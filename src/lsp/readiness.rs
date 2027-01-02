//! Tracks whether a language server has loaded the project it is asked about.
//!
//! Most servers answer requests while they are still loading, from whatever they know by
//! then: a single file, or nothing at all. The answers look complete, so the only way to
//! tell them apart is to know when loading is over, which every server announces
//! differently, see [`ReadinessSignal`].

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::time::timeout;

use crate::error::{CallwakeError, Result};
use crate::lsp::client::LspClient;
use crate::lsp::components::SCRIPTS_DOCUMENT;
use crate::lsp::csharp::FailedProjects;
use crate::lsp::elixir::{index_news, IndexNews};
use crate::lsp::java::BuildUpdates;
use crate::lsp::profile::Profile;
use crate::lsp::{bash, csharp, java, kotlin, scala};

/// Notification of `rust-analyzer` telling whether it has work left, sent to clients that
/// ask for it with [`SERVER_STATUS_CAPABILITY`].
pub const SERVER_STATUS_METHOD: &str = "experimental/serverStatus";

/// Notification of the C# server of Microsoft after it has loaded all projects.
pub const PROJECTS_LOADED_METHOD: &str = "workspace/projectInitializationComplete";

/// Notification of `kotlin-lsp` about loading the project with its build.
pub const WORKSPACE_IMPORT_METHOD: &str = "intellij/workspaceImportState";

/// Experimental client capability enabling [`SERVER_STATUS_METHOD`].
pub const SERVER_STATUS_CAPABILITY: &str = "serverStatusNotification";

/// A server that has not given its expected signal for this long is taken for one that never
/// does, such as an unusual version, instead of being waited for on every request.
const MISSING_SIGNAL_LIMIT: Duration = Duration::from_secs(60);

/// The same for a server that may have to download everything a project needs first.
const MISSING_IMPORT_LIMIT: Duration = Duration::from_secs(15 * 60);

/// How long to wait for the end of loading a project again.
const MISSING_RELOAD_LIMIT: Duration = Duration::from_secs(30);

/// Without one, `kotlin-lsp` only looks at the syntax of files, and does not say so.
const NO_BUILD: &str =
    "there is no Gradle or Maven build, so the language server knows nothing about the project";

/// How long `kotlin-lsp` may take to begin loading the project again after its build was changed.
const IMPORT_BEGIN_LIMIT: Duration = Duration::from_secs(3);

/// How long a progress token announced by `window/workDoneProgress/create` counts as running
/// before its `begin` arrives.
const ANNOUNCED_TOKEN_LIMIT: Duration = Duration::from_secs(1);

/// Upper bound on sleeping between two looks at the state, which also changes by the passing
/// of the limits above.
const RECHECK_INTERVAL: Duration = Duration::from_millis(250);

/// How long an index may take to be brought up to date if there is no progress about it. If nothing
/// is said after that, nothing will be.
const INDEX_REFRESH_LIMIT: Duration = Duration::from_secs(10);

/// Requests repeated because the project was loading while the server answered.
const MAX_ATTEMPTS: usize = 4;

/// Time granted to a server that is still loading to answer with what it has so far.
const PARTIAL_ANSWER_LIMIT: Duration = Duration::from_secs(5);

/// Lifecycle state of a language server session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ServerReadiness {
    Cold,
    Indexing,
    Ready,
}

/// How a server lets its clients know that it has loaded the project.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ReadinessSignal {
    /// `rust-analyzer`: [`SERVER_STATUS_METHOD`] with `quiescent: true`. Its progress is no
    /// substitute, because it pauses between phases and also covers `cargo check`.
    ServerStatus,
    /// Pyright and its forks: a log message with the number of source files found. They
    /// answer reference searches from the open files before that. Their progress reports
    /// belong to single requests or to the analysis of open files, see
    /// [`ProgressTracker::is_analyzing`], but not to loading.
    SourceScan,
    /// TypeScript servers: the end of the progress shown while `tsserver` loads a project,
    /// or any published diagnostics. A second process that only sees single files answers
    /// until then.
    ProjectLoad,
    /// The server of TypeScript 7: none. It loads the project before it answers anything about a
    /// file, so its answers are always final.
    OnDemand,
    /// `jdtls`: [`crate::lsp::java::STATUS_METHOD`] with
    /// `ServiceReady`. It reports progress for everything it does,
    /// also for single requests.
    ServiceReady,
    /// The C# server of Microsoft: [`PROJECTS_LOADED_METHOD`].
    ProjectsLoaded,
    /// `kotlin-lsp`: [`WORKSPACE_IMPORT_METHOD`]. It takes a second until it reports progress, and
    /// finds no errors in anything until the end of that.
    WorkspaceImport,
    /// `clangd`: none for single files, because it takes each on its own and reports on every
    /// version of it. Progress tells when it knows where symbols are used.
    EveryVersion,
    /// Several servers: none. They answer a request for the diagnostics of a file once they know
    /// all of them, whatever else there is to do. Progress tells when they know where symbols are
    /// used.
    FinalPulls,
    /// `bash-language-server`: a message in the log once it has read all scripts, and knows where
    /// symbols are used. Its reports are not needed.
    ScriptScan,
    /// Dart: the answer to a request, see [`crate::lsp::dart`].
    AnalysisRequest,
    /// Expert: a report on a document made for that, see [`crate::lsp::elixir`].
    BuildOnSave,
    /// Metals: a log message once the build is imported, and after that the answer to a command
    /// that compiles everything, see [`crate::lsp::scala`].
    CompileRequest,
    /// `sourcekit-lsp`: the answer to a request, see [`crate::lsp::swift`].
    IndexRequest,
    /// Sorbet: a notification that comes back once everything before it was handled, see
    /// [`crate::lsp::ruby`].
    Fence,
    /// Everything else: ready unless some progress is reported.
    #[default]
    ProgressOnly,
}

/// `gopls` shows what keeps it from loading the packages of a project as work that goes on until
/// that is corrected.
const LOAD_FAILURE: &str = "Error loading workspace";

/// How much of the project a request depends on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QueryScope {
    /// One file and what it imports.
    File,
    /// Every file of the project.
    Project,
}

/// State machine over everything a server says about its background work.
#[derive(Debug, Clone, Default)]
pub struct ProgressTracker {
    signal: ReadinessSignal,
    initialized_at: Option<Instant>,
    active_tokens: HashSet<String>,
    /// Tokens created by the server whose progress has not begun yet.
    announced_tokens: HashMap<String, Instant>,
    /// Latest `quiescent` flag, if the server sends any.
    quiescent: Option<bool>,
    /// The expected signal has arrived at least once.
    loaded_once: bool,
    seen_progress: bool,
    settle_count: u64,
    settled_at: Option<Instant>,
    generation: u64,
    config_problem: ConfigProblem,
    /// See [`ReadinessSignal::WorkspaceImport`].
    import_problem: Option<String>,
    /// A build was imported at least once without problems.
    has_imported: bool,
    import_token: Option<String>,
    /// When the server was last told about something that makes it load a project again.
    reload_asked_at: Option<Instant>,
    build_updates: BuildUpdates,
    /// See [`Profile::loading`].
    loading: Option<&'static [&'static str]>,
    /// See [`ReadinessSignal::BuildOnSave`].
    index: IndexRefresh,
    /// Tokens of the compilations that are going on, see [`ReadinessSignal::CompileRequest`].
    compilations: HashSet<String>,
    /// See [`kotlin::has_lost_connection`].
    has_lost_connection: bool,
    failed_projects: FailedProjects,
    /// The server says that it could not load the project.
    is_without_project: bool,
    /// Token of the work that stands for a project which cannot be loaded, and when it began. See
    /// [`LOAD_FAILURE`].
    load_failure: Option<(String, Instant)>,
}

/// Work on an index that is started again and again, as far as the log tells about it.
#[derive(Debug, Clone, Copy, Default)]
struct IndexRefresh {
    running_since: Option<Instant>,
    /// It has to be done once more, because something was changed in the meantime.
    is_pending: bool,
}

impl IndexRefresh {
    fn note(&mut self, news: IndexNews) {
        let now = Some(Instant::now());
        match news {
            IndexNews::Outdated if self.running_since.is_some() => self.is_pending = true,
            IndexNews::Outdated => self.running_since = now,
            IndexNews::Refreshed => {
                self.running_since = now.filter(|_| std::mem::take(&mut self.is_pending));
            }
        }
    }

    fn is_running(&self) -> bool {
        self.running_since
            .is_some_and(|since| since.elapsed() < INDEX_REFRESH_LIMIT)
    }
}

/// Complaint of Pyright about its configuration, which it then ignores in part or as a whole.
#[derive(Debug, Clone, Default)]
struct ConfigProblem {
    message: Option<String>,
    /// The project was loaded since, so the next message about the configuration starts over.
    is_settled: bool,
}

impl ConfigProblem {
    fn on_log_message(&mut self, is_error: bool, message: &str) {
        const LOADING: [&str; 3] = [
            "Loading configuration file",
            "Loading pyproject.toml file",
            "No configuration file found",
        ];
        const COMPLAINTS: [&str; 2] = ["Config ", "Pyproject file"];
        let complains = is_error && COMPLAINTS.iter().any(|start| message.starts_with(start));
        if !complains && !LOADING.iter().any(|start| message.starts_with(start)) {
            return;
        }
        if std::mem::take(&mut self.is_settled) {
            self.message = None;
        }
        if complains && self.message.is_none() {
            let line = message.lines().next().unwrap_or_default();
            self.message = Some(line.trim().to_string());
        }
    }
}

impl ProgressTracker {
    pub fn new(profile: &Profile) -> Self {
        Self {
            signal: profile.signal,
            loading: profile.loading,
            ..Self::default()
        }
    }

    pub fn signal(&self) -> ReadinessSignal {
        self.signal
    }

    pub fn state(&self) -> ServerReadiness {
        if self.initialized_at.is_none() && !self.has_running_work() {
            ServerReadiness::Cold
        } else if self.has_running_work() || self.is_loading(QueryScope::Project) {
            ServerReadiness::Indexing
        } else {
            ServerReadiness::Ready
        }
    }

    /// Returns true while answers to requests of the given `scope` may be incomplete because
    /// the project is still being loaded. Work that does not affect them, such as a compiler
    /// run, does not count.
    pub fn is_loading(&self, scope: QueryScope) -> bool {
        if let Some(quiescent) = self.quiescent {
            return !quiescent;
        }
        let limit = match self.signal {
            ReadinessSignal::ServiceReady
            | ReadinessSignal::ProjectsLoaded
            | ReadinessSignal::CompileRequest => MISSING_IMPORT_LIMIT,
            _ => MISSING_SIGNAL_LIMIT,
        };
        let missing_signal =
            !self.loaded_once && self.initialized_at.is_none_or(|at| at.elapsed() < limit);
        match self.signal {
            // Single files are analyzed without knowing about the others.
            ReadinessSignal::SourceScan | ReadinessSignal::ScriptScan => {
                scope == QueryScope::Project && missing_signal
            }
            ReadinessSignal::ServerStatus
            | ReadinessSignal::ProjectLoad
            | ReadinessSignal::CompileRequest => missing_signal || self.has_running_work(),
            ReadinessSignal::ProjectsLoaded => {
                let asked_at = self.reload_asked_at;
                missing_signal
                    || self.has_running_work()
                    || asked_at.is_some_and(|at| at.elapsed() < MISSING_RELOAD_LIMIT)
            }
            ReadinessSignal::WorkspaceImport => {
                let asked_at = self.reload_asked_at;
                // Reading files again is waited for by `LspClient::settle_kotlin`, which causes it.
                missing_signal
                    || self.import_token.is_some()
                    || asked_at.is_some_and(|at| at.elapsed() < IMPORT_BEGIN_LIMIT)
            }
            ReadinessSignal::ServiceReady => {
                let asked_at = self.reload_asked_at;
                missing_signal || asked_at.is_some_and(|at| at.elapsed() < MISSING_IMPORT_LIMIT)
            }
            // The others are asked, and wait on their own.
            ReadinessSignal::OnDemand
            | ReadinessSignal::AnalysisRequest
            | ReadinessSignal::IndexRequest
            | ReadinessSignal::Fence => false,
            ReadinessSignal::EveryVersion
            | ReadinessSignal::FinalPulls
            | ReadinessSignal::BuildOnSave => {
                scope == QueryScope::Project && self.has_running_work()
            }
            ReadinessSignal::ProgressOnly => self.has_running_work(),
        }
    }

    /// Returns true while any reported background work is unfinished.
    pub fn has_running_work(&self) -> bool {
        self.quiescent == Some(false)
            || (self.tracks_progress() && self.has_open_tokens(ANNOUNCED_TOKEN_LIMIT))
            || self.index.is_running()
    }

    /// Returns true while Pyright or one of its forks still has open files to analyze.
    ///
    /// They analyze in slices. After each one, they publish the diagnostics of every changed
    /// file, whether it was its turn yet or not. For those still waiting, these are the
    /// diagnostics of the previous content under the version of the new one. Right after that,
    /// they report progress if there is anything left to do, and its end once there is not.
    pub fn is_analyzing(&self) -> bool {
        // Progress begins after the client has confirmed it, which a busy server only notices
        // at the end of the next slice.
        self.signal == ReadinessSignal::SourceScan && self.has_open_tokens(MISSING_SIGNAL_LIMIT)
    }

    fn has_open_tokens(&self, announced_limit: Duration) -> bool {
        !self.active_tokens.is_empty()
            || self
                .announced_tokens
                .values()
                .any(|at| at.elapsed() < announced_limit)
    }

    /// Returns true while the server compiles, or may be about to, no matter who asked for it.
    pub fn is_compiling(&self) -> bool {
        !self.compilations.is_empty() || self.has_open_tokens(ANNOUNCED_TOKEN_LIMIT)
    }

    /// Returns true if the build could not be imported for a reason that may be gone by now.
    pub fn has_lost_connection(&self) -> bool {
        self.has_lost_connection && self.import_problem.is_some()
    }

    /// Returns true once the server has reported any background work.
    pub fn seen_progress(&self) -> bool {
        self.seen_progress
    }

    /// Number of times all reported background work has finished.
    pub fn settle_count(&self) -> u64 {
        self.settle_count
    }

    /// When all reported background work last finished.
    pub fn settled_at(&self) -> Option<Instant> {
        self.settled_at
    }

    /// Changes whenever loading starts, continues or ends, so that two equal values mean that
    /// nothing was loaded in between.
    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// Returns why the server does not follow the configuration of the project.
    pub fn config_problem(&self) -> Option<&str> {
        self.config_problem.message.as_deref()
    }

    /// Returns true if there is a project that the server could not load, so that it does not know
    /// all uses of anything.
    fn lacks_a_project(&self) -> bool {
        self.is_without_project || self.load_failure.is_some() || !self.failed_projects.is_empty()
    }

    /// Projects of a solution in C# that the server could not load.
    pub fn failed_projects(&self) -> &FailedProjects {
        &self.failed_projects
    }

    /// Returns true if no build could be imported so far. `kotlin-lsp` does not notice then that one
    /// is corrected.
    pub fn has_nothing_imported(&self) -> bool {
        self.import_problem.is_some() && !self.has_imported
    }

    /// Returns what keeps the server from loading the project, and since when. It goes on trying
    /// for every file.
    pub fn load_failure(&self) -> Option<(&str, Instant)> {
        let (_, since) = self.load_failure.as_ref()?;
        Some((self.config_problem()?, *since))
    }

    /// Returns why the server knows nothing about the project, or not enough.
    pub fn import_problem(&self) -> Option<&str> {
        self.import_problem.as_deref()
    }

    /// Records the end of the `initialize` handshake.
    ///
    /// `answers_pulls` tells that the server computes diagnostics on request. No TypeScript
    /// server built on `tsserver` does, and one that does has to load the project before it
    /// can answer anything, so there is no signal to wait for.
    pub fn on_initialized(&mut self, answers_pulls: bool) {
        self.initialized_at = Some(Instant::now());
        if answers_pulls && self.signal == ReadinessSignal::ProjectLoad {
            self.signal = ReadinessSignal::ProgressOnly;
        }
    }

    /// Records a `window/workDoneProgress/create` request.
    pub fn on_progress_created(&mut self, token: String) {
        if !self.is_about_loading(&token) {
            return;
        }
        self.announced_tokens.insert(token, Instant::now());
        if self.tracks_progress() {
            self.note_loading_progress();
        }
    }

    /// Processes the `value` of a `$/progress` notification about a [`LOAD_FAILURE`]. Returns false
    /// for anything else.
    pub fn on_load_failure(&mut self, token: &str, value: &Value) -> bool {
        let is_known = self
            .load_failure
            .as_ref()
            .is_some_and(|(own, _)| own == token);
        if value["title"] == LOAD_FAILURE {
            // Its announcement counted as loading.
            self.announced_tokens.remove(token);
            self.load_failure = Some((token.to_string(), Instant::now()));
            self.seen_progress = true;
        } else if !is_known {
            return false;
        }
        if value["kind"] == "end" {
            self.load_failure = None;
            self.config_problem.message = None;
            self.settle();
        } else if let Some(line) = value["message"]
            .as_str()
            .and_then(|text| text.lines().next())
        {
            self.config_problem.message = Some(line.trim().to_string());
        }
        self.generation += 1;
        true
    }

    /// Processes a `$/progress` notification payload. Only `begin` has a `title`.
    pub fn on_progress(&mut self, token: String, kind: &str, title: &str) {
        if !self.is_about_loading(&token) {
            return;
        }
        if kind == "end" && self.compilations.remove(&token) {
            return;
        }
        let is_scala = self.signal == ReadinessSignal::CompileRequest;
        if title.contains(SCRIPTS_DOCUMENT) || (is_scala && scala::is_own_work(title)) {
            if is_scala && scala::is_compilation(title) {
                self.compilations.insert(token.clone());
            }
            // Its announcement counted as loading.
            if self.announced_tokens.remove(&token).is_some() && self.tracks_progress() {
                self.generation -= 1;
            }
            return;
        }
        if !self.tracks_progress() {
            self.announced_tokens.remove(&token);
            // Unlike single requests, the analysis of open files has no title.
            if kind == "begin" && title.is_empty() {
                self.active_tokens.insert(token);
            } else if kind == "end" {
                self.active_tokens.remove(&token);
            }
            return;
        }
        if self.signal == ReadinessSignal::WorkspaceImport {
            let has_begun = kind == "begin" && title == "Importing";
            if has_begun {
                self.import_token = Some(token.clone());
                self.generation += 1;
            } else if kind == "end" && self.import_token.as_ref() == Some(&token) {
                self.import_token = None;
            }
            if self.reload_asked_at.is_some() {
                // It begins after the changed files were read.
                self.reload_asked_at = (!has_begun).then(Instant::now);
            }
        }
        match kind {
            // No other kind, because a last `report` may come after the `end`.
            "begin" => {
                self.seen_progress = true;
                self.announced_tokens.remove(&token);
                if self.active_tokens.insert(token) {
                    self.note_loading_progress();
                }
            }
            "end" => {
                self.announced_tokens.remove(&token);
                if self.active_tokens.remove(&token) {
                    self.note_loading_progress();
                    let has_own_end = matches!(
                        self.signal,
                        ReadinessSignal::WorkspaceImport | ReadinessSignal::CompileRequest
                    );
                    if self.active_tokens.is_empty() && !has_own_end {
                        self.settle();
                        if self.signal == ReadinessSignal::ProjectLoad {
                            self.loaded_once = true;
                        }
                    }
                }
            }
            _ => {}
        }
    }

    /// Processes a [`SERVER_STATUS_METHOD`] notification payload.
    pub fn on_server_status(&mut self, params: &Value) {
        let Some(quiescent) = params.get("quiescent").and_then(Value::as_bool) else {
            return;
        };
        self.seen_progress = true;
        // `rust-analyzer` finds no uses of anything then.
        self.is_without_project = params["health"] == "error";
        if self.quiescent.replace(quiescent) == Some(quiescent) {
            return;
        }
        self.generation += 1;
        if quiescent {
            self.loaded_once = true;
            self.settle();
        }
    }

    /// See [`crate::lsp::client::LspClient::expect_project_reload`].
    pub fn expect_reload(&mut self) {
        if matches!(
            self.signal,
            ReadinessSignal::ProjectsLoaded
                | ReadinessSignal::WorkspaceImport
                | ReadinessSignal::ServiceReady
        ) {
            if self.reload_asked_at.is_none() {
                self.build_updates = BuildUpdates::default();
            }
            self.build_updates.note_sent();
            self.reload_asked_at = Some(Instant::now());
            self.generation += 1;
        }
    }

    /// Looks for the end of the source file scan, or of loading a project again, in a
    /// `window/logMessage` text. Returns true if the message was about it.
    pub fn on_log_message(&mut self, is_error: bool, message: &str) -> bool {
        if self.signal == ReadinessSignal::ProjectsLoaded {
            self.failed_projects.note(is_error, message);
            return self.on_reload_message(message);
        }
        if self.signal == ReadinessSignal::ProgressOnly {
            self.failed_projects.note(is_error, message);
            return false;
        }
        if self.signal == ReadinessSignal::ServiceReady {
            if java::has_given_up(message) {
                self.on_java_build(false);
            } else if java::has_failed_to_load(message) && self.build_updates.note_failure() {
                self.config_problem.message = Some(java::BUILD_FAILED.to_string());
                self.generation += 1;
            }
            return false;
        }
        if self.signal == ReadinessSignal::ScriptScan && bash::has_read_scripts(message) {
            self.loaded_once = true;
            self.generation += 1;
            return true;
        }
        if self.signal == ReadinessSignal::BuildOnSave {
            let Some(news) = index_news(message) else {
                return false;
            };
            self.index.note(news);
            self.generation += 1;
            return true;
        }
        if self.signal == ReadinessSignal::WorkspaceImport {
            self.has_lost_connection |= kotlin::has_lost_connection(message);
            return false;
        }
        if self.signal == ReadinessSignal::CompileRequest {
            let Some(news) = scala::import_news(message) else {
                return false;
            };
            if let scala::ImportNews::Failed(problem) = news {
                self.import_problem = Some(problem.to_string());
            }
            self.loaded_once = true;
            self.generation += 1;
            self.settle();
            return true;
        }
        if self.signal != ReadinessSignal::SourceScan {
            return false;
        }
        self.config_problem.on_log_message(is_error, message);
        if !reports_source_scan(message) {
            return false;
        }
        self.config_problem.is_settled = true;
        self.loaded_once = true;
        self.generation += 1;
        self.settle();
        true
    }

    fn on_reload_message(&mut self, message: &str) -> bool {
        let Some(time) = csharp::reload_time(message) else {
            return false;
        };
        // If it had begun before, the server loads the project once more.
        let covers = |asked_at: Instant| asked_at.elapsed() > time;
        if self.reload_asked_at.is_none_or(covers) {
            self.reload_asked_at = None;
        }
        self.generation += 1;
        self.settle();
        true
    }

    /// Processes a [`crate::lsp::java::STATUS_METHOD`] notification payload.
    pub fn on_language_status(&mut self, params: &Value) {
        if self.signal != ReadinessSignal::ServiceReady {
            return;
        }
        match params["type"].as_str() {
            Some("ServiceReady") => {
                self.loaded_once = true;
                self.generation += 1;
                self.settle();
            }
            Some("ProjectStatus") => self.on_java_build(params["message"] == "OK"),
            _ => {}
        }
    }

    /// Processes the end of loading a build in Java.
    fn on_java_build(&mut self, is_ok: bool) {
        if let Some(is_ok) = self.build_updates.on_answer(is_ok) {
            self.reload_asked_at = None;
            self.generation += 1;
            self.config_problem.message = (!is_ok).then(|| java::BUILD_FAILED.to_string());
        }
    }

    /// Processes a [`WORKSPACE_IMPORT_METHOD`] notification payload.
    pub fn on_workspace_import(&mut self, params: &Value) {
        let folders = params["folders"].as_array().map_or(&[][..], Vec::as_slice);
        if self.signal != ReadinessSignal::WorkspaceImport || params["phase"] != "FINISHED" {
            return;
        }
        self.import_token = None;
        let failed = folders.iter().find(|folder| folder["status"] != "SUCCESS");
        self.has_lost_connection &= failed.is_some();
        self.has_imported |= failed.is_none();
        self.import_problem = failed.map(|folder| {
            let has_none = folder["message"] == "noBuildSystemFound";
            let problem = if has_none {
                NO_BUILD
            } else {
                java::BUILD_FAILED
            };
            problem.to_string()
        });
        self.loaded_once = true;
        self.generation += 1;
        self.settle();
    }

    /// Processes a [`PROJECTS_LOADED_METHOD`] notification.
    pub fn on_projects_loaded(&mut self) {
        if self.signal == ReadinessSignal::ProjectsLoaded {
            self.loaded_once = true;
            self.generation += 1;
            self.settle();
        }
    }

    /// Records a `textDocument/publishDiagnostics` notification.
    pub fn on_diagnostics_published(&mut self) {
        // `tsserver` only analyzes files once it has loaded their project.
        if self.signal == ReadinessSignal::ProjectLoad && !self.loaded_once {
            self.loaded_once = true;
            self.generation += 1;
        }
    }

    fn is_about_loading(&self, token: &str) -> bool {
        self.loading
            .is_none_or(|starts| starts.iter().any(|start| token.starts_with(start)))
    }

    fn tracks_progress(&self) -> bool {
        !matches!(
            self.signal,
            ReadinessSignal::SourceScan | ReadinessSignal::ServiceReady
        )
    }

    fn note_loading_progress(&mut self) {
        // Next to an explicit status, progress only tells what the server is busy with.
        if self.quiescent.is_none() && self.signal != ReadinessSignal::WorkspaceImport {
            self.generation += 1;
        }
    }

    fn settle(&mut self) {
        self.settle_count += 1;
        self.settled_at = Some(Instant::now());
    }
}

/// Recognizes `Found 12 source files`, `Found 1 source file` and `No source files found.`
fn reports_source_scan(message: &str) -> bool {
    let message = message.trim();
    if message.starts_with("No source files found") {
        return true;
    }
    message
        .strip_prefix("Found ")
        .and_then(|rest| rest.split_once(" source file"))
        .is_some_and(|(count, _)| count.parse::<u64>().is_ok())
}

/// Answer of a server together with whether it can be relied on.
#[derive(Debug, Clone, PartialEq)]
pub struct LoadedAnswer {
    pub value: Value,
    /// The project was still loading, so `value` may lack anything.
    pub indexing: bool,
}

/// Returns true for errors that only mean that the server is busy changing its state.
fn is_transient(err: &CallwakeError) -> bool {
    matches!(
        err,
        CallwakeError::LspRpc { .. } | CallwakeError::Timeout(_) | CallwakeError::Protocol(_)
    )
}

impl LspClient {
    /// Waits until the project is loaded as far as `scope` needs it. Returns false when
    /// `deadline` passes first. Does not wait at all on a loaded server.
    pub async fn wait_until_loaded(&self, scope: QueryScope, deadline: Instant) -> Result<bool> {
        self.wait_while(|progress| progress.is_loading(scope), deadline)
            .await
    }

    /// Waits as long as the server `is_busy`, and returns false when `deadline` passes first.
    pub(super) async fn wait_while(
        &self,
        is_busy: impl Fn(&ProgressTracker) -> bool,
        deadline: Instant,
    ) -> Result<bool> {
        let mut activity = self.subscribe_activity();
        loop {
            activity.borrow_and_update();
            if !is_busy(&self.progress()) {
                return Ok(true);
            }
            if !self.is_alive() {
                return Err(CallwakeError::ServerExited(
                    "process ended while loading the project".into(),
                ));
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Ok(false);
            }
            let _ = timeout(remaining.min(RECHECK_INTERVAL), activity.changed()).await;
        }
    }

    /// Sends a request once the project is loaded, and again if loading went on while the
    /// server was answering, because the answer may then stem from any point in between.
    ///
    /// Waits at most `limit` for loading. After that, the server gets a short time to answer
    /// with what it has, and the result is marked as `indexing`.
    pub async fn answer_when_loaded<F>(
        &self,
        scope: QueryScope,
        limit: Duration,
        ask: impl Fn() -> F,
    ) -> Result<LoadedAnswer>
    where
        F: Future<Output = Result<Value>>,
    {
        self.check_connection()?;
        if let (QueryScope::Project, Some(problem)) = (scope, self.index_problem()) {
            return Err(CallwakeError::Config(problem.to_string()));
        }
        let deadline = Instant::now() + limit;
        let mut attempt = 0;
        // Only one server needs to be asked for it.
        let mut is_built = true;
        loop {
            attempt += 1;
            if !self.wait_until_loaded(scope, deadline).await? {
                let value = match timeout(PARTIAL_ANSWER_LIMIT, ask()).await {
                    Err(_) => Value::Null,
                    Ok(Err(err)) if is_transient(&err) => Value::Null,
                    Ok(answer) => answer?,
                };
                return Ok(LoadedAnswer {
                    value,
                    indexing: true,
                });
            }

            match self.progress().signal() {
                ReadinessSignal::ServiceReady => {
                    let left = deadline.saturating_duration_since(Instant::now());
                    is_built = self.build_java(left).await?;
                }
                ReadinessSignal::WorkspaceImport => {
                    is_built = self.settle_kotlin(deadline).await?;
                }
                ReadinessSignal::AnalysisRequest => is_built = self.settle_dart(deadline).await?,
                ReadinessSignal::BuildOnSave => {
                    is_built = self.pass_fence(deadline).await?
                        && self.wait_until_loaded(scope, deadline).await?;
                }
                ReadinessSignal::CompileRequest => is_built = self.compile_scala(deadline).await?,
                ReadinessSignal::IndexRequest => is_built = self.settle_swift(deadline).await?,
                ReadinessSignal::Fence => is_built = self.pass_sorbet_fence(deadline).await?,
                _ => {}
            }
            if scope == QueryScope::Project {
                let problem = self.progress().import_problem().map(str::to_string);
                let knows_nothing =
                    |problem: &String| [NO_BUILD, scala::NO_IMPORT].contains(&&**problem);
                if let Some(problem) = problem.filter(knows_nothing) {
                    return Err(CallwakeError::Config(problem));
                }
            }
            let generation = self.progress().generation();
            let answer = ask().await;
            let progress = self.progress();
            let undisturbed = progress.generation() == generation;
            let retry = !undisturbed && attempt < MAX_ATTEMPTS;
            match answer {
                Err(CallwakeError::LspRpc { .. }) if retry => {}
                Err(err) => return Err(err),
                Ok(_) if retry => {}
                Ok(value) => {
                    return Ok(LoadedAnswer {
                        value,
                        indexing: !undisturbed
                            || !is_built
                            || progress.is_loading(scope)
                            || progress.lacks_a_project()
                            || self.shown_error().is_some(),
                    })
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_project_that_cannot_be_loaded_is_not_waited_for() {
        let mut gopls = ProgressTracker {
            initialized_at: Some(Instant::now()),
            loaded_once: true,
            ..ProgressTracker::default()
        };
        let failure = json!({
            "kind": "begin",
            "title": LOAD_FAILURE,
            "message": "go.mod:1: unknown directive: modul\nmore",
        });
        gopls.on_progress_created("7".to_string());
        assert!(gopls.is_loading(QueryScope::File));
        assert!(!gopls.on_load_failure("7", &json!({ "kind": "begin", "title": "Setting up" })));
        assert!(gopls.on_load_failure("7", &failure));
        assert!(!gopls.is_loading(QueryScope::Project));
        let expected = Some("go.mod:1: unknown directive: modul");
        assert_eq!(gopls.config_problem(), expected);

        let report = json!({ "kind": "report", "message": "go.mod:2: unknown directive: goo" });
        assert!(gopls.on_load_failure("7", &report));
        let expected = Some("go.mod:2: unknown directive: goo");
        assert_eq!(gopls.config_problem(), expected);
        assert!(gopls.on_load_failure("7", &json!({ "kind": "end", "message": "Done." })));
        assert_eq!(gopls.config_problem(), None);
        assert!(!gopls.on_load_failure("7", &json!({ "kind": "end" })));
    }

    #[test]
    fn compilations_of_metals_are_not_loading() {
        let mut tracker = ProgressTracker {
            signal: ReadinessSignal::CompileRequest,
            loaded_once: true,
            ..ProgressTracker::default()
        };
        let token = || "a".to_string();
        tracker.on_progress_created(token());
        assert!(tracker.is_compiling(), "what it is about is not known yet");
        tracker.on_progress(token(), "begin", "Compiling root");
        let generation = tracker.generation();
        assert!(tracker.is_compiling() && !tracker.is_loading(QueryScope::Project));
        tracker.on_progress(token(), "report", "");
        assert!(tracker.is_compiling());
        tracker.on_progress(token(), "end", "");
        assert!(!tracker.is_compiling() && tracker.generation() == generation);
        tracker.on_progress(token(), "begin", "Loading presentation compiler");
        assert!(!tracker.is_compiling());
    }

    #[test]
    fn a_lost_connection_is_forgotten_after_an_import() {
        let mut tracker = ProgressTracker {
            signal: ReadinessSignal::WorkspaceImport,
            ..ProgressTracker::default()
        };
        let import = |status: &str| serde_json::json!({ "phase": "FINISHED", "folders": [{ "status": status }] });
        tracker.on_workspace_import(&import("FAILED"));
        assert!(!tracker.has_lost_connection());
        let message =
            "Unable to import a Gradle project: org.gradle.tooling.GradleConnectionException";
        tracker.on_log_message(true, message);
        tracker.on_workspace_import(&import("FAILED"));
        assert!(tracker.has_lost_connection());
        tracker.on_workspace_import(&import("SUCCESS"));
        assert!(!tracker.has_lost_connection());
    }
    use serde_json::json;

    fn tracker(preset: &str) -> ProgressTracker {
        let mut tracker = ProgressTracker::new(&Profile::for_preset(Some(preset)));
        assert_eq!(tracker.state(), ServerReadiness::Cold);
        tracker.on_initialized(false);
        tracker
    }

    #[test]
    fn progress_of_single_requests_is_not_loading() {
        let mut php = tracker("phpantom");
        for token in ["phpantom/references/4", "phpantom/workspace-diagnostics/5"] {
            php.on_progress_created(token.to_string());
            php.on_progress(token.to_string(), "begin", "PHPantom: References");
        }
        assert_eq!(loading(&php), [false, false]);
        assert_eq!(php.generation(), 0);
        php.on_progress("phpantom/indexing/0".to_string(), "begin", "Indexing");
        assert_eq!(loading(&php), [false, true]);
        php.on_progress("phpantom/indexing/0".to_string(), "end", "");
        assert_eq!(loading(&php), [false, false]);

        let mut vtsls = tracker("vtsls");
        vtsls.on_progress_created("a".to_string());
        assert_eq!(vtsls.generation(), 1);
        let title = format!("Analyzing '{SCRIPTS_DOCUMENT}-1' and its dependencies");
        vtsls.on_progress("a".to_string(), "begin", &title);
        vtsls.on_progress("a".to_string(), "end", "");
        assert_eq!(vtsls.generation(), 0);

        // These load everything before they answer.
        for preset in ["lua-language-server", "dart"] {
            let mut server = tracker(preset);
            server.on_progress("1".to_string(), "begin", "Processing references");
            assert_eq!(loading(&server), [false, false], "{preset}");
            assert_eq!(server.generation(), 0);
        }
    }

    #[test]
    fn index_of_elixir_is_refreshed_after_each_build() {
        let mut expert = tracker("expert");
        let (built, refreshed) = ("Compiled shop in 20 ms", "Index refresh finished");
        for (message, is_refreshing) in [
            (built, true),
            (refreshed, false),
            (built, true),
            // The project was built again before the index was done.
            (built, true),
            ("Opened file:///a.ex", true),
            (refreshed, true),
            (refreshed, false),
        ] {
            expert.on_log_message(false, message);
            assert_eq!(loading(&expert), [false, is_refreshing], "{message}");
        }
    }

    fn loading(tracker: &ProgressTracker) -> [bool; 2] {
        [QueryScope::File, QueryScope::Project].map(|scope| tracker.is_loading(scope))
    }

    #[test]
    fn progress_tokens_are_followed_from_creation_to_end() {
        let mut tracker = tracker("gopls");
        assert_eq!(tracker.state(), ServerReadiness::Ready);
        assert_eq!(loading(&tracker), [false, false]);

        // The server may take a moment between announcing work and starting it.
        tracker.on_progress_created("tok1".to_string());
        assert_eq!(tracker.state(), ServerReadiness::Indexing);
        assert!(!tracker.seen_progress());
        tracker.on_progress("tok1".to_string(), "begin", "Loading");
        tracker.on_progress("tok2".to_string(), "begin", "Loading");
        tracker.on_progress("tok1".to_string(), "report", "");
        assert_eq!(loading(&tracker), [true, true]);

        // Only the end of the last active token counts as settling.
        tracker.on_progress("tok1".to_string(), "end", "");
        assert_eq!(tracker.state(), ServerReadiness::Indexing);
        assert_eq!(tracker.settle_count(), 0);
        tracker.on_progress("tok2".to_string(), "end", "");
        assert_eq!(tracker.state(), ServerReadiness::Ready);
        assert_eq!(tracker.settle_count(), 1);
        assert!(tracker.settled_at().is_some());
        tracker.on_progress("unknown".to_string(), "end", "");
        assert_eq!(tracker.settle_count(), 1);
    }

    #[test]
    fn announced_work_that_never_starts_is_forgotten() {
        let mut tracker = tracker("gopls");
        tracker.on_progress_created("lost".to_string());
        assert!(tracker.has_running_work());
        let created = tracker.announced_tokens.get_mut("lost").unwrap();
        *created -= ANNOUNCED_TOKEN_LIMIT;
        assert!(!tracker.has_running_work());
    }

    #[test]
    fn work_reported_before_initialization_ends_counts() {
        let mut tracker = ProgressTracker::new(&Profile::default());
        tracker.on_progress("early".to_string(), "begin", "Loading");
        assert_eq!(tracker.state(), ServerReadiness::Indexing);
        tracker.on_initialized(false);
        assert_eq!(tracker.state(), ServerReadiness::Indexing);
        tracker.on_progress("early".to_string(), "end", "");
        assert_eq!(tracker.state(), ServerReadiness::Ready);
    }

    #[test]
    fn server_status_decides_over_progress() {
        let status = |quiescent: bool| json!({ "health": "ok", "quiescent": quiescent });
        let mut tracker = tracker("rust-analyzer");
        // Nothing heard yet does not mean that there is nothing to load.
        assert_eq!(loading(&tracker), [true, true]);

        tracker.on_server_status(&status(false));
        // Phases follow each other with gaps that must not be taken for the end.
        for phase in ["Fetching", "Roots Scanned"] {
            tracker.on_progress(phase.to_string(), "begin", "Loading");
            tracker.on_progress(phase.to_string(), "end", "");
            assert_eq!(loading(&tracker), [true, true], "{phase}");
        }

        let generation = tracker.generation();
        tracker.on_server_status(&status(true));
        assert_ne!(tracker.generation(), generation);
        assert_eq!(loading(&tracker), [false, false]);
        assert_eq!(tracker.state(), ServerReadiness::Ready);

        // A compiler run is work in progress, but does not hold up other requests.
        let generation = tracker.generation();
        tracker.on_progress("flycheck".to_string(), "begin", "Loading");
        assert_eq!(loading(&tracker), [false, false]);
        assert_eq!(tracker.state(), ServerReadiness::Indexing);
        // Repeated and malformed reports change nothing.
        tracker.on_server_status(&status(true));
        tracker.on_server_status(&json!({ "health": "warning" }));
        assert_eq!(tracker.generation(), generation);

        // Changed manifests make the server load the project again.
        tracker.on_server_status(&status(false));
        assert_eq!(loading(&tracker), [true, true]);

        assert!(!tracker.lacks_a_project());
        tracker.on_server_status(&json!({ "health": "error", "quiescent": true }));
        assert!(tracker.lacks_a_project());
        tracker.on_server_status(&status(true));
        assert!(!tracker.lacks_a_project());
    }

    #[test]
    fn java_is_loaded_once_the_server_says_so() {
        let status = |kind: &str, message: &str| json!({ "type": kind, "message": message });
        let mut tracker = tracker("jdtls");
        assert_eq!(loading(&tracker), [true, true]);
        // It reports progress for each part of the build and for single requests.
        tracker.on_progress("import".to_string(), "begin", "Importing");
        tracker.on_progress("import".to_string(), "end", "");
        tracker.on_language_status(&status("Started", "Ready"));
        assert_eq!(loading(&tracker), [true, true]);
        tracker.on_language_status(&status("ProjectStatus", "WARNING"));
        assert!(tracker.config_problem.message.is_some());
        tracker.on_language_status(&status("ProjectStatus", "OK"));
        assert!(tracker.config_problem.message.is_none());

        // A changed build is loaded on request, and the status does not say that this failed.
        tracker.on_language_status(&status("ServiceReady", "ServiceReady"));
        assert_eq!(loading(&tracker), [false, false]);
        let failed = "Synchronize project shop failed due to an error connecting to the Gradle \
                      build. org.gradle.tooling.BuildActionFailureException";
        tracker.expect_reload();
        tracker.on_log_message(true, "Could not fetch model of type 'Map'");
        tracker.on_log_message(false, failed);
        assert_eq!(loading(&tracker), [true, true]);
        tracker.on_language_status(&status("ProjectStatus", "OK"));
        assert_eq!(loading(&tracker), [false, false]);
        assert_eq!(tracker.config_problem(), Some(java::BUILD_FAILED));
        // The first answer is about what was there before the second change.
        tracker.expect_reload();
        tracker.expect_reload();
        tracker.on_language_status(&status("ProjectStatus", "OK"));
        assert_eq!(loading(&tracker), [true, true]);
        tracker.on_language_status(&status("ProjectStatus", "OK"));
        assert_eq!(loading(&tracker), [false, false]);
        assert_eq!(tracker.config_problem(), None);
        tracker.expect_reload();
        let broken = "An internal error occurred during: \"Updating project configurations\".";
        tracker.on_log_message(true, broken);
        assert_eq!(loading(&tracker), [false, false]);
        assert_eq!(tracker.config_problem(), Some(java::BUILD_FAILED));

        let generation = tracker.generation();
        tracker.on_language_status(&status("ServiceReady", "ServiceReady"));
        assert_ne!(tracker.generation(), generation);
        assert_eq!(loading(&tracker), [false, false]);
        tracker.on_progress("search".to_string(), "begin", "Searching");
        assert_eq!(loading(&tracker), [false, false]);
    }

    #[test]
    fn csharp_is_loaded_once_all_projects_are() {
        let mut tracker = tracker("roslyn-language-server");
        assert_eq!(loading(&tracker), [true, true]);
        tracker.on_progress("restore".to_string(), "begin", "Restoring");
        tracker.on_progress("restore".to_string(), "end", "");
        assert_eq!(loading(&tracker), [true, true]);
        tracker.on_projects_loaded();
        assert_eq!(loading(&tracker), [false, false]);
    }

    #[test]
    fn csharp_loads_a_project_again_after_it_was_asked() {
        let mut tracker = tracker("roslyn-language-server");
        tracker.on_projects_loaded();
        let done = |millis: u32| {
            format!("[LanguageServerProjectSystem] Completed (re)load of 1 project(s) in 00:00:00.{millis:03}")
        };
        tracker.expect_reload();
        assert_eq!(loading(&tracker), [true, true]);
        std::thread::sleep(Duration::from_millis(20));
        // This one had begun before, so it may not know the change.
        assert!(tracker.on_log_message(false, &done(900)));
        assert_eq!(loading(&tracker), [true, true]);
        assert!(!tracker.on_log_message(false, "Loading Shop.csproj"));
        assert!(tracker.on_log_message(false, &done(1)));
        assert_eq!(loading(&tracker), [false, false]);
    }

    #[test]
    fn kotlin_is_loaded_once_its_build_is() {
        let mut tracker = tracker("kotlin-lsp");
        assert_eq!(loading(&tracker), [true, true]);
        let state = |phase: &str, folder: Value| json!({ "phase": phase, "folders": [folder] });
        tracker.on_progress("a".to_string(), "begin", "Importing");
        tracker.on_workspace_import(&state("STARTED", json!({})));
        tracker.on_progress("a".to_string(), "end", "");
        assert_eq!(loading(&tracker), [true, true]);
        let failed = json!({ "status": "FAILED", "message": "Gradle sync failed" });
        tracker.on_workspace_import(&state("FINISHED", failed.clone()));
        assert!(tracker.has_nothing_imported());
        tracker.on_workspace_import(&state("FINISHED", json!({ "status": "SUCCESS" })));
        assert_eq!(loading(&tracker), [false, false]);
        assert_eq!(tracker.import_problem(), None);

        tracker.expect_reload();
        assert_eq!(loading(&tracker), [true, true]);
        let generation = tracker.generation();
        tracker.on_progress("b".to_string(), "begin", "Indexing");
        tracker.on_progress("b".to_string(), "end", "");
        assert_eq!(loading(&tracker), [true, true]);
        assert_eq!(tracker.generation(), generation);
        tracker.on_progress("c".to_string(), "begin", "Importing");
        assert_ne!(tracker.generation(), generation);
        tracker.on_progress("c".to_string(), "end", "");
        tracker.on_workspace_import(&state("FINISHED", failed));
        assert!(!tracker.has_nothing_imported());
        assert_eq!(loading(&tracker), [false, false]);
        assert!(tracker
            .import_problem()
            .unwrap()
            .contains("could not be loaded"));
        let blocked = json!({ "status": "BLOCKED", "message": "noBuildSystemFound" });
        tracker.on_workspace_import(&state("FINISHED", blocked));
        assert!(tracker
            .import_problem()
            .unwrap()
            .contains("there is no Gradle"));
    }

    #[test]
    fn only_searches_wait_for_the_index_of_clangd() {
        let mut tracker = tracker("clangd");
        assert_eq!(loading(&tracker), [false, false]);
        tracker.on_progress("index".to_string(), "begin", "indexing");
        assert_eq!(loading(&tracker), [false, true]);
        tracker.on_progress("index".to_string(), "end", "");
        assert_eq!(loading(&tracker), [false, false]);
        // Only the server for Java sends these.
        tracker.on_language_status(&json!({ "type": "ProjectStatus", "message": "WARNING" }));
        assert!(tracker.config_problem.message.is_none());
    }

    #[test]
    fn source_scan_ends_with_its_log_message() {
        for preset in ["pyright", "basedpyright"] {
            let mut tracker = tracker(preset);
            assert_eq!(loading(&tracker), [false, true]);
            assert!(!tracker.on_log_message(false, "No include entries specified; assuming /repo"));
            assert!(!tracker.on_log_message(false, "Found that source file"));
            // Progress of a single request says nothing about loading.
            tracker.on_progress_created("references".to_string());
            tracker.on_progress("references".to_string(), "begin", "Loading");
            tracker.on_progress("references".to_string(), "end", "");
            assert_eq!(loading(&tracker), [false, true]);

            assert!(tracker.on_log_message(false, "Found 1246 source files"));
            assert_eq!(loading(&tracker), [false, false]);
            let generation = tracker.generation();
            tracker.on_progress("references".to_string(), "begin", "Loading");
            assert_eq!(tracker.generation(), generation);
            assert_eq!(tracker.state(), ServerReadiness::Ready);
        }
        assert!(reports_source_scan("Found 1 source file"));
        assert!(reports_source_scan("No source files found."));
        assert!(!tracker("gopls").on_log_message(false, "Found 3 source files"));
    }

    #[test]
    fn analysis_of_open_files_is_told_from_requests() {
        for preset in ["pyright", "basedpyright"] {
            let mut tracker = tracker(preset);
            assert!(tracker.on_log_message(false, "Found 3 source files"));
            let generation = tracker.generation();
            assert!(!tracker.is_analyzing());

            // Until it begins, any progress may be the one of the analysis.
            tracker.on_progress_created("references".to_string());
            assert!(tracker.is_analyzing());
            tracker.on_progress("references".to_string(), "begin", "Finding references");
            assert!(!tracker.is_analyzing());

            tracker.on_progress_created("analysis".to_string());
            assert!(tracker.is_analyzing());
            tracker.on_progress("analysis".to_string(), "begin", "");
            tracker.on_progress("analysis".to_string(), "report", "");
            tracker.on_progress("references".to_string(), "end", "");
            assert!(tracker.is_analyzing());
            tracker.on_progress("analysis".to_string(), "end", "");
            assert!(!tracker.is_analyzing());

            // Other requests do not depend on it.
            assert_eq!(tracker.generation(), generation);
            assert_eq!(tracker.settle_count(), 1);
            assert_eq!(tracker.state(), ServerReadiness::Ready);
        }

        let mut other = tracker("gopls");
        other.on_progress("load".to_string(), "begin", "");
        assert!(!other.is_analyzing());
    }

    #[test]
    fn project_load_is_awaited_until_progress_ends_or_diagnostics_arrive() {
        for preset in ["vtsls", "typescript-language-server"] {
            let mut by_progress = tracker(preset);
            assert_eq!(loading(&by_progress), [true, true]);
            by_progress.on_progress("load".to_string(), "begin", "Loading");
            assert_eq!(loading(&by_progress), [true, true]);
            by_progress.on_progress("load".to_string(), "end", "");
            assert_eq!(loading(&by_progress), [false, false]);
            // Opening a file of another project loads that one too.
            by_progress.on_progress_created("next".to_string());
            assert_eq!(loading(&by_progress), [true, true]);

            let mut by_push = tracker(preset);
            by_push.on_diagnostics_published();
            assert_eq!(loading(&by_push), [false, false]);
        }

        let mut native = ProgressTracker::new(&Profile::for_preset(Some("vtsls")));
        native.on_initialized(true);
        assert_eq!(loading(&native), [false, false]);
    }

    #[test]
    fn missing_signal_is_not_awaited_forever() {
        // Its progress is about projects that no request is waiting for.
        let mut on_demand = ProgressTracker::new(&Profile::for_preset(Some("tsc")));
        on_demand.on_initialized(true);
        on_demand.on_progress("t".to_string(), "begin", "Loading");
        assert_eq!(loading(&on_demand), [false, false]);

        for preset in ["rust-analyzer", "pyright", "vtsls"] {
            let mut tracker = tracker(preset);
            assert!(tracker.is_loading(QueryScope::Project), "{preset}");
            let Some(long_ago) = Instant::now().checked_sub(MISSING_SIGNAL_LIMIT) else {
                return;
            };
            tracker.initialized_at = Some(long_ago);
            assert!(!tracker.is_loading(QueryScope::Project), "{preset}");
        }
    }
}
