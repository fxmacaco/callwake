//! Answers `check` for Rust, Zig and scripts with runs of the compiler, or of the analyzer, that
//! belong to the daemon instead of a language server, and shares each of them between the requests
//! that can use it.

use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use tokio::sync::Mutex as AsyncMutex;
use tokio::time::timeout_at;
use toml_edit::{DocumentMut, Item};

use super::handlers::{summarize, MAX_CHECK_ATTEMPTS};
use super::session::{run_blocking, ClientContext, SessionKey};
use super::{lock, DaemonState};
use crate::daemon::cargo::{self, CargoReport, CargoRun, ImportFix};
use crate::daemon::files::{read_source_text, read_text_within};
use crate::daemon::registry::{load_repo_config, load_user_config, resolve_server, tool_command};
use crate::daemon::root::{
    confine_path_to_workspace, enclosing_checkout, language_root, resolve_workspace_root, Language,
    WorkspaceKey,
};
use crate::daemon::scripts::{self, Analyzer, ScriptReport, ScriptRun};
use crate::daemon::sync::ContentId;
use crate::daemon::trust::WorkspaceTrust;
use crate::daemon::zig::{self, ZigReport, ZigRun};
use crate::error::{CallwakeError, DaemonError, Result};
use crate::lsp::bash::CHECKER;
use crate::lsp::diagnostics::{DiagnosticsStore, DiagnosticsSummary, QueryTarget, UncoveredFiles};
use crate::lsp::uri::{display_path, path_to_uri};
use crate::lsp::verdict::Verdict;
use crate::lsp::zig::COMPILER;
use crate::tools::check::DIRECTORY_LIMIT;

/// The latest report on a package, workspace or project. Locked while the compiler runs, so that
/// others wait for the result instead of starting runs of their own.
type Slot = Arc<AsyncMutex<Option<Arc<Report>>>>;

/// Reports by project, toolchain and whether they are about the whole workspace. They are only
/// kept as long as somebody waits, since a new run costs little if nothing has changed.
pub(super) type CompilerReports = Mutex<HashMap<(SessionKey, bool), Slot>>;

/// Everything known after one run.
pub(super) enum Report {
    Cargo(CargoReport),
    Zig(ZigReport),
    Scripts(ScriptReport),
}

impl Report {
    fn started_at(&self) -> Instant {
        match self {
            Self::Cargo(report) => report.started_at,
            Self::Zig(report) => report.started_at,
            Self::Scripts(report) => report.started_at,
        }
    }

    fn store(&self) -> &DiagnosticsStore {
        match self {
            Self::Cargo(report) => &report.store,
            Self::Zig(report) => &report.store,
            Self::Scripts(report) => &report.store,
        }
    }

    fn verdict(&self) -> Verdict {
        match self {
            Self::Cargo(report) => report.verdict.clone(),
            Self::Zig(report) => report.verdict.clone(),
            Self::Scripts(report) => report.verdict.clone(),
        }
    }

    /// Returns true if it covers what `query` is about. One of Cargo always covers a package.
    fn answers(&self, query: &CompilerQuery) -> bool {
        match self {
            Self::Cargo(_) => true,
            Self::Zig(report) => report.is_about(&query.needed_files()),
            Self::Scripts(report) => report.is_about(&query.needed_files()),
        }
    }

    /// Returns which of `files` the compiler was not done with, and why.
    fn uncovered(&self, files: &[PathBuf]) -> Option<(UncoveredFiles, String)> {
        let (files, reason) = match self {
            Self::Cargo(report) => {
                let (files, reason) = report.uncovered(files)?;
                return Some((files, reason.to_string()));
            }
            Self::Zig(report) => report.uncovered(files)?,
            Self::Scripts(report) => report.uncovered(files)?,
        };
        let files = UncoveredFiles {
            count: files.len(),
            first: display_path(files.first()?),
        };
        Some((files, reason))
    }

    /// Returns true if files that matter were edited since the run has started.
    fn is_outdated(&self, known: &mut HashMap<PathBuf, Option<ContentId>>) -> bool {
        match self {
            Self::Cargo(report) => report.is_outdated(known),
            Self::Zig(report) => report.is_outdated(known),
            Self::Scripts(report) => report.is_outdated(known),
        }
    }
}

/// Everything needed to run a compiler.
enum Run {
    Cargo(CargoRun, PathBuf),
    Zig(ZigRun),
    Scripts(ScriptRun),
}

/// Returns true if `check` asks a compiler or analyzer instead of a language server about `language`.
pub(super) fn is_compiled(language: Language) -> bool {
    matches!(
        language,
        Language::Rust | Language::Zig | Language::PowerShell | Language::Bash
    )
}

/// What is asked about a file or directory of a project that is compiled.
pub(super) struct CompilerQuery {
    pub(super) workspace_root: PathBuf,
    pub(super) project: WorkspaceKey,
    /// Confined to the workspace.
    pub(super) file: PathBuf,
    /// The directory in question, or `None` if it is only about `file`.
    pub(super) directory: Option<PathBuf>,
    pub(super) whole_workspace: bool,
    /// All files that the result has to cover. `None` if the client does not name them.
    pub(super) files: Option<Vec<PathBuf>>,
    pub(super) with_hints: bool,
}

impl CompilerQuery {
    fn language(&self) -> Language {
        self.project.language
    }

    fn needed_files(&self) -> Vec<PathBuf> {
        let files = self.files.clone().filter(|files| !files.is_empty());
        files.unwrap_or_else(|| vec![self.file.clone()])
    }

    /// Rejects files outside of the workspace, and reports mistakes in the `callwake.toml` of
    /// every project that the query is about. They say nothing about the compiler, but the other
    /// tools do the same.
    fn verify(&self) -> Result<()> {
        let global = load_user_config()?;
        let dirs: BTreeSet<&Path> = self
            .files
            .iter()
            .flatten()
            .filter_map(|file| file.parent())
            .chain(self.directory.as_deref())
            .collect();
        let mut roots = BTreeSet::from([self.project.manifest_root.clone()]);
        for dir in dirs {
            match confine_path_to_workspace(dir, &self.workspace_root) {
                Ok(dir) => roots.insert(language_root(&dir, self.language())),
                // Deleted in the meantime, so that its files are not covered.
                Err(CallwakeError::FileNotFound(_)) => continue,
                Err(err) => return Err(err),
            };
        }
        for root in roots {
            load_repo_config(&root, &global)?;
        }
        Ok(())
    }
}

impl DaemonState {
    /// Checks a file with its package, or a directory with the whole workspace.
    pub(super) async fn check_compiled(
        self: &Arc<Self>,
        query: CompilerQuery,
        client: &ClientContext,
    ) -> Result<DiagnosticsSummary> {
        let is_rust = query.language() == Language::Rust;
        let (limits, stops_at_errors) = match query.language() {
            Language::Rust => (None, Some(true)),
            Language::Zig => (Some(zig::LIMITS), Some(false)),
            // Each script is looked at on its own.
            _ => (Some(scripts::LIMITS), None),
        };
        let mut limit = self.config.wait_limits.cold_start(query.language());
        if limits == Some(scripts::LIMITS) && query.directory.is_some() {
            // Nothing of it is known before all scripts were looked at.
            limit = limit.max(DIRECTORY_LIMIT);
        }
        let deadline = Instant::now() + limit;
        // Not left to the run, which may be that of another request.
        let query = Arc::new(query);
        let verified = Arc::clone(&query);
        run_blocking(move || verified.verify()).await?;
        let package = if query.whole_workspace || !is_rust {
            None
        } else {
            let root = query.project.manifest_root.clone();
            run_blocking(move || Ok(package_name(&root))).await?
        };
        let uri = path_to_uri(&query.file)?;
        let target = match &query.directory {
            Some(directory) => QueryTarget::Directory(directory),
            None if query.whole_workspace => QueryTarget::Workspace,
            None => QueryTarget::File(&uri),
        };
        let mut known_changes = HashMap::new();
        let mut attempt = 0;
        loop {
            attempt += 1;
            let before = content_of(&query.file).await?;
            let report = self.report_since(&query, client, Instant::now(), deadline);
            let Some(report) = report.await? else {
                let mut summary = DiagnosticsSummary::default();
                summary.set_verdict(Verdict::partial(match query.language() {
                    Language::Rust | Language::Zig => {
                        "the compiler is still running, retry in a moment"
                    }
                    _ => "the analysis is still running, retry in a moment",
                }));
                summary.package = package;
                return Ok(summary);
            };

            let mut summary = summarize(
                report.store(),
                stops_at_errors,
                target,
                query.with_hints,
                report.verdict(),
            );
            summary.limits = limits.map(str::to_string);
            if summary.is_complete() {
                match query.files.clone() {
                    Some(files) => {
                        let report = Arc::clone(&report);
                        let uncovered = run_blocking(move || Ok(report.uncovered(&files))).await?;
                        if let Some((files, reason)) = uncovered {
                            summary.set_verdict(Verdict::partial(reason));
                            summary.uncovered = query.whole_workspace.then_some(files);
                        }
                    }
                    None => summary.set_verdict(Verdict::partial(
                        "this version of the client does not tell which files it is about",
                    )),
                }
            }
            if summary.is_complete() {
                let reread = {
                    let (report, mut known) = (Arc::clone(&report), known_changes);
                    run_blocking(move || Ok((report.is_outdated(&mut known), known)))
                };
                let is_outdated;
                (is_outdated, known_changes) = reread.await?;
                // Compares the text as well, which tells more than the time.
                let is_edited = content_of(&query.file).await.ok() != Some(before);
                if is_outdated || is_edited {
                    if attempt < MAX_CHECK_ATTEMPTS && Instant::now() < deadline {
                        continue;
                    }
                    summary.set_verdict(Verdict::stale("files kept changing during the check"));
                }
            }
            summary.package = package;
            return Ok(summary);
        }
    }

    /// Returns what the compiler suggests to do about the imports of a file, or `None` if it is not
    /// done in time.
    pub(super) async fn compiled_import_fixes(
        self: &Arc<Self>,
        query: CompilerQuery,
        client: &ClientContext,
    ) -> Result<Option<Vec<ImportFix>>> {
        let deadline = Instant::now() + self.config.wait_limits.cold_start(Language::Rust);
        let uri = path_to_uri(&query.file)?;
        let query = Arc::new(query);
        let verified = Arc::clone(&query);
        run_blocking(move || verified.verify()).await?;
        let report = self.report_since(&query, client, Instant::now(), deadline);
        Ok(report.await?.map(|report| match &*report {
            Report::Cargo(report) => {
                let fixes = report.import_fixes.iter();
                fixes.filter(|fix| fix.uri == uri).cloned().collect()
            }
            Report::Zig(_) | Report::Scripts(_) => Vec::new(),
        }))
    }

    /// Returns a report on the files as they were at `needed_since` or later, or `None` if there
    /// is none before `deadline`. The run then goes on, so that a later request finds more of the
    /// work done.
    async fn report_since(
        self: &Arc<Self>,
        query: &CompilerQuery,
        client: &ClientContext,
        needed_since: Instant,
        deadline: Instant,
    ) -> Result<Option<Arc<Report>>> {
        let key = self.session_key(query.project.clone(), client).await?;
        let slot = {
            let mut reports = lock(&self.compiler_reports);
            reports.retain(|_, slot| Arc::strong_count(slot) > 1);
            Arc::clone(reports.entry((key, query.whole_workspace)).or_default())
        };
        let Ok(mut slot) = timeout_at(deadline.into(), slot.lock_owned()).await else {
            return Ok(None);
        };
        let latest = slot
            .as_ref()
            .filter(|report| report.started_at() >= needed_since && report.answers(query));
        if let Some(report) = latest {
            return Ok(Some(Arc::clone(report)));
        }

        let mut shutdown = self.shutdown_tx.subscribe();
        if *shutdown.borrow() || lock(&self.pool).closed {
            return Err(DaemonError::ShuttingDown.into());
        }
        let (root, whole_workspace) = (query.project.manifest_root.clone(), query.whole_workspace);
        let (language, files) = (query.language(), query.needed_files());
        let client = client.clone();
        let run = run_blocking(move || match language {
            Language::Zig => prepare_zig(root, files, &client),
            Language::PowerShell | Language::Bash => {
                prepare_scripts(language, root, files, &client)
            }
            _ => prepare_cargo(root, whole_workspace, &client),
        });
        let run = run.await?;
        let logger = self.logger.clone();
        // Goes on without the request, whose client may give up.
        let run = tokio::spawn(async move {
            let work = async {
                Result::Ok(match run {
                    Run::Cargo(run, root) => {
                        Report::Cargo(cargo::run_check(&run, root, &logger).await?)
                    }
                    Run::Zig(run) => Report::Zig(zig::run_check(run, &logger).await?),
                    Run::Scripts(run) => Report::Scripts(scripts::run_check(run, &logger).await?),
                })
            };
            let report = tokio::select! {
                report = work => Arc::new(report?),
                _ = shutdown.wait_for(|stop| *stop) => {
                    return Err(DaemonError::ShuttingDown.into())
                }
            };
            *slot = Some(Arc::clone(&report));
            Result::Ok(report)
        });
        match timeout_at(deadline.into(), run).await {
            Ok(report) => report.map_err(DaemonError::BackgroundTask)?.map(Some),
            Err(_) => Ok(None),
        }
    }
}

async fn content_of(file: &Path) -> Result<ContentId> {
    let file = file.to_path_buf();
    run_blocking(move || Ok(ContentId::of(&read_source_text(&file)?))).await
}

/// Returns `program`, which the files in `dir` cannot be checked without.
fn find_compiler(
    program: &str,
    hint: &str,
    language: Language,
    dir: &Path,
    client: &ClientContext,
) -> Result<std::process::Command> {
    let global = load_user_config()?;
    let found = tool_command(program, language, dir, &global, &client.search_path());
    found.ok_or_else(|| CallwakeError::ServerNotFound {
        language: language.config_key().to_string(),
        tried: vec![program.to_string()],
        install_hint: hint.to_string(),
        ignored: None,
    })
}

fn prepare_zig(root: PathBuf, files: Vec<PathBuf>, client: &ClientContext) -> Result<Run> {
    let hint = "https://ziglang.org/download";
    Ok(Run::Zig(ZigRun {
        compiler: find_compiler(COMPILER, hint, Language::Zig, &root, client)?,
        is_trusted: WorkspaceTrust::new(&root, &load_user_config()?).is_trusted(),
        root,
        files,
    }))
}

fn prepare_scripts(
    language: Language,
    root: PathBuf,
    files: Vec<PathBuf>,
    client: &ClientContext,
) -> Result<Run> {
    let analyzer = if language == Language::Bash {
        let hint = "run 'callwake setup' or see https://www.shellcheck.net";
        Analyzer::ShellCheck(find_compiler(CHECKER, hint, language, &root, client)?)
    } else {
        let global = load_user_config()?;
        let repo = load_repo_config(&root, &global)?;
        let search = client.search_path();
        let server = resolve_server(language, &root, &global, repo.as_ref(), &search)?;
        Analyzer::PowerShell(server)
    };
    Ok(Run::Scripts(ScriptRun {
        analyzer,
        root,
        files,
    }))
}

fn prepare_cargo(dir: PathBuf, whole_workspace: bool, client: &ClientContext) -> Result<Run> {
    let cargo = find_compiler("cargo", "https://rustup.rs", Language::Rust, &dir, client)?;
    let package = has_default_members(&dir)
        .then(|| package_name(&dir))
        .flatten();
    let diagnostics_root = resolve_workspace_root(&dir)?;
    let run = CargoRun {
        cargo,
        dir,
        whole_workspace,
        package,
    };
    Ok(Run::Cargo(run, diagnostics_root))
}

fn read_manifest(dir: &Path) -> Option<DocumentMut> {
    let root = enclosing_checkout(dir).unwrap_or(dir);
    let text = read_text_within(root, &dir.join("Cargo.toml")).ok()?;
    text.parse().ok()
}

fn package_name(dir: &Path) -> Option<String> {
    let manifest = read_manifest(dir)?;
    let name = manifest.get("package")?.get("name")?.as_str()?;
    Some(name.to_string())
}

/// Returns true if Cargo checks other packages than the one in `dir` when it is called there.
fn has_default_members(dir: &Path) -> bool {
    let manifest = read_manifest(dir);
    manifest
        .as_ref()
        .and_then(|manifest| manifest.get("workspace"))
        .and_then(Item::as_table_like)
        .is_some_and(|workspace| workspace.contains_key("default-members"))
}
