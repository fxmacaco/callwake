use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::{json, Map, Value};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::Semaphore;
use tokio::task::{spawn_blocking, AbortHandle, Id, JoinSet};
use tokio::time::{interval, timeout, MissedTickBehavior};

use crate::daemon::logger::{default_log_dir, FileLogger};
use crate::error::{CallwakeError, Result};
use crate::lsp::verdict::CheckStatus;
use crate::stats::{detect_client, record_for_client};
use crate::tools::affected::{execute_tests, format_tests_text};
use crate::tools::callers::{execute_callers, format_callers_text};
use crate::tools::check::{
    execute_check_on, failed_check, format_check_text, resolve_check_target,
};
use crate::tools::delete::{execute_delete, format_delete_text};
use crate::tools::edits::ChangeOutcome;
use crate::tools::find::{FindSummary, DEFAULT_LINES};
use crate::tools::impact::{execute_impact, format_impact_text, ImpactOptions};
use crate::tools::imports::{execute_fix_imports, format_imports_text, resolve_target};
use crate::tools::map::{execute_map, format_map_text};
use crate::tools::move_file::{execute_move, format_move_text};
use crate::tools::path_filter::split_patterns;
use crate::tools::rename::{execute_rename, format_rename_text, RenameOutcome};
use crate::tools::review::{execute_review, format_review_text, DEFAULT_BASE};
use crate::tools::several::{context_of_all, find_all, outline_all, split_list, split_paths};
use crate::tools::undo::{execute_undo, format_undo_text};
use crate::tools::unused::{execute_unused, format_unused_text};
use crate::tools::{confine_to_current_workspace, ToolBackend};

/// MCP protocol version of clients that do not name one in `initialize`.
pub const DEFAULT_MCP_PROTOCOL_VERSION: &str = "2024-11-05";

/// Versions that start with `initialize`, the latest first.
const HANDSHAKE_VERSIONS: [&str; 4] = [
    "2025-11-25",
    "2025-06-18",
    "2025-03-26",
    DEFAULT_MCP_PROTOCOL_VERSION,
];

/// Versions without a handshake, in which every request states what `initialize` did before.
const STATELESS_VERSIONS: [&str; 1] = ["2026-07-28"];

/// Members of `_meta` in stateless versions.
const META_VERSION: &str = "io.modelcontextprotocol/protocolVersion";
const META_CAPABILITIES: &str = "io.modelcontextprotocol/clientCapabilities";
const META_CLIENT: &str = "io.modelcontextprotocol/clientInfo";
const META_SERVER: &str = "io.modelcontextprotocol/serverInfo";

/// How long clients may keep the list of tools, which only changes with the binary.
const TOOLS_TTL: Duration = Duration::from_secs(60 * 60);

/// What clients tell the model about this server, for example to find its tools when they are
/// loaded on demand. Like the schema, every client pays for it.
const INSTRUCTIONS: &str =
    "Answers from warm language servers for most languages, also Vue, \
    Svelte, Bash and PowerShell. Use check after edits, review before a commit, and context, outline and \
    impact instead of reading and searching files.";

/// Hard character cap on the serialized MCP `tools/list` schema payload.
pub const MAX_MCP_SCHEMA_CHARS: usize = 2_120;

/// Hard estimated token cap on the serialized MCP `tools/list` schema payload.
pub const MAX_MCP_SCHEMA_TOKENS: usize = 530;

/// Tool calls that run at the same time.
const MAX_CONCURRENT_CALLS: usize = 16;

/// How long tool calls may continue after the client closed its end. Longer than any call
/// takes with default settings, so that input from a pipe is always answered.
const DRAIN_LIMIT: Duration = Duration::from_secs(120);

/// Time between two messages about the progress of a call. Clients that ask for them usually give
/// up on a call after a minute without any.
const PROGRESS_INTERVAL: Duration = Duration::from_secs(5);

/// Exact metrics of the serialized MCP `tools/list` schema.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct McpSchemaStats {
    pub tool_count: usize,
    pub chars: usize,
    pub estimated_tokens: usize,
}

/// Returns the canonical MCP `tools/list` payload.
///
/// Every agent pays for this text on each request, so it only has what a model needs to pick a tool
/// and call it. Related commands share a tool, and options that are rarely needed are left out here:
/// [`ToolCall::parse`] accepts them, and reports name them where they help.
pub fn mcp_tools_list_result() -> Value {
    let string = json!({ "type": "string" });
    let boolean = json!({ "type": "boolean" });
    // Lets clients run several calls at once. It is not true of `check`, because Cargo runs build
    // scripts and writes to the target directory.
    let reads_only = json!({ "readOnlyHint": true });
    json!({
        "tools": [
            {
                "name": "check",
                "description": "Errors in a file or directory. Unless the status is complete, retry or compile.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "path": string,
                        "dependents": { "type": "boolean", "description": "Also files that import it" },
                        "fix": { "type": "boolean", "description": "Fix imports first" }
                    }
                }
            },
            {
                "name": "impact",
                "annotations": reads_only,
                "description": "All uses of a symbol. Use before changing it. With depth, a tree of callers.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "file": { "type": "string", "description": "path or path:line" },
                        "symbol": string,
                        "depth": { "type": "integer" }
                    },
                    "required": ["file", "symbol"]
                }
            },
            {
                "name": "context",
                "annotations": reads_only,
                "description": "Type, definition and code of symbols: a,b. Without file, finds them by name: Cart.total.",
                "inputSchema": {
                    "type": "object",
                    "properties": { "symbol": string, "file": string },
                    "required": ["symbol"]
                }
            },
            {
                "name": "outline",
                "annotations": reads_only,
                "description": "Symbols of files with their lines, or a map of a directory. Use before reading.",
                "inputSchema": {
                    "type": "object",
                    "properties": { "file": string },
                    "required": ["file"]
                }
            },
            {
                "name": "rename",
                "description": "Rename a symbol everywhere. Without symbol, move the file to path new_name. Undone on errors.",
                "inputSchema": {
                    "type": "object",
                    "properties": { "file": string, "symbol": string, "new_name": string },
                    "required": ["file", "new_name"]
                }
            },
            {
                "name": "delete",
                "description": "Delete a symbol, or list what still uses it.",
                "inputSchema": {
                    "type": "object",
                    "properties": { "file": string, "symbol": string },
                    "required": ["file", "symbol"]
                }
            },
            {
                "name": "tests",
                "description": "Tests that depend on files. run returns their failures.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "files": { "type": "array", "items": string },
                        "run": boolean
                    },
                    "required": ["files"]
                }
            },
            {
                "name": "review",
                "description": "What uncommitted changes affect: uses, errors, tests. Use before a commit.",
                "inputSchema": { "type": "object", "properties": {} }
            },
            {
                "name": "unused",
                "annotations": reads_only,
                "description": "Code, files and libraries nobody uses.",
                "inputSchema": {
                    "type": "object",
                    "properties": { "path": string }
                }
            }
        ]
    })
}

/// Computes exact character length and conservative token estimate (`ceil(chars / 4)`)
/// of the serialized `tools/list` schema payload, except for annotations, which are for the client
/// and not for the model.
pub fn mcp_tools_schema_stats() -> McpSchemaStats {
    let mut payload = mcp_tools_list_result();
    for tool in payload["tools"].as_array_mut().into_iter().flatten() {
        if let Some(tool) = tool.as_object_mut() {
            tool.remove("annotations");
        }
    }
    let serialized = serde_json::to_string(&payload).unwrap_or_default();
    let chars = serialized.chars().count();
    let tool_count = payload
        .get("tools")
        .and_then(Value::as_array)
        .map_or(0, Vec::len);
    McpSchemaStats {
        tool_count,
        chars,
        estimated_tokens: chars.div_ceil(4),
    }
}

/// Runs the MCP JSON-RPC 2.0 stdio server (`callwake mcp`).
///
/// Strictly avoids writing to `stderr` so Windows anonymous pipes never fill or deadlock.
/// All diagnostics and warnings are routed exclusively to the rotating file logger.
pub async fn run_mcp_stdio() -> Result<()> {
    let logger = FileLogger::new(default_log_dir());
    logger.info(
        "mcp:stdio",
        &format!("starting callwake mcp v{}", crate::BINARY_VERSION),
    );

    let stdin = BufReader::new(tokio::io::stdin());
    let stdout = tokio::io::stdout();
    let backend = Arc::new(ToolBackend::persistent(logger.clone()));

    let run_res = serve_mcp_loop(stdin, stdout, &backend, &logger).await;
    backend.shutdown().await;

    if let Err(err) = run_res {
        logger.error(
            "mcp:stdio",
            &format!("stdio loop terminated with error: {err}"),
        );
        // Never bubble an error to main() where it would print to stderr. Returning is no option
        // either: the runtime would wait for the pending read of stdin, which ends only when the
        // client closes it.
        std::process::exit(0);
    }
    logger.info("mcp:stdio", "callwake mcp exited cleanly");
    Ok(())
}

/// Core newline-delimited JSON-RPC 2.0 loop, parameterized over async I/O streams
/// so unit tests can exercise protocol behavior directly in memory.
///
/// Tool calls run as tasks, so a slow one does not delay the messages after it. Everything else
/// is answered right away and in order. Only this loop writes to `writer`, one complete line at
/// a time. At the end of the input, it waits for the remaining calls up to [`DRAIN_LIMIT`].
pub async fn serve_mcp_loop<R, W>(
    mut reader: R,
    mut writer: W,
    backend: &Arc<ToolBackend>,
    logger: &FileLogger,
) -> Result<()>
where
    R: AsyncBufRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut client = String::new();
    let mut calls = ToolCalls::new(Arc::clone(backend), logger.clone());
    let mut line = Vec::new();
    let mut progress = interval(PROGRESS_INTERVAL);
    progress.set_missed_tick_behavior(MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            // When a call finishes first, the next turn reads the rest of the line into `line`.
            read = reader.read_until(b'\n', &mut line) => {
                read?;
                let at_end = line.last() != Some(&b'\n');
                if let Some(response) = handle_line(&line, &mut client, &mut calls, logger) {
                    write_message(&mut writer, &response).await?;
                }
                line.clear();
                if at_end {
                    break;
                }
            }
            Some(response) = calls.next(), if !calls.is_empty() => {
                if let Some(response) = response {
                    write_message(&mut writer, &response).await?;
                }
            }
            // Written here and not by the calls, so that none comes after the response.
            _ = progress.tick(), if !calls.is_empty() => {
                for message in calls.progress() {
                    write_message(&mut writer, &message).await?;
                }
            }
        }
    }

    let drain = async {
        while let Some(response) = calls.next().await {
            if let Some(response) = response {
                write_message(&mut writer, &response).await?;
            }
        }
        Ok(())
    };
    // Dropping the calls cancels the ones that are still running.
    timeout(DRAIN_LIMIT, drain).await.unwrap_or_else(|_| {
        logger.warn("mcp:stdio", "cancelled tool calls after the end of input");
        Ok(())
    })
}

async fn write_message<W: AsyncWrite + Unpin>(writer: &mut W, message: &Value) -> Result<()> {
    let mut serialized = serde_json::to_vec(message)?;
    serialized.push(b'\n');
    writer.write_all(&serialized).await?;
    writer.flush().await?;
    Ok(())
}

/// Who sent a request, and in which kind of protocol version.
#[derive(Clone)]
struct Caller {
    client: String,
    /// See [`STATELESS_VERSIONS`].
    is_stateless: bool,
}

impl Caller {
    /// Reads the caller of a request from its parameters. `client` is the name from `initialize`.
    /// The error is the one for the client, without the id of the request.
    fn of(method: &str, params: &Value, client: &str) -> std::result::Result<Self, Value> {
        let meta = params.get("_meta");
        let member = |name: &str| meta.and_then(|meta| meta.get(name));
        let is_stateless = method == "server/discover"
            || member(META_VERSION).is_some()
            || member(META_CAPABILITIES).is_some();
        if !is_stateless {
            return Ok(Self {
                client: client.to_owned(),
                is_stateless,
            });
        }
        let invalid = |name: &str, expected: &str| {
            let message = format!("Invalid params: expected {expected} in '_meta' as '{name}'");
            json!({ "code": -32602, "message": message })
        };
        let Some(version) = member(META_VERSION).and_then(Value::as_str) else {
            return Err(invalid(META_VERSION, "a string"));
        };
        if !STATELESS_VERSIONS.contains(&version) {
            return Err(json!({
                "code": -32022,
                "message": "Unsupported protocol version",
                "data": { "supported": STATELESS_VERSIONS, "requested": version }
            }));
        }
        if !member(META_CAPABILITIES).is_some_and(Value::is_object) {
            return Err(invalid(META_CAPABILITIES, "an object"));
        }
        let client = member(META_CLIENT)
            .and_then(|client| client.get("name"))
            .and_then(Value::as_str);
        Ok(Self {
            client: client.unwrap_or_default().to_owned(),
            is_stateless,
        })
    }

    /// Builds the response with `result`, and with what the version adds to every result.
    fn respond(&self, id: Value, mut result: Value) -> Value {
        if self.is_stateless {
            result["resultType"] = json!("complete");
            result["_meta"] = json!({ META_SERVER: server_info() });
        }
        jsonrpc_ok(id, result)
    }
}

fn server_info() -> Value {
    json!({ "name": "callwake", "version": crate::BINARY_VERSION })
}

/// Lets clients cache `result`, which is the same for every user.
fn cacheable(mut result: Value) -> Value {
    result["ttlMs"] = json!(TOOLS_TTL.as_millis() as u64);
    result["cacheScope"] = json!("public");
    result
}

/// A tool call that has no response yet.
struct Request {
    id: Value,
    task: AbortHandle,
    tool: &'static str,
    started: Instant,
    /// Set if the client wants to know about the progress of this call.
    progress_token: Option<Value>,
}

/// Tool calls in progress.
struct ToolCalls {
    backend: Arc<ToolBackend>,
    logger: FileLogger,
    /// Limits how many calls run at a time. The others wait for their turn as tasks, so the
    /// loop keeps reading.
    slots: Arc<Semaphore>,
    tasks: JoinSet<Value>,
    requests: HashMap<Id, Request>,
}

impl ToolCalls {
    fn new(backend: Arc<ToolBackend>, logger: FileLogger) -> Self {
        Self {
            backend,
            logger,
            slots: Arc::new(Semaphore::new(MAX_CONCURRENT_CALLS)),
            tasks: JoinSet::new(),
            requests: HashMap::new(),
        }
    }

    fn is_empty(&self) -> bool {
        self.tasks.is_empty()
    }

    fn start(
        &mut self,
        req_id: Value,
        call: ToolCall,
        caller: Caller,
        progress_token: Option<Value>,
    ) {
        let backend = Arc::clone(&self.backend);
        let logger = self.logger.clone();
        let slots = Arc::clone(&self.slots);
        let id = req_id.clone();
        let tool = call.name();
        let task = self.tasks.spawn(async move {
            // The semaphore is never closed.
            let _slot = slots.acquire().await;
            run_tool_call(id, call, &backend, &logger, &caller).await
        });
        let request = Request {
            id: req_id,
            tool,
            started: Instant::now(),
            progress_token,
            task,
        };
        self.requests.insert(request.task.id(), request);
    }

    /// Stops the call with the given request id. It gets no response, as MCP demands.
    fn cancel(&mut self, req_id: &Value) {
        for request in self.requests.values_mut() {
            if request.id == *req_id {
                request.task.abort();
                request.progress_token = None;
            }
        }
    }

    /// Returns the messages that tell clients which calls are still running.
    fn progress(&self) -> Vec<Value> {
        let requests = self.requests.values();
        requests
            .filter_map(|request| {
                let token = request.progress_token.as_ref()?;
                // Nobody knows how long a language server takes, but the time always increases.
                let secs = request.started.elapsed().as_secs();
                (secs >= PROGRESS_INTERVAL.as_secs()).then(|| {
                    json!({
                        "jsonrpc": "2.0",
                        "method": "notifications/progress",
                        "params": {
                            "progressToken": token,
                            "progress": secs,
                            "message": format!("{} is still running after {secs} s", request.tool)
                        }
                    })
                })
            })
            .collect()
    }

    /// Waits for the next call to end and returns its response, unless it was cancelled.
    /// Returns `None` when there are no calls.
    async fn next(&mut self) -> Option<Option<Value>> {
        let outcome = self.tasks.join_next_with_id().await?;
        let task = match &outcome {
            Ok((task, _)) => *task,
            Err(err) => err.id(),
        };
        let request = self.requests.remove(&task);
        Some(match outcome {
            Ok((_, response)) => Some(response),
            Err(err) if err.is_cancelled() => None,
            Err(err) => {
                self.logger
                    .error("mcp:tool", &format!("tool call failed: {err}"));
                request.map(|request| jsonrpc_error(request.id, -32603, "Internal error"))
            }
        })
    }
}

/// Handles one line of input and returns the response, if there is one already.
fn handle_line(
    line: &[u8],
    client: &mut String,
    calls: &mut ToolCalls,
    logger: &FileLogger,
) -> Option<Value> {
    let line = line.trim_ascii();
    if line.is_empty() {
        return None;
    }
    let message = match std::str::from_utf8(line) {
        Ok(text) => serde_json::from_str::<Value>(text).map_err(|err| err.to_string()),
        Err(err) => Err(err.to_string()),
    };
    match message {
        Ok(message) => handle_jsonrpc_message(&message, client, calls, logger),
        Err(reason) => {
            logger.warn("mcp:parse", &format!("invalid JSON-RPC line: {reason}"));
            Some(jsonrpc_error(Value::Null, -32700, "Parse error"))
        }
    }
}

fn handle_jsonrpc_message(
    msg: &Value,
    client: &mut String,
    calls: &mut ToolCalls,
    logger: &FileLogger,
) -> Option<Value> {
    let Some(obj) = msg.as_object() else {
        return Some(jsonrpc_error(Value::Null, -32600, "Invalid Request"));
    };

    let id = obj.get("id").cloned();
    let Some(method) = obj.get("method").and_then(Value::as_str) else {
        // Ignore responses or malformed notifications without an id.
        return id.map(|req_id| jsonrpc_error(req_id, -32600, "Invalid Request"));
    };
    let params = obj.get("params").unwrap_or(&Value::Null);

    // Notifications carry no `id` and MUST NOT receive a response.
    let Some(req_id) = id else {
        match method {
            "notifications/initialized" => {}
            "notifications/cancelled" => {
                if let Some(cancelled) = params.get("requestId") {
                    calls.cancel(cancelled);
                }
            }
            other => logger.info("mcp:notify", &format!("ignored notification: {other}")),
        }
        return None;
    };

    let caller = match Caller::of(method, params, client) {
        Ok(caller) => caller,
        Err(error) => return Some(json!({ "jsonrpc": "2.0", "id": req_id, "error": error })),
    };

    let reply = match method {
        "tools/list" if caller.is_stateless => {
            caller.respond(req_id, cacheable(mcp_tools_list_result()))
        }
        "server/discover" => caller.respond(
            req_id,
            cacheable(json!({
                "supportedVersions": STATELESS_VERSIONS,
                "capabilities": { "tools": {} },
                "instructions": INSTRUCTIONS
            })),
        ),
        "tools/call" => match ToolCall::parse(params) {
            Ok(call) => {
                let token = params.pointer("/_meta/progressToken");
                let token = token.filter(|token| token.is_string() || token.is_number());
                calls.start(req_id, call, caller, token.cloned());
                return None;
            }
            Err(message) => jsonrpc_error(req_id, -32602, &message),
        },
        // Everything below is only part of the versions with a handshake.
        other if caller.is_stateless => unknown_method(req_id, other, logger),
        // Ultra-fast initialize: never block on daemon or LSP warmup.
        "initialize" => {
            *client = params
                .pointer("/clientInfo/name")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            let requested = params
                .get("protocolVersion")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or(DEFAULT_MCP_PROTOCOL_VERSION);
            // A client that gets another version than its own decides whether it knows that one.
            let supported = HANDSHAKE_VERSIONS.contains(&requested);
            let proto = if supported {
                requested
            } else {
                HANDSHAKE_VERSIONS[0]
            };
            jsonrpc_ok(
                req_id,
                json!({
                    "protocolVersion": proto,
                    "capabilities": {
                        "tools": {}
                    },
                    "serverInfo": server_info(),
                    "instructions": INSTRUCTIONS
                }),
            )
        }
        "ping" => jsonrpc_ok(req_id, json!({})),
        "resources/list" => jsonrpc_ok(req_id, json!({ "resources": [] })),
        "resources/templates/list" => jsonrpc_ok(req_id, json!({ "resourceTemplates": [] })),
        "prompts/list" => jsonrpc_ok(req_id, json!({ "prompts": [] })),
        "tools/list" => jsonrpc_ok(req_id, mcp_tools_list_result()),
        other => unknown_method(req_id, other, logger),
    };

    Some(reply)
}

fn unknown_method(req_id: Value, method: &str, logger: &FileLogger) -> Value {
    logger.warn("mcp:rpc", &format!("unknown method requested: {method}"));
    jsonrpc_error(req_id, -32601, &format!("Method not found: {method}"))
}

/// Tool call with valid arguments.
#[derive(Debug, PartialEq)]
enum ToolCall {
    Check {
        path: Option<PathBuf>,
        dependents: bool,
        hints: bool,
        fix: bool,
    },
    Impact {
        file: PathBuf,
        symbol: String,
        line_hint: Option<u32>,
        options: ImpactOptions,
    },
    Rename {
        file: PathBuf,
        symbol: String,
        new_name: String,
        line_hint: Option<u32>,
        dry_run: bool,
    },
    Move {
        from: PathBuf,
        to: PathBuf,
        dry_run: bool,
    },
    Delete {
        file: PathBuf,
        symbol: String,
        line_hint: Option<u32>,
        dry_run: bool,
    },
    Tests {
        files: Vec<PathBuf>,
        run: bool,
    },
    Review {
        base: String,
        run: bool,
    },
    Find {
        names: Vec<String>,
    },
    Callers {
        file: PathBuf,
        symbol: String,
        line_hint: Option<u32>,
        depth: usize,
    },
    Undo {
        dry_run: bool,
    },
    Unused {
        path: PathBuf,
    },
    Context {
        file: PathBuf,
        symbols: Vec<String>,
        line_hint: Option<u32>,
    },
    Outline {
        files: Vec<PathBuf>,
    },
    Map {
        path: PathBuf,
    },
}

/// Tells how to take back a change that was made. The list of tools does not, which every
/// conversation begins with.
fn undo_hint(is_changed: bool) -> &'static str {
    if is_changed {
        "\nTo take it back: undo: true"
    } else {
        ""
    }
}

impl ToolCall {
    /// Reads the parameters of `tools/call`. The error is the message for the client.
    fn parse(params: &Value) -> std::result::Result<Self, String> {
        let Some(name) = params.get("name").and_then(Value::as_str) else {
            return Err("Missing tool name".to_string());
        };
        let args = Arguments::of(params)?;
        // A line in the path wins over none, and `line_hint` over both.
        let place = || {
            let (file, line) = split_place(args.required("file")?);
            Ok::<_, String>((file, args.integer("line_hint")?.or(line)))
        };
        let symbol = || {
            let symbol = args.string("symbol")?;
            Ok::<_, String>(symbol.filter(|symbol| !symbol.is_empty()))
        };
        let dry_run = || Ok::<_, String>(args.boolean("dry_run")?.unwrap_or(false));
        let path = || {
            let path = args.string("path")?.filter(|path| !path.is_empty());
            Ok::<_, String>(path.map(PathBuf::from))
        };
        let changes = matches!(name, "check" | "rename" | "delete");
        if changes && args.boolean("undo")?.unwrap_or(false) {
            return Ok(Self::Undo {
                dry_run: dry_run()?,
            });
        }
        Ok(match name {
            "check" => Self::Check {
                path: path()?,
                dependents: args.boolean("dependents")?.unwrap_or(false),
                hints: args.boolean("hints")?.unwrap_or(false),
                fix: args.boolean("fix")?.unwrap_or(false),
            },
            "impact" => {
                let (file, line_hint) = place()?;
                let symbol = args.required("symbol")?;
                match args.integer("depth")?.filter(|depth| *depth > 0) {
                    Some(depth) => Self::Callers {
                        file,
                        symbol,
                        line_hint,
                        depth,
                    },
                    None => Self::Impact {
                        file,
                        symbol,
                        line_hint,
                        options: impact_options(&args)?,
                    },
                }
            }
            "context" => {
                let names = split_list(args.strings("symbol")?);
                if args.string("file")?.is_none_or(|file| file.is_empty()) {
                    return Ok(Self::Find { names });
                }
                let (file, line_hint) = place()?;
                Self::Context {
                    file,
                    symbols: names,
                    line_hint,
                }
            }
            "outline" => {
                let files = split_paths(args.strings("file")?);
                let files = files.into_iter().map(|file| {
                    let file = file.to_string_lossy().into_owned();
                    split_place(file).0
                });
                let files: Vec<PathBuf> = files.collect();
                let is_dir = |path: &Path| {
                    confine_to_current_workspace(path).is_ok_and(|(path, _)| path.is_dir())
                };
                match files.as_slice() {
                    [path] if is_dir(path) => Self::Map { path: path.clone() },
                    _ => Self::Outline { files },
                }
            }
            "rename" => {
                let (file, line_hint) = place()?;
                let new_name = args.required("new_name")?;
                let dry_run = dry_run()?;
                match symbol()? {
                    Some(symbol) => Self::Rename {
                        file,
                        symbol,
                        new_name,
                        line_hint,
                        dry_run,
                    },
                    // Whoever forgets the symbol does not want to move the file.
                    None if !new_name.contains(['/', '\\', '.']) => {
                        return Err(format!(
                            "Missing argument 'symbol', without which 'new_name' has to be a path \
                             and not '{new_name}'"
                        ));
                    }
                    None => Self::Move {
                        from: file,
                        to: new_name.into(),
                        dry_run,
                    },
                }
            }
            "delete" => {
                let (file, line_hint) = place()?;
                Self::Delete {
                    file,
                    symbol: args.required("symbol")?,
                    line_hint,
                    dry_run: dry_run()?,
                }
            }
            "tests" => Self::Tests {
                files: args.paths("files")?,
                run: args.boolean("run")?.unwrap_or(false),
            },
            "review" => Self::Review {
                base: args
                    .string("base")?
                    .filter(|base| !base.is_empty())
                    .unwrap_or_else(|| DEFAULT_BASE.to_string()),
                run: args.boolean("run")?.unwrap_or(false),
            },
            "unused" => Self::Unused {
                path: path()?.unwrap_or_else(|| PathBuf::from(".")),
            },
            unknown => return Err(format!("Unknown tool: {unknown}")),
        })
    }

    fn name(&self) -> &'static str {
        match self {
            Self::Check { .. } => "check",
            Self::Impact { .. } => "impact",
            Self::Rename { .. } => "rename",
            Self::Move { .. } => "move",
            Self::Delete { .. } => "delete",
            Self::Tests { .. } => "tests",
            Self::Review { .. } => "review",
            Self::Find { .. } => "find",
            Self::Callers { .. } => "callers",
            Self::Undo { .. } => "undo",
            Self::Unused { .. } => "unused",
            Self::Context { .. } => "context",
            Self::Outline { .. } => "outline",
            Self::Map { .. } => "map",
        }
    }

    /// Runs the tool. Returns its report and the file to attribute the call to, unless there is
    /// nothing to report.
    async fn run(self, backend: &ToolBackend) -> Result<(String, Option<PathBuf>)> {
        let (text, file) = match self {
            Self::Check {
                path,
                dependents,
                hints,
                fix,
            } => {
                let fixed = if fix {
                    let target = resolve_target(path.clone()).await?;
                    let fixed = Box::pin(execute_fix_imports(backend, &target)).await?;
                    let is_changed =
                        !fixed.files.is_empty() && fixed.outcome == ChangeOutcome::Done;
                    format_imports_text(&fixed) + undo_hint(is_changed) + "\n"
                } else {
                    String::new()
                };
                let (text, file) = Self::run_check(path, dependents, hints, backend).await?;
                return Ok((fixed + &text, file));
            }
            Self::Impact {
                file,
                symbol,
                line_hint,
                options,
            } => {
                let summary = execute_impact(backend, &file, &symbol, line_hint, &options).await?;
                (format_impact_text(&summary), file)
            }
            Self::Rename {
                file,
                symbol,
                new_name,
                line_hint,
                dry_run,
            } => {
                let rename = execute_rename(backend, &file, &symbol, &new_name, line_hint, dry_run);
                let summary = Box::pin(rename).await?;
                let is_changed = summary.outcome == RenameOutcome::Renamed;
                let text = format_rename_text(&summary) + undo_hint(is_changed);
                // Not what was asked for, even though nothing went wrong here.
                let is_done = summary.outcome != RenameOutcome::Undone;
                return Ok((text, is_done.then_some(file)));
            }
            Self::Move { from, to, dry_run } => {
                let moved = Box::pin(execute_move(backend, &from, &to, dry_run)).await?;
                let is_changed = moved.outcome == ChangeOutcome::Done;
                let text = format_move_text(&moved) + undo_hint(is_changed);
                return Ok((
                    text,
                    match moved.outcome {
                        ChangeOutcome::Done => Some(to),
                        ChangeOutcome::Planned => Some(from),
                        ChangeOutcome::Undone => None,
                    },
                ));
            }
            Self::Delete {
                file,
                symbol,
                line_hint,
                dry_run,
            } => {
                let delete = execute_delete(backend, &file, &symbol, line_hint, dry_run);
                let summary = Box::pin(delete).await?;
                let is_done = summary.outcome != ChangeOutcome::Undone;
                // Who uses it is the answer to a request that only asks.
                let is_answer = is_done || dry_run;
                let is_changed = summary.outcome == ChangeOutcome::Done;
                let text = format_delete_text(&summary) + undo_hint(is_changed);
                return Ok((text, is_answer.then_some(file)));
            }
            Self::Undo { dry_run } => {
                let summary = execute_undo(dry_run).await?;
                let first = summary.files.first().map(PathBuf::from);
                (format_undo_text(&summary), first.unwrap_or_default())
            }
            Self::Review { base, run } => {
                let review = Box::pin(execute_review(backend, None, &base, run)).await?;
                let first = review.files.first().map(|file| PathBuf::from(&file.path));
                (format_review_text(&review), first.unwrap_or_default())
            }
            Self::Find { names } => {
                let find = find_all(backend, &names, None, DEFAULT_LINES);
                let answers = Box::pin(find).await?;
                let first = answers.found().find_map(FindSummary::first_file);
                let first = first.map(Path::to_path_buf).unwrap_or_default();
                // Only an error if there is nothing else.
                let has_any = answers.found().next().is_some();
                return Ok((answers.text(), has_any.then_some(first)));
            }
            Self::Callers {
                file,
                symbol,
                line_hint,
                depth,
            } => {
                let callers = execute_callers(backend, &file, &symbol, line_hint, depth);
                let summary = Box::pin(callers).await?;
                (format_callers_text(&summary), file)
            }
            Self::Unused { path } => {
                let summary = Box::pin(execute_unused(backend, &path)).await?;
                (format_unused_text(&summary), path)
            }
            Self::Tests { files, run } => {
                let tests = Box::pin(execute_tests(&files, run)).await?;
                let file = files.into_iter().next().unwrap_or_default();
                (format_tests_text(&tests, run), file)
            }
            Self::Context {
                file,
                symbols,
                line_hint,
            } => {
                let answers = context_of_all(backend, &file, &symbols, line_hint).await?;
                let has_any = answers.found().next().is_some();
                return Ok((answers.text(), has_any.then_some(file)));
            }
            Self::Outline { files } => {
                let answers = outline_all(backend, &files).await?;
                let has_any = answers.found().next().is_some();
                let first = files.into_iter().next().unwrap_or_default();
                return Ok((answers.text(), has_any.then_some(first)));
            }
            Self::Map { path } => {
                let summary = Box::pin(execute_map(backend, &path)).await?;
                (format_map_text(&summary), path)
            }
        };
        Ok((text, Some(file)))
    }

    /// Runs `check`. Failures have a status like every other result.
    async fn run_check(
        path: Option<PathBuf>,
        dependents: bool,
        hints: bool,
        backend: &ToolBackend,
    ) -> Result<(String, Option<PathBuf>)> {
        let requested = path.clone();
        let checked = async {
            // Searches directories, which must not hold up other requests.
            let resolve = move || {
                let mut target = resolve_check_target(path.as_deref())?;
                target.with_hints = hints;
                Ok::<_, CallwakeError>(target)
            };
            let mut target = spawn_blocking(resolve)
                .await
                .map_err(std::io::Error::from)??;
            if dependents {
                target = target.with_dependents().await;
            }
            let summary = execute_check_on(backend, &target).await?;
            Ok((summary, target.representative().to_path_buf()))
        };
        let cwd = std::env::current_dir().ok();
        Ok(match checked.await {
            Ok((summary, file)) => {
                let file = (summary.status != CheckStatus::Unavailable).then_some(file);
                (format_check_text(&summary, cwd.as_deref()), file)
            }
            Err(err) => {
                let summary = failed_check(requested.as_deref(), &err);
                (format_check_text(&summary, cwd.as_deref()), None)
            }
        })
    }
}

async fn run_tool_call(
    req_id: Value,
    call: ToolCall,
    backend: &ToolBackend,
    logger: &FileLogger,
    caller: &Caller,
) -> Value {
    let name = call.name();
    let started = Instant::now();
    let (text, is_error) = match call.run(backend).await {
        Ok((text, Some(file))) => {
            record_for_client(
                name,
                Some(&file),
                started.elapsed(),
                text.len() as u64,
                &detect_client(Some(&caller.client), "Unknown"),
            );
            (text, false)
        }
        Ok((text, None)) => {
            logger.warn("mcp:tool", &format!("tool '{name}' failed: {text}"));
            (text, true)
        }
        Err(err) => {
            logger.warn("mcp:tool", &format!("tool '{name}' failed: {err}"));
            (format!("error: {}", err.user_message()), true)
        }
    };
    caller.respond(
        req_id,
        json!({
            "content": [{
                "type": "text",
                "text": text
            }],
            "isError": is_error
        }),
    )
}

/// Arguments of a tool call. Values of the wrong type are errors: ignoring them would answer
/// another question than the one that was asked.
struct Arguments<'a>(Option<&'a Map<String, Value>>);

type ArgumentResult<T> = std::result::Result<T, String>;

impl<'a> Arguments<'a> {
    fn of(params: &'a Value) -> ArgumentResult<Self> {
        match params.get("arguments") {
            None | Some(Value::Null) => Ok(Self(None)),
            Some(Value::Object(args)) => Ok(Self(Some(args))),
            Some(other) => Err(format!(
                "Invalid 'arguments': expected an object, got {}",
                describe(other)
            )),
        }
    }

    /// Converts an argument with `read`, which returns `None` for a value of the wrong type.
    fn read<T>(
        &self,
        name: &str,
        expected: &str,
        read: impl FnOnce(&Value) -> Option<T>,
    ) -> ArgumentResult<Option<T>> {
        // Some clients send null for every optional argument.
        let value = self.0.and_then(|args| args.get(name));
        let Some(value) = value.filter(|value| !value.is_null()) else {
            return Ok(None);
        };
        read(value).map(Some).ok_or_else(|| {
            format!(
                "Invalid argument '{name}': expected {expected}, got {}",
                describe(value)
            )
        })
    }

    fn string(&self, name: &str) -> ArgumentResult<Option<String>> {
        self.read(name, "a string", |value| value.as_str().map(str::to_owned))
    }

    fn required(&self, name: &str) -> ArgumentResult<String> {
        self.string(name)?
            .ok_or_else(|| format!("Missing required argument '{name}'"))
    }

    /// Reads one or several names or paths. Some models send a list, whatever the schema says.
    fn strings(&self, name: &str) -> ArgumentResult<Vec<String>> {
        let strings = self.read(name, "a string", |value| {
            let string = |value: &Value| value.as_str().map(str::to_owned);
            match value.as_array() {
                Some(list) => list.iter().map(string).collect(),
                None => string(value).map(|string| vec![string]),
            }
        })?;
        strings.ok_or_else(|| format!("Missing required argument '{name}'"))
    }

    fn boolean(&self, name: &str) -> ArgumentResult<Option<bool>> {
        self.read(name, "a boolean", Value::as_bool)
    }

    /// Reads a list of paths. A single one may also be given without a list.
    fn paths(&self, name: &str) -> ArgumentResult<Vec<PathBuf>> {
        let paths = self.read(name, "a list of paths", |value| {
            let path = |value: &Value| Some(PathBuf::from(value.as_str()?));
            match value.as_array() {
                Some(list) => list.iter().map(path).collect(),
                None => path(value).map(|path| vec![path]),
            }
        })?;
        let paths = paths.filter(|paths: &Vec<PathBuf>| !paths.is_empty());
        paths.ok_or_else(|| format!("Missing required argument '{name}'"))
    }

    fn integer<T: TryFrom<u64>>(&self, name: &str) -> ArgumentResult<Option<T>> {
        self.read(name, "a non-negative integer", |value| {
            let number = value.as_u64().or_else(|| {
                // JSON does not tell 5.0 from 5, and some clients only have floats.
                let float = value.as_f64()?;
                let is_integer =
                    float.fract() == 0.0 && (0.0..=f64::from(u32::MAX)).contains(&float);
                is_integer.then_some(float as u64)
            })?;
            T::try_from(number).ok()
        })
    }

    /// Reads patterns, given as one comma-separated string or as an array of them.
    fn patterns(&self, name: &str) -> ArgumentResult<Vec<String>> {
        let patterns = self.read(name, "a string or an array of strings", |value| {
            Some(match value {
                Value::String(patterns) => split_patterns([patterns]),
                Value::Array(patterns) => split_patterns(
                    patterns
                        .iter()
                        .map(Value::as_str)
                        .collect::<Option<Vec<_>>>()?,
                ),
                _ => return None,
            })
        })?;
        Ok(patterns.unwrap_or_default())
    }
}

/// Describes a value of the wrong type in an error message.
fn describe(value: &Value) -> String {
    match value {
        Value::Null => "null".to_string(),
        Value::Bool(value) => format!("the boolean {value}"),
        Value::Number(value) => format!("the number {value}"),
        Value::String(_) => "a string".to_string(),
        Value::Array(_) => "an array".to_string(),
        Value::Object(_) => "an object".to_string(),
    }
}

/// Splits `src/cart.ts:12` into the path and the line. Reports name places like that, some of them
/// with a column or as `src/cart.ts:L12-L20`.
fn split_place(text: String) -> (PathBuf, Option<u32>) {
    let split = |text: &str| {
        let (path, line) = text.rsplit_once(':')?;
        let line = line.split('-').next()?;
        let line = line.strip_prefix('L').unwrap_or(line).parse().ok()?;
        // Not the letter of a drive.
        (path.len() > 1).then(|| (path.to_string(), line))
    };
    let Some((path, line)) = split(&text) else {
        return (text.into(), None);
    };
    match split(&path) {
        Some((path, line)) => (path.into(), Some(line)),
        None => (path.into(), Some(line)),
    }
}

fn impact_options(args: &Arguments<'_>) -> ArgumentResult<ImpactOptions> {
    let defaults = ImpactOptions::default();
    Ok(ImpactOptions {
        limit: args.integer("limit")?.unwrap_or(defaults.limit),
        offset: args.integer("offset")?.unwrap_or(defaults.offset),
        summary_only: args
            .boolean("summary_only")?
            .unwrap_or(defaults.summary_only),
        path_filter: args.patterns("path_filter")?,
        exclude: args.patterns("exclude")?,
    })
}

fn jsonrpc_ok(id: Value, result: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": result
    })
}

fn jsonrpc_error(id: Value, code: i32, message: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {
            "code": code,
            "message": message
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mcp_schema_exposes_exact_9_tools_within_token_budget() {
        let stats = mcp_tools_schema_stats();
        assert_eq!(stats.tool_count, 9);
        assert!(
            stats.chars < MAX_MCP_SCHEMA_CHARS,
            "MCP schema too large: {} chars (limit {})",
            stats.chars,
            MAX_MCP_SCHEMA_CHARS
        );
        assert!(
            stats.estimated_tokens < MAX_MCP_SCHEMA_TOKENS,
            "MCP schema exceeds token budget: {} tokens (limit {})",
            stats.estimated_tokens,
            MAX_MCP_SCHEMA_TOKENS
        );

        let payload = mcp_tools_list_result();
        let names: Vec<&str> = payload["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["name"].as_str().unwrap())
            .collect();
        assert_eq!(
            names,
            [
                "check", "impact", "context", "outline", "rename", "delete", "tests", "review",
                "unused"
            ]
        );
        for (index, name) in names.into_iter().enumerate() {
            // Checking Rust code runs its build scripts.
            let reads_only = &payload["tools"][index]["annotations"]["readOnlyHint"];
            let changes = ["check", "rename", "delete", "tests", "review"];
            let expected = !changes.contains(&name);
            assert_eq!(reads_only == true, expected, "{name}");
        }
        assert!(INSTRUCTIONS.chars().count() <= 240, "{INSTRUCTIONS}");
        assert!(!INSTRUCTIONS.contains("  "), "{INSTRUCTIONS}");
    }

    #[test]
    fn related_commands_share_a_tool() {
        let name = |name: &str, arguments: Value| {
            let call = ToolCall::parse(&json!({ "name": name, "arguments": arguments }));
            call.map(|call| call.name())
        };
        let shop = json!({ "file": "a.py", "symbol": "f" });
        assert_eq!(name("impact", shop.clone()), Ok("impact"));
        let deep = json!({ "file": "a.py", "symbol": "f", "depth": 2 });
        assert_eq!(name("impact", deep), Ok("callers"));
        // Some clients fill in what the model has left out.
        let zero = json!({ "file": "a.py", "symbol": "f", "depth": 0 });
        assert_eq!(name("impact", zero), Ok("impact"));
        assert_eq!(name("context", shop), Ok("context"));
        for file in [Value::Null, json!("")] {
            let arguments = json!({ "symbol": "Cart.total", "file": file });
            assert_eq!(name("context", arguments), Ok("find"));
        }
        let rename = json!({ "file": "a.py", "symbol": "f", "new_name": "g" });
        assert_eq!(name("rename", rename), Ok("rename"));
        for target in ["lib/a.py", "b.py", "lib/", "lib\\"] {
            let arguments = json!({ "file": "a.py", "new_name": target });
            assert_eq!(name("rename", arguments), Ok("move"), "{target}");
        }
        // This was meant to rename something.
        for symbol in [Value::Null, json!("")] {
            let arguments = json!({ "file": "a.py", "symbol": symbol, "new_name": "g" });
            let message = name("rename", arguments).unwrap_err();
            assert!(message.contains("'symbol'"), "{message}");
        }
    }

    #[test]
    fn places_from_reports_are_understood() {
        for (text, path, line) in [
            ("src/a.py", "src/a.py", None),
            ("src/a.py:12", "src/a.py", Some(12)),
            ("src/a.py:12:5", "src/a.py", Some(12)),
            ("src/a.py:L3-L9", "src/a.py", Some(3)),
            ("src/a.py:3-9", "src/a.py", Some(3)),
            ("C:/a.py", "C:/a.py", None),
            ("C:\\a.py:7", "C:\\a.py", Some(7)),
            ("C:7", "C:7", None),
            ("a:b", "a:b", None),
        ] {
            let expected = (PathBuf::from(path), line);
            assert_eq!(split_place(text.to_string()), expected, "{text}");
        }
        let arguments = json!({ "file": "a.py:3", "symbol": "f", "line_hint": 5 });
        let call = ToolCall::parse(&json!({ "name": "delete", "arguments": arguments })).unwrap();
        let expected = ToolCall::Delete {
            file: "a.py".into(),
            symbol: "f".to_string(),
            line_hint: Some(5),
            dry_run: false,
        };
        assert_eq!(call, expected);
    }

    #[test]
    fn impact_options_accept_strings_and_arrays() {
        let parse = |args: Value| impact_options(&Arguments(args.as_object())).unwrap();
        assert_eq!(parse(json!({})), ImpactOptions::default());
        assert_eq!(
            parse(json!({
                "limit": 5,
                "offset": 10,
                "summary_only": true,
                "path_filter": "src/, lib/",
                "exclude": ["tests", "*.md,docs"]
            })),
            ImpactOptions {
                limit: 5,
                offset: 10,
                summary_only: true,
                path_filter: vec!["src/".to_string(), "lib/".to_string()],
                exclude: vec!["tests".to_string(), "*.md".to_string(), "docs".to_string()],
            }
        );
    }

    /// Runs the loop on `input` and returns its responses.
    async fn respond_to(input: &[u8]) -> Vec<Value> {
        let logger = FileLogger::noop();
        let backend = Arc::new(ToolBackend::persistent(logger.clone()));
        let mut output = Vec::new();
        // A tiny buffer splits every line into many reads.
        let reader = BufReader::with_capacity(7, input);
        serve_mcp_loop(reader, &mut output, &backend, &logger)
            .await
            .unwrap();
        String::from_utf8(output)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    #[tokio::test]
    async fn invalid_input_is_a_parse_error_and_not_the_end() {
        let mut input = Vec::new();
        input.extend_from_slice(
            b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"ping\",\"params\":\"\xff\"}\n",
        );
        input.extend_from_slice(b"{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"ping\"}\r\n\n");
        input.extend_from_slice(b"{not json}\n");
        // The last line may lack its end.
        input.extend_from_slice(b"{\"jsonrpc\":\"2.0\",\"id\":3,\"method\":\"ping\"}");

        let responses = respond_to(&input).await;
        assert_eq!(responses.len(), 4, "{responses:?}");
        for index in [0, 2] {
            assert_eq!(responses[index]["error"]["code"], -32700);
            assert_eq!(responses[index]["id"], Value::Null);
        }
        assert_eq!(responses[1], jsonrpc_ok(json!(2), json!({})));
        assert_eq!(responses[3], jsonrpc_ok(json!(3), json!({})));
    }

    #[tokio::test]
    async fn arguments_of_the_wrong_type_are_invalid_params() {
        let call = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": { "name": "check", "arguments": { "path": 123 } }
        });
        let responses = respond_to(call.to_string().as_bytes()).await;
        assert_eq!(
            responses,
            [jsonrpc_error(
                json!(1),
                -32602,
                "Invalid argument 'path': expected a string, got the number 123"
            )]
        );
    }

    #[test]
    fn tool_arguments_are_checked() {
        let parse = |name: &str, arguments: Value| {
            ToolCall::parse(&json!({ "name": name, "arguments": arguments }))
        };
        for (name, arguments, problem) in [
            ("check", json!([]), "'arguments': expected an object"),
            ("outline", json!({}), "Missing required argument 'file'"),
            ("outline", json!({ "file": null }), "Missing required"),
            ("context", json!({ "file": "a.py" }), "argument 'symbol'"),
            (
                "context",
                json!({ "file": "a.py", "symbol": "f", "line_hint": -1 }),
                "'line_hint': expected a non-negative integer, got the number -1",
            ),
            (
                "impact",
                json!({ "file": "a.py", "symbol": "f", "limit": 2.5 }),
                "'limit': expected",
            ),
            (
                "impact",
                json!({ "file": "a.py", "symbol": "f", "summary_only": "yes" }),
                "'summary_only': expected a boolean, got a string",
            ),
            (
                "impact",
                json!({ "file": "a.py", "symbol": "f", "exclude": ["a", 1] }),
                "'exclude': expected a string or an array of strings, got an array",
            ),
            (
                "tests",
                json!({ "files": ["a.py", 1] }),
                "'files': expected a list of paths",
            ),
            ("tests", json!({ "files": [] }), "argument 'files'"),
            ("delete", json!({ "file": "a.py" }), "argument 'symbol'"),
            ("rename", json!({ "file": "a.py" }), "argument 'new_name'"),
            ("move", json!({}), "Unknown tool: move"),
            ("format", json!({}), "Unknown tool: format"),
        ] {
            let message = parse(name, arguments).unwrap_err();
            assert!(message.contains(problem), "{message}");
        }

        for arguments in [
            Value::Null,
            json!({}),
            json!({ "path": null }),
            json!({ "path": "" }),
        ] {
            assert_eq!(
                parse("check", arguments),
                Ok(ToolCall::Check {
                    path: None,
                    dependents: false,
                    hints: false,
                    fix: false
                })
            );
        }
        let hint = |line: Value| {
            let arguments = json!({ "file": "a.py", "symbol": "f", "line_hint": line });
            match parse("context", arguments) {
                Ok(ToolCall::Context { line_hint, .. }) => line_hint,
                other => panic!("unexpected {other:?}"),
            }
        };
        assert_eq!(hint(json!(3)), Some(3));
        assert_eq!(hint(json!(3.0)), Some(3));
        assert_eq!(hint(Value::Null), None);
        assert_eq!(
            parse("review", json!({ "base": "" })),
            Ok(ToolCall::Review {
                base: DEFAULT_BASE.to_string(),
                run: false
            })
        );
    }

    #[tokio::test]
    async fn mcp_loop_handles_handshake_and_empty_discovery_lists() {
        let input = concat!(
            "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{\"protocolVersion\":\"2024-11-05\"}}\n",
            "{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\n",
            "{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"ping\"}\n",
            "{\"jsonrpc\":\"2.0\",\"id\":3,\"method\":\"resources/list\"}\n",
            "{\"jsonrpc\":\"2.0\",\"id\":4,\"method\":\"resources/templates/list\"}\n",
            "{\"jsonrpc\":\"2.0\",\"id\":5,\"method\":\"prompts/list\"}\n",
            "{\"jsonrpc\":\"2.0\",\"id\":6,\"method\":\"tools/list\"}\n"
        );
        let reader = BufReader::new(input.as_bytes());
        let mut output: Vec<u8> = Vec::new();
        let logger = FileLogger::noop();
        let backend = Arc::new(ToolBackend::persistent(logger.clone()));

        serve_mcp_loop(reader, &mut output, &backend, &logger)
            .await
            .unwrap();

        let text = String::from_utf8(output).unwrap();
        let lines: Vec<Value> = text
            .lines()
            .map(|l| serde_json::from_str::<Value>(l).unwrap())
            .collect();
        // 6 requests -> 6 responses (notification produces 0 responses)
        assert_eq!(lines.len(), 6);
        assert_eq!(lines[0]["id"], 1);
        assert_eq!(lines[0]["result"]["serverInfo"]["name"], "callwake");
        assert_eq!(lines[1]["result"], json!({}));
        assert_eq!(lines[2]["result"], json!({ "resources": [] }));
        assert_eq!(lines[3]["result"], json!({ "resourceTemplates": [] }));
        assert_eq!(lines[4]["result"], json!({ "prompts": [] }));
        assert_eq!(lines[5]["result"]["tools"].as_array().unwrap().len(), 9);
    }

    fn request(id: u32, method: &str, params: Value) -> String {
        let request = json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params });
        format!("{request}\n")
    }

    #[tokio::test]
    async fn initialize_only_agrees_to_known_versions() {
        for (requested, expected) in [
            (json!("2024-11-05"), "2024-11-05"),
            (json!("2025-06-18"), "2025-06-18"),
            (json!("2025-11-25"), "2025-11-25"),
            // This one has no handshake.
            (json!("2026-07-28"), "2025-11-25"),
            (json!("1999-01-01"), "2025-11-25"),
            (json!(null), "2024-11-05"),
        ] {
            let params = json!({ "protocolVersion": requested, "clientInfo": { "name": "a" } });
            let responses = respond_to(request(1, "initialize", params).as_bytes()).await;
            let result = &responses[0]["result"];
            assert_eq!(result["protocolVersion"], expected, "{requested}");
            assert_eq!(result["instructions"], INSTRUCTIONS);
            assert!(result.get("resultType").is_none(), "{result}");
        }
    }

    fn stateless(mut params: Value) -> Value {
        params["_meta"] = json!({
            META_VERSION: "2026-07-28",
            META_CAPABILITIES: {},
            META_CLIENT: { "name": "claude-code", "version": "1" }
        });
        params
    }

    #[tokio::test]
    async fn stateless_requests_need_no_handshake() {
        let missing = json!({ "name": "outline", "arguments": { "file": "gone.py" } });
        let input = [
            request(1, "server/discover", stateless(json!({}))),
            request(2, "tools/list", stateless(json!({}))),
            request(3, "tools/call", stateless(missing)),
        ]
        .concat();
        let responses = respond_to(input.as_bytes()).await;
        assert_eq!(responses.len(), 3, "{responses:?}");
        for response in &responses {
            let result = &response["result"];
            assert_eq!(result["resultType"], "complete", "{response}");
            assert_eq!(result["_meta"][META_SERVER], server_info(), "{response}");
        }
        let discovered = &responses[0]["result"];
        assert_eq!(discovered["supportedVersions"], json!(["2026-07-28"]));
        assert_eq!(discovered["capabilities"], json!({ "tools": {} }));
        assert_eq!(discovered["instructions"], INSTRUCTIONS);
        let tools = &responses[1]["result"];
        assert_eq!(tools["tools"], mcp_tools_list_result()["tools"]);
        for result in [discovered, tools] {
            assert_eq!(result["cacheScope"], "public");
            assert!(result["ttlMs"].as_u64().is_some(), "{result}");
        }
        assert_eq!(responses[2]["result"]["isError"], true);
    }

    #[tokio::test]
    async fn stateless_requests_state_a_known_version_and_capabilities() {
        let with_meta = |meta: Value| json!({ "_meta": meta });
        let version = "2026-07-28";
        for (method, params, code) in [
            ("server/discover", json!({}), -32602),
            ("server/discover", Value::Null, -32602),
            (
                "tools/list",
                with_meta(json!({ META_VERSION: version })),
                -32602,
            ),
            (
                "tools/list",
                with_meta(json!({ META_CAPABILITIES: {} })),
                -32602,
            ),
            (
                "tools/list",
                with_meta(json!({ META_VERSION: 1, META_CAPABILITIES: {} })),
                -32602,
            ),
            // Removed in this version, or not offered.
            ("ping", stateless(json!({})), -32601),
            ("initialize", stateless(json!({})), -32601),
            ("resources/list", stateless(json!({})), -32601),
        ] {
            let responses = respond_to(request(1, method, params.clone()).as_bytes()).await;
            assert_eq!(responses[0]["error"]["code"], code, "{method} {params}");
        }

        let params = with_meta(json!({ META_VERSION: "2030-01-01", META_CAPABILITIES: {} }));
        let responses = respond_to(request(1, "tools/list", params).as_bytes()).await;
        let error = &responses[0]["error"];
        assert_eq!(error["code"], -32022);
        let expected = json!({ "supported": ["2026-07-28"], "requested": "2030-01-01" });
        assert_eq!(error["data"], expected);
    }

    #[tokio::test]
    async fn progress_is_only_reported_for_long_calls_that_ask_for_it() {
        let logger = FileLogger::noop();
        let backend = Arc::new(ToolBackend::persistent(logger.clone()));
        let mut calls = ToolCalls::new(backend, logger);
        let caller = Caller {
            client: String::new(),
            is_stateless: false,
        };
        for (id, token) in [(1, Some(json!("a"))), (2, None), (3, Some(json!(7)))] {
            let call = ToolCall::Check {
                path: None,
                dependents: false,
                hints: false,
                fix: false,
            };
            calls.start(json!(id), call, caller.clone(), token);
        }
        assert_eq!(calls.progress(), Vec::<Value>::new());

        let long_ago = Instant::now().checked_sub(Duration::from_secs(12)).unwrap();
        for request in calls.requests.values_mut() {
            request.started = long_ago;
        }
        let mut messages = calls.progress();
        messages.sort_by_key(|message| message["params"]["progressToken"].is_string());
        assert_eq!(messages.len(), 2, "{messages:?}");
        assert_eq!(messages[0]["params"]["progressToken"], 7);
        assert_eq!(messages[1]["params"]["progressToken"], "a");
        assert_eq!(messages[1]["params"]["progress"], 12);
        assert_eq!(messages[1]["method"], "notifications/progress");
        assert!(messages[1].get("id").is_none());

        // A cancelled call must not be mentioned again, even before its task has ended.
        calls.cancel(&json!(1));
        assert_eq!(calls.progress().len(), 1);
    }
}
