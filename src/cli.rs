use std::future::Future;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{Duration, Instant};

use clap::{Args, Parser, Subcommand, ValueEnum};
use serde::Serialize;
use serde_json::{json, Value};

use crate::bench::local::{format_bench_table, run_local_bench};
use crate::daemon::client::{
    query_daemon_status_if_running, send_daemon_request, stop_daemon_if_running,
};
use crate::daemon::logger::default_log_dir;
use crate::daemon::registry::{
    default_global_config_path, detect_installed_servers, ignored_settings, load_user_config,
    preset_by_id, resolve_in_path, tools_in_use, GlobalConfig, ServerDetection, ServerPreset,
    ToolInUse,
};
use crate::daemon::root::Language;
use crate::daemon::server::{run_foreground_daemon, DaemonConfig};
use crate::error::Result;
use crate::install::{
    detect_installed_clients, format_install_run_report, print_config_snippet, resolve_home_dir,
    run_install_full, ClientTarget, InstallOptions, PrintConfigFormat,
};
use crate::ipc::ipc_endpoint_display;
use crate::lsp::diagnostics::DiagnosticsSummary;
use crate::lsp::uri::{display_path, strip_windows_verbatim_prefix};
use crate::lsp::verdict::CheckStatus;
use crate::mcp::stdio::run_mcp_stdio;
use crate::setup::{run_setup, SetupOptions};
use crate::stats::{
    format_stats_table, load_default_ledger, record_tool_invocation, reset_default_ledger,
};
use crate::tools::affected::{execute_tests, format_tests_text, TestOutcome};
use crate::tools::callers::{execute_callers, format_callers_text, DEFAULT_DEPTH};
use crate::tools::check::{
    execute_check_on, failed_check, format_check_text, resolve_check_target, CheckTarget,
};
use crate::tools::claude_hook::execute_claude_hook;
use crate::tools::delete::{execute_delete, format_delete_text};
use crate::tools::edits::ChangeOutcome;
use crate::tools::find::{FindSummary, DEFAULT_LINES};
use crate::tools::hook::execute_hook;
use crate::tools::impact::{
    execute_impact, format_impact_text, ImpactOptions, DEFAULT_IMPACT_LIMIT,
};
use crate::tools::imports::{execute_fix_imports, format_imports_text, resolve_target};
use crate::tools::map::{execute_map, format_map_text};
use crate::tools::move_file::{execute_move, format_move_text};
use crate::tools::path_filter::split_patterns;
use crate::tools::rename::{execute_rename, format_rename_text, RenameOutcome};
use crate::tools::review::{execute_review, format_review_text, DEFAULT_BASE};
use crate::tools::several::{
    context_of_all, find_all, outline_all, split_list, split_paths, Answers,
};
use crate::tools::sources::latest_source_files;
use crate::tools::undo::{execute_undo, format_undo_text};
use crate::tools::unused::{execute_unused, format_unused_text};
use crate::tools::{ToolBackend, INDEXING_WARNING};
use crate::ui::{run_ui_server, DEFAULT_UI_PORT};
use crate::update::{is_newer, passive_latest_version, run_update};

/// Exit code of commands whose result may be incomplete, for example because the language server
/// had not finished loading the project. Errors exit with 1 and invalid arguments with 2.
pub const EXIT_INCOMPLETE: u8 = 3;

/// Language servers kept warm between calls, for coding agents (CLI and MCP server).
#[derive(Debug, Parser)]
#[command(
    name = "callwake",
    version,
    about,
    long_about = None,
    after_help = "Exit codes: 0 complete result (which may contain errors in your code), \
                  1 failure, 2 invalid arguments, 3 incomplete result (partial or stale)"
)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Commands,
}

#[derive(Debug, Subcommand)]
pub enum Commands {
    /// Start the MCP JSON-RPC 2.0 stdio server.
    Mcp,

    /// Manage the persistent background LSP daemon.
    Daemon(DaemonArgs),

    /// Show whether the background daemon is running (same as `daemon --status`).
    Status(StatusArgs),

    /// Stop the background daemon (same as `daemon --stop`).
    Stop(StopArgs),

    /// Retrieve prioritized diagnostics for a file or directory (capped to top 20) and state
    /// whether they are complete.
    Check(CheckArgs),

    /// Find all references to a symbol, counted per file with production code first.
    Impact(ImpactArgs),

    /// Rename a symbol in the whole project, unless that leads to new errors.
    Rename(RenameArgs),

    /// Move a file or give it another name, and change what imports it, unless that leads to new
    /// errors.
    Move(MoveArgs),

    /// Delete a function or type with its comments, unless it is still used.
    Delete(DeleteArgs),
    /// Take back the last rename, move, deletion or correction of imports that callwake has made in
    /// this project, unless the files were changed since.
    Undo(UndoArgs),

    /// List functions, types and constants that nothing in the project uses.
    Unused(UnusedArgs),

    /// Find the tests that depend on changed files, and run only those.
    Tests(TestsArgs),

    /// Review everything that was changed since the last commit: which functions, who uses them,
    /// errors, and which tests to run.
    Review(ReviewArgs),

    /// Inspect hover signature, definition, and surrounding context for symbols in a file.
    Context(ContextArgs),

    /// List compact document symbols and line ranges for files.
    Outline(OutlineArgs),

    /// Describe a project in about a page: where it starts, which files the others need most, and
    /// what these are for.
    Map(MapArgs),

    /// Find where something is defined by its name alone, and show its code.
    Find(FindArgs),

    /// Show who calls a function, who calls those, and so on, as a tree.
    Callers(CallersArgs),

    /// Post-edit hook that states whether the file was checked and lists its errors.
    Hook(HookArgs),

    /// Diagnose installed language servers, IPC channel, and environment health.
    Doctor(DoctorArgs),

    /// Run local CLI check vs. warm callwake latency and footprint benchmarks.
    Bench(BenchArgs),

    /// Install the language servers that the projects in a directory need, and set up all clients.
    Setup(SetupArgs),

    /// Add callwake to MCP clients with lossless edits, backups, and optional rules.
    Install(InstallArgs),

    /// View or reset local zero-telemetry time and token savings statistics.
    Stats(StatsArgs),

    /// Serve the embedded 127.0.0.1 local web dashboard.
    Ui(UiArgs),

    /// Update callwake to the latest release, after checking where it was built.
    Update(UpdateArgs),
}

#[derive(Debug, Args)]
pub struct DaemonArgs {
    /// Run the daemon directly in the foreground (logs strictly to rotating files).
    #[arg(long)]
    pub foreground: bool,

    /// Request graceful shutdown of the running background daemon.
    #[arg(long, conflicts_with = "foreground")]
    pub stop: bool,

    /// Query status of the currently running daemon.
    #[arg(long, conflicts_with_all = ["foreground", "stop"])]
    pub status: bool,

    /// Output status as JSON.
    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Args)]
pub struct StatusArgs {
    /// Output status as JSON.
    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Args)]
pub struct StopArgs {
    /// Output the result as JSON.
    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Args)]
pub struct UpdateArgs {
    /// Only report whether an update is available, without changing anything.
    #[arg(long)]
    pub check: bool,
}

#[derive(Debug, Args)]
pub struct CheckArgs {
    /// Optional path to a source file or directory (defaults to current working directory).
    pub path: Option<PathBuf>,

    /// Also check the files that directly or indirectly import what is checked.
    #[arg(long)]
    pub dependents: bool,

    /// Before that, add missing imports and remove unused ones, unless that leads to new errors.
    #[arg(long)]
    pub fix: bool,

    /// Also list hints, which are suggestions and not problems. Otherwise, they are only counted.
    #[arg(long)]
    pub hints: bool,

    /// Output structured JSON.
    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Args)]
pub struct ImpactArgs {
    #[command(flatten)]
    pub query: SymbolQueryArgs,

    /// Report only the number of references per file.
    #[arg(long)]
    pub summary_only: bool,

    /// Keep only matching files: glob, path prefix or part of a path (comma-separated or repeated).
    #[arg(long, value_name = "PATTERN")]
    pub path_filter: Vec<String>,

    /// Leave out matching files, with the same patterns as --path-filter.
    #[arg(long, value_name = "PATTERN")]
    pub exclude: Vec<String>,

    /// Maximum number of reference lines.
    #[arg(long, default_value_t = DEFAULT_IMPACT_LIMIT)]
    pub limit: usize,

    /// Number of reference lines to skip.
    #[arg(long, default_value_t = 0)]
    pub offset: usize,
}

#[derive(Debug, Args)]
pub struct SymbolQueryArgs {
    /// Path to the source file containing the symbol.
    pub file: PathBuf,

    /// Identifier name to locate.
    pub symbol: String,

    /// Optional 1-based line hint to disambiguate multiple occurrences.
    #[arg(long)]
    pub line: Option<u32>,

    /// Output structured JSON.
    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Args)]
pub struct ContextArgs {
    /// Path to the source file containing the symbols.
    pub file: PathBuf,

    /// Identifier names to locate.
    #[arg(required = true)]
    pub symbols: Vec<String>,

    /// Optional 1-based line hint to disambiguate multiple occurrences.
    #[arg(long)]
    pub line: Option<u32>,

    /// Output structured JSON, as a list if there are several symbols.
    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Args)]
pub struct RenameArgs {
    /// Path to a source file containing the symbol.
    pub file: PathBuf,

    /// Current name of the symbol.
    pub symbol: String,

    /// Name that it gets.
    pub new_name: String,

    /// Optional 1-based line hint to disambiguate multiple occurrences.
    #[arg(long)]
    pub line: Option<u32>,

    /// Only show what would change.
    #[arg(long)]
    pub dry_run: bool,

    /// Output structured JSON.
    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Args)]
pub struct MoveArgs {
    /// Path to a source file.
    pub from: PathBuf,

    /// New path, or a directory. Missing directories are created.
    pub to: PathBuf,

    /// Only show what would change.
    #[arg(long)]
    pub dry_run: bool,

    /// Output structured JSON.
    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Args)]
pub struct UndoArgs {
    /// Only show what would be taken back.
    #[arg(long)]
    pub dry_run: bool,

    /// Output structured JSON.
    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Args)]
pub struct DeleteArgs {
    /// Path to the source file that defines the symbol.
    pub file: PathBuf,

    /// Name of the function, type or constant.
    pub symbol: String,

    /// Optional 1-based line hint to disambiguate multiple occurrences.
    #[arg(long)]
    pub line: Option<u32>,

    /// Only show who uses it, or what would be deleted.
    #[arg(long)]
    pub dry_run: bool,

    /// Output structured JSON.
    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Args)]
pub struct UnusedArgs {
    /// Source file or directory to look at. Uses are searched in the whole project.
    #[arg(default_value = ".")]
    pub path: PathBuf,

    /// Output structured JSON.
    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Args)]
pub struct TestsArgs {
    /// Paths to the changed source files.
    #[arg(required = true)]
    pub files: Vec<PathBuf>,

    /// Run the tests, which needs the project to be in trusted_workspaces.
    #[arg(long)]
    pub run: bool,

    /// Output structured JSON.
    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Args)]
pub struct OutlineArgs {
    /// Paths to the source files to outline.
    #[arg(required = true)]
    pub files: Vec<String>,

    /// Output structured JSON, as a list if there are several files.
    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Args)]
pub struct MapArgs {
    /// Directory to describe.
    #[arg(default_value = ".")]
    pub path: PathBuf,

    /// Output structured JSON.
    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Args)]
pub struct FindArgs {
    /// Names of functions, types or anything else, optionally with what they are in: Cart.total.
    #[arg(required = true)]
    pub names: Vec<String>,

    /// Only look in this directory or file.
    #[arg(long)]
    pub path: Option<PathBuf>,

    /// Maximum number of lines of code to show for each name. Several names get less.
    #[arg(long, default_value_t = DEFAULT_LINES)]
    pub lines: usize,

    /// Output structured JSON, as a list if there are several names.
    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Args)]
pub struct CallersArgs {
    #[command(flatten)]
    pub query: SymbolQueryArgs,

    /// How many levels of callers to show, at most 8.
    #[arg(long, default_value_t = DEFAULT_DEPTH)]
    pub depth: usize,
}

#[derive(Debug, Args)]
pub struct ReviewArgs {
    /// Only review changes in this directory or file.
    pub path: Option<PathBuf>,

    /// Commit or branch to compare with.
    #[arg(long, default_value = DEFAULT_BASE)]
    pub base: String,

    /// Run the affected tests, which needs the project to be in trusted_workspaces.
    #[arg(long)]
    pub run: bool,

    /// Output structured JSON.
    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Args)]
pub struct HookArgs {
    /// Path to the edited source file to check.
    #[arg(long, required_unless_present = "claude")]
    pub file: Option<PathBuf>,

    /// Answer the hooks of Claude Code, which describe the event on the standard input: PreToolUse
    /// has the outline of a huge file, PostToolUse checks the edited file, and Stop everything that
    /// was changed and what depends on it.
    #[arg(long, conflicts_with = "file")]
    pub claude: bool,

    /// Seconds after which the hook says that there is no verdict yet, instead of waiting on.
    #[arg(
        long,
        value_name = "SECONDS",
        default_value_t = 40,
        value_parser = clap::value_parser!(u64).range(1..=600)
    )]
    pub max_wait: u64,
}

#[derive(Debug, Args)]
pub struct DoctorArgs {
    /// Output machine-readable JSON report.
    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Args)]
pub struct BenchArgs {
    /// Output machine-readable JSON report.
    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Args)]
pub struct StatsArgs {
    /// Output full stats ledger and computed latency metrics as JSON.
    #[arg(long)]
    pub json: bool,

    /// Reset the local savings ledger to zero.
    #[arg(long)]
    pub reset: bool,
}

#[derive(Debug, Args)]
pub struct UiArgs {
    /// Local TCP port to bind strictly on 127.0.0.1 (use 0 for an ephemeral port).
    #[arg(long, default_value_t = DEFAULT_UI_PORT)]
    pub port: u16,

    /// Do not open the dashboard URL automatically.
    #[arg(long)]
    pub no_open: bool,

    /// Force opening the dashboard in a normal browser tab instead of app-window mode.
    #[arg(long)]
    pub browser: bool,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum ClientArg {
    Codex,
    Claude,
    Antigravity,
    Gemini,
    Cursor,
    /// VS Code and the Copilot CLI.
    #[value(name = "vscode")]
    VsCode,
    All,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum PrintFormatArg {
    Json,
    Toml,
}

#[derive(Debug, Args)]
pub struct SetupArgs {
    /// Directory with one or more projects (defaults to current working directory, or asks in the
    /// home directory).
    pub path: Option<PathBuf>,

    /// Do everything that is listed without asking, except for trusting the directory.
    #[arg(long, short)]
    pub yes: bool,

    /// Only list what would be done.
    #[arg(long)]
    pub dry_run: bool,

    /// Add the directory to trusted_workspaces, which servers that run the build of a project need, such as those for Java, C# and Swift.
    #[arg(long)]
    pub trust: bool,

    /// Only install language servers, and leave the configuration of clients alone.
    #[arg(long)]
    pub no_clients: bool,

    /// Override the home directory with the configuration of clients.
    #[arg(long)]
    pub home: Option<PathBuf>,
}

#[derive(Debug, Args)]
pub struct InstallArgs {
    /// Target MCP client to configure. Without this, those that are found on this computer.
    #[arg(long, value_enum)]
    pub client: Option<ClientArg>,

    /// Preview planned changes without modifying any files or creating backups.
    #[arg(long)]
    pub dry_run: bool,

    /// Cleanly remove the callwake MCP server entry, managed rules block and hook.
    #[arg(long)]
    pub uninstall: bool,

    /// Inject (or remove with --uninstall) the reversible callwake behavioral rules block.
    #[arg(long)]
    pub with_rules: bool,

    /// Check every file that Claude Code edits, and everything again before it finishes, with hooks
    /// in its settings.
    #[arg(long)]
    pub with_hook: bool,

    /// Skip creating (or removing) the Windows Start Menu shortcut.
    #[arg(long)]
    pub no_shortcut: bool,

    /// Print a ready-to-paste MCP configuration snippet for other clients.
    #[arg(long, value_enum)]
    pub print_config: Option<PrintFormatArg>,

    /// Override the user home directory (primarily for isolated environments and testing).
    #[arg(long)]
    pub home: Option<PathBuf>,
}

#[derive(Debug, Serialize)]
struct DoctorReport {
    binary_version: &'static str,
    /// The program that was started.
    binary_path: Option<String>,
    /// The one that clients start by its name.
    binary_on_path: Option<String>,
    protocol_version: u32,
    platform: &'static str,
    arch: &'static str,
    ipc_endpoint: String,
    log_dir: String,
    global_config_path: String,
    /// Entries of the global configuration without an effect.
    ignored_settings: Vec<String>,
    cwd: String,
    wsl2_mnt_warning: Option<String>,
    daemon_running: bool,
    daemon_status: Option<Value>,
    servers: Vec<ServerDetection>,
    /// What runs for files in `cwd`.
    in_use: Vec<ToolInUse>,
}

/// Executes the parsed CLI subcommand.
pub async fn run() -> Result<ExitCode> {
    #[cfg(windows)]
    let cli = {
        use std::io::IsTerminal;
        if std::env::args_os().len() == 1 && std::io::stdin().is_terminal() {
            Cli::parse_from(["callwake", "ui"])
        } else {
            Cli::parse()
        }
    };
    #[cfg(not(windows))]
    let cli = Cli::parse();

    match cli.command {
        Commands::Check(args) => return handle_check(args).await,
        Commands::Impact(args) => return handle_impact(args).await,
        Commands::Rename(args) => return handle_rename(args).await,
        Commands::Move(args) => return handle_move(args).await,
        Commands::Delete(args) => return handle_delete(args).await,
        Commands::Undo(args) => return handle_undo(args).await,
        Commands::Unused(args) => return handle_unused(args).await,
        Commands::Tests(args) => return handle_tests(args).await,
        Commands::Review(args) => return handle_review(args).await,
        Commands::Context(args) => return handle_context(args).await,
        Commands::Outline(args) => return handle_outline(args).await,
        Commands::Map(args) => return handle_map(args).await,
        Commands::Find(args) => return handle_find(args).await,
        Commands::Callers(args) => return handle_callers(args).await,
        Commands::Mcp => run_mcp_stdio().await,
        Commands::Daemon(args) => handle_daemon(args).await,
        Commands::Status(args) => handle_status(args.json).await,
        Commands::Stop(args) => handle_stop(args.json).await,
        Commands::Doctor(args) => handle_doctor(args).await,
        Commands::Hook(args) => {
            let max_wait = Duration::from_secs(args.max_wait);
            if let Some(file) = &args.file {
                return Ok(execute_hook(file, max_wait).await?.exit_code());
            }
            // Any other code would keep the answer from the model.
            execute_claude_hook(max_wait).await
        }
        Commands::Bench(args) => handle_bench(args).await,
        Commands::Setup(args) => {
            let opts = SetupOptions {
                dir: args.path,
                yes: args.yes,
                dry_run: args.dry_run,
                trust: args.trust,
                no_clients: args.no_clients,
                home: args.home,
            };
            run_setup(&opts).await
        }
        Commands::Install(args) => handle_install(args),
        Commands::Stats(args) => handle_stats(args),
        Commands::Ui(args) => run_ui_server(args.port, args.no_open, args.browser).await,
        Commands::Update(args) => run_update(args.check).await,
    }?;
    Ok(ExitCode::SUCCESS)
}

impl CheckStatus {
    fn exit_code(self) -> ExitCode {
        match self {
            Self::Complete => ExitCode::SUCCESS,
            Self::Partial | Self::Stale => ExitCode::from(EXIT_INCOMPLETE),
            Self::Unavailable => ExitCode::FAILURE,
        }
    }
}

/// Prints the result of a tool and returns the matching exit code.
fn print_result(output: &str, json: bool, indexing: bool) -> ExitCode {
    println!("{output}");
    if !indexing {
        return ExitCode::SUCCESS;
    }
    if json {
        // The text report already contains the warning. JSON has a flag, which is easy to miss.
        eprintln!("{INDEXING_WARNING}");
    }
    ExitCode::from(EXIT_INCOMPLETE)
}

async fn handle_stop(json: bool) -> Result<()> {
    let stopped = stop_daemon_if_running().await?;
    if json {
        let report = if stopped {
            json!({ "stopped": true })
        } else {
            json!({ "stopped": false, "running": false })
        };
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else if stopped {
        println!("callwake daemon stopped.");
    } else {
        println!("callwake daemon is not running.");
    }
    Ok(())
}

async fn handle_status(json: bool) -> Result<()> {
    let status = query_daemon_status_if_running().await;
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({
                "running": status.is_some(),
                "status": status
            }))?
        );
        return Ok(());
    }
    let Some(status) = status else {
        println!("callwake daemon is not running.");
        return Ok(());
    };
    println!("{}", format_status_text(&status));
    Ok(())
}

/// Formats the response to `daemon/status`, with one line for each warm language server.
fn format_status_text(status: &Value) -> String {
    let number = |value: &Value, name: &str| value.get(name).and_then(Value::as_u64);
    let workspaces = status
        .get("active_workspaces")
        .and_then(Value::as_array)
        .map_or(&[][..], Vec::as_slice);
    let mut lines = vec![format!(
        "callwake daemon running (pid={}, uptime={}s, active_workspaces={})",
        number(status, "pid").unwrap_or(0),
        number(status, "uptime_secs").unwrap_or(0),
        workspaces.len()
    )];
    for workspace in workspaces {
        let text = |name: &str| workspace.get(name).and_then(Value::as_str).unwrap_or("?");
        let memory = number(workspace, "rss_bytes")
            .map_or_else(|| "?".to_string(), |bytes| (bytes >> 20).to_string());
        lines.push(format!(
            "  {} ({}): {memory} MiB",
            strip_windows_verbatim_prefix(text("manifest_root")),
            text("language")
        ));
    }
    lines.join("\n")
}

async fn handle_daemon(args: DaemonArgs) -> Result<()> {
    if args.foreground {
        return run_foreground_daemon(DaemonConfig::default()).await;
    }

    if args.stop {
        return handle_stop(args.json).await;
    }

    if args.status {
        return handle_status(args.json).await;
    }

    // Default `callwake daemon`: ensure background daemon is running and print status.
    let status = send_daemon_request("daemon/status", json!({}), true).await?;
    if args.json {
        println!("{}", serde_json::to_string_pretty(&status)?);
    } else {
        let pid = status.get("pid").and_then(Value::as_u64).unwrap_or(0);
        println!(
            "callwake daemon active (pid={pid}, ipc={})",
            ipc_endpoint_display()
        );
    }
    Ok(())
}

async fn handle_doctor(args: DoctorArgs) -> Result<()> {
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let global = load_user_config().unwrap_or_else(|err| {
        eprintln!("warning: {}", err.user_message());
        GlobalConfig::default()
    });
    let config = default_global_config_path().and_then(|path| std::fs::read_to_string(path).ok());
    let servers = detect_installed_servers(Some(&cwd), &global);
    let in_use = tools_in_use(&cwd, &global);
    let binary = std::env::current_exe().ok();
    let on_path = resolve_in_path("callwake");
    let daemon_status = query_daemon_status_if_running().await;
    let wsl2_mnt_warning = detect_wsl2_mnt_pitfall(&cwd);

    let report = DoctorReport {
        binary_version: crate::BINARY_VERSION,
        binary_path: binary.as_deref().map(display_path),
        binary_on_path: on_path.as_deref().map(display_path),
        protocol_version: crate::PROTOCOL_VERSION,
        platform: std::env::consts::OS,
        arch: std::env::consts::ARCH,
        ipc_endpoint: ipc_endpoint_display(),
        log_dir: default_log_dir().display().to_string(),
        global_config_path: default_global_config_path().map_or_else(
            || "none, because this user has no home directory".to_string(),
            |path| path.display().to_string(),
        ),
        ignored_settings: config.as_deref().map_or_else(Vec::new, ignored_settings),
        cwd: cwd.display().to_string(),
        wsl2_mnt_warning,
        daemon_running: daemon_status.is_some(),
        daemon_status,
        servers,
        in_use,
    };

    if args.json {
        println!("{}", serde_json::to_string_pretty(&report)?);
        return Ok(());
    }

    println!(
        "callwake doctor v{} (protocol v{})",
        report.binary_version, report.protocol_version
    );
    println!(
        "This binary:    {}",
        report.binary_path.as_deref().unwrap_or("unknown")
    );
    println!(
        "On PATH:        {}",
        describe_on_path(binary.as_deref(), on_path.as_deref())
    );
    println!("Platform:       {}/{}", report.platform, report.arch);
    println!("IPC endpoint:   {}", report.ipc_endpoint);
    println!("Log directory:  {}", report.log_dir);
    println!("Global config:  {}", report.global_config_path);
    for setting in &report.ignored_settings {
        println!("WARNING:        global config: {setting}, so it has no effect");
    }
    println!(
        "Daemon status:  {}",
        describe_daemon(report.daemon_status.as_ref(), binary.as_deref())
    );

    if let Some(warning) = &report.wsl2_mnt_warning {
        println!("WARNING:        {warning}");
    }

    println!("\nLanguage Servers:");
    let here = languages_here(&cwd);
    let is_here = |language: &str| here.contains(&language);
    let is_covered = |language: &String| {
        let mut installed = report.servers.iter().filter(|srv| srv.installed);
        installed.any(|srv| srv.languages.contains(language))
    };
    let mut others = Vec::new();
    for srv in &report.servers {
        let langs = srv.languages.join(",");
        let mut needed = srv.languages.iter().filter(|language| is_here(language));
        let is_needed = needed.any(|language| !is_covered(language));
        if let Some(path) = &srv.resolved_path {
            println!(
                "  [OK]      {:<28} ({:<21}) -> {} [{}]",
                srv.preset_id,
                langs,
                display_path(path),
                srv.source.map_or("unknown", |source| source.label())
            );
        } else if !is_needed {
            others.push(format!("{} ({langs})", srv.preset_id));
        } else {
            println!(
                "  [MISSING] {:<28} ({:<21}) -> {} not found; install: {}",
                srv.preset_id,
                langs,
                preset_by_id(&srv.preset_id)
                    .map_or_else(|| srv.binary_name.clone(), ServerPreset::searched_program),
                srv.install_hint
                    .as_deref()
                    .unwrap_or("see its documentation")
            );
        }
        if let Some(path) = &srv.ignored_path {
            println!(
                "            not run: {}; add the project to trusted_workspaces in the global config \
                 to use it",
                display_path(path)
            );
        }
    }

    if !others.is_empty() {
        println!(
            "  Not installed, and not needed here: {}",
            others.join(", ")
        );
    }

    println!("\nRuns for files in {}:", display_path(&cwd));
    let in_use = report.in_use.iter();
    for tool in in_use.filter(|tool| tool.path.is_some() || is_here(tool.language)) {
        let what = match (&tool.path, tool.source, &tool.problem) {
            (Some(path), Some(source), problem) => {
                let problem = problem.as_ref().map(|problem| format!("; {problem}"));
                format!(
                    "{} -> {} [{}]{}",
                    tool.name,
                    display_path(path),
                    source.label(),
                    problem.unwrap_or_default()
                )
            }
            (_, _, problem) => {
                format!("{}: {}", tool.name, problem.as_deref().unwrap_or("unknown"))
            }
        };
        let purpose = if tool.is_checker { ", for check" } else { "" };
        println!("  {:<10} {what}{purpose}", tool.language);
    }

    if let Some(latest) = passive_latest_version().await {
        if is_newer(&latest, crate::BINARY_VERSION) {
            println!("\nUpdate available: v{latest} (run 'callwake update')");
        }
    }

    Ok(())
}

/// Returns the names of the languages of the files in `dir`, both those for users and those in the
/// configuration.
fn languages_here(dir: &Path) -> Vec<&'static str> {
    let languages = latest_source_files(dir)
        .into_iter()
        .filter_map(|file| Some(Language::from_path(&file).ok()?.session_language()));
    languages
        .flat_map(|language| [language.display_name(), language.config_key()])
        .collect()
}

/// Tells whether clients that start `callwake` by its name get `this` binary.
fn describe_on_path(this: Option<&Path>, on_path: Option<&Path>) -> String {
    match on_path {
        None => "none, so clients need the full path as their command".to_string(),
        Some(found) if this.is_some_and(|this| is_same_file(this, found)) => {
            "this binary".to_string()
        }
        Some(found) => format!(
            "{} (another binary, which clients start by the name 'callwake')",
            display_path(found)
        ),
    }
}

/// Describes the running daemon, which may be another binary than `this`.
fn describe_daemon(status: Option<&Value>, this: Option<&Path>) -> String {
    let Some(status) = status else {
        return "stopped".to_string();
    };
    let text = |name: &str| status.get(name).and_then(Value::as_str);
    let version = text("binary_version").unwrap_or("?");
    // Versions before 0.8.0 do not tell.
    let Some(path) = text("binary_path") else {
        return format!("running, v{version}");
    };
    let is_this = this.is_some_and(|this| is_same_file(this, Path::new(path)));
    if is_this {
        format!("running, v{version}, this binary")
    } else {
        format!("running, v{version}, {path} (another binary, until 'callwake stop' ends it)")
    }
}

fn is_same_file(a: &Path, b: &Path) -> bool {
    a == b || matches!((a.canonicalize(), b.canonicalize()), (Ok(a), Ok(b)) if a == b)
}

async fn handle_check(args: CheckArgs) -> Result<ExitCode> {
    let backend = ToolBackend::cli();
    let started = Instant::now();
    let render = |summary: &DiagnosticsSummary| -> Result<String> {
        if args.json {
            return Ok(serde_json::to_string_pretty(summary)?);
        }
        let cwd = std::env::current_dir().ok();
        Ok(format_check_text(summary, cwd.as_deref()))
    };
    let fixed = if args.fix {
        let change = async {
            let target = resolve_target(args.path.clone()).await?;
            execute_fix_imports(&backend, &target).await
        };
        let Some(fixed) = unless_interrupted(Box::pin(change)).await? else {
            return Ok(ExitCode::FAILURE);
        };
        Some(fixed)
    } else {
        None
    };
    let (target, summary) = match run_check(&backend, &args).await {
        Ok(checked) => checked,
        Err(err) => {
            // The caller may only look at the output, which has to tell this from a result.
            println!("{}", render(&failed_check(args.path.as_deref(), &err))?);
            return Err(err);
        }
    };
    let mut output = render(&summary)?;
    if let Some(fixed) = &fixed {
        output = if args.json {
            let mut value = serde_json::to_value(&summary)?;
            value["imports"] = serde_json::to_value(fixed)?;
            serde_json::to_string_pretty(&value)?
        } else {
            format!("{}\n{output}", format_imports_text(fixed))
        };
    }
    println!("{output}");
    if summary.status != CheckStatus::Unavailable {
        record_tool_invocation(
            "check",
            Some(target.representative()),
            started.elapsed(),
            output.len() as u64 + 1,
        );
    }
    Ok(summary.status.exit_code())
}

async fn run_check(
    backend: &ToolBackend,
    args: &CheckArgs,
) -> Result<(CheckTarget, DiagnosticsSummary)> {
    let mut target = resolve_check_target(args.path.as_deref())?;
    target.with_hints = args.hints;
    if args.dependents {
        target = target.with_dependents().await;
    }
    let summary = execute_check_on(backend, &target).await?;
    Ok((target, summary))
}

async fn handle_impact(args: ImpactArgs) -> Result<ExitCode> {
    let backend = ToolBackend::cli();
    let started = Instant::now();
    let options = ImpactOptions {
        limit: args.limit,
        offset: args.offset,
        summary_only: args.summary_only,
        path_filter: split_patterns(&args.path_filter),
        exclude: split_patterns(&args.exclude),
    };
    let args = args.query;
    let summary = execute_impact(&backend, &args.file, &args.symbol, args.line, &options).await?;
    let output = if args.json {
        serde_json::to_string_pretty(&summary)?
    } else {
        format_impact_text(&summary)
    };
    record_tool_invocation(
        "impact",
        Some(&args.file),
        started.elapsed(),
        output.len() as u64 + 1,
    );
    Ok(print_result(&output, args.json, summary.indexing))
}

/// Waits for a tool that changes files. Returns `None` if the user stops it, which puts all files
/// back.
async fn unless_interrupted<T>(change: impl Future<Output = Result<T>>) -> Result<Option<T>> {
    tokio::select! {
        summary = change => summary.map(Some),
        _ = tokio::signal::ctrl_c() => {
            eprintln!("interrupted, all files are as before");
            Ok(None)
        }
    }
}

/// Returns the exit code of a tool that changes files. `status` tells how far that was checked.
fn change_exit_code(outcome: ChangeOutcome, status: Option<CheckStatus>) -> ExitCode {
    match (outcome, status) {
        (ChangeOutcome::Undone, _) => ExitCode::FAILURE,
        (_, None | Some(CheckStatus::Complete)) => ExitCode::SUCCESS,
        _ => ExitCode::from(EXIT_INCOMPLETE),
    }
}

async fn handle_move(args: MoveArgs) -> Result<ExitCode> {
    let backend = ToolBackend::cli();
    let started = Instant::now();
    let change = execute_move(&backend, &args.from, &args.to, args.dry_run);
    let Some(summary) = unless_interrupted(change).await? else {
        return Ok(ExitCode::FAILURE);
    };
    let output = if args.json {
        serde_json::to_string_pretty(&summary)?
    } else {
        format_move_text(&summary)
    };
    println!("{output}");
    let moved = match summary.outcome {
        ChangeOutcome::Done => &args.to,
        _ => &args.from,
    };
    record_tool_invocation(
        "move",
        Some(moved),
        started.elapsed(),
        output.len() as u64 + 1,
    );
    Ok(change_exit_code(summary.outcome, summary.status))
}

async fn handle_delete(args: DeleteArgs) -> Result<ExitCode> {
    let backend = ToolBackend::cli();
    let started = Instant::now();
    let (file, symbol) = (&args.file, &args.symbol);
    let change = execute_delete(&backend, file, symbol, args.line, args.dry_run);
    let Some(summary) = unless_interrupted(change).await? else {
        return Ok(ExitCode::FAILURE);
    };
    let output = if args.json {
        serde_json::to_string_pretty(&summary)?
    } else {
        format_delete_text(&summary)
    };
    println!("{output}");
    record_tool_invocation(
        "delete",
        Some(&args.file),
        started.elapsed(),
        output.len() as u64 + 1,
    );
    Ok(change_exit_code(summary.outcome, summary.status))
}

async fn handle_undo(args: UndoArgs) -> Result<ExitCode> {
    let started = Instant::now();
    let summary = execute_undo(args.dry_run).await?;
    let output = if args.json {
        serde_json::to_string_pretty(&summary)?
    } else {
        format_undo_text(&summary)
    };
    println!("{output}");
    record_tool_invocation("undo", None, started.elapsed(), output.len() as u64 + 1);
    Ok(ExitCode::SUCCESS)
}

async fn handle_map(args: MapArgs) -> Result<ExitCode> {
    let backend = ToolBackend::cli();
    let started = Instant::now();
    let summary = Box::pin(execute_map(&backend, &args.path)).await?;
    let output = if args.json {
        serde_json::to_string_pretty(&summary)?
    } else {
        format_map_text(&summary)
    };
    record_tool_invocation(
        "map",
        Some(&args.path),
        started.elapsed(),
        output.len() as u64 + 1,
    );
    Ok(print_result(&output, args.json, summary.indexing))
}

async fn handle_unused(args: UnusedArgs) -> Result<ExitCode> {
    let backend = ToolBackend::cli();
    let started = Instant::now();
    let summary = execute_unused(&backend, &args.path).await?;
    let output = if args.json {
        serde_json::to_string_pretty(&summary)?
    } else {
        format_unused_text(&summary)
    };
    println!("{output}");
    record_tool_invocation(
        "unused",
        Some(&args.path),
        started.elapsed(),
        output.len() as u64 + 1,
    );
    Ok(if summary.is_complete() {
        ExitCode::SUCCESS
    } else {
        ExitCode::from(EXIT_INCOMPLETE)
    })
}

async fn handle_rename(args: RenameArgs) -> Result<ExitCode> {
    let backend = ToolBackend::cli();
    let started = Instant::now();
    let rename = execute_rename(
        &backend,
        &args.file,
        &args.symbol,
        &args.new_name,
        args.line,
        args.dry_run,
    );
    let Some(summary) = unless_interrupted(rename).await? else {
        return Ok(ExitCode::FAILURE);
    };
    let output = if args.json {
        serde_json::to_string_pretty(&summary)?
    } else {
        format_rename_text(&summary)
    };
    println!("{output}");
    record_tool_invocation(
        "rename",
        Some(&args.file),
        started.elapsed(),
        output.len() as u64 + 1,
    );
    Ok(match (summary.outcome, summary.status) {
        (RenameOutcome::Undone, _) => ExitCode::FAILURE,
        (_, None | Some(CheckStatus::Complete)) => ExitCode::SUCCESS,
        _ => ExitCode::from(EXIT_INCOMPLETE),
    })
}

async fn handle_tests(args: TestsArgs) -> Result<ExitCode> {
    let started = Instant::now();
    let tests = execute_tests(&args.files, args.run).await?;
    let output = if args.json {
        serde_json::to_string_pretty(&tests)?
    } else {
        format_tests_text(&tests, args.run)
    };
    println!("{output}");
    record_tool_invocation(
        "tests",
        args.files.first().map(PathBuf::as_path),
        started.elapsed(),
        output.len() as u64 + 1,
    );
    Ok(match tests.outcome() {
        _ if !args.run || tests.test_files.is_empty() => ExitCode::SUCCESS,
        TestOutcome::Passed => ExitCode::SUCCESS,
        TestOutcome::Failed => ExitCode::FAILURE,
        TestOutcome::NotRun => ExitCode::from(EXIT_INCOMPLETE),
    })
}

async fn handle_review(args: ReviewArgs) -> Result<ExitCode> {
    let backend = ToolBackend::cli();
    let started = Instant::now();
    let review = execute_review(&backend, args.path.as_deref(), &args.base, args.run);
    let summary = Box::pin(review).await?;
    let output = if args.json {
        serde_json::to_string_pretty(&summary)?
    } else {
        format_review_text(&summary)
    };
    println!("{output}");
    record_tool_invocation(
        "review",
        summary.files.first().map(|file| Path::new(&file.path)),
        started.elapsed(),
        output.len() as u64 + 1,
    );
    Ok(if summary.has_failed() {
        ExitCode::FAILURE
    } else if summary.is_complete() {
        ExitCode::SUCCESS
    } else {
        ExitCode::from(EXIT_INCOMPLETE)
    })
}

async fn handle_context(args: ContextArgs) -> Result<ExitCode> {
    let backend = ToolBackend::cli();
    let started = Instant::now();
    let symbols = split_list(&args.symbols);
    let answers = context_of_all(&backend, &args.file, &symbols, args.line).await?;
    print_answers("context", Some(&args.file), started, args.json, &answers)
}

/// Prints the results for several names or files, and returns the matching exit code.
fn print_answers<T: Serialize>(
    tool: &str,
    file: Option<&Path>,
    started: Instant,
    json: bool,
    answers: &Answers<T>,
) -> Result<ExitCode> {
    let output = if json {
        answers.json()?
    } else {
        answers.text()
    };
    record_tool_invocation(tool, file, started.elapsed(), output.len() as u64 + 1);
    let code = print_result(&output, json, answers.is_indexing());
    Ok(if answers.has_failed() {
        ExitCode::FAILURE
    } else {
        code
    })
}

async fn handle_find(args: FindArgs) -> Result<ExitCode> {
    let backend = ToolBackend::cli();
    let started = Instant::now();
    let names = split_list(&args.names);
    let answers = find_all(&backend, &names, args.path.as_deref(), args.lines).await?;
    let first = answers.found().find_map(FindSummary::first_file);
    print_answers("find", first, started, args.json, &answers)
}

async fn handle_callers(args: CallersArgs) -> Result<ExitCode> {
    let backend = ToolBackend::cli();
    let started = Instant::now();
    let SymbolQueryArgs {
        file,
        symbol,
        line,
        json,
    } = args.query;
    let callers = execute_callers(&backend, &file, &symbol, line, args.depth);
    let summary = Box::pin(callers).await?;
    let output = if json {
        serde_json::to_string_pretty(&summary)?
    } else {
        format_callers_text(&summary)
    };
    record_tool_invocation(
        "callers",
        Some(&file),
        started.elapsed(),
        output.len() as u64 + 1,
    );
    Ok(print_result(&output, json, summary.indexing))
}

async fn handle_outline(args: OutlineArgs) -> Result<ExitCode> {
    let backend = ToolBackend::cli();
    let started = Instant::now();
    let files = split_paths(&args.files);
    let answers = outline_all(&backend, &files).await?;
    let first = files.first().map(PathBuf::as_path);
    print_answers("outline", first, started, args.json, &answers)
}

fn handle_stats(args: StatsArgs) -> Result<()> {
    if args.reset {
        let cleared = reset_default_ledger()?;
        if args.json {
            println!(
                "{}",
                serde_json::to_string_pretty(&cleared.into_snapshot())?
            );
        } else {
            println!("callwake stats ledger reset.");
        }
        return Ok(());
    }

    let snapshot = load_default_ledger()?.into_snapshot();
    if args.json {
        println!("{}", serde_json::to_string_pretty(&snapshot)?);
        return Ok(());
    }
    println!("{}", format_stats_table(&snapshot));
    Ok(())
}

async fn handle_bench(args: BenchArgs) -> Result<()> {
    let cwd = std::env::current_dir()?;
    let report = run_local_bench(&cwd).await?;
    if args.json {
        println!("{}", serde_json::to_string_pretty(&report)?);
        return Ok(());
    }
    println!("{}", format_bench_table(&report));
    Ok(())
}

fn handle_install(args: InstallArgs) -> Result<()> {
    if let Some(fmt) = args.print_config {
        let format = match fmt {
            PrintFormatArg::Json => PrintConfigFormat::Json,
            PrintFormatArg::Toml => PrintConfigFormat::Toml,
        };
        println!("{}", print_config_snippet(format));
        return Ok(());
    }

    let targets = match args.client {
        Some(ClientArg::Codex) => vec![ClientTarget::Codex],
        Some(ClientArg::Claude) => vec![ClientTarget::Claude],
        Some(ClientArg::Antigravity) => vec![ClientTarget::Antigravity],
        Some(ClientArg::Gemini) => vec![ClientTarget::Gemini],
        Some(ClientArg::Cursor) => vec![ClientTarget::Cursor],
        Some(ClientArg::VsCode) => vec![ClientTarget::VsCode],
        Some(ClientArg::All) => ClientTarget::ALL.to_vec(),
        None => {
            let home = resolve_home_dir(args.home.as_deref())?;
            detect_installed_clients(&home)
        }
    };

    let opts = InstallOptions {
        targets,
        dry_run: args.dry_run,
        uninstall: args.uninstall,
        with_rules: args.with_rules,
        with_hook: args.with_hook,
        no_shortcut: args.no_shortcut,
        home_dir: args.home,
    };

    let report = run_install_full(&opts)?;
    println!("{}", format_install_run_report(&report, args.dry_run));
    Ok(())
}

/// Checks for the WSL2 `/mnt/<drive>/` 9P filesystem performance pitfall.
pub fn detect_wsl2_mnt_pitfall(cwd: &std::path::Path) -> Option<String> {
    #[cfg(target_os = "linux")]
    {
        let proc_ver = std::fs::read_to_string("/proc/version").unwrap_or_default();
        let is_wsl = proc_ver.to_ascii_lowercase().contains("microsoft")
            || std::env::var_os("WSL_DISTRO_NAME").is_some();
        if is_wsl {
            return check_wsl_mnt_path(&cwd.to_string_lossy());
        }
        None
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = cwd;
        None
    }
}

/// Pure path evaluator for WSL2 `/mnt/<drive>/` detection (unit-testable on all OSes).
pub fn check_wsl_mnt_path(cwd_str: &str) -> Option<String> {
    if let Some(rest) = cwd_str.strip_prefix("/mnt/") {
        let mut chars = rest.chars();
        if let (Some(drive), Some('/')) = (chars.next(), chars.next()) {
            if drive.is_ascii_alphabetic() {
                return Some(format!(
                    "Running inside WSL2 on Windows-mounted path '{cwd_str}'. Cross-OS 9P I/O severely degrades LSP indexing and file watching; move the repository to the Linux filesystem (e.g., ~/projects) or run native Windows callwake.exe."
                ));
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_wsl2_mnt_c_pitfall() {
        assert!(check_wsl_mnt_path("/mnt/c/Users/alice/repo").is_some());
        assert!(check_wsl_mnt_path("/mnt/d/work/app").is_some());
        assert!(check_wsl_mnt_path("/home/alice/projects/callwake").is_none());
    }

    #[test]
    fn parses_ui_cli_flags_including_browser_and_no_open() {
        let default_ui = Cli::try_parse_from(["callwake", "ui"]).unwrap();
        match default_ui.command {
            Commands::Ui(args) => {
                assert_eq!(args.port, DEFAULT_UI_PORT);
                assert!(!args.no_open);
                assert!(!args.browser);
            }
            _ => panic!("expected Ui subcommand"),
        }

        let browser_ui =
            Cli::try_parse_from(["callwake", "ui", "--port", "8080", "--browser"]).unwrap();
        match browser_ui.command {
            Commands::Ui(args) => {
                assert_eq!(args.port, 8080);
                assert!(!args.no_open);
                assert!(args.browser);
            }
            _ => panic!("expected Ui subcommand"),
        }

        let no_open_ui =
            Cli::try_parse_from(["callwake", "ui", "--port", "0", "--no-open"]).unwrap();
        match no_open_ui.command {
            Commands::Ui(args) => {
                assert_eq!(args.port, 0);
                assert!(args.no_open);
                assert!(!args.browser);
            }
            _ => panic!("expected Ui subcommand"),
        }
    }

    #[test]
    fn parses_impact_options() {
        let parse = |args: &[&str]| {
            let args = [&["callwake", "impact", "a.py", "main"], args].concat();
            match Cli::try_parse_from(args).unwrap().command {
                Commands::Impact(args) => args,
                _ => panic!("expected Impact subcommand"),
            }
        };
        let args = parse(&[]);
        assert_eq!((args.limit, args.offset), (DEFAULT_IMPACT_LIMIT, 0));
        assert!(!args.summary_only && args.path_filter.is_empty());

        let args = parse(&[
            "--summary-only",
            "--exclude",
            "docs_src,tests",
            "--exclude",
            "*.md",
            "--path-filter",
            "app/",
            "--limit",
            "5",
            "--offset",
            "10",
            "--line",
            "3",
            "--json",
        ]);
        assert!(args.summary_only && args.query.json);
        assert_eq!(split_patterns(&args.exclude), ["docs_src", "tests", "*.md"]);
        assert_eq!(args.path_filter, ["app/"]);
        assert_eq!((args.limit, args.offset, args.query.line), (5, 10, Some(3)));
    }

    #[test]
    fn parses_update_and_stop_subcommands() {
        let parse = |args: &[&str]| Cli::try_parse_from(args).map(|cli| cli.command);

        assert!(matches!(
            parse(&["callwake", "update"]),
            Ok(Commands::Update(UpdateArgs { check: false }))
        ));
        assert!(matches!(
            parse(&["callwake", "update", "--check"]),
            Ok(Commands::Update(UpdateArgs { check: true }))
        ));
        assert!(matches!(
            parse(&["callwake", "status", "--json"]),
            Ok(Commands::Status(StatusArgs { json: true }))
        ));
        assert!(matches!(
            parse(&["callwake", "stop"]),
            Ok(Commands::Stop(StopArgs { json: false }))
        ));
        assert!(matches!(
            parse(&["callwake", "stop", "--json"]),
            Ok(Commands::Stop(StopArgs { json: true }))
        ));
        assert!(matches!(
            parse(&["callwake", "daemon", "--stop"]),
            Ok(Commands::Daemon(DaemonArgs { stop: true, .. }))
        ));
        assert!(parse(&["callwake", "update", "--force"]).is_err());
    }

    #[test]
    fn parses_install_cli_flags_including_dry_run_and_no_shortcut() {
        let dry = Cli::try_parse_from(["callwake", "install", "--dry-run"]).unwrap();
        match dry.command {
            Commands::Install(args) => {
                assert!(args.client.is_none());
                assert!(args.dry_run);
                assert!(!args.no_shortcut);
            }
            _ => panic!("expected Install subcommand"),
        }

        let no_sc = Cli::try_parse_from(["callwake", "install", "--no-shortcut"]).unwrap();
        match no_sc.command {
            Commands::Install(args) => {
                assert!(!args.dry_run);
                assert!(args.no_shortcut);
            }
            _ => panic!("expected Install subcommand"),
        }
    }
}
