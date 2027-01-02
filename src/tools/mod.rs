pub mod affected;
mod before;
mod build_tests;
pub mod callers;
pub mod changes;
pub mod check;
pub mod claude_hook;
pub mod context;
pub mod delete;
pub mod dependents;
pub mod edits;
pub mod find;
pub mod guard;
pub mod hook;
pub mod impact;
pub mod imports;
pub mod leftovers;
mod links;
pub mod map;
pub mod move_file;
pub mod outline;
pub mod path_filter;
mod path_moves;
mod python_moves;
pub mod rename;
pub mod review;
mod script_tests;
pub mod several;
pub mod sources;
pub mod tsconfig;
pub mod undo;
pub mod unused;
mod warm;

use std::collections::HashMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::task::Poll;

use serde::Deserialize;
use serde_json::{json, Value};
use tokio::sync::Mutex as AsyncMutex;
use tokio::time::{timeout_at, Instant};

use crate::daemon::client::{execute_in_process_fallback, PersistentConnection};
use crate::daemon::files::{read_source_text, read_text_within};
use crate::daemon::logger::{default_log_dir, FileLogger};
use crate::daemon::root::{confine_path_in_workspace, resolve_workspace_root};
use crate::daemon::server::{DaemonConfig, DaemonState};
use crate::error::{CallwakeError, Result};
use crate::ipc::IpcRequest;
use crate::lsp::encoding::Position;
use crate::lsp::fuzzy::is_mentioned;
use crate::lsp::uri::{strip_windows_verbatim_prefix, uri_to_path};

/// Ends every result obtained from a language server that has not loaded the project yet, so
/// that missing entries are not mistaken for a complete answer.
pub const INDEXING_WARNING: &str =
    "[warning: the language server does not know the whole project yet, so results may be incomplete; \
     retry in a moment, and look at the build files if that does not help]";

/// Joins the `lines` of a text report, followed by [`INDEXING_WARNING`] if it applies.
fn finish_report(mut lines: Vec<String>, indexing: bool) -> String {
    if indexing {
        lines.push(INDEXING_WARNING.to_string());
    }
    lines.join("\n")
}

/// Reads the `indexing` flag of a daemon response.
fn is_indexing(response: &Value) -> bool {
    response
        .get("indexing")
        .and_then(Value::as_bool)
        .unwrap_or(false)
}

/// Tells the daemon in the `params` of a request that it is one of many that belong together, the
/// first of which was made when they `started`. The daemon then does not read files again that it has
/// read since. Nobody who changes files in between may say so.
fn note_start(params: &mut Value, started: Instant) {
    // Rounded down, which makes the daemon take less for granted, and not more.
    let age = u64::try_from(started.elapsed().as_millis()).unwrap_or(0);
    params["age_ms"] = json!(age);
}

/// Requests that a single call sends at the same time.
const PARALLEL_REQUESTS: usize = 4;

/// The same for a server that takes its time for an answer, whether it has others to give or not.
const PARALLEL_WAITS: usize = 32;

/// Returns what `ask` returns for each index below `count`, as far as there is an answer before the
/// `deadline`.
async fn ask_for_all<T, F: Future<Output = T>>(
    count: usize,
    deadline: Instant,
    ask: impl Fn(usize) -> F,
) -> Vec<Option<T>> {
    ask_at_once(PARALLEL_REQUESTS, count, deadline, ask).await
}

/// Like [`ask_for_all`], with up to `parallel` requests at the same time.
async fn ask_at_once<T, F: Future<Output = T>>(
    parallel: usize,
    count: usize,
    deadline: Instant,
    ask: impl Fn(usize) -> F,
) -> Vec<Option<T>> {
    let next = AtomicUsize::new(0);
    let answers: Mutex<Vec<Option<T>>> = Mutex::new((0..count).map(|_| None).collect());
    let work = |limit: usize| {
        let (next, answers, ask) = (&next, &answers, &ask);
        async move {
            for _ in 0..limit {
                let index = next.fetch_add(1, Ordering::Relaxed);
                if index >= count {
                    return;
                }
                let Ok(answer) = timeout_at(deadline, Box::pin(ask(index))).await else {
                    return;
                };
                answers.lock().unwrap_or_else(PoisonError::into_inner)[index] = Some(answer);
            }
        }
    };
    // The first request starts the daemon and the server, which the others would only wait for.
    work(1).await;
    let mut workers: Vec<_> = (0..parallel.min(count))
        .map(|_| Some(Box::pin(work(usize::MAX))))
        .collect();
    std::future::poll_fn(|cx| {
        for worker in &mut workers {
            if worker
                .as_mut()
                .is_some_and(|work| work.as_mut().poll(cx).is_ready())
            {
                *worker = None;
            }
        }
        match workers.iter().all(Option::is_none) {
            true => Poll::Ready(()),
            false => Poll::Pending,
        }
    })
    .await;
    // They borrow the answers.
    drop(workers);
    let mut answers = answers.lock().unwrap_or_else(PoisonError::into_inner);
    std::mem::take(&mut *answers)
}

/// Execution backend for tool handlers.
///
/// Connects transparently to the persistent background daemon over IPC (handling
/// auto-start and version-skew restarts). When OS sandboxing blocks IPC with
/// `PermissionDenied`, a long-lived `ToolBackend::persistent()` instance switches
/// seamlessly to a warm single-workspace in-process `DaemonState`.
pub struct ToolBackend {
    /// Connection reused across requests, including concurrent ones.
    connection: PersistentConnection,
    /// Whether to keep servers for later requests if a sandbox denies access to the daemon.
    is_long_lived: bool,
    logger: FileLogger,
    in_process: AsyncMutex<Option<Arc<DaemonState>>>,
}

impl ToolBackend {
    /// Creates a one-shot CLI backend backed by the shared daemon (with one-shot
    /// sandbox fallback on `PermissionDenied`).
    pub fn cli() -> Self {
        Self {
            connection: PersistentConnection::default(),
            is_long_lived: false,
            logger: FileLogger::new(default_log_dir()),
            in_process: AsyncMutex::new(None),
        }
    }

    /// Creates a long-lived backend (used by `callwake mcp`) that keeps its daemon
    /// connection open, or a warm single-workspace in-process LSP session if IPC is
    /// sandbox-restricted.
    pub fn persistent(logger: FileLogger) -> Self {
        Self {
            connection: PersistentConnection::default(),
            is_long_lived: true,
            logger,
            in_process: AsyncMutex::new(None),
        }
    }

    /// Sends an RPC request to the daemon or the active in-process sandbox session.
    pub async fn request(&self, method: &str, params: Value, auto_start: bool) -> Result<Value> {
        // If already in sandbox fallback mode, reuse the warm single-workspace session directly.
        if let Some(state) = self.in_process.lock().await.clone() {
            return Self::dispatch_in_process(&state, method, params).await;
        }

        match self
            .connection
            .request(method, params.clone(), auto_start)
            .await
        {
            Ok(val) => Ok(val),
            Err(CallwakeError::SandboxFallback(_)) if !self.is_long_lived => {
                execute_in_process_fallback(method, params).await
            }
            Err(CallwakeError::SandboxFallback(reason)) => {
                self.logger.warn(
                    "tools:sandbox",
                    &format!(
                        "IPC blocked ({reason}); switching to in-process single-workspace LSP"
                    ),
                );
                let state = self.get_or_init_in_process().await;
                Self::dispatch_in_process(&state, method, params).await
            }
            Err(err) => Err(err),
        }
    }

    /// Shuts down any in-process sandbox LSP session cleanly when exiting.
    pub async fn shutdown(&self) {
        let maybe_state = self.in_process.lock().await.take();
        if let Some(state) = maybe_state {
            state.shutdown_all_sessions().await;
        }
    }

    async fn get_or_init_in_process(&self) -> Arc<DaemonState> {
        let mut guard = self.in_process.lock().await;
        if let Some(existing) = guard.as_ref() {
            return Arc::clone(existing);
        }
        let cfg = DaemonConfig {
            max_workspaces: 1,
            ..DaemonConfig::default()
        };
        let (state, _rx) = DaemonState::new(cfg, self.logger.clone());
        *guard = Some(Arc::clone(&state));
        state
    }

    async fn dispatch_in_process(
        state: &Arc<DaemonState>,
        method: &str,
        params: Value,
    ) -> Result<Value> {
        let resp = state.handle_rpc(IpcRequest::new(1, method, params)).await;
        if let Some(err) = resp.error {
            return Err(CallwakeError::DaemonRpc {
                code: err.code,
                message: err.message,
            });
        }
        Ok(resp.result.unwrap_or(Value::Null))
    }
}

/// Resolves `requested` against the current working directory and enforces strict
/// confinement inside the resolved workspace root.
///
/// Returns `(canonical_path, canonical_workspace_root)`.
pub fn confine_to_current_workspace(requested: &Path) -> Result<(PathBuf, PathBuf)> {
    confine_to_workspace_of(&std::env::current_dir()?, requested)
}

/// Confines `requested` like [`confine_to_current_workspace`], with `dir` as the current directory.
pub fn confine_to_workspace_of(dir: &Path, requested: &Path) -> Result<(PathBuf, PathBuf)> {
    let workspace_root = resolve_workspace_root(dir)?;
    let confined = confine_path_in_workspace(requested, dir, &workspace_root)?;
    Ok((confined, workspace_root))
}

/// Confines `file` like [`confine_to_current_workspace`] and makes sure that it mentions
/// `symbol`, so that a typo is reported without starting a language server.
fn confine_symbol_query(file: &Path, symbol: &str) -> Result<(PathBuf, PathBuf)> {
    let (file, workspace_root) = confine_to_current_workspace(file)?;
    if is_mentioned(&read_source_text(&file)?, symbol) {
        Ok((file, workspace_root))
    } else {
        Err(CallwakeError::SymbolNotFound {
            symbol: symbol.to_string(),
            file: file.display().to_string(),
        })
    }
}

/// Reads the name and position of the symbol that the daemon found for `requested`.
fn resolved_symbol(response: &Value, requested: &str) -> Result<(String, Position)> {
    let name = response["symbol"].as_str().unwrap_or(requested);
    let position = Position::deserialize(&response["position"])?;
    Ok((name.to_string(), position))
}

/// Formats a `file://` URI into a compact, display-friendly path relative to `cwd`
/// when possible.
pub fn format_uri_display(uri: &str, cwd: Option<&Path>) -> String {
    let Ok(path) = uri_to_path(uri) else {
        return uri.to_string();
    };
    format_path_display(&path, cwd)
}

/// Formats an absolute path relative to `cwd` when inside `cwd`, using forward slashes.
pub fn format_path_display(path: &Path, cwd: Option<&Path>) -> String {
    let clean_path = PathBuf::from(strip_windows_verbatim_prefix(&path.to_string_lossy()));
    if let Some(base) = cwd {
        let clean_base = PathBuf::from(strip_windows_verbatim_prefix(&base.to_string_lossy()));
        if let Ok(rel) = clean_path.strip_prefix(&clean_base) {
            let s = rel.to_string_lossy().replace('\\', "/");
            if !s.is_empty() {
                return s;
            }
        }
    }
    clean_path.to_string_lossy().replace('\\', "/")
}

/// Lines of the source files quoted in one response, so that any number of locations in
/// the same file cost a single read.
///
/// Language servers also name files outside of the workspace, such as the source code of
/// dependencies. Those are not read, because a project can make its server name any file.
pub struct SourceLines {
    workspace_root: PathBuf,
    files: HashMap<PathBuf, Vec<String>>,
}

impl SourceLines {
    pub fn new(workspace_root: &Path) -> Self {
        Self {
            workspace_root: workspace_root.to_path_buf(),
            files: HashMap::new(),
        }
    }

    /// Returns all lines of `path`, or none if it cannot be read or is outside of the workspace.
    pub fn lines(&mut self, path: &Path) -> &[String] {
        if !self.files.contains_key(path) {
            let content = read_text_within(&self.workspace_root, path).unwrap_or_default();
            let lines = content.lines().map(ToString::to_string).collect();
            self.files.insert(path.to_path_buf(), lines);
        }
        self.files.get(path).map_or(&[], Vec::as_slice)
    }

    /// Returns a single 0-based line of `path`, trimmed and length-capped.
    pub fn read_line_snippet(
        &mut self,
        path: &Path,
        line_0based: u32,
        max_chars: usize,
    ) -> Option<String> {
        let line = self.lines(path).get(line_0based as usize)?.trim();
        if line.is_empty() {
            return None;
        }
        if line.chars().count() <= max_chars {
            Some(line.to_string())
        } else {
            let truncated: String = line.chars().take(max_chars.saturating_sub(3)).collect();
            Some(format!("{truncated}..."))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[tokio::test]
    async fn requests_wait_together_but_never_too_many() {
        use std::time::Duration;

        let (now, most) = (AtomicUsize::new(0), AtomicUsize::new(0));
        let ask = |index: usize| {
            let (now, most) = (&now, &most);
            async move {
                let count = now.fetch_add(1, Ordering::Relaxed) + 1;
                most.fetch_max(count, Ordering::Relaxed);
                tokio::time::sleep(Duration::from_millis(20)).await;
                now.fetch_sub(1, Ordering::Relaxed);
                index
            }
        };
        let deadline = Instant::now() + Duration::from_secs(60);
        let answers = ask_at_once(5, 11, deadline, ask).await;
        assert_eq!(answers, (0..11).map(Some).collect::<Vec<_>>());
        assert_eq!(most.load(Ordering::Relaxed), 5);

        // What takes too long has no answer, and the rest keeps its own.
        let ask = |index: usize| async move {
            if index > 3 {
                std::future::pending::<()>().await;
            }
            index
        };
        let deadline = Instant::now() + Duration::from_millis(50);
        let answers = ask_at_once(5, 7, deadline, ask).await;
        assert_eq!(
            answers,
            [Some(0), Some(1), Some(2), Some(3), None, None, None]
        );
        assert!(ask_at_once(5, 0, deadline, ask).await.is_empty());
    }

    #[test]
    fn files_outside_of_the_workspace_are_not_quoted() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("root");
        fs::create_dir(&root).unwrap();
        let secret = tmp.path().join("secret.py");
        fs::write(&secret, "password = 1\n").unwrap();
        for path in [&secret, &root.join("../secret.py")] {
            assert!(SourceLines::new(&root).lines(path).is_empty());
        }
        assert_eq!(
            SourceLines::new(tmp.path()).lines(&secret),
            ["password = 1"]
        );
    }

    #[test]
    fn source_lines_are_read_once_per_file() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("lib.rs");
        fs::write(&file, "fn a() {}\r\n\n    let long_name = 1;\n").unwrap();

        let mut source = SourceLines::new(tmp.path());
        assert_eq!(
            source.read_line_snippet(&file, 0, 100).as_deref(),
            Some("fn a() {}")
        );
        // Every later line comes from memory, even once the file is gone.
        fs::remove_file(&file).unwrap();
        assert_eq!(source.read_line_snippet(&file, 1, 100), None);
        assert_eq!(
            source.read_line_snippet(&file, 2, 11).as_deref(),
            Some("let long...")
        );
        assert_eq!(source.read_line_snippet(&file, 3, 100), None);
        assert_eq!(
            source.read_line_snippet(&tmp.path().join("missing.rs"), 0, 100),
            None
        );
    }
}
