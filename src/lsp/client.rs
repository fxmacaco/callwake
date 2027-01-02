use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use tokio::io::{
    AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader,
};
use tokio::process::{Child, ChildStdin, Command};
use tokio::runtime::Handle;
use tokio::sync::{mpsc, oneshot, watch, Mutex as AsyncMutex, Notify};
use tokio::time::{sleep, timeout, timeout_at};

use crate::daemon::files::read_source_text;
use crate::daemon::files::read_text_within;
use crate::daemon::logger::FileLogger;
use crate::daemon::registry::ResolvedServer;
use crate::daemon::root::{is_file_on_disk, is_path_within_root, leads_off_disk, Language};
use crate::daemon::sync::{Cause, FileChangeType};
use crate::daemon::trust::{WithheldTools, WorkspaceTrust};
use crate::error::{CallwakeError, DaemonError, Result, ServerExit};
use crate::ipc::processes::ProcessTree;
use crate::lsp::components::{Components, SCRIPTS_DOCUMENT};
use crate::lsp::diagnostics::{DiagnosticItem, DiagnosticsStore};
use crate::lsp::encoding::Position;
use crate::lsp::kotlin::SourceFolders;
use crate::lsp::launch;
use crate::lsp::masking::only_scripts;
use crate::lsp::profile::Profile;
use crate::lsp::readiness::{
    ProgressTracker, ReadinessSignal, ServerReadiness, PROJECTS_LOADED_METHOD,
    SERVER_STATUS_CAPABILITY, SERVER_STATUS_METHOD, WORKSPACE_IMPORT_METHOD,
};
use crate::lsp::scala::{self, Build, BuildCheck, EditedDocument};
use crate::lsp::symbols::tidy;
use crate::lsp::untrusted::{python_problem, typescript_problem};
use crate::lsp::uri::{normalize_uri, path_str_to_uri, path_to_uri, uri_to_path};
use crate::lsp::{clangd, dart, elixir, go, java, kotlin, lua, ruby, sorbet, swift};

/// Hard frame size cap (64 MB) for incoming and outgoing LSP JSON-RPC messages.
pub const MAX_LSP_FRAME_BYTES: usize = 64 * 1024 * 1024;

/// Bounded wait for LSP `shutdown` RPC response during teardown.
pub const LSP_SHUTDOWN_REQUEST_TIMEOUT: Duration = Duration::from_secs(2);

/// Bounded wait for writing LSP `exit` notification during teardown.
pub const LSP_EXIT_NOTIFY_TIMEOUT: Duration = Duration::from_millis(500);

/// Bounded wait for graceful child exit after `exit` notification before forced kill.
pub const LSP_GRACEFUL_EXIT_WAIT: Duration = Duration::from_secs(1);

/// Bounded wait after forced termination to reap the child process cleanly.
pub const LSP_FORCE_KILL_WAIT: Duration = Duration::from_millis(500);

/// Bounded wait for the supervisor to confirm the end of a server that was told to stop, in
/// case the operating system cannot end the process.
const SUPERVISOR_STOP_LIMIT: Duration = Duration::from_secs(5);

/// Standard LSP JSON-RPC error code: document content modified while request was in flight.
pub const LSP_ERR_CONTENT_MODIFIED: i64 = -32801;

/// Standard LSP JSON-RPC error code: request cancelled by the server.
pub const LSP_ERR_SERVER_CANCELLED: i64 = -32802;

/// Standard JSON-RPC error code: the request is not valid for this server.
pub const JSONRPC_ERR_INVALID_REQUEST: i64 = -32600;

/// Standard JSON-RPC error code: the server does not implement the method.
pub const JSONRPC_ERR_METHOD_NOT_FOUND: i64 = -32601;

/// Bounded wait for `textDocument/references`. The first search of a session makes servers
/// read every file of the project, which takes far longer than any other request.
pub const REFERENCES_TIMEOUT: Duration = Duration::from_secs(45);

/// Bounded wait for all other requests.
pub const DEFAULT_REQUEST_TIMEOUT: Duration = Duration::from_secs(20);

/// Time for a server that reports on the configuration of a project after it has loaded it, which
/// may come a moment after its first answer.
const CONFIG_REPORT_LIMIT: Duration = Duration::from_millis(500);

/// Silence after which a server counts as hung if nobody has waited for it for longer than those
/// who gave up on it.
const HANG_PATIENCE: Duration = Duration::from_secs(5);

/// How often to look for a sign of life from a server that may be hung.
const SILENCE_CHECK_INTERVAL: Duration = Duration::from_millis(100);

/// Time in which the last words of a server that has ended are read.
const COMPLAINT_DELAY: Duration = Duration::from_millis(500);

/// Lines and characters to repeat of what a server says that cannot start.
const MAX_COMPLAINTS: usize = 3;
const MAX_COMPLAINT_CHARS: usize = 300;

/// Returns the first `limit` characters of `text`.
fn shorten(text: &str, limit: usize) -> Cow<'_, str> {
    match text.char_indices().nth(limit) {
        Some((end, _)) => Cow::Owned(format!("{}...", &text[..end])),
        None => Cow::Borrowed(text),
    }
}

/// Longest message of a server that the log shows in full. Some list all errors of a project in one.
const MAX_LOGGED_CHARS: usize = 2_000;

/// Longest message of a server that is repeated as the reason of an answer.
const MAX_SHOWN_CHARS: usize = 300;

/// Value of `edits_sent` before the server got to know any document.
const FIRST_EDIT: u64 = 1;

/// Command of the TypeScript servers that passes a request on to `tsserver`.
const TSSERVER_REQUEST_COMMAND: &str = "typescript.tsserverRequest";

/// `tsserver` requests that together return every diagnostic of a file.
const TSSERVER_DIAGNOSTIC_REQUESTS: [&str; 3] = [
    "syntacticDiagnosticsSync",
    "semanticDiagnosticsSync",
    "suggestionDiagnosticsSync",
];

/// Request that no server implements. Servers have to reject requests starting with `$/` that
/// they do not know, which makes it a cheap way to find out that they got this far.
const BARRIER_REQUEST: &str = "$/callwake/barrier";

/// Server request announcing that all pulled diagnostics are outdated.
const DIAGNOSTIC_REFRESH_METHOD: &str = "workspace/diagnostic/refresh";

/// Returns true when an LSP JSON-RPC error code is transient and safe to retry.
pub fn is_retryable_lsp_error(code: i64) -> bool {
    matches!(code, LSP_ERR_CONTENT_MODIFIED | LSP_ERR_SERVER_CANCELLED)
}

/// Bounded exponential backoff retry configuration for transient LSP failures.
#[derive(Debug, Clone, Copy)]
pub struct RetryPolicy {
    pub max_attempts: usize,
    pub base_delay: Duration,
    pub max_delay: Duration,
}

impl Default for RetryPolicy {
    fn default() -> Self {
        Self {
            max_attempts: 4,
            base_delay: Duration::from_millis(25),
            max_delay: Duration::from_millis(250),
        }
    }
}

impl RetryPolicy {
    /// Computes bounded exponential backoff delay for 1-based retry attempt number.
    pub fn delay_for_attempt(self, attempt: usize) -> Duration {
        let shift = attempt.saturating_sub(1).min(10) as u32;
        let factor = 1u32.checked_shl(shift).unwrap_or(u32::MAX);
        self.base_delay.saturating_mul(factor).min(self.max_delay)
    }
}

/// Default exclude globs injected into `initializationOptions` so language servers
/// do not waste CPU/memory indexing build artifacts or VCS metadata.
pub const DEFAULT_EXCLUDE_GLOBS: &[&str] = &[
    "**/.git/**",
    "**/node_modules/**",
    "**/target/**",
    "**/.venv/**",
    "**/venv/**",
    "**/__pycache__/**",
    "**/dist/**",
    "**/build/**",
    "**/.next/**",
    "**/.cache/**",
];

/// Builds language-specific `initializationOptions` with default exclude patterns injected.
pub fn default_initialization_options(language: Language) -> Value {
    let excludes: Vec<&str> = DEFAULT_EXCLUDE_GLOBS.to_vec();
    match language {
        Language::TypeScript | Language::JavaScript => json!({
            "preferences": {
                "includePackageJsonAutoImports": "auto"
            },
            "files": {
                "exclude": excludes
            },
            "vtsls": {
                "autoUseWorkspaceTsdk": true
            }
        }),
        Language::Python => json!({
            "python": {
                "analysis": {
                    "autoSearchPaths": true,
                    "diagnosticMode": "openFilesOnly",
                    "exclude": excludes
                }
            }
        }),
        Language::Rust => json!({
            "files": {
                // Compiler errors in excluded files are dropped, so leave out directories that
                // may contain modules, such as `build`.
                "excludeDirs": [".git", "node_modules", "target", ".venv"]
            },
            // `check` runs Cargo itself, see `daemon::cargo`.
            "checkOnSave": false,
            "cargo": {
                "buildScripts": { "enable": true }
            }
        }),
        Language::Go => json!({
            "directoryFilters": [
                "-.git",
                "-node_modules",
                "-target",
                "-.venv"
            ]
        }),
        Language::Java => java::initialization_options(),
        // See `lsp::clangd` for the options that depend on the installed compilers, and
        // `lsp::launch` for those of the other servers.
        _ => json!({}),
    }
}

/// Builds the settings tree that `workspace/configuration` requests are answered from. `options`
/// are those that the server got when it was initialized.
///
/// Rust and Go servers read the content of their settings section as initialization
/// options, while the options for the other servers already start at the top level.
pub fn workspace_settings(language: Language, options: Value) -> Value {
    match language {
        Language::Rust => json!({ "rust-analyzer": options }),
        Language::Go => json!({ "gopls": options }),
        Language::Python => {
            let mut settings = options;
            settings["pyright"] = json!({});
            settings["basedpyright"] = json!({ "analysis": settings["python"]["analysis"] });
            settings
        }
        Language::TypeScript | Language::JavaScript => {
            let mut settings = options;
            let shared = json!({ "preferences": settings["preferences"] });
            settings["typescript"] = shared.clone();
            settings["javascript"] = shared;
            settings["formattingOptions"] = json!({});
            settings
        }
        Language::Java => options["settings"].clone(),
        _ => options,
    }
}

/// Returns the part of `settings` named by a possibly dotted `section`, such as
/// `python.analysis`. A missing or empty section stands for all settings, and an unknown
/// one yields `null` as the protocol requires.
pub fn configuration_section(settings: &Value, section: Option<&str>) -> Value {
    let Some(section) = section.filter(|s| !s.is_empty()) else {
        return settings.clone();
    };
    section
        .split('.')
        .try_fold(settings, |node, key| node.get(key))
        .cloned()
        .unwrap_or(Value::Null)
}

/// Writes a single Content-Length framed LSP JSON-RPC payload.
pub async fn write_lsp_frame<W: AsyncWrite + Unpin>(writer: &mut W, payload: &[u8]) -> Result<()> {
    if payload.len() > MAX_LSP_FRAME_BYTES {
        return Err(CallwakeError::FrameTooLarge {
            size: payload.len(),
            limit: MAX_LSP_FRAME_BYTES,
        });
    }

    let header = format!("Content-Length: {}\r\n\r\n", payload.len());
    writer.write_all(header.as_bytes()).await?;
    writer.write_all(payload).await?;
    writer.flush().await?;
    Ok(())
}

/// Reads a single Content-Length framed LSP JSON-RPC payload.
///
/// Returns `Ok(None)` on clean EOF before any header bytes are read.
pub async fn read_lsp_frame<R: AsyncBufRead + Unpin>(reader: &mut R) -> Result<Option<Vec<u8>>> {
    let mut content_length: Option<usize> = None;
    let mut header_line = String::new();
    let mut saw_any_header = false;

    loop {
        header_line.clear();
        let bytes_read = reader.read_line(&mut header_line).await?;
        if bytes_read == 0 {
            if !saw_any_header {
                return Ok(None);
            }
            return Err(CallwakeError::Protocol(
                "unexpected EOF while reading LSP headers".to_string(),
            ));
        }

        let trimmed = header_line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            if saw_any_header {
                break;
            }
            continue;
        }

        saw_any_header = true;
        if let Some((name, val)) = trimmed.split_once(':') {
            if name.trim().eq_ignore_ascii_case("Content-Length") {
                let len = val.trim().parse::<usize>().map_err(|_| {
                    CallwakeError::Protocol(format!("invalid Content-Length header: {val}"))
                })?;
                if len > MAX_LSP_FRAME_BYTES {
                    return Err(CallwakeError::FrameTooLarge {
                        size: len,
                        limit: MAX_LSP_FRAME_BYTES,
                    });
                }
                content_length = Some(len);
            }
        }
    }

    let len = content_length
        .ok_or_else(|| CallwakeError::Protocol("missing Content-Length header".to_string()))?;
    let mut body = vec![0u8; len];
    reader.read_exact(&mut body).await?;
    Ok(Some(body))
}

type ServerRequestHandler = Arc<dyn Fn(&Value) -> Value + Send + Sync>;

/// Pre-registered handlers for server-to-client LSP requests (registered BEFORE `initialize`).
///
/// Any other request gets `null`, which is the answer to most of them. Those with another one are
/// here even if callwake never offers them, because servers read the members of the answer.
fn build_server_handlers(
    settings: Value,
    workspace_folders: Value,
) -> HashMap<String, ServerRequestHandler> {
    let mut map: HashMap<String, ServerRequestHandler> = HashMap::new();

    map.insert(
        "workspace/configuration".to_string(),
        Arc::new(move |params: &Value| {
            let items = params.get("items").and_then(Value::as_array);
            items
                .into_iter()
                .flatten()
                .map(|item| configuration_section(&settings, item["section"].as_str()))
                .collect()
        }),
    );

    // Without an answer, only a single file would be open.
    map.insert(
        "workspace/workspaceFolders".to_string(),
        Arc::new(move |_| workspace_folders.clone()),
    );
    // Servers never get to change files or to open anything.
    map.insert(
        "workspace/applyEdit".to_string(),
        Arc::new(|_| json!({ "applied": false, "failureReason": "callwake only reads files" })),
    );
    map.insert(
        "window/showDocument".to_string(),
        Arc::new(|_| json!({ "success": false })),
    );

    map.insert(
        "client/registerCapability".to_string(),
        Arc::new(|_| Value::Null),
    );
    map.insert(
        "client/unregisterCapability".to_string(),
        Arc::new(|_| Value::Null),
    );
    map.insert(
        "window/workDoneProgress/create".to_string(),
        Arc::new(|_| Value::Null),
    );
    map.insert(
        "window/showMessageRequest".to_string(),
        Arc::new(|_| Value::Null),
    );
    // Acknowledged here; `dispatch_incoming_message` invalidates the affected results.
    map.insert(
        DIAGNOSTIC_REFRESH_METHOD.to_string(),
        Arc::new(|_| Value::Null),
    );

    map
}

/// Returns the folders that a server is started for.
fn workspace_folders(workspace_root: &Path) -> Result<Value> {
    let name = workspace_root.file_name().and_then(|name| name.to_str());
    Ok(json!([{
        "uri": crate::lsp::uri::path_to_uri(workspace_root)?,
        "name": name.unwrap_or("workspace")
    }]))
}

/// How a server wants document changes delivered (`TextDocumentSyncKind`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum DocumentChangeSync {
    #[default]
    None,
    Full,
    Incremental,
}

/// Document synchronization features announced by the server.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TextDocumentSync {
    pub open_close: bool,
    pub change: DocumentChangeSync,
    pub save: bool,
    pub save_include_text: bool,
}

/// Subset of the `initialize` response capabilities that drives client behavior.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ServerCapabilities {
    pub diagnostic_provider: bool,
    /// The server passes requests on to `tsserver`, see [`TSSERVER_REQUEST_COMMAND`].
    pub tsserver_requests: bool,
    /// The server knows what has to change when a file gets another path.
    pub will_rename_files: bool,
    pub text_document_sync: TextDocumentSync,
}

impl ServerCapabilities {
    /// Parses the `initialize` result object.
    pub fn from_initialize_result(result: &Value) -> Self {
        let caps = &result["capabilities"];
        Self {
            diagnostic_provider: is_provided(&caps["diagnosticProvider"]),
            tsserver_requests: caps["executeCommandProvider"]["commands"]
                .as_array()
                .is_some_and(|commands| commands.iter().any(|c| c == TSSERVER_REQUEST_COMMAND)),
            will_rename_files: is_provided(&caps["workspace"]["fileOperations"]["willRename"]),
            text_document_sync: parse_text_document_sync(&caps["textDocumentSync"]),
        }
    }
}

/// Returns the path of a document as `tsserver` spells it.
fn tsserver_path(uri: &str) -> Result<String> {
    Ok(uri_to_path(uri)?.to_string_lossy().replace('\\', "/"))
}

fn is_provided(capability: &Value) -> bool {
    !matches!(capability, Value::Null | Value::Bool(false))
}

fn parse_text_document_sync(value: &Value) -> TextDocumentSync {
    let change_kind = |v: &Value| match v.as_u64() {
        Some(1) => DocumentChangeSync::Full,
        Some(2) => DocumentChangeSync::Incremental,
        _ => DocumentChangeSync::None,
    };
    if value.is_number() {
        // The legacy numeric form implies open, close, and save notifications.
        let change = change_kind(value);
        let enabled = change != DocumentChangeSync::None;
        return TextDocumentSync {
            open_close: enabled,
            change,
            save: enabled,
            save_include_text: false,
        };
    }
    TextDocumentSync {
        open_close: value["openClose"].as_bool().unwrap_or(false),
        change: change_kind(&value["change"]),
        save: is_provided(&value["save"]),
        save_include_text: value["save"]["includeText"].as_bool().unwrap_or(false),
    }
}

/// A message on its way to the server.
struct OutgoingFrame {
    payload: Vec<u8>,
    /// Dropped without a signal if the server is gone before it could be written.
    written: Option<oneshot::Sender<()>>,
}

type Reply = oneshot::Receiver<Result<Value>>;

/// Connection state shared between the client handle and its background tasks.
struct Connection {
    /// The last change that `kotlin-lsp` has asked for, which is only ever looked at.
    offered_edit: Mutex<Option<Value>>,
    /// See [`LspClient::told_at`].
    told_at: Mutex<Option<Instant>>,
    /// Number of times that a server with a queue was told about changes, see
    /// [`java::change_mark`].
    marks_sent: AtomicU64,
    /// The latest of them that it has reached.
    mark_reached: watch::Sender<u64>,
    /// Number of messages that told the server about another content of any file.
    edits_sent: AtomicU64,
    /// The revision of the diagnostics before the last of them.
    edited_at: AtomicU64,
    /// How many of these `jdtls` or Metals had got when it was last asked to build the project,
    /// and did it.
    edits_built: AtomicU64,
    /// Held by the one that has `jdtls` build the project.
    build_turn: AsyncMutex<()>,
    /// What Metals knows of the build. Held by the one that has it compiled.
    build: AsyncMutex<Option<Build>>,
    build_check: AsyncMutex<BuildCheck>,
    /// The documents that Metals has open.
    open_documents: Mutex<HashSet<String>>,
    /// Those that it was told about changes of, see [`LspClient::renew_index`].
    changed_documents: Mutex<HashSet<String>>,
    /// Those of them that it may have reported old errors of, see
    /// [`LspClient::repeat_scala_reports`]. Held while a document is changed.
    edited_documents: AsyncMutex<HashMap<String, EditedDocument>>,
    /// The open documents that the server for Dart has analyzed, see [`dart::LABELS_METHOD`].
    analyzed_documents: Mutex<HashSet<String>>,
    /// What the server for Kotlin has said last about the project.
    source_folders: AsyncMutex<Option<SourceFolders>>,
    /// What `clangd` does, for each open file.
    clangd_files: Mutex<HashMap<String, clangd::FileWork>>,
    /// The first lines that the server wrote to its error output.
    complaints: Mutex<Vec<String>>,
    /// The latest error that the server had shown to the user, and `edits_sent` at that time.
    shown_error: Mutex<Option<(u64, String)>>,
    /// Why the server is gone, once it is.
    exit: watch::Sender<Option<ServerExit>>,
    /// Makes [`supervise`] end the processes at once.
    kill: Notify,
    /// Messages in the order in which [`write_frames`] sends them.
    outbox: mpsc::UnboundedSender<OutgoingFrame>,
    pending: Mutex<HashMap<u64, oneshot::Sender<Result<Value>>>>,
    next_id: AtomicU64,
    /// When the latest message of any kind arrived.
    heard_at: Mutex<Instant>,
    /// Silence after which a server that was asked something counts as hung in any case.
    hang_limit: Duration,
    /// Set while [`Self::suspect`] waits for a sign of life.
    is_suspected: AtomicBool,
    /// Set once the server was ended for its silence.
    is_hung: AtomicBool,
    /// The server only counts as hung after `hang_limit`, until it has answered a request.
    has_more_time: AtomicBool,
    /// When each [`ClientUse`] began.
    uses: Mutex<HashMap<u64, Instant>>,
    diagnostics: Arc<Mutex<DiagnosticsStore>>,
    progress: Mutex<ProgressTracker>,
    /// Number of `workspace/diagnostic/refresh` requests received.
    diagnostic_refreshes: AtomicU64,
    /// Bumped on every diagnostics push or refresh, progress change, and on process death.
    activity: watch::Sender<u64>,
    logger: FileLogger,
}

impl Connection {
    /// Marks the server as gone and fails every in-flight request immediately. Only the first
    /// reason counts. Returns false if it had been given before.
    fn mark_dead(&self, exit: impl Into<ServerExit>) -> bool {
        let mut exit = exit.into();
        // Set the state before draining: `register` checks it under the same lock, so
        // no request can slip in after the drain and wait for its full timeout.
        let is_first = self.exit.send_if_modified(|current| {
            if let Some(first) = current {
                exit = first.clone();
                return false;
            }
            self.logger
                .info("lsp:client", &format!("connection closed: {exit}"));
            *current = Some(exit.clone());
            true
        });
        if let Ok(mut pending) = self.pending.lock() {
            for (_, tx) in pending.drain() {
                let _ = tx.send(Err(CallwakeError::ServerExited(exit.clone())));
            }
        }
        self.signal_activity();
        is_first
    }

    /// Asks the server to shut down, unless it is gone already.
    ///
    /// Requests in progress fail first, and can then be repeated elsewhere. The server would
    /// otherwise reject them, which looks like an answer, and an empty one to many callers.
    fn request_shutdown(&self) -> Option<Reply> {
        if !self.mark_dead("it was told to stop") {
            return None;
        }
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, reply) = oneshot::channel();
        self.pending.lock().ok()?.insert(id, tx);
        self.send(&request_message(id, "shutdown", Value::Null), None)
            .ok()?;
        Some(reply)
    }

    /// Ends the server without giving it a chance to do so itself.
    fn abort(&self, exit: ServerExit) {
        self.logger
            .warn("lsp:client", &format!("ending the language server: {exit}"));
        self.mark_dead(exit);
        self.kill.notify_one();
    }

    fn ensure_alive(&self) -> Result<()> {
        match &*self.exit.borrow() {
            Some(exit) => Err(CallwakeError::ServerExited(exit.clone())),
            None => Ok(()),
        }
    }

    fn register(&self, id: u64) -> Result<Reply> {
        let (tx, rx) = oneshot::channel();
        let mut pending = self
            .pending
            .lock()
            .map_err(|_| CallwakeError::Protocol("pending request map poisoned".to_string()))?;
        self.ensure_alive()?;
        pending.insert(id, tx);
        Ok(rx)
    }

    fn unregister(&self, id: u64) -> Option<oneshot::Sender<Result<Value>>> {
        self.pending.lock().ok()?.remove(&id)
    }

    /// Queues one message for a server in use.
    fn enqueue(&self, message: &Value, written: Option<oneshot::Sender<()>>) -> Result<()> {
        self.ensure_alive()?;
        self.send(message, written)
    }

    /// Queues one message, even for a server that was told to stop. It is sent as a whole, whatever
    /// happens to the caller, or else the rest of the connection would be unusable.
    fn send(&self, message: &Value, written: Option<oneshot::Sender<()>>) -> Result<()> {
        let payload = serde_json::to_vec(message)?;
        if payload.len() > MAX_LSP_FRAME_BYTES {
            return Err(CallwakeError::FrameTooLarge {
                size: payload.len(),
                limit: MAX_LSP_FRAME_BYTES,
            });
        }
        // Fails if the server is gone, which the caller finds out from `written`.
        let _ = self.outbox.send(OutgoingFrame { payload, written });
        Ok(())
    }

    /// Writes one message and waits until the server has taken it.
    async fn write(&self, message: &Value) -> Result<()> {
        let (written, receipt) = oneshot::channel();
        let mut exit = self.exit.subscribe();
        self.enqueue(message, Some(written))?;
        tokio::select! {
            Ok(()) = receipt => return Ok(()),
            _ = exit.wait_for(Option::is_some) => {}
        }
        self.ensure_alive()?;
        Err(CallwakeError::ServerExited(
            "connection already closed".into(),
        ))
    }

    /// Remembers a line that the server wrote to its error output, if it is one of the first.
    fn note_complaint(&self, line: &str) {
        if let Ok(mut complaints) = self.complaints.lock() {
            // Every `jdtls` begins with such lines.
            if complaints.len() < MAX_COMPLAINTS && !line.starts_with("WARNING:") {
                complaints.push(line.to_string());
            }
        }
    }

    /// Returns what the server had to complain about when it started.
    fn complaints(&self) -> String {
        let lines = self.complaints.lock().map(|lines| lines.join(" "));
        shorten(&lines.unwrap_or_default(), MAX_COMPLAINT_CHARS).into_owned()
    }

    fn signal_activity(&self) {
        self.activity.send_modify(|n| *n = n.wrapping_add(1));
    }

    fn heard_at(&self) -> Instant {
        *self.heard_at.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn note_heard(&self) {
        *self.heard_at.lock().unwrap_or_else(PoisonError::into_inner) = Instant::now();
    }

    /// Returns the silence after which the server counts as hung for those who gave up on something
    /// they asked at `asked_at`.
    fn patience(&self, asked_at: Instant) -> Duration {
        let uses = self.uses.lock().unwrap_or_else(PoisonError::into_inner);
        // It may be busy with what somebody else asked before and still waits for.
        let is_awaited = uses.values().any(|since| *since < asked_at);
        if is_awaited || self.has_more_time.load(Ordering::SeqCst) {
            self.hang_limit
        } else {
            HANG_PATIENCE.min(self.hang_limit)
        }
    }

    /// Finds out whether a server that did not finish what it was asked at `asked_at` is only busy.
    /// If it goes on to say nothing at all, it is ended, so that the next request gets a new one.
    fn suspect(self: &Arc<Self>, asked_at: Instant) {
        // Requests may be dropped together with the runtime, which ends the server anyway.
        let Ok(runtime) = Handle::try_current() else {
            return;
        };
        if self.is_dead() || self.is_suspected.swap(true, Ordering::SeqCst) {
            return;
        }
        let connection = Arc::clone(self);
        runtime.spawn(async move {
            let last_heard = connection.heard_at();
            let silent_since = last_heard.max(asked_at);
            // It may have nothing to say about what it was asked, but it has to reject this.
            let id = connection.next_id.fetch_add(1, Ordering::Relaxed);
            let _ = connection.enqueue(&request_message(id, BARRIER_REQUEST, Value::Null), None);
            let probed_at = Instant::now();
            let mut exit = connection.exit.subscribe();
            while connection.heard_at() == last_heard && !connection.is_dead() {
                // Others may give up as well in the meantime.
                let limit = connection.patience(asked_at);
                let deadline = (silent_since + limit).max(probed_at + limit / 4);
                let left = deadline.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    let secs = silent_since.elapsed().as_secs();
                    connection.is_hung.store(true, Ordering::SeqCst);
                    connection.abort(format!("it has not responded for {secs}s").into());
                    break;
                }
                let step = left.min(SILENCE_CHECK_INTERVAL);
                let _ = timeout(step, exit.wait_for(Option::is_some)).await;
            }
            connection.is_suspected.store(false, Ordering::SeqCst);
        });
    }

    fn is_dead(&self) -> bool {
        self.exit.borrow().is_some()
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn request_message(id: u64, method: &str, params: Value) -> Value {
    let mut message = json!({ "jsonrpc": "2.0", "id": id, "method": method });
    // JSON-RPC has no null here, and some servers reject it.
    if !params.is_null() {
        message["params"] = params;
    }
    message
}

/// A request without a response so far. Dropping it tells the server not to go on with it.
struct PendingRequest<'a> {
    connection: &'a Arc<Connection>,
    id: u64,
    sent_at: Instant,
}

impl Drop for PendingRequest<'_> {
    fn drop(&mut self) {
        if self.connection.unregister(self.id).is_none() {
            return;
        }
        let cancel = json!({
            "jsonrpc": "2.0",
            "method": "$/cancelRequest",
            "params": { "id": self.id }
        });
        let _ = self.connection.enqueue(&cancel, None);
        self.connection.suspect(self.sent_at);
    }
}

/// Use of a server by one request, which may consist of many to the server.
pub struct ClientUse {
    connection: Arc<Connection>,
    id: u64,
    since: Instant,
}

impl ClientUse {
    pub fn since(&self) -> Instant {
        self.since
    }
}

impl Drop for ClientUse {
    fn drop(&mut self) {
        let mut uses = self
            .connection
            .uses
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        uses.remove(&self.id);
    }
}

/// Sends queued messages until the server has `ended`.
async fn write_frames(
    mut stdin: ChildStdin,
    mut queue: mpsc::UnboundedReceiver<OutgoingFrame>,
    connection: Arc<Connection>,
    mut ended: watch::Receiver<bool>,
) {
    let write_all = async {
        while let Some(frame) = queue.recv().await {
            let write = write_lsp_frame(&mut stdin, &frame.payload);
            match timeout(connection.hang_limit, write).await {
                Ok(Ok(())) => {
                    if let Some(written) = frame.written {
                        let _ = written.send(());
                    }
                }
                Ok(Err(err)) => {
                    connection.mark_dead(format!("write failed: {err}"));
                    return;
                }
                Err(_) => {
                    let secs = connection.hang_limit.as_secs();
                    let reason = format!("it has not read its input for {secs}s");
                    return connection.abort(reason.into());
                }
            }
        }
    };
    tokio::select! {
        () = write_all => {}
        _ = ended.wait_for(|ended| *ended) => {}
    }
}

/// Waits for the end of a server process and then cleans up behind it.
///
/// The process may be a launcher that dies without its children, which would go on using memory
/// and keep the output stream open. Ending the whole tree as soon as its root is gone also
/// fails pending requests right away.
async fn supervise(
    mut child: Child,
    processes: Arc<ProcessTree>,
    mut stop: watch::Receiver<bool>,
    ended: watch::Sender<bool>,
    connection: Arc<Connection>,
) {
    let stop_requested = tokio::select! {
        _ = child.wait() => None,
        changed = stop.changed() => Some(changed.is_ok()),
        () = connection.kill.notified() => Some(false),
    };
    match stop_requested {
        None => {
            // Pending requests need not wait until the rest of the tree is gone as well.
            connection.mark_dead("process exited");
            processes.end().await;
        }
        Some(true) => terminate_child_with_bounds(&mut child, &processes).await,
        // The server is hung, or the client was dropped without a shutdown.
        Some(false) => {
            processes.kill();
            let _ = child.kill().await;
        }
    }
    connection.mark_dead("process exited");
    ended.send_replace(true);
}

/// Asynchronous LSP 3.17 JSON-RPC 2.0 client managing a child language server process.
pub struct LspClient {
    processes: Arc<ProcessTree>,
    /// Tells the task owning the process to end it. Dropping this does the same, but at once.
    stop: watch::Sender<bool>,
    /// Becomes true once the process has ended.
    ended: watch::Receiver<bool>,
    connection: Arc<Connection>,
    capabilities: ServerCapabilities,
    /// Set when the server rejects requests for diagnostics despite announcing them.
    pull_diagnostics_unsupported: AtomicBool,
    initialized_at: Instant,
    retry_policy: RetryPolicy,
    logger: FileLogger,
    language: Language,
    profile: Profile,
    /// Directory that the server was started for.
    root: PathBuf,
    /// Directory whose files are part of the workspace.
    diagnostics_root: PathBuf,
    /// What the results leave out, see [`launch::Launch::gap`].
    gap: Option<String>,
    /// See [`launch::Launch::index_problem`].
    index_problem: Option<String>,
    /// See [`swift::PackageCheck`].
    swift_package: Option<swift::PackageCheck>,
    components: Components,
    /// Number of the last change of the document that tells how far the server got, see
    /// [`crate::lsp::elixir`].
    fence: AsyncMutex<u64>,
    /// See [`elixir::CompiledDocuments`].
    compiled_documents: elixir::CompiledDocuments,
    /// See [`go::Packages`].
    go_packages: go::Packages,
    /// See [`LspClient::build_java`].
    has_asked_for_build: AtomicBool,
    /// See [`lua::Modules`].
    lua_modules: lua::Modules,
    /// Requests for the diagnostics of a document that are in progress. A second one would end the
    /// first with what there is so far.
    pulls: Mutex<HashMap<String, Arc<AsyncMutex<()>>>>,
    trust: Option<WorkspaceTrust>,
    withheld: Option<WithheldTools>,
    /// Version of TypeScript that the server uses, or `None` if it does not tell.
    typescript_version: OnceLock<Option<String>>,
    /// Until when to wait for reports on the project configurations in these directories.
    config_reports: Mutex<HashMap<PathBuf, Instant>>,
    /// Compiler options for C and C++ files that nothing is known about.
    pub(super) fallback_flags: Vec<String>,
    /// Whether the project contains C, but no C++, once that is known.
    pub(super) is_c_project: OnceLock<bool>,
}

impl LspClient {
    /// Spawns a language server binary directly (never via a shell), pre-registers
    /// all server-to-client handlers, starts dedicated stdout/stderr background tasks,
    /// and executes the LSP `initialize` + `initialized` handshake.
    ///
    /// Workspace-wide diagnostics are limited to files inside `diagnostics_root`, which
    /// may enclose `workspace_root` (e.g. the repository containing a package).
    ///
    /// A server that says nothing for `hang_limit` after it was asked something is ended, and if
    /// nobody waits for it anymore, sooner.
    pub async fn spawn_and_initialize(
        server: &ResolvedServer,
        workspace_root: &Path,
        diagnostics_root: &Path,
        language: Language,
        hang_limit: Duration,
        logger: FileLogger,
    ) -> Result<Self> {
        let (launch, withheld) = {
            let server = server.clone();
            let root = workspace_root.to_path_buf();
            tokio::task::spawn_blocking(move || {
                let launch = launch::prepare(&server, language, &root)?;
                Ok::<_, CallwakeError>((launch, server.withheld()))
            })
            .await
            .map_err(DaemonError::BackgroundTask)??
        };
        let options = launch.options;
        let profile = Profile::of(server);
        let mut cmd = Command::new(&launch.program);
        // The daemon may have been started by hand, with all variables of the user.
        cmd.env_clear().envs(server.environment.iter().cloned());
        if let Some(path) = &server.path_env {
            cmd.env("PATH", path);
        }
        cmd.envs(launch.environment);
        cmd.args(&launch.args)
            .current_dir(workspace_root)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);

        let (mut child, processes) = ProcessTree::spawn(&mut cmd, &logger).map_err(|e| {
            CallwakeError::Protocol(format!(
                "failed to spawn language server '{}': {e}",
                server.executable.display()
            ))
        })?;

        let stdin = child.stdin.take().ok_or_else(|| {
            CallwakeError::Protocol("failed to capture language server stdin".to_string())
        })?;
        let stdout = child.stdout.take().ok_or_else(|| {
            CallwakeError::Protocol("failed to capture language server stdout".to_string())
        })?;
        let stderr = child.stderr.take().ok_or_else(|| {
            CallwakeError::Protocol("failed to capture language server stderr".to_string())
        })?;

        let (outbox, queue) = mpsc::unbounded_channel();
        let connection = Arc::new(Connection {
            offered_edit: Mutex::default(),
            told_at: Mutex::default(),
            marks_sent: AtomicU64::new(0),
            edits_sent: AtomicU64::new(FIRST_EDIT),
            shown_error: Mutex::default(),
            edited_at: AtomicU64::new(0),
            edits_built: AtomicU64::new(0),
            build_turn: AsyncMutex::default(),
            build: AsyncMutex::default(),
            build_check: AsyncMutex::default(),
            open_documents: Mutex::default(),
            changed_documents: Mutex::default(),
            edited_documents: AsyncMutex::default(),
            analyzed_documents: Mutex::default(),
            source_folders: AsyncMutex::default(),
            mark_reached: watch::Sender::new(0),
            clangd_files: Mutex::default(),
            complaints: Mutex::default(),
            exit: watch::Sender::new(None),
            kill: Notify::new(),
            outbox,
            pending: Mutex::new(HashMap::new()),
            next_id: AtomicU64::new(1),
            heard_at: Mutex::new(Instant::now()),
            hang_limit,
            is_suspected: AtomicBool::new(false),
            is_hung: AtomicBool::new(false),
            has_more_time: AtomicBool::new(false),
            uses: Mutex::default(),
            diagnostics: Arc::new(Mutex::new(DiagnosticsStore::with_workspace_root(
                diagnostics_root.to_path_buf(),
            ))),
            progress: Mutex::new(ProgressTracker::new(&profile)),
            diagnostic_refreshes: AtomicU64::new(0),
            activity: watch::Sender::new(0),
            logger: logger.clone(),
        });
        let (ended_tx, ended) = watch::channel(false);
        tokio::spawn(write_frames(
            stdin,
            queue,
            Arc::clone(&connection),
            ended.clone(),
        ));

        // Pre-register server-to-client request handlers BEFORE sending `initialize`.
        let mut folders = workspace_folders(workspace_root)?;
        profile.addresses.respell(&mut folders);
        let mut server_handlers = build_server_handlers(launch.settings.clone(), folders);
        if server.known_preset_id() == Some("kotlin-lsp") {
            let offers = Arc::clone(&connection);
            let refuse = Arc::clone(&server_handlers["workspace/applyEdit"]);
            let keep: ServerRequestHandler = Arc::new(move |params| {
                if let Some(slot) = offers.offered_edit.lock().ok().as_deref_mut() {
                    *slot = Some(params["edit"].clone());
                }
                refuse(params)
            });
            server_handlers.insert("workspace/applyEdit".to_string(), keep);
        }

        // Dedicated async stderr drain task -> writes exclusively to FileLogger (never stdout).
        let stderr_logger = logger.clone();
        let preset_tag = server.preset_id.clone();
        let complaints = Arc::clone(&connection);
        let errors_read = tokio::spawn(async move {
            let mut reader = BufReader::new(stderr);
            let mut line = String::new();
            loop {
                line.clear();
                match reader.read_line(&mut line).await {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {
                        let msg = line.trim();
                        if !msg.is_empty() {
                            stderr_logger.info(&format!("lsp:{preset_tag}:stderr"), msg);
                            complaints.note_complaint(msg);
                        }
                    }
                }
            }
        });

        // Dedicated async stdout reader task dispatching responses, server requests, and notifications.
        let reader = Arc::clone(&connection);
        tokio::spawn(async move {
            let mut stdout = BufReader::new(stdout);
            let reason = loop {
                match read_lsp_frame(&mut stdout).await {
                    Ok(Some(bytes)) => {
                        reader.note_heard();
                        let Ok(msg) = serde_json::from_slice::<Value>(&bytes) else {
                            reader
                                .logger
                                .warn("lsp:reader", "failed to decode JSON-RPC frame");
                            continue;
                        };
                        dispatch_incoming_message(msg, &reader, &server_handlers);
                    }
                    Ok(None) => break "server closed its output stream".to_string(),
                    Err(err) => break format!("read failed: {err}"),
                }
            };
            reader.mark_dead(reason);
        });

        let processes = Arc::new(processes);
        let (stop, stop_requested) = watch::channel(false);
        tokio::spawn(supervise(
            child,
            Arc::clone(&processes),
            stop_requested,
            ended_tx,
            Arc::clone(&connection),
        ));

        let mut client = Self {
            processes,
            stop,
            ended,
            connection,
            capabilities: ServerCapabilities::default(),
            pull_diagnostics_unsupported: AtomicBool::new(false),
            initialized_at: Instant::now(),
            retry_policy: RetryPolicy::default(),
            logger,
            language,
            profile,
            root: workspace_root.to_path_buf(),
            diagnostics_root: diagnostics_root.to_path_buf(),
            gap: launch.gap,
            index_problem: launch.index_problem,
            swift_package: launch.swift_package,
            components: launch.components,
            fence: AsyncMutex::new(0),
            compiled_documents: elixir::CompiledDocuments::default(),
            go_packages: go::Packages::default(),
            has_asked_for_build: AtomicBool::new(false),
            lua_modules: lua::Modules::default(),
            pulls: Mutex::default(),
            trust: server.trust.clone(),
            withheld,
            typescript_version: OnceLock::new(),
            config_reports: Mutex::default(),
            fallback_flags: serde_json::from_value(options["fallbackFlags"].clone())
                .unwrap_or_default(),
            is_c_project: OnceLock::new(),
        };

        let init_result = match client.initialize(workspace_root, options).await {
            // A server that cannot even start is a hard failure, not a session to retry.
            Err(CallwakeError::ServerExited(reason)) => {
                // Usually, it has said why.
                let _ = timeout(COMPLAINT_DELAY, errors_read).await;
                let complaints = client.connection.complaints();
                let reason = if complaints.is_empty() {
                    reason.to_string()
                } else {
                    complaints
                };
                return Err(CallwakeError::Protocol(format!(
                    "language server '{}' exited during initialization: {reason}",
                    server.executable.display()
                )));
            }
            result => result?,
        };
        client.capabilities = ServerCapabilities::from_initialize_result(&init_result);
        if client.progress().signal() == ReadinessSignal::OnDemand {
            let version = init_result["serverInfo"]["version"].as_str();
            client.typescript_version = OnceLock::from(version.map(str::to_string));
        }
        if matches!(
            client.progress().signal(),
            ReadinessSignal::ProjectsLoaded | ReadinessSignal::IndexRequest
        ) {
            // They only announce this to clients that take registrations for it later.
            client.capabilities.diagnostic_provider = true;
        }
        if launch.announces_settings {
            let params = json!({ "settings": launch.settings });
            client
                .notify("workspace/didChangeConfiguration", params)
                .await?;
        }
        if client.capabilities.tsserver_requests {
            client.hasten_tsserver_watchers().await;
        }
        client.initialized_at = Instant::now();
        Ok(client)
    }

    /// The directory that the server was started for.
    pub(crate) fn root(&self) -> &Path {
        &self.root
    }

    pub(crate) fn profile(&self) -> &Profile {
        &self.profile
    }

    pub(crate) fn fence(&self) -> &AsyncMutex<u64> {
        &self.fence
    }

    pub(super) fn lua_modules(&self) -> &lua::Modules {
        &self.lua_modules
    }

    pub(super) fn has_asked_for_build(&self) -> &AtomicBool {
        &self.has_asked_for_build
    }

    pub(super) fn go_packages(&self) -> &go::Packages {
        &self.go_packages
    }

    pub(crate) fn compiled_documents(&self) -> &elixir::CompiledDocuments {
        &self.compiled_documents
    }

    /// Returns what the results leave out because the server has to do without something.
    pub(crate) fn gap(&self) -> Option<&str> {
        self.gap.as_deref()
    }

    /// Returns why the server does not know where names are used in files that are not open.
    pub(crate) fn index_problem(&self) -> Option<&str> {
        self.index_problem.as_deref()
    }

    pub(super) fn swift_package(&self) -> Option<&swift::PackageCheck> {
        self.swift_package.as_ref()
    }

    /// Returns why the server cannot check files of `language`, if it knows only a part of those
    /// that it is responsible for.
    pub(crate) fn missing_support(&self, language: Language) -> Option<&str> {
        self.components.obstacle(language)
    }

    /// What a server for TypeScript can do with components.
    pub(crate) fn components(&self) -> &Components {
        &self.components
    }

    pub(crate) fn diagnostics_root(&self) -> &Path {
        &self.diagnostics_root
    }

    /// All processes of the server.
    pub fn processes(&self) -> &Arc<ProcessTree> {
        &self.processes
    }

    pub(crate) fn lock_diagnostics(&self) -> Result<MutexGuard<'_, DiagnosticsStore>> {
        self.connection
            .diagnostics
            .lock()
            .map_err(|_| CallwakeError::Protocol("diagnostics store lock poisoned".to_string()))
    }

    pub fn readiness(&self) -> ServerReadiness {
        self.progress().state()
    }

    pub fn language(&self) -> Language {
        self.language
    }

    /// Returns what `clangd` does, for each open file.
    pub(crate) fn clangd_files(&self) -> MutexGuard<'_, HashMap<String, clangd::FileWork>> {
        lock(&self.connection.clangd_files)
    }

    /// Returns when the server was last told about changed files.
    pub(crate) fn told_at(&self) -> Option<Instant> {
        self.connection.told_at.lock().ok().and_then(|at| *at)
    }

    /// Counts the project as loading until the server says that it was loaded again after now.
    pub fn expect_project_reload(&self) {
        if let Ok(mut tracker) = self.connection.progress.lock() {
            tracker.expect_reload();
        }
    }

    /// Returns a snapshot of what the server reported about its background work.
    pub fn progress(&self) -> ProgressTracker {
        self.connection
            .progress
            .lock()
            .map(|p| p.clone())
            .unwrap_or_default()
    }

    /// Capabilities announced in the `initialize` response.
    pub fn capabilities(&self) -> &ServerCapabilities {
        &self.capabilities
    }

    /// When the `initialize` handshake completed.
    pub fn initialized_at(&self) -> Instant {
        self.initialized_at
    }

    /// Number of times the server declared all pulled diagnostics outdated.
    pub fn diagnostic_refreshes(&self) -> u64 {
        self.connection.diagnostic_refreshes.load(Ordering::SeqCst)
    }

    /// Subscribes to a signal raised on every diagnostics push or refresh, progress change,
    /// and on process death.
    pub fn subscribe_activity(&self) -> watch::Receiver<u64> {
        self.connection.activity.subscribe()
    }

    /// Returns false once the server process exited or its connection broke.
    pub fn is_alive(&self) -> bool {
        !self.connection.is_dead()
    }

    /// Ends the server at once. Its requests fail with `exit`.
    pub fn abort(&self, exit: ServerExit) {
        self.connection.abort(exit);
    }

    /// Registers a request that will need the server until the returned value is dropped.
    pub fn begin_use(&self) -> ClientUse {
        let connection = Arc::clone(&self.connection);
        let id = self.next_request_id();
        let since = Instant::now();
        connection
            .uses
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(id, since);
        ClientUse {
            connection,
            id,
            since,
        }
    }

    pub fn is_in_use(&self) -> bool {
        let uses = self.connection.uses.lock();
        !uses.unwrap_or_else(PoisonError::into_inner).is_empty()
    }

    /// Returns true if the server was ended because it was hung.
    pub fn is_hung(&self) -> bool {
        self.connection.is_hung.load(Ordering::SeqCst)
    }

    /// Gives the server as much time for its first answer as there is, because another one took too
    /// long for the same project. It might otherwise be replaced over and over, however close it is.
    pub fn allow_more_time(&self) {
        self.connection.has_more_time.store(true, Ordering::SeqCst);
    }

    /// Checks that the server is not hung after it did not finish what it was asked at `asked_at`.
    /// Returns at once and ends a hung server later.
    pub fn suspect(&self, asked_at: Instant) {
        self.connection.suspect(asked_at);
    }

    /// Returns true when the server announced a way to request diagnostics and has not
    /// rejected such a request.
    pub fn supports_pull_diagnostics(&self) -> bool {
        (self.capabilities.diagnostic_provider || self.capabilities.tsserver_requests)
            && !self.pull_diagnostics_unsupported.load(Ordering::Relaxed)
    }

    /// Waits until the server has handled everything it did before now, so that all of its
    /// messages about that have arrived. Returns false if it takes longer than `limit`.
    pub async fn wait_for_barrier(&self, limit: Duration) -> Result<bool> {
        let id = self.next_request_id();
        let reply = self.send_request_as(id, BARRIER_REQUEST, Value::Null, limit);
        match reply.await {
            Ok(_) | Err(CallwakeError::LspRpc { .. }) => Ok(true),
            Err(CallwakeError::Timeout(_)) => Ok(false),
            Err(err) => Err(err),
        }
    }

    async fn initialize(&self, workspace_root: &Path, options: Value) -> Result<Value> {
        let root_uri = crate::lsp::uri::path_to_uri(workspace_root)?;
        let params = json!({
            "processId": std::process::id(),
            "clientInfo": {
                "name": "callwake",
                "version": crate::BINARY_VERSION
            },
            "rootUri": root_uri,
            "workspaceFolders": workspace_folders(workspace_root)?,
            "initializationOptions": options,
            "capabilities": {
                "window": {
                    "workDoneProgress": true
                },
                "workspace": {
                    "configuration": true,
                    "workspaceFolders": true,
                    "didChangeWatchedFiles": {
                        "dynamicRegistration": true
                    },
                    "diagnostics": {
                        "refreshSupport": true
                    },
                    // The answers to a request for a new name. See `tools::rename`, which only
                    // accepts the second operation. The server for Java wants all or none.
                    "workspaceEdit": {
                        "documentChanges": true,
                        "resourceOperations": ["create", "rename", "delete"]
                    },
                    "fileOperations": {
                        "willRename": true
                    }
                },
                "textDocument": {
                    "synchronization": {
                        "didSave": true,
                        "dynamicRegistration": false
                    },
                    "publishDiagnostics": {
                        "relatedInformation": true,
                        "versionSupport": true
                    },
                    "diagnostic": {
                        // Without it, the Swift server sends reports that do not tell which version
                        // of a file they are about.
                        "dynamicRegistration":
                            self.progress().signal() == ReadinessSignal::IndexRequest
                    },
                    "hover": {
                        "contentFormat": ["markdown", "plaintext"]
                    },
                    "definition": {
                        "linkSupport": true
                    },
                    "references": {},
                    "rename": {},
                    // Without it, some servers only answer with commands.
                    "codeAction": {
                        "codeActionLiteralSupport": {
                            "codeActionKind": {
                                "valueSet": ["quickfix", "source", "source.organizeImports"]
                            }
                        }
                    },
                    "documentSymbol": {
                        "hierarchicalDocumentSymbolSupport": true
                    }
                },
                "experimental": {
                    SERVER_STATUS_CAPABILITY: true
                }
            }
        });

        // These read what they have stored about the project first, or start other programs.
        let limit = match self.language {
            Language::Java
            | Language::Kotlin
            | Language::Scala
            | Language::CSharp
            | Language::Elixir
            | Language::PowerShell => 3 * DEFAULT_REQUEST_TIMEOUT,
            _ => DEFAULT_REQUEST_TIMEOUT,
        };
        let init_result = self.send_request_once("initialize", params, limit).await?;
        self.notify("initialized", json!({})).await?;

        let capabilities = ServerCapabilities::from_initialize_result(&init_result);
        if let Ok(mut tracker) = self.connection.progress.lock() {
            tracker.on_initialized(capabilities.diagnostic_provider);
        }
        self.logger
            .info("lsp:client", "initialized language server");
        Ok(init_result)
    }

    /// Sends a JSON-RPC request with bounded exponential backoff retry on
    /// `-32801` (`ContentModified`) and `-32802` (`ServerCancelled`).
    pub async fn request(&self, method: &str, params: Value) -> Result<Value> {
        self.request_within(method, params, DEFAULT_REQUEST_TIMEOUT)
            .await
    }

    /// Like [`Self::request`] with another limit for each attempt.
    pub(crate) async fn request_within(
        &self,
        method: &str,
        params: Value,
        limit: Duration,
    ) -> Result<Value> {
        let mut attempt = 0usize;
        loop {
            attempt += 1;
            match self.send_request_once(method, params.clone(), limit).await {
                Ok(val) => {
                    self.connection.has_more_time.store(false, Ordering::SeqCst);
                    return Ok(val);
                }
                Err(CallwakeError::LspRpc { code, message })
                    if is_retryable_lsp_error(code) && attempt < self.retry_policy.max_attempts =>
                {
                    let delay = self.retry_policy.delay_for_attempt(attempt);
                    self.logger.warn(
                        "lsp:retry",
                        &format!(
                            "retrying {method} after code {code} ({message}); attempt {attempt} in {}ms",
                            delay.as_millis()
                        ),
                    );
                    sleep(delay).await;
                }
                Err(err) => return Err(err),
            }
        }
    }

    fn next_request_id(&self) -> u64 {
        self.connection.next_id.fetch_add(1, Ordering::Relaxed)
    }

    async fn send_request_once(
        &self,
        method: &str,
        params: Value,
        limit: Duration,
    ) -> Result<Value> {
        self.send_request_as(self.next_request_id(), method, params, limit)
            .await
    }

    async fn send_request_as(
        &self,
        id: u64,
        method: &str,
        params: Value,
        limit: Duration,
    ) -> Result<Value> {
        let reply = self.connection.register(id)?;
        let _pending = PendingRequest {
            connection: &self.connection,
            id,
            sent_at: Instant::now(),
        };
        let mut message = request_message(id, method, params);
        self.profile.addresses.respell(&mut message);
        let exchange = async {
            self.connection.write(&message).await?;
            reply.await.unwrap_or_else(|_| {
                Err(CallwakeError::Protocol(format!(
                    "response channel dropped for '{method}'"
                )))
            })
        };
        timeout(limit, exchange).await.unwrap_or_else(|_| {
            Err(CallwakeError::Timeout(format!(
                "LSP request '{method}' timed out after {}s",
                limit.as_secs()
            )))
        })
    }

    /// Sends a JSON-RPC notification (no response expected).
    pub async fn notify(&self, method: &str, params: Value) -> Result<()> {
        let mut message = json!({ "jsonrpc": "2.0", "method": method, "params": params });
        self.profile.addresses.respell(&mut message);
        self.connection.write(&message).await
    }

    /// Waits until the server has read what it was told, if it does not do so on its own.
    async fn await_reading(&self) -> Result<()> {
        if self.profile.answers_early {
            self.wait_for_barrier(DEFAULT_REQUEST_TIMEOUT).await?;
        }
        Ok(())
    }

    pub async fn did_open(
        &self,
        uri: &str,
        language_id: &str,
        version: i32,
        text: &str,
    ) -> Result<()> {
        let is_looked_at_later =
            self.progress().signal() == ReadinessSignal::BuildOnSave && elixir::is_script(uri);
        self.note_clangd_version(uri, true);
        self.compiled_documents.sent.fetch_add(1, Ordering::SeqCst);
        self.note_mix_source(uri, false);
        let mut edited = self.edited_documents().lock().await;
        if let Some(edited) = edited.get_mut(uri) {
            edited.version = version;
            edited.text = text.to_string();
            edited.is_open = true;
        }
        self.notify(
            "textDocument/didOpen",
            json!({
                "textDocument": {
                    "uri": uri,
                    "languageId": language_id,
                    "version": version - i32::from(is_looked_at_later),
                    "text": text
                }
            }),
        )
        .await?;
        drop(edited);
        if self.progress().signal() == ReadinessSignal::CompileRequest {
            lock(&self.connection.open_documents).insert(uri.to_string());
        }
        if is_looked_at_later {
            let end = Position::end_of(text);
            let cause = Cause::OtherFiles;
            return self.did_change(uri, version, end, text, cause).await;
        }
        self.await_reading().await
    }

    /// Replaces the content of a document, which so far ends at `replaced_end`, by `text`.
    pub async fn did_change(
        &self,
        uri: &str,
        version: i32,
        replaced_end: Position,
        text: &str,
        cause: Cause,
    ) -> Result<()> {
        self.compiled_documents.sent.fetch_add(1, Ordering::SeqCst);
        let mut change = json!({ "text": text });
        // Without a range, `vtsls` 0.3.0 only replaces as many lines as the new text has. The rest
        // of a longer old text stays, and may define what the new one is missing.
        if (self.capabilities.tsserver_requests || self.profile.needs_range)
            && self.capabilities.text_document_sync.change == DocumentChangeSync::Incremental
        {
            change["range"] = json!({
                "start": { "line": 0, "character": 0 },
                "end": replaced_end
            });
        }
        let mut params = json!({
            "textDocument": {
                "uri": uri,
                "version": version
            },
            "contentChanges": [change]
        });
        if cause != Cause::Edit && self.progress().signal() == ReadinessSignal::EveryVersion {
            // Without it, `clangd` stays silent if no header has changed. And it goes by their size
            // and the second in which they were changed.
            params["forceRebuild"] = json!(true);
        }
        self.note_clangd_version(uri, false);
        let revision = self.lock_diagnostics()?.revision();
        let is_compiled_later = self.progress().signal() == ReadinessSignal::CompileRequest;
        let mut edited = match is_compiled_later {
            true => Some(self.edited_documents().lock().await),
            false => None,
        };
        self.notify("textDocument/didChange", params).await?;
        self.note_edit_sent(if cause == Cause::OtherFiles {
            0
        } else {
            revision
        });
        if let Some(edited) = &mut edited {
            lock(&self.connection.changed_documents).insert(uri.to_string());
            let document = EditedDocument {
                version,
                text: text.to_string(),
                is_open: true,
                edit: self.edits_sent_and_built().0,
            };
            edited.insert(uri.to_string(), document);
        }
        drop(edited);
        self.await_reading().await
    }

    /// Reports that the document on disk matches its synced content, for servers that ask
    /// for save notifications. Some only run their full analysis at this point.
    pub async fn did_save(&self, uri: &str, text: &str) -> Result<()> {
        let sync = self.capabilities.text_document_sync;
        // `clangd` would look at all other open files, and drop what it was asked to do for them.
        if !sync.save || self.progress().signal() == ReadinessSignal::EveryVersion {
            return Ok(());
        }
        self.note_mix_source(uri, false);
        let mut params = json!({ "textDocument": { "uri": uri } });
        if sync.save_include_text {
            params["text"] = Value::from(text);
        }
        self.notify("textDocument/didSave", params).await?;
        // The edit itself was noted when it was sent.
        self.note_edit_sent(0);
        Ok(())
    }

    /// Returns false if the server says nothing about a file that is opened again, because nothing
    /// has changed since its last report. Silence means that there are no errors with these servers.
    pub(crate) fn repeats_reports(&self) -> bool {
        if let Language::Custom(custom) = self.language {
            return !custom.reports_before_answers;
        }
        // Metals tells what the compiler has said about all files, open or not. Sorbet ignores it if
        // a document is closed and opened again before it has looked at either.
        !matches!(
            self.progress().signal(),
            ReadinessSignal::CompileRequest | ReadinessSignal::Fence
        )
    }

    pub async fn did_close(&self, uri: &str) -> Result<()> {
        self.clangd_files().remove(uri);
        lock(&self.connection.open_documents).remove(uri);
        lock(&self.connection.analyzed_documents).remove(uri);
        let revision = self.lock_diagnostics()?.revision();
        let is_deleted = !uri_to_path(uri).is_ok_and(|path| path.is_file());
        let mut edited = self.edited_documents().lock().await;
        if is_deleted {
            edited.remove(uri);
        } else if let Some(edited) = edited.get_mut(uri) {
            edited.is_open = false;
        }
        self.notify(
            "textDocument/didClose",
            json!({ "textDocument": { "uri": uri } }),
        )
        .await?;
        drop(edited);
        if is_deleted {
            self.note_edit_sent(revision);
        }
        Ok(())
    }

    pub async fn did_change_watched_files(
        &self,
        changes: &[(String, FileChangeType)],
    ) -> Result<()> {
        if changes.is_empty() {
            return Ok(());
        }
        if let Ok(mut at) = self.connection.told_at.lock() {
            *at = Some(Instant::now());
        }
        if self.profile.watches_files {
            return Ok(());
        }
        for (uri, kind) in changes {
            self.note_mix_source(uri, *kind == FileChangeType::Changed);
        }
        let entry = |uri: &str, kind: FileChangeType| json!({ "uri": uri, "type": kind as u8 });
        let mut entries: Vec<Value> = changes
            .iter()
            .map(|(uri, kind)| entry(uri, *kind))
            .collect();
        if self.progress().signal() == ReadinessSignal::ServiceReady {
            let number = self.connection.marks_sent.fetch_add(1, Ordering::SeqCst) + 1;
            let mark = java::change_mark(&self.diagnostics_root, number)?;
            entries.push(entry(&mark, FileChangeType::Deleted));
        }
        if self.progress().signal() == ReadinessSignal::Fence {
            let changed = changes.iter().map(|(uri, _)| uri.as_str());
            let message = sorbet::changed_files(changed, &self.root);
            self.notify(sorbet::CHANGED_FILES_METHOD, message).await?;
        } else {
            let message = json!({ "changes": entries });
            self.notify("workspace/didChangeWatchedFiles", message)
                .await?;
        }
        // The session knows whether these are edits that the server has not heard of yet.
        self.note_edit_sent(0);
        Ok(())
    }

    /// Called once the message is on its way, so that no build that began before counts for it.
    /// For `revision`, see [`Self::note_outdated`].
    fn note_edit_sent(&self, revision: u64) {
        self.connection.edits_sent.fetch_add(1, Ordering::SeqCst);
        self.note_outdated(revision);
    }

    /// Records that the files have changed since the diagnostics had this `revision`.
    pub(crate) fn note_outdated(&self, revision: u64) {
        self.connection
            .edited_at
            .fetch_max(revision, Ordering::SeqCst);
    }

    /// Returns the revision of the diagnostics before the last edit was sent. All later ones may be
    /// about it.
    pub(super) fn edited_at(&self) -> u64 {
        self.connection.edited_at.load(Ordering::SeqCst)
    }

    /// Ends a server whose answers are not to be relied on any more, and returns the error that
    /// makes the daemon ask a new one.
    pub(super) fn give_up(&self, reason: &str) -> CallwakeError {
        self.connection.abort(reason.into());
        CallwakeError::ServerExited(reason.into())
    }

    /// Returns how often the server was told about another content of any file, and how many of
    /// these messages came before the last build, see [`Self::note_built`].
    pub(crate) fn edits_sent_and_built(&self) -> (u64, u64) {
        let [sent, built] = [&self.connection.edits_sent, &self.connection.edits_built];
        let built = built.load(Ordering::SeqCst);
        (sent.load(Ordering::SeqCst), built)
    }

    /// Returns an error that a server added by the user has shown to them since the last edit, or
    /// before it got to know any document, which then is about the project. It may say so nowhere else
    /// that it cannot read the project.
    pub(crate) fn shown_error(&self) -> Option<String> {
        if !matches!(self.language(), Language::Custom(_)) {
            return None;
        }
        let (edits, _) = self.edits_sent_and_built();
        let shown = lock(&self.connection.shown_error).clone();
        let is_current = |at: u64| at == edits || at == FIRST_EDIT;
        shown.and_then(|(at, message)| is_current(at).then_some(message))
    }

    /// Records that the server has built the project after it got the first `edits` messages.
    pub(crate) fn note_built(&self, edits: u64) {
        self.connection
            .edits_built
            .fetch_max(edits, Ordering::SeqCst);
    }

    pub(super) fn build_turn(&self) -> &AsyncMutex<()> {
        &self.connection.build_turn
    }

    pub(super) fn build(&self) -> &AsyncMutex<Option<Build>> {
        &self.connection.build
    }

    pub(super) fn build_check(&self) -> &AsyncMutex<BuildCheck> {
        &self.connection.build_check
    }

    pub(super) fn edited_documents(&self) -> &AsyncMutex<HashMap<String, EditedDocument>> {
        &self.connection.edited_documents
    }

    /// The workspace, spelled like the paths that come from addresses of files.
    pub(super) fn plain_root(&self) -> Result<PathBuf> {
        uri_to_path(&path_to_uri(self.root())?)
    }

    pub(super) fn source_folders(&self) -> &AsyncMutex<Option<SourceFolders>> {
        &self.connection.source_folders
    }

    /// Returns true if the server for Dart has analyzed the open document at `uri`.
    pub(super) fn is_analyzed(&self, uri: &str) -> bool {
        lock(&self.connection.analyzed_documents).contains(uri)
    }

    /// Returns the addresses of all documents that Metals has open.
    pub(super) fn open_documents(&self) -> Vec<String> {
        let open = lock(&self.connection.open_documents);
        open.iter().cloned().collect()
    }

    /// Returns the addresses of the documents that were changed since this was last called.
    pub(super) fn take_changed_documents(&self) -> HashSet<String> {
        std::mem::take(&mut *lock(&self.connection.changed_documents))
    }

    /// Waits until a server with a queue has taken in all changes that it was told about. Returns
    /// false if that takes until `deadline`.
    pub(crate) async fn await_marked_changes(&self, deadline: Instant) -> Result<bool> {
        let latest = self.connection.marks_sent.load(Ordering::SeqCst);
        self.await_mark(latest, deadline).await
    }

    /// Waits until the server has reported on the mark with the number `latest`, or on a later one.
    /// Returns false if that takes until `deadline`.
    pub(crate) async fn await_mark(&self, latest: u64, deadline: Instant) -> Result<bool> {
        let mut reached = self.connection.mark_reached.subscribe();
        let mut exit = self.connection.exit.subscribe();
        let left = deadline.saturating_duration_since(Instant::now());
        tokio::select! {
            reached = timeout(left, reached.wait_for(|number| *number >= latest)) => {
                Ok(reached.is_ok())
            }
            _ = exit.wait_for(Option::is_some) => {
                self.connection.ensure_alive()?;
                Ok(false)
            }
        }
    }

    /// Sends an LSP 3.17 pull diagnostic request (`textDocument/diagnostic`) and records
    /// the returned items in the hybrid `DiagnosticsStore`.
    ///
    /// A server that rejects the method is remembered, see `supports_pull_diagnostics`.
    pub async fn pull_diagnostics(&self, uri: &str) -> Result<()> {
        let turn = Arc::clone(lock(&self.pulls).entry(uri.to_string()).or_default());
        let _turn = turn.lock().await;
        let refreshes = self.diagnostic_refreshes();
        let prev_id = self
            .connection
            .diagnostics
            .lock()
            .ok()
            .and_then(|s| s.previous_result_id(uri).map(ToString::to_string));

        let mut params = json!({
            "textDocument": { "uri": uri }
        });
        if let Some(id) = prev_id {
            if let Some(obj) = params.as_object_mut() {
                obj.insert("previousResultId".to_string(), Value::String(id));
            }
        }

        let resp = self
            .request("textDocument/diagnostic", params)
            .await
            .inspect_err(|err| self.note_rejected_pull(err))?;
        let canonical = normalize_uri(uri).unwrap_or_else(|_| uri.to_string());
        let kind = resp.get("kind").and_then(Value::as_str).unwrap_or("full");
        let result_id = resp
            .get("resultId")
            .and_then(Value::as_str)
            .map(ToString::to_string);

        let items = (kind != "unchanged").then(|| {
            let items = resp.get("items").and_then(Value::as_array);
            items
                .into_iter()
                .flatten()
                .filter_map(|v| DiagnosticItem::from_lsp_value(canonical.clone(), v))
                .collect::<Vec<_>>()
        });

        if let Ok(mut store) = self.connection.diagnostics.lock() {
            // A refresh handled since the request was sent outdates this report, so the
            // next pull must not refer to it.
            let result_id = result_id.filter(|_| self.diagnostic_refreshes() == refreshes);
            store.update_pull(canonical, result_id, items);
        }
        Ok(())
    }

    /// Remembers a server that turns out not to support requests for diagnostics.
    fn note_rejected_pull(&self, err: &CallwakeError) {
        if let CallwakeError::LspRpc {
            code: JSONRPC_ERR_METHOD_NOT_FOUND | JSONRPC_ERR_INVALID_REQUEST,
            ..
        } = err
        {
            self.pull_diagnostics_unsupported
                .store(true, Ordering::Relaxed);
        }
    }

    /// Asks `tsserver` for all diagnostics of `uri` and records them as the complete report.
    ///
    /// The diagnostics that TypeScript servers push arrive in several parts without telling
    /// which one is the last, and the first part is usually empty. `tsserver` answers these
    /// requests only after it has loaded the project and analyzed the synced content.
    pub async fn pull_tsserver_diagnostics(&self, uri: &str) -> Result<()> {
        let file = uri_to_path(uri)?.to_string_lossy().replace('\\', "/");
        let ask = |request: &'static str| {
            self.request(
                "workspace/executeCommand",
                json!({
                    "command": TSSERVER_REQUEST_COMMAND,
                    "arguments": [request, { "file": file }]
                }),
            )
        };
        let [syntactic, semantic, suggestion] = TSSERVER_DIAGNOSTIC_REQUESTS;
        let replies = tokio::try_join!(ask(syntactic), ask(semantic), ask(suggestion))
            .inspect_err(|err| self.note_rejected_pull(err))?;

        let canonical = normalize_uri(uri).unwrap_or_else(|_| uri.to_string());
        let mut items = Vec::new();
        for reply in [replies.0, replies.1, replies.2] {
            let Some(body) = reply.get("body").and_then(Value::as_array) else {
                return Err(CallwakeError::Protocol(
                    "tsserver returned no diagnostics".to_string(),
                ));
            };
            items.extend(
                body.iter()
                    .filter_map(|v| DiagnosticItem::from_tsserver_value(canonical.clone(), v)),
            );
        }
        self.lock_diagnostics()?.update_complete(canonical, items);
        Ok(())
    }

    /// Lets `tsserver` know at once which files are new or back. Where the system cannot watch a whole
    /// directory tree, as on Linux, it otherwise looks for them a second later, and goes on to
    /// report until then that they are missing.
    async fn hasten_tsserver_watchers(&self) {
        let options = json!({ "watchOptions": { "synchronousWatchDirectory": true } });
        let params = json!({
            "command": TSSERVER_REQUEST_COMMAND,
            "arguments": ["configure", options]
        });
        let answer = self.request("workspace/executeCommand", params).await;
        if let Err(err) = answer {
            self.logger
                .warn("lsp:client", &format!("new files are noticed late: {err}"));
        }
    }

    /// Makes `tsserver` read the file at `uri` from disk again, which must not be an open document.
    /// Does nothing if the file is not part of a loaded project.
    pub async fn reload_file(&self, uri: &str) -> Result<()> {
        let file = uri_to_path(uri)?.to_string_lossy().replace('\\', "/");
        self.request(
            "workspace/executeCommand",
            json!({
                "command": TSSERVER_REQUEST_COMMAND,
                "arguments": ["reload", { "file": file }]
            }),
        )
        .await?;
        Ok(())
    }

    /// Returns why results differ from those of the tools that the project brings along.
    pub(crate) async fn tools_problem(&self) -> Result<Option<String>> {
        let find: Box<dyn FnOnce() -> Option<String> + Send> = match self.language {
            Language::Python => {
                let Some(withheld) = self.withheld.clone() else {
                    return Ok(None);
                };
                Box::new(move || python_problem(&withheld))
            }
            Language::TypeScript | Language::JavaScript => {
                let Some(trust) = self.trust.clone() else {
                    return Ok(None);
                };
                let used = self.used_typescript().await?;
                Box::new(move || typescript_problem(&trust.typescript()?, used.as_deref()))
            }
            _ => return Ok(None),
        };
        // Looks at the file system every time, because packages may be installed at any time.
        Ok(tokio::task::spawn_blocking(find)
            .await
            .map_err(DaemonError::BackgroundTask)?)
    }

    async fn used_typescript(&self) -> Result<Option<String>> {
        if let Some(version) = self.typescript_version.get() {
            return Ok(version.clone());
        }
        if !self.capabilities.tsserver_requests {
            return Ok(None);
        }
        let status = self
            .request(
                "workspace/executeCommand",
                json!({
                    "command": TSSERVER_REQUEST_COMMAND,
                    "arguments": ["status", {}]
                }),
            )
            .await;
        let version = match status {
            Err(CallwakeError::ServerExited(reason)) => {
                return Err(CallwakeError::ServerExited(reason))
            }
            // Another attempt may work.
            Err(CallwakeError::Timeout(_)) => return Ok(None),
            status => status
                .ok()
                .and_then(|status| status["body"]["version"].as_str().map(str::to_string)),
        };
        Ok(self.typescript_version.get_or_init(|| version).clone())
    }

    /// Returns an error in the configuration of the project of `uri` that a server has reported on
    /// its own, which goes on with default options where the compiler alone would fail.
    pub(crate) async fn published_config_problem(&self, uri: &str) -> Result<Option<String>> {
        let (file, root) = (uri_to_path(uri)?, self.diagnostics_root.clone());
        let find = move || {
            let mut dirs = file.ancestors().skip(1);
            let has_config = |dir: &Path| {
                let names = ["tsconfig.json", "jsconfig.json"];
                names.iter().any(|name| is_file_on_disk(&dir.join(name)))
            };
            dirs.by_ref()
                .take_while(|dir| is_path_within_root(dir, &root))
                .find(|dir| has_config(dir))
                .map(Path::to_path_buf)
        };
        let config_dir = tokio::task::spawn_blocking(find)
            .await
            .map_err(DaemonError::BackgroundTask)?;
        // The report comes once, and never for projects that are split into several configurations
        // with names of their own.
        if let Some(dir) = config_dir {
            let until = {
                let mut reports = self
                    .config_reports
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                let limit = Instant::now() + CONFIG_REPORT_LIMIT;
                *reports.entry(dir.clone()).or_insert(limit)
            };
            let mut activity = self.subscribe_activity();
            loop {
                activity.borrow_and_update();
                let has_arrived = self.lock_diagnostics()?.has_config_push(&dir);
                if has_arrived || Instant::now() >= until || !self.is_alive() {
                    break;
                }
                let _ = timeout_at(until.into(), activity.changed()).await;
            }
        }
        let store = self.lock_diagnostics()?;
        Ok(store.config_error().map(|error| {
            let name = error.uri.rsplit('/').next().unwrap_or(&error.uri);
            match &error.code {
                Some(code) => format!("{name}: (TS{code}) {}", error.message),
                None => format!("{name}: {}", error.message),
            }
        }))
    }

    /// Returns why `tsserver` does not check `uri` like the compiler would, if it knows.
    ///
    /// It goes on with default options where `tsc` reports an invalid configuration, so errors
    /// that need for example `strict` go missing without notice.
    pub(crate) async fn tsserver_project_problem(&self, uri: &str) -> Result<Option<String>> {
        let file = uri_to_path(uri)?.to_string_lossy().replace('\\', "/");
        let ask = |request: &'static str, arguments: Value| {
            self.request(
                "workspace/executeCommand",
                json!({
                    "command": TSSERVER_REQUEST_COMMAND,
                    "arguments": [request, arguments]
                }),
            )
        };
        let project = ask(
            "projectInfo",
            json!({ "file": file, "needFileNameList": false }),
        )
        .await?;
        // A configuration can extend a file on another machine.
        let is_file = |name: &str| {
            let path = Path::new(name);
            !leads_off_disk(path, &self.diagnostics_root) && path.is_file()
        };
        let project = &project["body"];
        if project["languageServiceDisabled"] == true {
            return Ok(Some(
                "the project is too large for tsserver, which only checks syntax".to_string(),
            ));
        }
        // Files outside of every project have made-up names of projects.
        let Some(config) = project["configFileName"]
            .as_str()
            .filter(|name| is_file(name))
        else {
            return Ok(None);
        };
        // Problems are only listed for the exact file asked about, so configurations that this one
        // extends have to be asked about by name. The list of files ends with them.
        let mut configs = vec![config.to_string()];
        let (root, path) = (self.diagnostics_root.clone(), PathBuf::from(config));
        let text = tokio::task::spawn_blocking(move || read_text_within(&root, &path)).await;
        // Without its text, asking is the only way to find out.
        let extends = !matches!(text, Ok(Ok(text)) if !text.contains("extends"));
        if extends {
            let files = ask(
                "projectInfo",
                json!({ "file": file, "needFileNameList": true }),
            )
            .await?;
            let files = files["body"]["fileNames"].as_array();
            configs.extend(
                files
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                    .skip_while(|name| *name != config)
                    .skip(1)
                    .map(str::to_string),
            );
        }
        for name in &configs {
            let short = name.rsplit('/').next().unwrap_or(name);
            // tsserver keeps this one to itself, because it belongs to no file.
            if !is_file(name) {
                return Ok(Some(format!("cannot read {short}, which tsconfig extends")));
            }
            let problems = ask(
                "semanticDiagnosticsSync",
                json!({ "file": name, "projectFileName": config }),
            )
            .await?;
            let first = problems["body"]
                .as_array()
                .into_iter()
                .flatten()
                .find(|problem| problem["category"] == "error");
            if let Some(problem) = first {
                let text = problem["text"].as_str().unwrap_or("invalid configuration");
                return Ok(Some(match problem["code"].as_u64() {
                    Some(code) => format!("{short}: (TS{code}) {text}"),
                    None => format!("{short}: {text}"),
                }));
            }
        }
        Ok(None)
    }

    pub async fn hover(&self, uri: &str, pos: Position) -> Result<Value> {
        self.request(
            "textDocument/hover",
            json!({
                "textDocument": { "uri": uri },
                "position": { "line": pos.line, "character": pos.character }
            }),
        )
        .await
    }

    pub async fn definition(&self, uri: &str, pos: Position) -> Result<Value> {
        self.request(
            "textDocument/definition",
            json!({
                "textDocument": { "uri": uri },
                "position": { "line": pos.line, "character": pos.character }
            }),
        )
        .await
    }

    pub async fn references(&self, uri: &str, pos: Position, include_decl: bool) -> Result<Value> {
        self.request_within(
            "textDocument/references",
            json!({
                "textDocument": { "uri": uri },
                "position": { "line": pos.line, "character": pos.character },
                "context": { "includeDeclaration": include_decl }
            }),
            REFERENCES_TIMEOUT,
        )
        .await
    }

    /// Asks what has to change to give the symbol at `pos` another name. Changes nothing.
    pub async fn rename(&self, uri: &str, pos: Position, new_name: &str) -> Result<Value> {
        if self.language == Language::PowerShell {
            let reason = "the language server for powershell only renames within one file, which \
                          would leave the others as they are";
            return Err(CallwakeError::Refused(reason.to_string()));
        }
        let renamed = self.request_within(
            "textDocument/rename",
            json!({
                "textDocument": { "uri": uri },
                "position": { "line": pos.line, "character": pos.character },
                "newName": new_name
            }),
            REFERENCES_TIMEOUT,
        );
        match renamed.await {
            Err(CallwakeError::LspRpc {
                code: JSONRPC_ERR_METHOD_NOT_FOUND,
                ..
            }) => Err(CallwakeError::Refused(format!(
                "the language server for {} cannot rename",
                self.language.display_name()
            ))),
            answer => answer,
        }
    }

    /// Asks what has to change when the file `uri` gets the path `new_uri`. Changes nothing. Returns
    /// null if the server knows nothing about that.
    pub async fn will_rename_file(&self, uri: &str, new_uri: &str) -> Result<Value> {
        if self.capabilities.tsserver_requests {
            return self.tsserver_file_edits(uri, new_uri).await;
        }
        // The server for Java does not tell that it knows.
        if !self.capabilities.will_rename_files && self.language != Language::Java {
            return Ok(Value::Null);
        }
        let files = json!([{ "oldUri": uri, "newUri": new_uri }]);
        let ask = || {
            let params = json!({ "files": files });
            self.request_within("workspace/willRenameFiles", params, REFERENCES_TIMEOUT)
        };
        let is_metals = self.progress().signal() == ReadinessSignal::CompileRequest;
        if is_metals {
            self.renew_index().await;
        }
        let mut answer = ask().await?;
        if is_metals {
            // It reads what the compiler has found out a moment after that has ended, and leaves out
            // the files that it has not got to.
            for _ in 0..scala::MAX_REPEATED_ANSWERS {
                sleep(scala::REPEAT_DELAY).await;
                let previous = std::mem::replace(&mut answer, ask().await?);
                if answer == previous {
                    break;
                }
            }
        }
        Ok(answer)
    }

    /// Asks how to add missing imports to a file or to remove unused ones. Changes nothing. Returns
    /// a list of choices, each of which is a list of alternative `WorkspaceEdit`s.
    ///
    /// Some servers correct all imports at once, and those of the others go by the `diagnostics`.
    pub async fn import_fixes(
        &self,
        uri: &str,
        is_missing: bool,
        diagnostics: &[Value],
    ) -> Result<Value> {
        if self.capabilities.tsserver_requests {
            let scope = json!({ "type": "file", "args": { "file": tsserver_path(uri)? } });
            let edit = if is_missing {
                let arguments = json!({ "scope": scope, "fixId": "fixMissingImport" });
                let command = "getCombinedCodeFix";
                self.tsserver_edits(command, arguments, "/body/changes")
                    .await?
            } else {
                let arguments = json!({ "scope": scope, "mode": "RemoveUnused" });
                self.tsserver_edits("organizeImports", arguments, "/body")
                    .await?
            };
            return Ok(json!([[edit]]));
        }
        if self.language == Language::Kotlin && !is_missing {
            let edit = self.kotlin_organized_imports(uri).await?;
            return Ok(json!([edit.into_iter().collect::<Vec<_>>()]));
        }
        let kind = match (self.language.session_language(), is_missing) {
            // Does both at once.
            (Language::Go, true) | (Language::Java | Language::CSharp, false) => {
                "source.organizeImports"
            }
            (Language::Go, false) => return Ok(json!([])),
            (Language::TypeScript, false) => "source.removeUnusedImports",
            _ => "quickfix",
        };
        if kind != "quickfix" {
            let whole = json!({
                "start": { "line": 0, "character": 0 },
                "end": { "line": 0, "character": 0 }
            });
            let edits = self.code_actions(uri, &whole, diagnostics, kind).await?;
            return Ok(Value::Array(vec![edits]));
        }
        let reported = match self.language {
            Language::Kotlin => self.kotlin_diagnostics(uri, diagnostics).await?,
            _ => diagnostics.to_vec(),
        };
        let mut choices = Vec::new();
        for diagnostic in &reported {
            let mut diagnostic = diagnostic.clone();
            if self.language.session_language() == Language::Java {
                let message = diagnostic["message"].as_str().unwrap_or_default();
                diagnostic["code"] = json!(java::unknown_name_code(message));
            }
            let about = std::slice::from_ref(&diagnostic);
            let range = &diagnostic["range"];
            choices.push(self.code_actions(uri, range, about, kind).await?);
        }
        Ok(Value::Array(choices))
    }

    /// Returns the `WorkspaceEdit`s of the code actions of a `kind`. Those that only consist of a
    /// command are left out, because a server could do anything then.
    async fn code_actions(
        &self,
        uri: &str,
        range: &Value,
        diagnostics: &[Value],
        kind: &str,
    ) -> Result<Value> {
        let params = json!({
            "textDocument": { "uri": uri },
            "range": range,
            "context": { "diagnostics": diagnostics, "only": [kind] }
        });
        let method = "textDocument/codeAction";
        let actions = self
            .request_within(method, params, REFERENCES_TIMEOUT)
            .await?;
        let mut edits = Vec::new();
        for action in actions.as_array().into_iter().flatten() {
            if action["edit"].is_object() {
                edits.push(action["edit"].clone());
            } else if action["command"]["command"] == "java.apply.workspaceEdit" {
                // Meant for the client, which is told what to change.
                edits.push(action["command"]["arguments"][0].clone());
            } else if self.language == Language::Kotlin {
                let path = uri_to_path(uri)?;
                let text = tokio::task::spawn_blocking(move || read_source_text(&path));
                let text = text.await.map_err(DaemonError::BackgroundTask)??;
                edits.extend(kotlin::offered_edit(&action["command"], uri, &text));
            } else if !action["data"].is_null() && action["kind"].is_string() {
                let resolved = self.request("codeAction/resolve", action.clone()).await?;
                if resolved["edit"].is_object() {
                    edits.push(resolved["edit"].clone());
                }
            }
        }
        Ok(Value::Array(edits))
    }

    /// Returns the `diagnostics` the way that `kotlin-lsp` reports them: it finds what to do about one
    /// by the data that comes with it.
    async fn kotlin_diagnostics(&self, uri: &str, diagnostics: &[Value]) -> Result<Vec<Value>> {
        let params = json!({ "textDocument": { "uri": uri } });
        let report = self.request("textDocument/diagnostic", params).await?;
        let is_same = |a: &Value, b: &Value| a["range"] == b["range"] && a["code"] == b["code"];
        let items = report["items"].as_array().into_iter().flatten();
        let items = items.filter(|item| diagnostics.iter().any(|known| is_same(item, known)));
        Ok(items.cloned().collect())
    }

    /// Returns the change of the imports of a file that `kotlin-lsp` asks for when it is told to
    /// organize them.
    async fn kotlin_organized_imports(&self, uri: &str) -> Result<Option<Value>> {
        let take = || {
            let slot = self.connection.offered_edit.lock();
            slot.ok().and_then(|mut slot| slot.take())
        };
        take();
        let params = json!({ "command": kotlin::ORGANIZE_COMMAND, "arguments": [uri] });
        let method = "workspace/executeCommand";
        match self
            .request_within(method, params, REFERENCES_TIMEOUT)
            .await
        {
            // Complains that nothing was changed.
            Ok(_) | Err(CallwakeError::LspRpc { .. }) => Ok(take()),
            Err(err) => Err(err),
        }
    }

    /// Like [`Self::will_rename_file`] for `tsserver`.
    async fn tsserver_file_edits(&self, uri: &str, new_uri: &str) -> Result<Value> {
        let (old, new) = (tsserver_path(uri)?, tsserver_path(new_uri)?);
        let arguments = json!({ "oldFilePath": old, "newFilePath": new });
        self.tsserver_edits("getEditsForFileRename", arguments, "/body")
            .await
    }

    /// Sends a request to `tsserver`, and turns what is `at` a place in the answer into a
    /// `WorkspaceEdit`.
    async fn tsserver_edits(&self, command: &str, arguments: Value, at: &str) -> Result<Value> {
        let reply = self
            .request_within(
                "workspace/executeCommand",
                json!({
                    "command": TSSERVER_REQUEST_COMMAND,
                    "arguments": [command, arguments]
                }),
                REFERENCES_TIMEOUT,
            )
            .await?;
        let files = reply.pointer(at).and_then(Value::as_array).ok_or_else(|| {
            CallwakeError::Protocol("tsserver did not tell what has to change".to_string())
        })?;
        // It counts lines and columns from 1.
        let position = |at: &Value| {
            let from_zero = |value: &Value| value.as_u64().and_then(|value| value.checked_sub(1));
            json!({ "line": from_zero(&at["line"]), "character": from_zero(&at["offset"]) })
        };
        let mut changes = serde_json::Map::new();
        for file in files {
            let edits = file["textChanges"].as_array().into_iter().flatten();
            let edits = edits.map(|edit| {
                json!({
                    "range": { "start": position(&edit["start"]), "end": position(&edit["end"]) },
                    "newText": edit["newText"]
                })
            });
            let name = file["fileName"].as_str().unwrap_or_default();
            changes.insert(path_str_to_uri(name)?, edits.collect());
        }
        Ok(json!({ "changes": changes }))
    }

    /// Returns the symbols of a document in `language`, with the names that they have in its code.
    /// The ones in its `text` are only needed for components of Vue.
    pub async fn document_symbol(
        &self,
        uri: &str,
        language: Language,
        text: Option<&str>,
    ) -> Result<Value> {
        let mut symbols = match text {
            Some(text) if language == Language::Vue => self.symbols_of_scripts(text).await?,
            _ => {
                let params = json!({ "textDocument": { "uri": uri } });
                self.request("textDocument/documentSymbol", params).await?
            }
        };
        tidy(&mut symbols, language);
        Ok(symbols)
    }

    /// Returns the symbols in the scripts of a component, for a server that does not list them. It is
    /// shown a document that only has the scripts, each where it is in `text`.
    async fn symbols_of_scripts(&self, text: &str) -> Result<Value> {
        /// Closes the document, whatever happens.
        struct Shown<'a>(&'a Connection, Value);

        impl Drop for Shown<'_> {
            fn drop(&mut self) {
                let params = json!({ "textDocument": self.1 });
                let close = json!({
                    "jsonrpc": "2.0", "method": "textDocument/didClose", "params": params
                });
                let _ = self.0.send(&close, None);
            }
        }

        static NEXT: AtomicU64 = AtomicU64::new(1);
        let (scripts, language_id) = only_scripts(text);
        let number = NEXT.fetch_add(1, Ordering::Relaxed);
        let uri = format!("untitled:{SCRIPTS_DOCUMENT}-{number}");
        let shown = Shown(&self.connection, json!({ "uri": uri }));
        let document = json!({
            "uri": uri, "languageId": language_id, "version": 1, "text": scripts
        });
        self.notify("textDocument/didOpen", json!({ "textDocument": document }))
            .await?;
        let params = json!({ "textDocument": shown.1 });
        self.request("textDocument/documentSymbol", params).await
    }

    /// Fails all requests in progress and gracefully shuts down the child language server
    /// (`shutdown` + `exit`), falling back to forced process-tree / process-group termination if it
    /// does not exit promptly.
    pub async fn shutdown(&self) {
        if let Some(reply) = self.connection.request_shutdown() {
            let _ = timeout(LSP_SHUTDOWN_REQUEST_TIMEOUT, reply).await;
            let (written, receipt) = oneshot::channel();
            let exit = json!({ "jsonrpc": "2.0", "method": "exit" });
            if self.connection.send(&exit, Some(written)).is_ok() {
                let _ = timeout(LSP_EXIT_NOTIFY_TIMEOUT, receipt).await;
            }
        }

        self.stop.send_replace(true);
        self.wait_until_ended(SUPERVISOR_STOP_LIMIT).await;
    }

    /// Waits until the process has ended, which has to be under way.
    pub async fn wait_until_ended(&self, limit: Duration) {
        let mut ended = self.ended.clone();
        let _ = timeout(limit, ended.wait_for(|ended| *ended)).await;
    }
}

/// Waits briefly for `child`, the root of `processes`, to exit cleanly, then ends what is left
/// of the tree and reaps the child so no zombies remain.
pub async fn terminate_child_with_bounds(child: &mut Child, processes: &ProcessTree) {
    let _ = timeout(LSP_GRACEFUL_EXIT_WAIT, child.wait()).await;
    // The child belongs to the tree until it is reaped, so do that while the tree ends.
    let (reaped, ()) = tokio::join!(timeout(LSP_FORCE_KILL_WAIT, child.wait()), processes.end());
    if !matches!(reaped, Ok(Ok(_))) {
        let _ = timeout(LSP_FORCE_KILL_WAIT, child.kill()).await;
    }
}

fn dispatch_incoming_message(
    msg: Value,
    connection: &Connection,
    server_handlers: &HashMap<String, ServerRequestHandler>,
) {
    let has_method = msg.get("method").and_then(Value::as_str);
    let has_id = msg.get("id");

    match (has_method, has_id) {
        // Server-to-client request: reply immediately using pre-registered handlers.
        (Some(method), Some(id)) => {
            let params = msg.get("params").cloned().unwrap_or(Value::Null);
            let result = if let Some(handler) = server_handlers.get(method) {
                handler(&params)
            } else {
                connection.logger.info(
                    "lsp:server_req",
                    &format!("returning null for unhandled server request '{method}'"),
                );
                Value::Null
            };

            let response = json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": result
            });
            // Waiting for the server to read it could keep it from writing.
            let _ = connection.send(&response, None);
            if method == "window/workDoneProgress/create" {
                if let (Some(token), Ok(mut tracker)) =
                    (progress_token(&params), connection.progress.lock())
                {
                    tracker.on_progress_created(token);
                }
                connection.signal_activity();
            }
            if method == "window/showMessageRequest" {
                note_message(connection, &params);
            }
            if method == DIAGNOSTIC_REFRESH_METHOD {
                if let Ok(mut store) = connection.diagnostics.lock() {
                    store.invalidate_pull_results();
                    // Counted under the lock, so a pull stored later notices the refresh.
                    connection
                        .diagnostic_refreshes
                        .fetch_add(1, Ordering::SeqCst);
                }
                connection.signal_activity();
            }
        }
        // Response to one of our outgoing requests.
        (None, Some(id_val)) => {
            let Some(id) = id_val.as_u64() else {
                return;
            };
            if let Some(tx) = connection.unregister(id) {
                if let Some(err_obj) = msg.get("error") {
                    let code = err_obj
                        .get("code")
                        .and_then(Value::as_i64)
                        .unwrap_or(-32603);
                    let message = err_obj
                        .get("message")
                        .and_then(Value::as_str)
                        .unwrap_or("unknown LSP error")
                        .to_string();
                    let _ = tx.send(Err(CallwakeError::LspRpc { code, message }));
                } else {
                    let result = msg.get("result").cloned().unwrap_or(Value::Null);
                    let _ = tx.send(Ok(result));
                }
            }
        }
        // Server-to-client notification (`publishDiagnostics`, `$/progress`, etc.).
        (Some(method), None) => {
            let params = msg.get("params").unwrap_or(&Value::Null);
            handle_notification(method, params, connection);
        }
        (None, None) => {}
    }
}

/// Returns the progress token in `params`, which may be a string or a number.
fn progress_token(params: &Value) -> Option<String> {
    match params.get("token")? {
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

/// Logs a message for the user, and looks at what it says about loading the project.
fn note_message(connection: &Connection, params: &Value) {
    let Some(message) = params["message"].as_str() else {
        return;
    };
    connection
        .logger
        .info("lsp:notify", &shorten(message, MAX_LOGGED_CHARS));
    let is_error = params["type"] == 1;
    let mut progress = connection.progress.lock();
    let is_news = progress
        .as_mut()
        .is_ok_and(|tracker| tracker.on_log_message(is_error, message));
    drop(progress);
    if is_news {
        // What was built before the project was loaded again does not count anymore.
        connection.edits_sent.fetch_add(1, Ordering::SeqCst);
        connection.signal_activity();
    }
}

fn handle_notification(method: &str, params: &Value, connection: &Connection) {
    match method {
        "textDocument/publishDiagnostics" => {
            let Some(raw_uri) = params.get("uri").and_then(Value::as_str) else {
                return;
            };
            if let Some(number) = java::marked_change(raw_uri) {
                let latest = &connection.mark_reached;
                latest.send_modify(|reached| *reached = number.max(*reached));
                return;
            }
            if let Some(number) = elixir::reported_fence(raw_uri, params) {
                let latest = &connection.mark_reached;
                latest.send_modify(|reached| *reached = number.max(*reached));
                return;
            }
            let canonical_uri = normalize_uri(raw_uri).unwrap_or_else(|_| raw_uri.to_string());
            let version = params.get("version").and_then(Value::as_i64);
            let items = params
                .get("diagnostics")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(|v| DiagnosticItem::from_lsp_value(canonical_uri.clone(), v))
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();

            if let Ok(mut store) = connection.diagnostics.lock() {
                store.update_push(canonical_uri, version, items);
            }
            if let Ok(mut tracker) = connection.progress.lock() {
                tracker.on_diagnostics_published();
            }
            connection.signal_activity();
        }
        "$/progress" => {
            let Some(token) = progress_token(params) else {
                return;
            };
            let kind = params["value"]["kind"].as_str().unwrap_or_default();
            let title = params["value"]["title"].as_str().unwrap_or_default();
            if let Ok(mut tracker) = connection.progress.lock() {
                if !tracker.on_load_failure(&token, &params["value"]) {
                    tracker.on_progress(token, kind, title);
                }
            }
            connection.signal_activity();
        }
        clangd::FILE_STATUS_METHOD => {
            let uri = params["uri"].as_str().unwrap_or_default();
            let uri = normalize_uri(uri).unwrap_or_else(|_| uri.to_string());
            let mut files = lock(&connection.clangd_files);
            if let Some(work) = files.get_mut(&uri) {
                work.on_status(params["state"].as_str().unwrap_or_default());
            }
            drop(files);
            connection.signal_activity();
        }
        dart::LABELS_METHOD => {
            let uri = params["uri"].as_str().unwrap_or_default();
            let uri = normalize_uri(uri).unwrap_or_else(|_| uri.to_string());
            lock(&connection.analyzed_documents).insert(uri);
            connection.signal_activity();
        }
        java::STATUS_METHOD => {
            if let Ok(mut tracker) = connection.progress.lock() {
                tracker.on_language_status(params);
            }
            connection.signal_activity();
        }
        ruby::FENCE_METHOD => {
            let number = params.as_u64().unwrap_or_default();
            let latest = &connection.mark_reached;
            latest.send_modify(|reached| *reached = number.max(*reached));
        }
        PROJECTS_LOADED_METHOD => {
            if let Ok(mut tracker) = connection.progress.lock() {
                tracker.on_projects_loaded();
            }
            connection.signal_activity();
        }
        WORKSPACE_IMPORT_METHOD => {
            if let Ok(mut tracker) = connection.progress.lock() {
                tracker.on_workspace_import(params);
            }
            connection.signal_activity();
        }
        SERVER_STATUS_METHOD => {
            if let Ok(mut tracker) = connection.progress.lock() {
                tracker.on_server_status(params);
            }
            connection.signal_activity();
        }
        "window/logMessage" | "window/showMessage" => {
            let shown = params["message"].as_str().filter(|_| params["type"] == 1);
            if let Some(message) = shown.filter(|_| method == "window/showMessage") {
                let edits = connection.edits_sent.load(Ordering::SeqCst);
                let message: Vec<&str> = message.split_whitespace().collect();
                let message = shorten(&message.join(" "), MAX_SHOWN_CHARS).into_owned();
                *lock(&connection.shown_error) = Some((edits, message));
            }
            note_message(connection, params);
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::BufReader;

    #[tokio::test]
    async fn content_length_frame_round_trip_and_size_cap() {
        let mut buf = Vec::new();
        let payload = br#"{"jsonrpc":"2.0","id":1,"method":"initialize"}"#;
        write_lsp_frame(&mut buf, payload).await.unwrap();

        let mut reader = BufReader::new(buf.as_slice());
        let decoded = read_lsp_frame(&mut reader).await.unwrap().unwrap();
        assert_eq!(decoded, payload);
        assert!(read_lsp_frame(&mut reader).await.unwrap().is_none());

        // Oversized header must be rejected before allocating body
        let oversized = format!("Content-Length: {}\r\n\r\n", MAX_LSP_FRAME_BYTES + 1);
        let mut bad_reader = BufReader::new(oversized.as_bytes());
        let err = read_lsp_frame(&mut bad_reader).await.unwrap_err();
        assert!(matches!(err, CallwakeError::FrameTooLarge { .. }));
    }

    #[test]
    fn requests_without_parameters_leave_them_out() {
        let shutdown = request_message(7, "shutdown", Value::Null);
        let expected = json!({ "jsonrpc": "2.0", "id": 7, "method": "shutdown" });
        assert_eq!(shutdown, expected);
        assert_eq!(request_message(8, "a", json!({}))["params"], json!({}));
    }

    #[test]
    fn retry_classification_and_bounded_backoff() {
        assert!(is_retryable_lsp_error(LSP_ERR_CONTENT_MODIFIED));
        assert!(is_retryable_lsp_error(LSP_ERR_SERVER_CANCELLED));
        assert!(!is_retryable_lsp_error(-32601));
        assert!(!is_retryable_lsp_error(-32603));

        let policy = RetryPolicy::default();
        assert_eq!(policy.delay_for_attempt(1), Duration::from_millis(25));
        assert_eq!(policy.delay_for_attempt(2), Duration::from_millis(50));
        assert_eq!(policy.delay_for_attempt(3), Duration::from_millis(100));
        assert_eq!(policy.delay_for_attempt(4), Duration::from_millis(200));
        assert_eq!(policy.delay_for_attempt(5), Duration::from_millis(250));
    }

    #[test]
    fn server_capabilities_parse_all_announced_forms() {
        let parse = |caps: Value| {
            ServerCapabilities::from_initialize_result(&json!({ "capabilities": caps }))
        };

        for absent in [
            json!({}),
            json!({ "diagnosticProvider": null, "textDocumentSync": null }),
            json!({ "diagnosticProvider": false, "textDocumentSync": 0 }),
        ] {
            assert_eq!(parse(absent), ServerCapabilities::default());
        }

        let legacy = parse(json!({ "diagnosticProvider": {}, "textDocumentSync": 1 }));
        assert!(legacy.diagnostic_provider);
        assert_eq!(
            legacy.text_document_sync,
            TextDocumentSync {
                open_close: true,
                change: DocumentChangeSync::Full,
                save: true,
                save_include_text: false,
            }
        );

        let detailed = parse(json!({
            "textDocumentSync": {
                "openClose": true,
                "change": 2,
                "save": { "includeText": true }
            }
        }));
        assert!(!detailed.diagnostic_provider);
        assert_eq!(
            detailed.text_document_sync,
            TextDocumentSync {
                open_close: true,
                change: DocumentChangeSync::Incremental,
                save: true,
                save_include_text: true,
            }
        );
        assert!(!detailed.tsserver_requests);
        let commands = json!({ "commands": ["_other", "typescript.tsserverRequest"] });
        assert!(parse(json!({ "executeCommandProvider": commands })).tsserver_requests);
        let files = json!({ "willRename": { "filters": [] } });
        let caps = parse(json!({ "workspace": { "fileOperations": files } }));
        assert!(caps.will_rename_files);
        let no_save = parse(json!({ "textDocumentSync": { "change": 1, "save": false } }));
        assert!(!no_save.text_document_sync.save);
    }

    fn settings(language: Language) -> Value {
        workspace_settings(language, default_initialization_options(language))
    }

    #[test]
    fn default_server_handlers_pre_registered_for_core_methods() {
        let folders = json!([{ "uri": "file:///repo", "name": "repo" }]);
        let handlers = build_server_handlers(settings(Language::Rust), folders.clone());
        assert_eq!(handlers["workspace/workspaceFolders"](&json!({})), folders);
        let edit = handlers["workspace/applyEdit"](&json!({ "edit": {} }));
        assert_eq!(edit["applied"], false);
        assert_eq!(
            handlers["window/showDocument"](&json!({}))["success"],
            false
        );
        assert!(handlers.contains_key("workspace/configuration"));
        assert!(handlers.contains_key("client/registerCapability"));
        assert!(handlers.contains_key("window/workDoneProgress/create"));

        let cfg_handler = &handlers["workspace/configuration"];
        let resp = cfg_handler(&json!({ "items": [{}, {}] }));
        assert_eq!(resp.as_array().map(Vec::len), Some(2));
        assert_eq!(cfg_handler(&json!({})), json!([]));

        let refresh = &handlers["workspace/diagnostic/refresh"];
        assert_eq!(refresh(&Value::Null), Value::Null);
    }

    #[test]
    fn configuration_requests_are_answered_per_section() {
        let ask = |language, sections: &[Value]| {
            let items: Vec<Value> = sections
                .iter()
                .map(|section| json!({ "scopeUri": "file:///repo", "section": section }))
                .collect();
            let handlers = build_server_handlers(settings(language), json!([]));
            handlers["workspace/configuration"](&json!({ "items": items }))
        };

        let python = default_initialization_options(Language::Python);
        let analysis = &python["python"]["analysis"];
        assert_eq!(
            ask(
                Language::Python,
                &[
                    json!("python"),
                    json!("python.analysis"),
                    json!("python.analysis.diagnosticMode"),
                    json!("pyright"),
                    json!("basedpyright.analysis"),
                    json!("python.unknown.key"),
                    json!("editor"),
                ]
            ),
            json!([
                python["python"],
                analysis,
                "openFilesOnly",
                {},
                analysis,
                null,
                null
            ])
        );

        let rust = default_initialization_options(Language::Rust);
        assert_eq!(
            ask(
                Language::Rust,
                &[json!("rust-analyzer"), json!("rust-analyzer.cargo")]
            ),
            json!([rust, rust["cargo"]])
        );
        assert_eq!(
            ask(Language::Go, &[json!("gopls")]),
            json!([default_initialization_options(Language::Go)])
        );

        let settings = settings(Language::TypeScript);
        let auto_imports = &settings["preferences"]["includePackageJsonAutoImports"];
        assert_eq!(
            ask(
                Language::TypeScript,
                &[
                    json!("formattingOptions"),
                    json!("typescript.preferences.includePackageJsonAutoImports"),
                    json!("vtsls"),
                    json!(""),
                    Value::Null,
                ]
            ),
            json!([{}, auto_imports, settings["vtsls"], settings, settings])
        );
    }

    #[test]
    fn initialization_options_inject_default_excludes() {
        let ts_opts = default_initialization_options(Language::TypeScript);
        let excludes = ts_opts["files"]["exclude"].as_array().unwrap();
        assert!(excludes.iter().any(|v| v == "**/node_modules/**"));
        assert!(excludes.iter().any(|v| v == "**/.git/**"));

        let rs_opts = default_initialization_options(Language::Rust);
        let rs_excludes = rs_opts["files"]["excludeDirs"].as_array().unwrap();
        assert!(rs_excludes.iter().any(|v| v == "target"));
    }

    #[tokio::test]
    async fn terminate_child_with_bounds_forces_clean_reap_on_long_running_child() {
        #[cfg(windows)]
        let mut cmd = {
            let mut c = Command::new("powershell.exe");
            c.args([
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                "Start-Sleep -Seconds 30",
            ]);
            c
        };
        #[cfg(unix)]
        let mut cmd = {
            let mut c = Command::new("sh");
            c.args(["-c", "sleep 30"]);
            c
        };

        cmd.stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true);

        let (mut child, processes) =
            ProcessTree::spawn(&mut cmd, &FileLogger::noop()).expect("spawn test child");
        terminate_child_with_bounds(&mut child, &processes).await;

        // After bounded teardown, child must already be reaped with an exit status.
        assert!(
            child.try_wait().expect("try_wait").is_some(),
            "expected child process to be terminated and reaped"
        );
    }
}
