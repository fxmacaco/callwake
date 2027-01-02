//! RPC dispatch and the handlers behind each daemon method.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::sync::Semaphore;
use tokio::time::timeout;

use super::compile::{is_compiled, CompilerQuery};
use super::documents::SyncedDocument;
use super::lifecycle::measure_memory;
use super::pool::retire_sessions;
use super::programs::Question;
use super::session::{run_blocking, ClientContext, SessionLease, WorkspaceSession};
use super::{lock, DaemonState, MAX_REQUEST_LIMIT, REQUEST_TIMEOUT_ENV_VAR};
use crate::daemon::root::{
    confine_path_to_workspace, is_file_on_disk, is_path_within_root, Language,
};
use crate::daemon::sync::{ContentId, FileChangeType};
use crate::error::{CallwakeError, DaemonError, Result};
use crate::ipc::{
    ipc_endpoint_display, measure_rss_bytes, IpcRequest, IpcResponse, DAEMON_ERROR_CODE,
    DAEMON_STOPPING_CODE, PING_METHOD,
};
use crate::lsp::clangd::{self, has_compile_commands};
use crate::lsp::client::LspClient;
use crate::lsp::diagnostics::{
    DiagnosticsStore, DiagnosticsSummary, QueryTarget, UncoveredFiles, MAX_DIAGNOSTICS_CAP,
};
use crate::lsp::fuzzy::{is_mentioned, resolve_symbol, ResolvedSymbol};
use crate::lsp::readiness::{LoadedAnswer, QueryScope, ReadinessSignal};
use crate::lsp::settle::DiagnosticsTarget;
use crate::lsp::sorbet;
use crate::lsp::uri::{display_path, path_str_to_uri, path_to_uri, uri_to_path};
use crate::lsp::verdict::Verdict;
use crate::lsp::{dart, javascript, python, switches};
use crate::tools::dependents::project_dir;
use crate::tools::edits::describe_list;
use crate::tools::format_path_display;
use crate::tools::rename::contains_word;
use crate::tools::sources::read_source_files;

/// Time granted to a server to list the symbols of a document before its text is searched.
const SYMBOL_LOOKUP_LIMIT: Duration = Duration::from_secs(3);

/// Time for the file watcher to notice changes made just before a request.
const WATCHER_DELAY: Duration = Duration::from_millis(20);

/// Time for the server to take note of directories that were made for a file that is to be moved.
const NEW_DIRS_TIMEOUT: Duration = Duration::from_secs(10);

/// Time for `clangd` to begin with the files of a project after it was asked about the first one.
const INDEX_START_LIMIT: Duration = Duration::from_secs(1);

/// Checks repeated because files changed in the meantime.
pub(super) const MAX_CHECK_ATTEMPTS: usize = 3;

/// Active workspace snapshot reported by `daemon/status`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ActiveWorkspaceInfo {
    pub manifest_root: String,
    pub language: String,
    pub preset: String,
    /// Executable of the language server.
    #[serde(default)]
    pub server_path: String,
    pub readiness: String,
    /// The process that was started, which may only be a launcher.
    pub pid: Option<u32>,
    /// Memory of that process and all of its descendants.
    pub rss_bytes: Option<u64>,
}

/// Looks after the language server of a request that is given up, for lack of time or because the
/// client is gone. The server may be the reason.
#[derive(Default)]
struct HangWatch(Mutex<Option<(Arc<LspClient>, Instant)>>);

impl HangWatch {
    fn watch(&self, session: &SessionLease) {
        *lock(&self.0) = Some((Arc::clone(&session.client), session.since()));
    }

    fn finish(self) {
        lock(&self.0).take();
    }
}

impl Drop for HangWatch {
    fn drop(&mut self) {
        if let Some((client, asked_at)) = lock(&self.0).take() {
            client.suspect(asked_at);
        }
    }
}

/// Files that may use a symbol, see [`DaemonState::open_uses`].
struct Users {
    opened: Vec<String>,
    /// There are not too many of them, and the server has read them in time.
    are_all: bool,
}

impl Default for Users {
    /// For servers that know all files.
    fn default() -> Self {
        Self {
            opened: Vec::new(),
            are_all: true,
        }
    }
}

impl DaemonState {
    pub async fn handle_rpc(self: &Arc<Self>, req: IpcRequest) -> IpcResponse {
        self.handle_queued_rpc(req, &Semaphore::new(1)).await
    }

    /// Handles a request as soon as one of the `permits` is free. The time until then counts, so
    /// that the client gets an answer in any case.
    pub(super) async fn handle_queued_rpc(
        self: &Arc<Self>,
        req: IpcRequest,
        permits: &Semaphore,
    ) -> IpcResponse {
        self.record_activity();
        let limit = req
            .timeout_ms
            .map_or(self.config.request_limit, Duration::from_millis)
            .min(MAX_REQUEST_LIMIT);
        let work = async {
            // Clients ask for a sign of life because of what holds the permits.
            let _permit = match req.method.as_str() {
                PING_METHOD => None,
                // Never closed, so this cannot fail.
                _ => permits.acquire().await.ok(),
            };
            self.dispatch_with_retry(&req).await
        };
        let outcome = timeout(limit, work).await.unwrap_or_else(|_| {
            Err(CallwakeError::Timeout(format!(
                "{} timed out after {}s ({REQUEST_TIMEOUT_ENV_VAR})",
                req.method,
                limit.as_secs()
            )))
        });
        match outcome {
            Ok(val) => IpcResponse::ok(req.id, val),
            Err(err) => {
                let code = match err {
                    CallwakeError::Daemon(DaemonError::ShuttingDown) => DAEMON_STOPPING_CODE,
                    // Told to stop during a second attempt.
                    CallwakeError::ServerExited(ref exit)
                        if exit.is_retryable && lock(&self.pool).closed =>
                    {
                        DAEMON_STOPPING_CODE
                    }
                    _ => DAEMON_ERROR_CODE,
                };
                IpcResponse::err(req.id, code, err.to_string())
            }
        }
    }

    async fn dispatch_with_retry(self: &Arc<Self>, req: &IpcRequest) -> Result<Value> {
        match self.dispatch_rpc(req).await {
            Err(CallwakeError::ServerExited(exit)) if exit.is_retryable => {
                // The server died while handling the request. Retry once on a new session;
                // a second death is most likely caused by the request itself.
                self.logger.warn(
                    "daemon:rpc",
                    &format!("retrying {} on a new session: {exit}", req.method),
                );
                self.dispatch_rpc(req).await
            }
            outcome => outcome,
        }
    }

    async fn dispatch_rpc(self: &Arc<Self>, req: &IpcRequest) -> Result<Value> {
        let watch = HangWatch::default();
        let outcome = self.dispatch_watched(req, &watch).await;
        watch.finish();
        outcome
    }

    async fn dispatch_watched(
        self: &Arc<Self>,
        req: &IpcRequest,
        watch: &HangWatch,
    ) -> Result<Value> {
        match req.method.as_str() {
            PING_METHOD => Ok(Value::Null),
            "daemon/status" => Ok(self.rpc_status().await),
            "daemon/shutdown" => {
                self.logger
                    .info("daemon:rpc", "shutdown requested by client");
                self.request_shutdown();
                Ok(json!({ "stopping": true }))
            }
            "lsp/warm" => self.rpc_warm(req),
            "lsp/check" => self.rpc_check(req, watch).await,
            "lsp/impact" => self.rpc_impact(req, watch).await,
            "lsp/rename" => self.rpc_rename(req, watch).await,
            "lsp/move" => self.rpc_move(req, watch).await,
            "lsp/imports" => self.rpc_imports(req, watch).await,
            "lsp/context" => self.rpc_context(req, watch).await,
            "lsp/outline" => self.rpc_outline(req, watch).await,
            other => Err(DaemonError::UnknownMethod(other.to_string()).into()),
        }
    }

    async fn rpc_status(&self) -> Value {
        let (dead, sessions) = {
            let mut pool = lock(&self.pool);
            (pool.take_dead(), pool.ready())
        };
        retire_sessions(dead.into_iter().map(|(_, session)| session));
        let own_pid = std::process::id();
        let (memory, own_memory) =
            tokio::join!(measure_memory(&sessions), measure_rss_bytes(own_pid));
        let active: Vec<ActiveWorkspaceInfo> = sessions
            .into_iter()
            .zip(memory)
            .map(|((key, session), rss_bytes)| ActiveWorkspaceInfo {
                manifest_root: display_path(&key.manifest_root),
                language: key.language.config_key().to_string(),
                preset: session.preset_id.clone(),
                server_path: display_path(&session.executable),
                readiness: format!("{:?}", session.client.readiness()).to_lowercase(),
                pid: Some(session.client.processes().root()),
                rss_bytes,
            })
            .collect();

        json!({
            "pid": own_pid,
            "rss_bytes": own_memory,
            "binary_version": crate::BINARY_VERSION,
            "binary_path": std::env::current_exe().ok().map(|path| display_path(&path)),
            "protocol_version": crate::PROTOCOL_VERSION,
            "uptime_secs": self.started_at.elapsed().as_secs(),
            "connections_accepted": self.connections_accepted.load(Ordering::Relaxed),
            "ipc_endpoint": ipc_endpoint_display(),
            "log_file": self.logger.log_file_path().map(|path| display_path(&path)),
            "max_workspaces": self.config.max_workspaces,
            "max_memory_bytes": self.config.max_total_rss_bytes,
            "request_timeout_secs": self.config.request_limit.as_secs(),
            "idle_ttl_secs": self.config.idle_ttl.as_secs(),
            "active_workspaces": active
        })
    }

    /// Starts the server for a file, if there is none yet, without waiting for it. For Rust, the
    /// compiler first does the dependencies, so that both do not need all processors at once.
    fn rpc_warm(self: &Arc<Self>, req: &IpcRequest) -> Result<Value> {
        let (file, workspace_root) = requested_file(req)?;
        let state = Arc::clone(self);
        let client = ClientContext::of(req);
        tokio::spawn(async move {
            let warm = async {
                // These keep what they have compiled.
                if matches!(Language::from_path(&file)?, Language::Rust | Language::Zig) {
                    let located = state.locate_file(file.clone(), workspace_root.clone());
                    let (file, project) = located.await?;
                    let query = CompilerQuery {
                        workspace_root: workspace_root.clone(),
                        project,
                        files: Some(vec![file.clone()]),
                        file: file.clone(),
                        directory: None,
                        whole_workspace: false,
                        with_hints: false,
                    };
                    state.check_compiled(query, &client).await?;
                }
                let (session, file) = state.open_session(file, workspace_root, &client).await?;
                Self::sync_file(session, file, None).await.map(drop)
            };
            if let Err(err) = warm.await {
                // The next request that needs the server reports it.
                state
                    .logger
                    .info("daemon:warm", &format!("nothing was started: {err}"));
            }
        });
        Ok(json!({ "started": true }))
    }

    async fn rpc_check(self: &Arc<Self>, req: &IpcRequest, watch: &HangWatch) -> Result<Value> {
        let workspace_wide = req
            .params
            .get("workspace_wide")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        // Clients before 1.1.0 do not say whether they want them, and expect all.
        let with_hints = req.params["hints"].as_bool().unwrap_or(true);
        let directory = optional_path_param(&req.params, "directory");
        let is_alone = req.params["alone"].as_bool().unwrap_or(false);
        let language = Language::from_path(Path::new(required_str_param(&req.params, "file")?))?;
        if is_compiled(language) {
            let (file, workspace_root) = requested_file(req)?;
            let (file, project) = self.locate_file(file, workspace_root.clone()).await?;
            let files = if workspace_wide {
                let files = req.params.get("files").cloned();
                files.and_then(|files| serde_json::from_value(files).ok())
            } else {
                Some(vec![file.clone()])
            };
            let query = CompilerQuery {
                workspace_root,
                project,
                file,
                directory,
                whole_workspace: workspace_wide,
                files,
                with_hints,
            };
            let summary = self.check_compiled(query, &ClientContext::of(req)).await?;
            return Ok(serde_json::to_value(summary)?);
        }
        // The operating system reports a change a moment after it was made.
        tokio::time::sleep(WATCHER_DELAY).await;

        let started = Instant::now();
        let mut attempt = 0;
        let mut known_changes = HashMap::new();
        loop {
            attempt += 1;
            let document = self.sync_requested_file(req, watch).await?;
            let SyncedDocument {
                session,
                uri,
                snapshot,
                ..
            } = &document;
            let client = &session.client;
            session.wait_for_config_reload().await;
            if is_alone
                && attempt < MAX_CHECK_ATTEMPTS
                && session.is_silent_library(&document.path, uri).await?
            {
                continue;
            }

            let target = DiagnosticsTarget {
                uri,
                version: snapshot.version,
                push_baseline: snapshot.push_baseline,
                sent_at: snapshot.sent_at,
                workspace_wide,
            };
            let wait = self.config.wait_limits.for_diagnostics(client.language());
            let verdict = client.settle_diagnostics(&target, &wait).await?;
            let refreshes = client.diagnostic_refreshes();
            let query = match &directory {
                Some(directory) => QueryTarget::Directory(directory),
                None if workspace_wide => QueryTarget::Workspace,
                None => QueryTarget::File(uri),
            };
            let mut summary = summarize(
                &*client.lock_diagnostics()?,
                None,
                query,
                with_hints,
                verdict,
            );
            summary.limits = client.profile().limits.map(str::to_string);
            let left_out = [dart::NOT_ANALYZED, python::IGNORED];
            let reason = summary.reason.clone();
            summary.excluded = reason.filter(|reason| left_out.contains(&reason.as_str()));
            if client.progress().signal() == ReadinessSignal::Fence {
                self.add_gaps_of_sorbet(req, &document, &mut summary)
                    .await?;
            }
            let is_clean = summary.is_complete() && !summary.has_errors();
            if is_clean && summary.limits.is_none() {
                let (files, root) = (requested_files(req, &document), requested_file(req)?.1);
                let is_script = client.language().is_script();
                let find = move || {
                    let javascript = is_script.then(|| javascript::limits(&files, &root));
                    let limits = javascript.flatten();
                    Ok(limits.or_else(|| switches::limits(&files, &root)))
                };
                summary.limits = run_blocking(find).await?;
            }
            if client.language() == Language::Lua && summary.is_complete() {
                client.check_lua_modules(uri, &mut summary).await?;
            }
            if client.language() == Language::Go && summary.is_complete() {
                let is_settled = client.check_go_packages(uri, &mut summary).await?;
                if !is_settled && attempt < MAX_CHECK_ATTEMPTS {
                    continue;
                }
            }

            if summary.is_complete() {
                // Looks for edits after reading the diagnostics, so that none in between is missed.
                let changed = has_changed(&document, &mut known_changes).await;
                // The server has just said that its answer was not the last one.
                let is_outdated = client.diagnostic_refreshes() != refreshes;
                if (changed || is_outdated)
                    && attempt < MAX_CHECK_ATTEMPTS
                    && started.elapsed() < wait.cold_start
                {
                    continue;
                }
                if changed {
                    summary.set_verdict(Verdict::stale("files kept changing during the check"));
                } else if !session.watches_files() {
                    summary.set_verdict(Verdict::stale(
                        "changes of other files go unnoticed because they cannot be watched",
                    ));
                }
            }
            if !summary.is_complete() {
                // What is missing may be about a build that was corrected just now.
                let in_time = started.elapsed() < wait.cold_start;
                if session.is_config_outdated() && attempt < MAX_CHECK_ATTEMPTS && in_time {
                    continue;
                }
                client.suspect(started);
            }
            return Ok(serde_json::to_value(summary)?);
        }
    }

    async fn rpc_impact(self: &Arc<Self>, req: &IpcRequest, watch: &HangWatch) -> Result<Value> {
        let params = &req.params;
        let symbol = required_str_param(params, "symbol")?;
        // References in a file that was edited just now would have old positions, or be missing.
        tokio::time::sleep(WATCHER_DELAY).await;
        let mut document = self.sync_requested_file(req, watch).await?;
        let requested = RequestedSymbol::new(params, symbol, document.take_text()?)?;

        let users = self.open_uses(req, &document, symbol).await?;
        let mut gap = self.unknown_uses(req, &document, symbol).await?;
        let uri = document.uri.clone();
        let client = &document.session.client;
        let mut answer = client
            .answer_when_loaded(QueryScope::Project, self.cold_start(client), || async {
                let found = requested.locate(client, &uri).await?;
                let references = client.references(&uri, found.at.position(), true).await;
                Ok(json!({ "found": found_json(&found), "references": references? }))
            })
            .await?;
        answer.indexing |= !users.are_all || client.lacks_package(&uri).await?;
        if gap.is_none() {
            let (known, root) = (&answer.value["references"], requested_file(req)?.1);
            let reports = client.lock_diagnostics()?;
            gap = clangd::hidden_uses(&reports, &users.opened, known, &root);
        }
        let question = Question::References;
        let others = self.ask_other_programs(req, &document, symbol, question, &mut answer);
        if !others.await? {
            gap = Some("not all files that mention this name could be looked at".to_string());
        }
        if client.progress().signal() == ReadinessSignal::Fence {
            let found = answer.value["found"]["name"].as_str().unwrap_or(symbol);
            let found = found.to_string();
            let known = sorbet::known_places(&answer.value["references"]);
            gap = unchecked_by_sorbet(req, found, known).await?;
        }
        let mut response = requested.respond(&uri, answer, &["references"])?;
        response["gap"] = json!(gap);
        Ok(response)
    }

    /// Adds to `summary` what Sorbet does not look at without saying so.
    async fn add_gaps_of_sorbet(
        &self,
        req: &IpcRequest,
        document: &SyncedDocument,
        summary: &mut DiagnosticsSummary,
    ) -> Result<()> {
        let whole_project = req.params["workspace_wide"].as_bool().unwrap_or(false);
        let files = requested_files(req, document);
        let (_, root) = requested_file(req)?;
        let count = files.len();
        let gaps = run_blocking(move || Ok(sorbet::Gaps::of(&files, &root))).await?;
        summary.limits = gaps.limits(count);
        if let Some(first) = gaps.left_out.first().filter(|_| summary.is_complete()) {
            summary.set_verdict(Verdict::partial(gaps.reason));
            summary.uncovered = whole_project.then(|| UncoveredFiles {
                count: gaps.left_out.len(),
                first: display_path(first),
            });
        }
        Ok(())
    }

    /// Returns what has to change to rename a symbol. The client decides whether to do it.
    async fn rpc_rename(self: &Arc<Self>, req: &IpcRequest, watch: &HangWatch) -> Result<Value> {
        let params = &req.params;
        let symbol = required_str_param(params, "symbol")?;
        let new_name = required_str_param(params, "new_name")?;
        tokio::time::sleep(WATCHER_DELAY).await;
        let mut document = self.sync_requested_file(req, watch).await?;
        let requested = RequestedSymbol::new(params, symbol, document.take_text()?)?;

        if let Some(gap) = self.unknown_uses(req, &document, symbol).await? {
            return Err(CallwakeError::Refused(gap));
        }
        let has_all_uses = self.open_uses(req, &document, symbol).await?.are_all;
        let uri = document.uri.clone();
        let client = &document.session.client;
        let mut answer = client
            .answer_when_loaded(QueryScope::Project, self.cold_start(client), || async {
                let found = requested.locate(client, &uri).await?;
                let edit = client.rename(&uri, found.at.position(), new_name).await;
                Ok(json!({ "found": found_json(&found), "edit": edit? }))
            })
            .await?;
        answer.indexing |= !has_all_uses || client.lacks_package(&uri).await?;
        let question = Question::Rename(new_name);
        let others = self.ask_other_programs(req, &document, symbol, question, &mut answer);
        let has_others = others.await?;
        answer.indexing |= !has_others;
        requested.respond(&uri, answer, &["edit"])
    }

    /// Returns what has to change to move a file. The client decides whether to do it.
    async fn rpc_move(self: &Arc<Self>, req: &IpcRequest, watch: &HangWatch) -> Result<Value> {
        let to = path_str_to_uri(required_str_param(&req.params, "to")?)?;
        tokio::time::sleep(WATCHER_DELAY).await;
        let document = self.sync_requested_file(req, watch).await?;
        // Without a configuration, some servers only know open files.
        let (_, workspace_root) = requested_file(req)?;
        let importers = req.params["importers"].as_array().into_iter().flatten();
        let since = Some(Instant::now());
        for path in importers.filter_map(Value::as_str) {
            let path = confine_path_to_workspace(Path::new(path), &workspace_root)?;
            let language = document.session.client.language();
            if Language::from_path(&path)?.session_language() == language.session_language() {
                let sync = Self::sync_file(document.session.share(), path, since);
                let sync = tokio::spawn(sync);
                sync.await.map_err(DaemonError::BackgroundTask)??;
            }
        }
        let SyncedDocument { session, uri, .. } = document;
        let client = &session.client;
        let new_dirs = req.params["new_dirs"].as_array().into_iter().flatten();
        let mut changes = Vec::new();
        for path in new_dirs.filter_map(Value::as_str) {
            let path = confine_path_to_workspace(Path::new(path), &workspace_root)?;
            changes.push((path_to_uri(&path)?, FileChangeType::Created));
        }
        client.did_change_watched_files(&changes).await?;
        let answer = client
            .answer_when_loaded(QueryScope::Project, self.cold_start(client), || async {
                if !changes.is_empty() {
                    let deadline = Instant::now() + NEW_DIRS_TIMEOUT;
                    client.await_marked_changes(deadline).await?;
                }
                client.will_rename_file(&uri, &to).await
            })
            .await?;
        Ok(json!({ "edit": answer.value, "indexing": answer.indexing }))
    }

    /// Returns ways to add missing imports to a file or to remove unused ones, depending on `step`.
    /// Each choice is about one import, unless the server corrects all of them at once, and has one
    /// or more options. The client decides whether to do any of it.
    async fn rpc_imports(self: &Arc<Self>, req: &IpcRequest, watch: &HangWatch) -> Result<Value> {
        let params = &req.params;
        let is_missing = match required_str_param(params, "step")? {
            "missing" => true,
            "unused" => false,
            other => {
                return Err(CallwakeError::Protocol(format!(
                    "'step' is neither 'missing' nor 'unused', but '{other}'"
                )))
            }
        };
        let (file, workspace_root) = requested_file(req)?;
        if Language::from_path(&file)? == Language::Rust {
            let (file, project) = self.locate_file(file, workspace_root.clone()).await?;
            let query = CompilerQuery {
                workspace_root,
                project,
                files: Some(vec![file.clone()]),
                file,
                directory: None,
                whole_workspace: false,
                with_hints: false,
            };
            let client = ClientContext::of(req);
            let fixes = self.compiled_import_fixes(query, &client).await?;
            let fixes = fixes.ok_or_else(|| {
                CallwakeError::Timeout("the compiler is still running, retry in a moment".into())
            })?;
            let choices = fixes.iter().filter(|fix| fix.is_missing == is_missing);
            let choices = choices.map(|fix| {
                let options = fix.options.iter().map(|places| {
                    let edits = places
                        .iter()
                        .map(|(range, text)| json!({ "range": range, "newText": text }));
                    let edits: Vec<Value> = edits.collect();
                    json!({ "changes": { fix.uri.as_str(): edits } })
                });
                Value::Array(options.collect())
            });
            return Ok(json!({ "choices": choices.collect::<Vec<_>>(), "indexing": false }));
        }
        tokio::time::sleep(WATCHER_DELAY).await;
        let SyncedDocument { session, uri, .. } = self.sync_requested_file(req, watch).await?;
        let client = &session.client;
        let diagnostics = params["diagnostics"]
            .as_array()
            .map_or(&[][..], Vec::as_slice);
        let answer = client
            .answer_when_loaded(QueryScope::Project, self.cold_start(client), || {
                client.import_fixes(&uri, is_missing, diagnostics)
            })
            .await?;
        Ok(json!({ "choices": answer.value, "indexing": answer.indexing }))
    }

    /// Makes sure that the server knows all files which may use `symbol`.
    ///
    /// `clangd` needs that. It looks for uses in the files that `compile_commands.json` lists and in
    /// open ones, and most projects do not have that list. The server for Svelte only looks in open
    /// components.
    async fn open_uses(
        &self,
        req: &IpcRequest,
        document: &SyncedDocument,
        symbol: &str,
    ) -> Result<Users> {
        let client = &document.session.client;
        let is_svelte = client.language() == Language::Svelte;
        if !is_svelte && client.progress().signal() != ReadinessSignal::EveryVersion {
            return Ok(Users::default());
        }
        let started = Instant::now();
        let (file, symbol) = (document.path.clone(), symbol.to_string());
        let (_, workspace_root) = requested_file(req)?;
        let limit = self.config.max_open_documents.saturating_sub(1);
        let find = move || {
            if !is_svelte && has_compile_commands(&file) {
                return Ok(None);
            }
            // The last part of a qualified name.
            let name = symbol.rsplit([':', '.']).next().unwrap_or(&symbol);
            let project = project_dir(&file, &workspace_root);
            let uses = |path: &Path, text: String| {
                let is_relevant = match Language::from_path(path) {
                    Ok(Language::C | Language::Cpp) => !is_svelte,
                    Ok(Language::Svelte) => is_svelte,
                    _ => false,
                };
                let is_user = is_relevant && path != file && contains_word(&text, name);
                is_user.then(|| path.to_path_buf())
            };
            let (found, uses) = read_source_files(&project, &workspace_root, uses);
            let mut uses: Vec<PathBuf> = uses.into_iter().flatten().collect();
            let is_complete = uses.len() <= limit && !found.truncated;
            uses.truncate(limit);
            Ok(Some((uses, is_complete)))
        };
        let Some((uses, is_complete)) = run_blocking(find).await? else {
            // The list is read in the background, right after the first file was opened.
            let deadline = started + INDEX_START_LIMIT;
            while !client.progress().seen_progress() && Instant::now() < deadline {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            return Ok(Users::default());
        };
        let mut opened = Vec::new();
        for path in uses {
            // Goes on if the request is cancelled, like `sync_requested_file`.
            let sync = Self::sync_file(document.session.share(), path, Some(started));
            let sync = tokio::spawn(sync);
            opened.push(sync.await.map_err(DaemonError::BackgroundTask)??);
        }
        let uris = opened.iter().map(|document| document.uri.clone()).collect();
        if is_svelte {
            return Ok(Users {
                opened: uris,
                are_all: is_complete,
            });
        }
        let deadline = started + self.cold_start(client);
        for document in &opened {
            let target = DiagnosticsTarget {
                uri: &document.uri,
                version: document.snapshot.version,
                push_baseline: document.snapshot.push_baseline,
                sent_at: document.snapshot.sent_at,
                workspace_wide: false,
            };
            client.settle_clangd(&target, deadline).await?;
        }
        Ok(Users {
            opened: uris,
            are_all: is_complete && Instant::now() < deadline,
        })
    }

    /// Returns what is known about uses of `symbol` in components that the server cannot read, if there
    /// may be any.
    async fn unknown_uses(
        &self,
        req: &IpcRequest,
        document: &SyncedDocument,
        symbol: &str,
    ) -> Result<Option<String>> {
        let unknown = document.session.client.components().unknown();
        if unknown.is_empty() {
            return Ok(None);
        }
        let (file, symbol) = (document.path.clone(), symbol.to_string());
        let (_, workspace_root) = requested_file(req)?;
        let languages: Vec<Language> = unknown.iter().map(|(of, _)| of.language).collect();
        let count = move || {
            let name = symbol.rsplit('.').next().unwrap_or(&symbol);
            let project = project_dir(&file, &workspace_root);
            let (_, users) = read_source_files(&project, &workspace_root, |path, text| {
                let language = Language::from_path(path).ok();
                language.filter(|_| contains_word(&text, name))
            });
            let count = |language: &Language| {
                let users = users.iter().flatten();
                users.filter(|user| *user == language).count()
            };
            Ok(languages.iter().map(count).collect::<Vec<usize>>())
        };
        let counts = run_blocking(count).await?;
        let gaps = unknown.iter().zip(counts).filter(|(_, users)| *users > 0);
        let gaps = gaps.map(|((framework, obstacle), users)| {
            let components = match users {
                1 => "1 component of",
                _ => &format!("{users} components of"),
            };
            format!(
                "how {components} {} that mention this name use it is unknown, because {obstacle}",
                framework.name
            )
        });
        let gaps: Vec<String> = gaps.collect();
        Ok((!gaps.is_empty()).then(|| gaps.join("; ")))
    }

    async fn rpc_context(self: &Arc<Self>, req: &IpcRequest, watch: &HangWatch) -> Result<Value> {
        let params = &req.params;
        let symbol = required_str_param(params, "symbol")?;
        tokio::time::sleep(WATCHER_DELAY).await;
        let mut document = self.sync_requested_file(req, watch).await?;
        let requested = RequestedSymbol::new(params, symbol, document.take_text()?)?;

        let SyncedDocument { session, uri, .. } = document;
        let client = &session.client;
        let answer = client
            .answer_when_loaded(QueryScope::File, self.cold_start(client), || async {
                let found = requested.locate(client, &uri).await?;
                let pos = found.at.position();
                Ok(json!({
                    "found": found_json(&found),
                    "hover": null_unless_exited(client.hover(&uri, pos).await)?,
                    "definition": null_unless_exited(client.definition(&uri, pos).await)?
                }))
            })
            .await?;
        requested.respond(&uri, answer, &["hover", "definition"])
    }

    async fn rpc_outline(self: &Arc<Self>, req: &IpcRequest, watch: &HangWatch) -> Result<Value> {
        let mut synced = self.sync_requested_file(req, watch).await?;
        let language = Language::from_path(&synced.path)?;
        let text = match language {
            Language::Vue => Some(synced.take_text()?),
            _ => None,
        };
        let SyncedDocument { session, uri, .. } = &synced;
        let symbols = self
            .document_symbols(&session.client, uri, language, text.as_deref())
            .await?;
        Ok(json!({
            "uri": uri,
            "symbols": symbols.value,
            "indexing": symbols.indexing
        }))
    }

    /// Requests the symbols of a document.
    ///
    /// They only depend on its text, so they are normally available at once. While loading a
    /// project, however, servers may not know the file for a moment and report nothing.
    async fn document_symbols(
        &self,
        client: &LspClient,
        uri: &str,
        language: Language,
        text: Option<&str>,
    ) -> Result<LoadedAnswer> {
        let before = client.progress();
        let first = client.document_symbol(uri, language, text).await;
        if first.as_ref().is_ok_and(has_entries) {
            return first.map(|value| LoadedAnswer {
                value,
                indexing: false,
            });
        }
        let steady = !before.is_loading(QueryScope::File)
            && client.progress().generation() == before.generation();
        if steady || matches!(first, Err(CallwakeError::ServerExited(_))) {
            return first.map(|value| LoadedAnswer {
                value,
                indexing: false,
            });
        }
        client
            .answer_when_loaded(QueryScope::File, self.cold_start(client), || {
                client.document_symbol(uri, language, text)
            })
            .await
    }

    /// Returns how long a request may wait for `client` to load its project.
    fn cold_start(&self, client: &LspClient) -> Duration {
        self.config.wait_limits.cold_start(client.language())
    }

    /// Syncs the file named by the `file` and `workspace_root` parameters.
    ///
    /// Goes on if the request is cancelled. Otherwise, the server might have received something
    /// that nobody keeps account of, or be stopped halfway through its start.
    async fn sync_requested_file(
        self: &Arc<Self>,
        req: &IpcRequest,
        watch: &HangWatch,
    ) -> Result<SyncedDocument> {
        let received_at = Instant::now();
        let (file, workspace_root) = requested_file(req)?;
        let state = Arc::clone(self);
        let client = ClientContext::of(req);
        let open = async move { state.open_session(file, workspace_root, &client).await };
        let (session, file) = tokio::spawn(open)
            .await
            .map_err(DaemonError::BackgroundTask)??;
        watch.watch(&session);
        // Symbols only depend on the text of the file itself.
        #[cfg(unix)]
        if req.method != "lsp/outline" {
            session.await_changes().await;
        }
        // How long ago the command was given that the request belongs to. It may consist of many.
        let age = req.params["age_ms"].as_u64().map(Duration::from_millis);
        let since = age.and_then(|age| received_at.checked_sub(age));
        tokio::spawn(Self::sync_file(session, file, since))
            .await
            .map_err(DaemonError::BackgroundTask)?
    }
}

/// Returns true if the document or anything else that may matter was edited since it was synced.
///
/// `known` contains the changes found by earlier calls for the same request. A build script may
/// write the same source files in every compiler run, which is only a change the first time.
async fn has_changed(
    document: &SyncedDocument,
    known: &mut HashMap<PathBuf, Option<ContentId>>,
) -> bool {
    let session: &WorkspaceSession = &document.session;
    #[cfg(unix)]
    session.await_changes().await;
    let documents = session.documents.lock().await;
    if session.is_config_outdated()
        || session.has_other_packages()
        || session.has_other_options(&document.path)
    {
        return true;
    }
    // Another request may have sent an edit in the meantime, so that nothing is unsent.
    let mut changed = !documents.is_current(&document.path, &document.snapshot)
        || documents.edits() != document.edits
        || documents.has_unread();
    let Some(unsent) = session.unsent_changes(&documents) else {
        return true;
    };
    drop(documents);
    let read = run_blocking(move || {
        let read = |path: PathBuf| (ContentId::of_file(&path), path);
        Ok(unsent.into_iter().map(read).collect::<Vec<_>>())
    });
    let Ok(contents) = read.await else {
        return true;
    };
    for (content, path) in contents {
        changed |= known.insert(path, content) != Some(content);
    }
    changed
}

/// Collects the diagnostics for `target` and takes into account what errors in other files mean
/// for them. That only makes sense if `store` contains the errors `of_compiler`: language servers
/// only report on open files, so what they know about the rest is accidental.
pub(super) fn summarize(
    store: &DiagnosticsStore,
    // `Some` if it is from a compiler, and true if that stops at errors in other files.
    stops_at_errors: Option<bool>,
    target: QueryTarget<'_>,
    with_hints: bool,
    mut verdict: Verdict,
) -> DiagnosticsSummary {
    let mut summary = store.query_with(target, MAX_DIAGNOSTICS_CAP, with_hints);
    if let Some(stops) = stops_at_errors {
        let errors = store.errors_outside(target);
        summary.errors_elsewhere = errors.len();
        summary.first_error_elsewhere = errors.first().map(|error| (*error).clone());
        let blocking = stops
            && errors
                .iter()
                .any(|error| !is_independent_target(&error.uri, target));
        if verdict.is_complete() && blocking && !summary.has_errors() {
            verdict = Verdict::partial(
                "errors in other files may have kept the compiler from checking this scope",
            );
        }
    }
    summary.set_verdict(verdict);
    summary
}

/// Returns the files that a check is about, which began with `document`.
fn requested_files(req: &IpcRequest, document: &SyncedDocument) -> Vec<PathBuf> {
    let whole_project = req.params["workspace_wide"].as_bool().unwrap_or(false);
    let listed = req.params.get("files").filter(|_| whole_project).cloned();
    let listed = listed.and_then(|files| serde_json::from_value(files).ok());
    listed.unwrap_or_else(|| vec![document.path.clone()])
}

/// Returns the `file` and `workspace_root` parameters.
pub(super) fn requested_file(req: &IpcRequest) -> Result<(PathBuf, PathBuf)> {
    let file = required_str_param(&req.params, "file")?;
    // Guessing it from the file would let a link in the path move it.
    let workspace_root = optional_path_param(&req.params, "workspace_root")
        .ok_or(DaemonError::MissingParameter("workspace_root"))?;
    if workspace_root.is_absolute() {
        Ok((PathBuf::from(file), workspace_root))
    } else {
        Err(CallwakeError::SecurityPolicy(format!(
            "workspace root '{}' is not an absolute path",
            workspace_root.display()
        )))
    }
}

/// Returns true if the file belongs to a test, benchmark or example of a crate, on which no other
/// depends, and is not next to the checked file.
fn is_independent_target(uri: &str, target: QueryTarget<'_>) -> bool {
    let Ok(path) = uri_to_path(uri) else {
        return false;
    };
    let target_dir = path.ancestors().find(|dir| {
        let name = dir.file_name().and_then(|name| name.to_str());
        matches!(name, Some("tests" | "benches" | "examples"))
            && dir
                .parent()
                .is_some_and(|package| is_file_on_disk(&package.join("Cargo.toml")))
    });
    let checked = match target {
        QueryTarget::File(uri) => uri_to_path(uri).ok(),
        QueryTarget::Directory(dir) => Some(dir.to_path_buf()),
        QueryTarget::Workspace => None,
    };
    match (target_dir, checked) {
        (Some(target_dir), Some(checked)) => !is_path_within_root(&checked, target_dir),
        _ => false,
    }
}

fn has_entries(value: &Value) -> bool {
    value.as_array().is_some_and(|entries| !entries.is_empty())
}

/// Symbol named by the parameters of a request.
struct RequestedSymbol<'a> {
    name: &'a str,
    file: &'a str,
    /// Zero-based.
    line_hint: Option<u32>,
    language: Language,
    text: String,
}

impl<'a> RequestedSymbol<'a> {
    /// Fails right away if the document cannot contain the symbol.
    fn new(params: &'a Value, name: &'a str, text: String) -> Result<Self> {
        let file = required_str_param(params, "file")?;
        let line_hint = params
            .get("line_hint")
            .or_else(|| params.get("line"))
            .and_then(Value::as_u64)
            .map(|line| u32::try_from(line).unwrap_or(u32::MAX).saturating_sub(1));
        let requested = Self {
            name,
            file,
            line_hint,
            language: Language::from_path(Path::new(file))?,
            text,
        };
        if is_mentioned(&requested.text, name) {
            Ok(requested)
        } else {
            Err(requested.not_found())
        }
    }

    /// Looks the symbol up among those of the document, or else in its text.
    async fn locate(&self, client: &LspClient, uri: &str) -> Result<ResolvedSymbol> {
        if matches!(self.language, Language::Vue | Language::Svelte) {
            // Their servers would take longer for the symbols than for everything else.
            return self.resolve(&Value::Null);
        }
        let symbols = client.document_symbol(uri, self.language, None);
        let lookup = timeout(SYMBOL_LOOKUP_LIMIT, symbols);
        let symbols = match lookup.await {
            Ok(symbols) => null_unless_exited(symbols)?,
            Err(_) => Value::Null,
        };
        self.resolve(&symbols)
    }

    fn resolve(&self, document_symbols: &Value) -> Result<ResolvedSymbol> {
        resolve_symbol(
            &self.text,
            self.name,
            self.line_hint,
            self.language,
            document_symbols,
        )
        .ok_or_else(|| self.not_found())
    }

    fn not_found(&self) -> CallwakeError {
        CallwakeError::SymbolNotFound {
            symbol: self.name.to_string(),
            file: self.file.to_string(),
        }
    }

    /// Creates the response from the `fields` of `answer` and the symbol it is about.
    fn respond(&self, uri: &str, answer: LoadedAnswer, fields: &[&str]) -> Result<Value> {
        let found = match answer.value.get("found") {
            Some(found) => found.clone(),
            // The server is too busy to answer anything.
            None => found_json(&self.resolve(&Value::Null)?),
        };
        let mut response = json!({
            "uri": uri,
            "symbol": found["name"],
            "position": found["position"],
            "indexing": answer.indexing
        });
        for &field in fields {
            response[field] = answer.value[field].clone();
        }
        Ok(response)
    }
}

/// Describes the places with `name` that Sorbet does not check, other than those `known` from its
/// answer.
async fn unchecked_by_sorbet(
    req: &IpcRequest,
    name: String,
    known: HashSet<(PathBuf, u32)>,
) -> Result<Option<String>> {
    let (file, root) = requested_file(req)?;
    let find = move || {
        let mut places = sorbet::unchecked_uses(&file, &root, &name);
        places.retain(|place| !known.contains(place));
        let places = places.iter();
        let places =
            places.map(|(path, line)| format!("{}:{line}", format_path_display(path, Some(&root))));
        Ok(places.collect::<Vec<String>>())
    };
    let places = run_blocking(find).await?;
    Ok((!places.is_empty()).then(|| {
        format!(
            "Sorbet does not check some code that has this name as well: {}",
            describe_list(&places)
        )
    }))
}

fn found_json(found: &ResolvedSymbol) -> Value {
    json!({ "name": found.name, "position": found.at.position() })
}

/// Treats a failed optional lookup as absent, but reports the death of the server so the
/// request can be retried on a new session.
fn null_unless_exited(result: Result<Value>) -> Result<Value> {
    match result {
        Err(CallwakeError::ServerExited(reason)) => Err(CallwakeError::ServerExited(reason)),
        other => Ok(other.unwrap_or(Value::Null)),
    }
}

fn optional_path_param(params: &Value, field: &str) -> Option<PathBuf> {
    params
        .get(field)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
}

fn required_str_param<'a>(params: &'a Value, field: &'static str) -> Result<&'a str> {
    params
        .get(field)
        .and_then(Value::as_str)
        .ok_or_else(|| DaemonError::MissingParameter(field).into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::logger::FileLogger;
    use crate::daemon::server::DaemonConfig;

    /// Older and newer clients print these messages as received.
    #[tokio::test]
    async fn rejected_requests_keep_their_wire_format() {
        let (state, _shutdown) = DaemonState::new(DaemonConfig::default(), FileLogger::noop());
        let respond = |method: &str, params: Value| {
            let request = IpcRequest::new(7, method, params);
            let state = Arc::clone(&state);
            async move { serde_json::to_value(state.handle_rpc(request).await).unwrap() }
        };
        let error = |code: i32, message: &str| json!({ "id": 7, "result": null, "error": { "code": code, "message": message } });
        let failure = |message: &str| error(-32000, message);

        assert_eq!(
            respond("lsp/unknown", json!({})).await,
            failure("protocol error: unknown RPC method: lsp/unknown")
        );
        assert_eq!(
            respond("lsp/check", json!({})).await,
            failure("protocol error: missing required parameter 'file'")
        );
        assert_eq!(
            respond("lsp/impact", json!({ "file": "a.rs" })).await,
            failure("protocol error: missing required parameter 'symbol'")
        );

        assert_eq!(
            respond("lsp/outline", json!({ "file": "a.rs" })).await,
            failure("protocol error: missing required parameter 'workspace_root'")
        );
        assert_eq!(
            respond(
                "lsp/check",
                json!({ "file": "a.rs", "workspace_root": "x" })
            )
            .await,
            failure("security policy violation: workspace root 'x' is not an absolute path")
        );

        state.shutdown_all_sessions().await;
        let root = std::env::current_dir().unwrap();
        let params = json!({ "file": root.join("src/lib.rs"), "workspace_root": root });
        assert_eq!(
            respond("lsp/outline", params).await,
            error(-32001, "daemon unavailable: the daemon is shutting down")
        );
    }

    #[test]
    fn missing_symbols_keep_their_message() {
        let params = json!({ "file": "a.rs" });
        let request = |text: &str| RequestedSymbol::new(&params, "missing", text.to_string());
        let expected = "protocol error: symbol 'missing' not found in a.rs";
        let err = request("fn main() {}").err().expect("not mentioned");
        assert_eq!(err.to_string(), expected);
        let requested = request("fn main() {} // missing").expect("mentioned");
        let err = requested.resolve(&Value::Null).unwrap_err();
        assert_eq!(err.to_string(), expected);
    }
}
