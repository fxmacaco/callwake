//! Decides how long `check` waits for a language server to report on a document.

use std::time::{Duration, Instant};

use serde_json::json;
use tokio::time::timeout;

use crate::daemon::root::Language;
use crate::error::{CallwakeError, DaemonError, Result};
use crate::lsp::client::LspClient;
use crate::lsp::components::missing_packages;
use crate::lsp::diagnostics::QueryTarget;
use crate::lsp::java::OUTSIDE_SOURCES;
use crate::lsp::readiness::{QueryScope, ReadinessSignal};
use crate::lsp::uri::{normalize_uri, uri_to_path};
use crate::lsp::verdict::Verdict;
use crate::lsp::{dart, javascript, python};

/// Extra time for a push that trails a pull response or the end of background work.
const TRAILING_PUSH_GRACE: Duration = Duration::from_millis(250);

/// Limit on pulls repeated for refresh requests, in case a server answers every pull with one.
const MAX_REFRESH_PULLS: usize = 5;

/// Limit for the first sign of life from a server that has not said anything about loading.
const SILENT_SERVER_LIMIT: Duration = Duration::from_secs(5);

/// Configured upper bounds on how long requests wait for a language server.
#[derive(Debug, Clone, Copy)]
pub struct WaitLimits {
    /// Limit for a warm server to report on an edited document.
    pub push: Duration,
    /// Limit for a server to load the project, or `None` for the default of each language.
    pub cold_start: Option<Duration>,
}

impl Default for WaitLimits {
    fn default() -> Self {
        Self {
            push: Duration::from_secs(2),
            cold_start: None,
        }
    }
}

impl WaitLimits {
    /// Returns how long requests may wait for a server of `language` to load a project.
    ///
    /// The defaults leave room for an answer within the minute that MCP clients commonly
    /// allow for a call.
    pub fn cold_start(&self, language: Language) -> Duration {
        self.cold_start
            .unwrap_or(Duration::from_secs(match language {
                // Runs Cargo and build scripts before it can analyze anything.
                Language::Rust => 30,
                Language::Go | Language::C | Language::Cpp => 20,
                // Runs Gradle or Maven, which may download the libraries of the project first.
                Language::Java | Language::Kotlin => 45,
                // Restores packages, if that was not done yet.
                Language::CSharp => 40,
                Language::TypeScript | Language::JavaScript | Language::Python => 15,
                Language::Vue | Language::Svelte | Language::Luau | Language::Bash => 15,
                Language::Dart | Language::Php | Language::Lua | Language::PowerShell => 20,
                Language::Ruby | Language::Zig | Language::Custom(_) => 30,
                // Run the build of the project, which may download its libraries first.
                Language::Elixir | Language::Scala | Language::Swift => 45,
            }))
    }

    pub fn for_diagnostics(&self, language: Language) -> DiagnosticsWait {
        DiagnosticsWait {
            push: match language {
                // Runs `go list` first if a file is new or gone, which takes seconds. Of a server
                // that the user has added, nothing is known.
                Language::Go | Language::Custom(_) => self.push * 5,
                _ => self.push,
            },
            cold_start: self.cold_start(language),
        }
    }
}

pub(crate) const STILL_ANALYZING: &str = "the language server is still analyzing the project";
pub(crate) const NO_REPORT: &str =
    "the language server has not reported on this version of the file";

/// Upper bounds on how long `check` waits for diagnostics.
#[derive(Debug, Clone, Copy)]
pub struct DiagnosticsWait {
    /// Limit for a warm server to report on an edited document.
    pub push: Duration,
    /// Limit for a starting or indexing server to report on a document for the first time.
    pub cold_start: Duration,
}

/// The synced document version `check` needs diagnostics for.
#[derive(Debug, Clone, Copy)]
pub struct DiagnosticsTarget<'a> {
    pub uri: &'a str,
    pub version: i32,
    /// Diagnostics store revision read just before `version` was sent.
    pub push_baseline: u64,
    pub sent_at: Instant,
    /// Also wait for background work to finish, since it may cover any file.
    pub workspace_wide: bool,
}

/// Result of the latest request for diagnostics.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PullOutcome {
    Unavailable,
    Empty,
    Items,
    /// The report covers everything the server knows, whether it is empty or not.
    Complete,
}

/// Everything the wait decision depends on at one point in time.
#[derive(Debug, Clone, Copy)]
struct Observation {
    pull: PullOutcome,
    /// A push covering the synced version has arrived.
    fresh_push: bool,
    /// The server has pushed for this document before.
    published: bool,
    /// Pushed diagnostics are stored that may predate the synced version.
    push_items: bool,
    /// The server has pushed for any document before.
    session_published: bool,
    /// Pushed diagnostics are the only source, and one that covers the synced version, or
    /// replaces an early one that only claims to, is certain to come.
    awaiting_push: bool,
    /// Every push may be followed by another one with more diagnostics.
    unfinished_pushes: bool,
    /// The project is still being loaded, so any diagnostics are preliminary.
    loading: bool,
    /// The server is busy, with loading or anything else.
    indexing: bool,
    seen_progress: bool,
    settled_at: Option<Instant>,
    sent_at: Instant,
    initialized_at: Instant,
    workspace_wide: bool,
}

impl Observation {
    /// Returns when to stop waiting, or `None` when the stored diagnostics are final.
    fn deadline(&self, started: Instant, wait: &DiagnosticsWait) -> Option<Instant> {
        if self.loading || self.awaiting_push {
            return Some(started + wait.cold_start);
        }
        if self.pull == PullOutcome::Complete {
            let unfinished = self.workspace_wide && self.indexing;
            return unfinished.then(|| started + wait.cold_start);
        }
        // A server that also pushes does so for what it leaves out of its answers to pulls.
        let answered = (self.fresh_push && !self.may_be_cleared())
            || (self.pull == PullOutcome::Items && !self.session_published);
        let starting = started < self.initialized_at + wait.cold_start;

        if self.indexing {
            return if self.workspace_wide {
                Some(started + wait.cold_start)
            } else if answered {
                None
            } else if self.published && !(self.fresh_push && starting) {
                Some(started + wait.push)
            } else {
                Some(started + wait.cold_start)
            };
        }
        if answered {
            return None;
        }

        let settled_after_sync = self.settled_at.filter(|at| *at > self.sent_at);
        if self.fresh_push {
            // Servers may announce the end of a compiler run just before its results.
            return settled_after_sync.map(|at| at + TRAILING_PUSH_GRACE);
        }
        let idle_since = settled_after_sync.unwrap_or(self.sent_at);
        let deadline = match self.pull {
            // Nothing heard from this server yet: it may be loading without saying so.
            PullOutcome::Unavailable if !self.session_published && !self.seen_progress => {
                let first_report = wait.cold_start.min(SILENT_SERVER_LIMIT);
                (self.sent_at + wait.push).max(self.initialized_at + first_report)
            }
            PullOutcome::Unavailable => idle_since + wait.push,
            // Pushed results from an earlier version should be replaced, unless the
            // server finished its work without changing them.
            _ if (self.push_items || self.session_published) && settled_after_sync.is_none() => {
                self.sent_at + wait.push
            }
            _ if self.session_published || self.seen_progress || starting => {
                idle_since + TRAILING_PUSH_GRACE
            }
            // A server that only answers pulls has nothing more to say.
            _ => return None,
        };
        Some(deadline.min(started + wait.cold_start + wait.push))
    }

    /// Returns true when the stored diagnostics may be incomplete because the server has not
    /// finished its work.
    fn is_incomplete(&self) -> bool {
        if self.loading || self.awaiting_push {
            return true;
        }
        if self.pull == PullOutcome::Complete {
            return self.workspace_wide && self.indexing;
        }
        self.indexing && (self.workspace_wide || !self.fresh_push || self.is_empty())
    }

    /// Returns how far the stored diagnostics can be relied on once waiting is over.
    fn verdict(&self) -> Verdict {
        let settled_after_sync = self.settled_at.is_some_and(|at| at > self.sent_at);
        let has_old_items = self.push_items && !self.fresh_push && !settled_after_sync;
        if self.pull != PullOutcome::Complete && has_old_items {
            return Verdict::stale("the language server has not replaced its earlier report yet");
        }
        let complete_pull = self.pull == PullOutcome::Complete;
        if self.is_incomplete() || (self.indexing && !complete_pull) {
            return Verdict::partial("the language server is still analyzing the project");
        }
        if complete_pull {
            return Verdict::complete();
        }
        if self.unfinished_pushes {
            return Verdict::partial(
                "the language server reports in parts without saying which one is the last",
            );
        }
        if self.fresh_push {
            return Verdict::complete();
        }
        let answered = self.pull != PullOutcome::Unavailable;
        if answered && (!self.session_published || settled_after_sync) {
            return Verdict::complete();
        }
        Verdict::partial(NO_REPORT)
    }

    fn is_empty(&self) -> bool {
        !self.push_items && self.pull != PullOutcome::Items
    }

    /// Returns true when the empty result may only be the server withdrawing its previous
    /// report at the start of a new compiler run, as `rust-analyzer` does.
    fn may_be_cleared(&self) -> bool {
        let worked_since_sync =
            self.indexing || self.settled_at.is_some_and(|at| at > self.sent_at);
        self.is_empty() && worked_since_sync
    }
}

fn not_applied(problem: &str) -> Verdict {
    Verdict::partial(format!(
        "the project configuration is not applied as written: {problem}"
    ))
}

impl LspClient {
    /// Refreshes pulled diagnostics and waits, within bounds, for pushed diagnostics that
    /// cover `target`. Wakes on server activity instead of polling.
    ///
    /// Only if the returned verdict is complete does an empty result mean that the document has
    /// no problems.
    pub async fn settle_diagnostics(
        &self,
        target: &DiagnosticsTarget<'_>,
        wait: &DiagnosticsWait,
    ) -> Result<Verdict> {
        self.check_connection()?;
        let mut verdict = self.settle_analyzed(target, wait).await?;
        if let (Language::Custom(custom), Some(NO_REPORT)) =
            (self.language(), verdict.reason.as_deref())
        {
            verdict.reason = Some(format!(
                "{NO_REPORT}. If it never does for files without problems, see \
                 'reports_before_answers' for [languages.{}]",
                custom.name
            ));
        }
        if verdict.is_complete() {
            if let Some(shown) = self.shown_error() {
                return Ok(Verdict::partial(format!(
                    "the language server says: {shown}"
                )));
            }
            let packages = || missing_packages(&uri_to_path(target.uri).ok()?);
            if let Some(problem) = self.progress().import_problem().or(self.gap()) {
                verdict = Verdict::partial(problem.to_string());
            } else if let Some(problem) = packages() {
                verdict = Verdict::partial(problem);
            } else if let Some(problem) = self.config_problem(target.uri).await? {
                verdict = not_applied(&problem);
            } else if let Some(problem) = self.tools_problem().await? {
                verdict = Verdict::partial(problem);
            } else if !target.workspace_wide {
                if let Some(reason) = self.why_unseen(target.uri).await? {
                    verdict = Verdict::partial(reason);
                }
            }
        }
        Ok(verdict)
    }

    /// Returns why the server would not say so if there were errors in the file at `uri`.
    async fn why_unseen(&self, uri: &str) -> Result<Option<&'static str>> {
        Ok(match self.language() {
            Language::Python => {
                let (file, root) = (uri_to_path(uri)?, self.plain_root()?);
                let find = move || python::Sources::of(&root).ignores(&file);
                let found = tokio::task::spawn_blocking(find).await;
                let is_ignored = found.map_err(DaemonError::BackgroundTask)?;
                is_ignored.then_some(python::IGNORED)
            }
            Language::Kotlin if self.is_outside_kotlin_sources(uri).await? => Some(OUTSIDE_SOURCES),
            Language::CSharp if self.is_in_no_csharp_project(uri).await? => {
                Some("no project includes this file, so only its syntax was checked")
            }
            _ => None,
        })
    }

    /// Returns why the server analyzes the project under other rules than its command line
    /// counterpart, which refuses to work with a broken configuration.
    async fn config_problem(&self, uri: &str) -> Result<Option<String>> {
        if let Some(problem) = self.progress().config_problem() {
            return Ok(Some(problem.to_string()));
        }
        if self.language() == Language::Svelte {
            let (file, root) = (uri_to_path(uri)?, self.diagnostics_root().to_path_buf());
            let find = move || javascript::config_problem(&file, &root);
            let found = tokio::task::spawn_blocking(find).await;
            return Ok(found.map_err(DaemonError::BackgroundTask)?);
        }
        if self.progress().signal() == ReadinessSignal::OnDemand {
            return self.published_config_problem(uri).await;
        }
        let failed = self.progress().failed_projects().clone();
        if !failed.is_empty() {
            let file = uri_to_path(uri)?;
            let found = tokio::task::spawn_blocking(move || failed.problem_for(&file)).await;
            return Ok(found.map_err(DaemonError::BackgroundTask)?);
        }
        if !self.capabilities().tsserver_requests {
            return Ok(None);
        }
        match self.tsserver_project_problem(uri).await {
            Err(CallwakeError::ServerExited(reason)) => Err(CallwakeError::ServerExited(reason)),
            // Not every version answers this.
            Err(_) => Ok(None),
            Ok(problem) => Ok(problem),
        }
    }

    /// Waits for the report of a server that analyzes files on its own.
    async fn settle_analyzed(
        &self,
        target: &DiagnosticsTarget<'_>,
        wait: &DiagnosticsWait,
    ) -> Result<Verdict> {
        let still_loading = || Verdict::partial("the language server is still loading the project");
        let done_if = |is_done: bool| {
            if is_done {
                Verdict::complete()
            } else {
                Verdict::partial(STILL_ANALYZING)
            }
        };
        let started = Instant::now();
        // Reports made before the project is loaded lack most errors and contain false ones.
        let deadline = started + wait.cold_start;
        if !self.wait_until_loaded(QueryScope::File, deadline).await? {
            return Ok(still_loading());
        }

        if let Language::Custom(custom) = self.language() {
            if custom.reports_before_answers {
                return self.settle_silent(target.uri, deadline).await;
            }
        }
        match self.progress().signal() {
            ReadinessSignal::ServiceReady => return self.settle_java(target.uri, deadline).await,
            ReadinessSignal::EveryVersion => return self.settle_clangd(target, deadline).await,
            ReadinessSignal::AnalysisRequest => {
                if !self.settle_dart(deadline).await? {
                    return Ok(done_if(false));
                }
                if target.workspace_wide || self.looks_at_dart_file(target.uri, deadline).await? {
                    return Ok(done_if(true));
                }
                return Ok(Verdict::partial(dart::NOT_ANALYZED));
            }
            ReadinessSignal::BuildOnSave => return self.settle_expert(target.uri, deadline).await,
            ReadinessSignal::CompileRequest => {
                return self.settle_metals(target.uri, deadline).await
            }
            ReadinessSignal::Fence => return Ok(done_if(self.pass_sorbet_fence(deadline).await?)),
            ReadinessSignal::IndexRequest => {
                return self.settle_sourcekit(target.uri, deadline).await
            }
            ReadinessSignal::WorkspaceImport if !self.settle_kotlin(deadline).await? => {
                return Ok(still_loading())
            }
            _ => {}
        }

        let mut activity = self.subscribe_activity();
        let mut settle_count = self.progress().settle_count();
        let mut refreshes = self.diagnostic_refreshes();
        let mut refresh_pulls = 0;
        let mut pull = self.refresh_pull(target.uri).await?;

        loop {
            activity.borrow_and_update();
            if !self.is_alive() {
                return Err(CallwakeError::ServerExited(
                    "process ended while waiting for diagnostics".into(),
                ));
            }

            // The server changed its mind about everything it answered so far.
            let latest_refresh = self.diagnostic_refreshes();
            if latest_refresh != refreshes
                && refresh_pulls < MAX_REFRESH_PULLS
                && self.supports_pull_diagnostics()
            {
                refreshes = latest_refresh;
                refresh_pulls += 1;
                pull = self.refresh_pull(target.uri).await?;
                continue;
            }

            let progress = self.progress();
            let loading = progress.is_loading(QueryScope::File);
            // `kotlin-lsp` was already waited for, and is busy for a moment after each time.
            let is_waited_for = progress.signal() == ReadinessSignal::WorkspaceImport;
            let indexing = loading || (!is_waited_for && progress.has_running_work());
            // A pull answered while indexing is outdated once indexing has finished.
            if !indexing
                && progress.settle_count() != settle_count
                && self.supports_pull_diagnostics()
            {
                settle_count = progress.settle_count();
                pull = self.refresh_pull(target.uri).await?;
                continue;
            }

            let analyzing = progress.is_analyzing();
            // Both from the same look at the store. A push that arrived between two looks would
            // count as fresh without having been noticed as an early one.
            let (observation, early_push) = {
                let store = self.lock_diagnostics()?;
                let fresh_push =
                    store.has_fresh_push(target.uri, target.push_baseline, target.version);
                let is_early = progress.signal() == ReadinessSignal::SourceScan
                    && !analyzing
                    && fresh_push
                    && !store.is_push_final(target.uri);
                let early_push = is_early.then(|| store.push_revision(target.uri));
                let published = store.has_push(target.uri);
                let will_push = match progress.signal() {
                    // Pyright reports on every version of an open document.
                    ReadinessSignal::SourceScan | ReadinessSignal::ScriptScan => true,
                    // TypeScript servers stay silent if a clean document stays clean.
                    ReadinessSignal::ProjectLoad => !published || self.supports_pull_diagnostics(),
                    ReadinessSignal::ServerStatus
                    | ReadinessSignal::OnDemand
                    | ReadinessSignal::ServiceReady
                    | ReadinessSignal::ProjectsLoaded
                    | ReadinessSignal::WorkspaceImport
                    | ReadinessSignal::EveryVersion
                    | ReadinessSignal::FinalPulls
                    | ReadinessSignal::AnalysisRequest
                    | ReadinessSignal::BuildOnSave
                    | ReadinessSignal::CompileRequest
                    | ReadinessSignal::IndexRequest
                    | ReadinessSignal::Fence
                    | ReadinessSignal::ProgressOnly => false,
                };
                let observation = Observation {
                    pull,
                    fresh_push,
                    awaiting_push: (analyzing || (will_push && !fresh_push))
                        && pull == PullOutcome::Unavailable,
                    unfinished_pushes: progress.signal() == ReadinessSignal::ProjectLoad,
                    loading,
                    published,
                    push_items: store.has_push_items(target.uri),
                    session_published: store.revision() > 0,
                    indexing,
                    seen_progress: progress.seen_progress(),
                    settled_at: progress.settled_at(),
                    sent_at: target.sent_at,
                    initialized_at: self.initialized_at(),
                    workspace_wide: target.workspace_wide,
                };
                (observation, early_push)
            };
            if let Some(push_revision) = early_push {
                // The server says whether it is done right after the push.
                let remaining = deadline.saturating_duration_since(Instant::now());
                if !self.wait_for_barrier(remaining).await? {
                    return Ok(still_loading());
                }
                if !self.progress().is_analyzing() {
                    self.lock_diagnostics()?
                        .mark_push_final(target.uri, push_revision);
                }
                continue;
            }

            let mut until = observation.deadline(started, wait);
            if let (Some(at), Some((problem, since))) = (until, progress.load_failure()) {
                // Only the first reports say what is wrong, the server finds nothing else.
                let is_known = since < target.sent_at;
                let end = target.sent_at + wait.push / if is_known { 50 } else { 5 };
                if end <= Instant::now() {
                    return Ok(not_applied(problem));
                }
                until = Some(at.min(end));
            }
            let remaining = until
                .map(|at| at.saturating_duration_since(Instant::now()))
                .filter(|left| !left.is_zero());
            let Some(remaining) = remaining else {
                return Ok(observation.verdict());
            };
            let _ = timeout(remaining, activity.changed()).await;
        }
    }

    /// Waits for a server that says nothing about files without problems.
    ///
    /// Some say nothing either if a problem is gone because a file is what it was before, as the one
    /// of Gleam does. What it has not repeated since the last edit may be wrong, and only a new
    /// server can tell.
    async fn settle_silent(&self, uri: &str, deadline: Instant) -> Result<Verdict> {
        let edited_at = self.edited_at();
        if !self.pass_answer(uri, deadline).await? {
            return Ok(Verdict::partial(STILL_ANALYZING));
        }
        let own = normalize_uri(uri).unwrap_or_else(|_| uri.to_string());
        if self.lock_diagnostics()?.has_reports_until(&own, edited_at) {
            return Err(self.give_up("it did not say whether its old reports are still right"));
        }
        Ok(match self.obstacle_elsewhere(uri, |_| true)? {
            Some(obstacle) => Verdict::partial(obstacle),
            None => Verdict::complete(),
        })
    }

    /// Waits for the answer to a request about `uri`. Returns false if there is none in time.
    async fn pass_answer(&self, uri: &str, deadline: Instant) -> Result<bool> {
        let params = json!({ "textDocument": { "uri": uri } });
        let limit = deadline.saturating_duration_since(Instant::now());
        let method = "textDocument/documentSymbol";
        match self.request_within(method, params, limit).await {
            // Servers refuse what they do not know as soon as it is its turn, too.
            Ok(_) | Err(CallwakeError::LspRpc { .. }) => Ok(true),
            Err(CallwakeError::Timeout(_)) => Ok(false),
            Err(err) => Err(err),
        }
    }

    /// Returns why errors in `uri` may be missing if there are none: a compiler that stops at the
    /// errors in some files does not get to all others.
    pub(crate) fn obstacle_elsewhere(
        &self,
        uri: &str,
        holds_up_others: fn(&str) -> bool,
    ) -> Result<Option<String>> {
        let uri = normalize_uri(uri).unwrap_or_else(|_| uri.to_string());
        let store = self.lock_diagnostics()?;
        if store.has_push_errors(&uri) {
            return Ok(None);
        }
        let errors = store.errors_outside(QueryTarget::File(&uri));
        let first = errors.iter().find(|error| holds_up_others(&error.uri));
        Ok(first.map(|error| {
            format!(
                "errors in other files keep the compiler from looking at all of this one: {}:{}",
                error.uri.rsplit('/').next().unwrap_or(&error.uri),
                error.range.start.line + 1
            )
        }))
    }

    /// Pulls diagnostics when the server supports it. Failures other than the death of
    /// the server leave pushed diagnostics as the only source.
    async fn refresh_pull(&self, uri: &str) -> Result<PullOutcome> {
        if !self.supports_pull_diagnostics() {
            return Ok(PullOutcome::Unavailable);
        }
        let is_tsserver = self.capabilities().tsserver_requests;
        let complete = is_tsserver
            || matches!(
                self.progress().signal(),
                ReadinessSignal::OnDemand | ReadinessSignal::FinalPulls
            );
        let pulled = if is_tsserver {
            self.pull_tsserver_diagnostics(uri).await
        } else {
            self.pull_diagnostics(uri).await
        };
        if matches!(pulled, Err(CallwakeError::ServerExited(_))) {
            return pulled.map(|()| PullOutcome::Unavailable);
        }

        let mut store = self.lock_diagnostics()?;
        Ok(if pulled.is_err() {
            store.discard_pull(uri);
            PullOutcome::Unavailable
        } else if complete {
            PullOutcome::Complete
        } else if store.has_pull_items(uri) {
            PullOutcome::Items
        } else {
            PullOutcome::Empty
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lsp::verdict::CheckStatus;

    const WAIT: DiagnosticsWait = DiagnosticsWait {
        push: Duration::from_secs(2),
        cold_start: Duration::from_secs(5),
    };

    /// A document just synced to a long-running, idle server that has pushed before.
    fn warm(started: Instant, pull: PullOutcome) -> Observation {
        Observation {
            pull,
            fresh_push: false,
            published: true,
            push_items: false,
            session_published: true,
            awaiting_push: false,
            unfinished_pushes: false,
            loading: false,
            indexing: false,
            seen_progress: false,
            settled_at: None,
            sent_at: started,
            initialized_at: started - Duration::from_secs(60),
            workspace_wide: false,
        }
    }

    #[test]
    fn answered_documents_are_not_waited_for() {
        let now = Instant::now() + Duration::from_secs(120);
        let mut seen = warm(now, PullOutcome::Unavailable);
        assert_eq!(seen.deadline(now, &WAIT), Some(now + WAIT.push));
        seen.fresh_push = true;
        assert_eq!(seen.deadline(now, &WAIT), None);

        // What a server has found itself says nothing about what it is going to push.
        let hybrid = warm(now, PullOutcome::Items);
        assert_eq!(hybrid.deadline(now, &WAIT), Some(now + WAIT.push));
        assert_eq!(hybrid.verdict().status, CheckStatus::Partial);

        // A server that never pushes is trusted as soon as it answers a pull.
        let mut pull_only = warm(now, PullOutcome::Empty);
        pull_only.published = false;
        pull_only.session_published = false;
        assert_eq!(pull_only.deadline(now, &WAIT), None);
        assert!(pull_only.verdict().is_complete());
        pull_only.pull = PullOutcome::Items;
        assert_eq!(pull_only.deadline(now, &WAIT), None);
        assert!(pull_only.verdict().is_complete());
    }

    #[test]
    fn only_a_report_on_the_current_version_is_complete() {
        let now = Instant::now() + Duration::from_secs(120);
        let mut seen = warm(now, PullOutcome::Unavailable);
        // Silence of an idle server is no report.
        assert_eq!(seen.verdict().status, CheckStatus::Partial);
        seen.push_items = true;
        assert_eq!(seen.verdict().status, CheckStatus::Stale);
        seen.fresh_push = true;
        assert!(seen.verdict().is_complete());
        seen.unfinished_pushes = true;
        assert_eq!(seen.verdict().status, CheckStatus::Partial);
        seen.pull = PullOutcome::Complete;
        assert!(seen.verdict().is_complete());

        // The server withdrew nothing while working on the new version.
        let mut seen = warm(now, PullOutcome::Empty);
        assert_eq!(seen.verdict().status, CheckStatus::Partial);
        seen.settled_at = Some(now + Duration::from_millis(100));
        assert!(seen.verdict().is_complete());
        seen.indexing = true;
        seen.fresh_push = true;
        seen.push_items = true;
        assert_eq!(seen.verdict().status, CheckStatus::Partial);
    }

    #[test]
    fn repeated_checks_of_an_unchanged_document_do_not_wait_again() {
        let now = Instant::now() + Duration::from_secs(120);
        for pull in [PullOutcome::Unavailable, PullOutcome::Empty] {
            let mut seen = warm(now, pull);
            seen.published = false;
            seen.sent_at = now - Duration::from_secs(30);
            assert!(seen.deadline(now, &WAIT).is_none_or(|at| at <= now));
        }
    }

    #[test]
    fn outdated_push_is_awaited_until_the_server_settles() {
        let now = Instant::now() + Duration::from_secs(120);
        let mut seen = warm(now, PullOutcome::Empty);
        seen.push_items = true;
        assert_eq!(seen.deadline(now, &WAIT), Some(now + WAIT.push));

        let settled = now + Duration::from_millis(400);
        seen.settled_at = Some(settled);
        assert_eq!(
            seen.deadline(now, &WAIT),
            Some(settled + TRAILING_PUSH_GRACE)
        );
        // Work that finished before the document was sent says nothing about it.
        seen.settled_at = Some(now - Duration::from_secs(1));
        assert_eq!(seen.deadline(now, &WAIT), Some(now + WAIT.push));
    }

    #[test]
    fn indexing_extends_the_wait_and_marks_the_result_incomplete() {
        let now = Instant::now() + Duration::from_secs(120);
        let mut seen = warm(now, PullOutcome::Empty);
        seen.indexing = true;
        seen.published = false;
        assert_eq!(seen.deadline(now, &WAIT), Some(now + WAIT.cold_start));
        assert!(seen.is_incomplete());

        seen.published = true;
        assert_eq!(seen.deadline(now, &WAIT), Some(now + WAIT.push));
        assert!(seen.is_incomplete());

        seen.fresh_push = true;
        seen.push_items = true;
        assert_eq!(seen.deadline(now, &WAIT), None);
        assert!(!seen.is_incomplete());

        // One reported file does not make a workspace-wide result complete.
        seen.workspace_wide = true;
        assert_eq!(seen.deadline(now, &WAIT), Some(now + WAIT.cold_start));
        assert!(seen.is_incomplete());
    }

    #[test]
    fn empty_push_while_indexing_is_not_a_clean_result() {
        let now = Instant::now() + Duration::from_secs(120);
        for pull in [PullOutcome::Unavailable, PullOutcome::Empty] {
            let mut seen = warm(now, pull);
            seen.sent_at = now - Duration::from_secs(3);
            seen.fresh_push = true;
            seen.indexing = true;
            assert_eq!(seen.deadline(now, &WAIT), Some(now + WAIT.push));
            assert!(seen.is_incomplete());

            // A server that has just started gets the longer limit.
            seen.initialized_at = now - Duration::from_secs(3);
            assert_eq!(seen.deadline(now, &WAIT), Some(now + WAIT.cold_start));

            // The results may follow the end of the work that produced them.
            let settled = now + Duration::from_millis(400);
            seen.indexing = false;
            seen.settled_at = Some(settled);
            assert_eq!(
                seen.deadline(now, &WAIT),
                Some(settled + TRAILING_PUSH_GRACE)
            );
            assert!(!seen.is_incomplete());

            seen.push_items = true;
            assert_eq!(seen.deadline(now, &WAIT), None);

            // Work that finished before the document was sent cannot have cleared anything.
            seen.push_items = false;
            seen.settled_at = Some(seen.sent_at - Duration::from_secs(1));
            assert_eq!(seen.deadline(now, &WAIT), None);
        }

        // Diagnostics that were found are reported without waiting for the rest.
        let mut seen = warm(now, PullOutcome::Items);
        seen.fresh_push = true;
        seen.indexing = true;
        assert_eq!(seen.deadline(now, &WAIT), None);
        assert!(!seen.is_incomplete());
    }

    #[test]
    fn nothing_is_final_while_the_project_is_loading() {
        let now = Instant::now() + Duration::from_secs(120);
        for pull in [
            PullOutcome::Unavailable,
            PullOutcome::Empty,
            PullOutcome::Items,
            PullOutcome::Complete,
        ] {
            let mut seen = warm(now, pull);
            seen.loading = true;
            seen.indexing = true;
            seen.fresh_push = true;
            seen.push_items = true;
            assert_eq!(seen.deadline(now, &WAIT), Some(now + WAIT.cold_start));
            assert!(seen.is_incomplete());
        }
    }

    #[test]
    fn missing_report_of_a_server_that_always_pushes_is_not_a_clean_result() {
        let now = Instant::now() + Duration::from_secs(120);
        let mut seen = warm(now, PullOutcome::Unavailable);
        seen.awaiting_push = true;
        assert_eq!(seen.deadline(now, &WAIT), Some(now + WAIT.cold_start));
        assert!(seen.is_incomplete());

        seen.awaiting_push = false;
        seen.fresh_push = true;
        assert_eq!(seen.deadline(now, &WAIT), None);
        assert!(!seen.is_incomplete());
    }

    #[test]
    fn complete_report_is_final_at_once() {
        let now = Instant::now() + Duration::from_secs(120);
        let mut seen = warm(now, PullOutcome::Complete);
        // Outdated pushes and work on other files do not matter for a single file.
        seen.push_items = true;
        seen.indexing = true;
        assert_eq!(seen.deadline(now, &WAIT), None);
        assert!(!seen.is_incomplete());

        seen.workspace_wide = true;
        assert_eq!(seen.deadline(now, &WAIT), Some(now + WAIT.cold_start));
        assert!(seen.is_incomplete());
        seen.indexing = false;
        assert_eq!(seen.deadline(now, &WAIT), None);
        assert!(!seen.is_incomplete());
    }

    #[test]
    fn cold_start_limit_depends_on_the_language_unless_configured() {
        let mut limits = WaitLimits::default();
        assert!(limits.cold_start(Language::Rust) > limits.cold_start(Language::Python));
        limits.cold_start = Some(Duration::from_secs(1));
        for language in [Language::Rust, Language::Python] {
            assert_eq!(limits.cold_start(language), Duration::from_secs(1));
        }
    }

    #[test]
    fn silent_push_only_server_gets_the_cold_start_window_once() {
        let now = Instant::now() + Duration::from_secs(120);
        let mut seen = warm(now, PullOutcome::Unavailable);
        seen.published = false;
        seen.session_published = false;
        seen.initialized_at = now;
        assert_eq!(seen.deadline(now, &WAIT), Some(now + WAIT.cold_start));

        seen.initialized_at = now - Duration::from_secs(60);
        assert_eq!(seen.deadline(now, &WAIT), Some(now + WAIT.push));
    }
}
