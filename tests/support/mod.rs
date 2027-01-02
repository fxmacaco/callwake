//! Shared parts of the end-to-end suites that run against a scripted language server.
//!
//! The daemon starts language servers as child processes, so a test binary plays both roles:
//! it is installed under the names of real servers in a directory on the `PATH`, and when
//! started with `--stdio` it speaks LSP instead of running tests. That needs no external
//! runtime and behaves the same on every platform, but requires a custom `main`
//! (`harness = false`).

// Every suite uses a different subset.
#![allow(dead_code)]
#![allow(unsafe_code, reason = "tests signal the processes they started")]

use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{ChildStdin, ChildStdout, Command, ExitCode, Output, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use callwake::daemon::logger::FileLogger;
use callwake::daemon::server::{DaemonConfig, DaemonState};
use callwake::ipc::{IpcRequest, IpcResponse};
use callwake::lsp::diagnostics::DiagnosticsSummary;
use callwake::lsp::settle::WaitLimits;
use callwake::lsp::uri::display_path;
use serde_json::{json, Value};
use tempfile::TempDir;

/// Runs `tests` like the default harness would, or the language server if started as one.
pub fn run(tests: &[(&'static str, fn())]) -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if let Some(trace) = std::env::var_os("CALLWAKE_TEST_TRACE") {
        // Installed under the name of a program that must not be run.
        let this = std::env::current_exe().expect("test binary path");
        if this.file_stem().is_some_and(|name| name == "cargo") {
            fs::write(trace, args.join(" ")).expect("write trace");
            return ExitCode::FAILURE;
        }
    }
    if args == ["--start-daemon"] {
        // This binary also stands in for the daemon, to see what a real one is given.
        let this = std::env::current_exe().expect("test binary path");
        #[cfg(windows)]
        callwake::ipc::windows::spawn_detached_daemon(&this).expect("start daemon");
        #[cfg(unix)]
        callwake::ipc::unix::spawn_detached_daemon(&this).expect("start daemon");
        return ExitCode::SUCCESS;
    }
    if args == ["daemon", "--foreground"] {
        let dump = std::env::var_os("CALLWAKE_TEST_DUMP").expect("dump file");
        // Readers never see a part of it.
        let unfinished = Path::new(&dump).with_extension("tmp");
        fs::write(&unfinished, environment()).expect("write environment");
        fs::rename(unfinished, dump).expect("publish environment");
        return ExitCode::SUCCESS;
    }
    if args.iter().any(|arg| arg == "--version") {
        // Asked of `rust-analyzer` to tell it from an unusable `rustup` proxy.
        if let Some(dump) = std::env::var_os("CALLWAKE_TEST_DUMP") {
            fs::write(dump, environment()).expect("write environment");
        }
        println!("fake-server 1.0.0");
        return ExitCode::SUCCESS;
    }
    if args.iter().any(|arg| arg == "--stdio") {
        fake_server::run();
        return ExitCode::SUCCESS;
    }
    if let [mode, heartbeat] = args.as_slice() {
        if mode == "--helper" {
            fake_server::run_helper(Path::new(heartbeat));
            return ExitCode::SUCCESS;
        }
    }
    if args.iter().any(|arg| arg == "--list") {
        for (name, _) in tests {
            println!("{name}: test");
        }
        return ExitCode::SUCCESS;
    }

    // Honor `cargo test <filter>`. Other harness flags have no meaning here, but the
    // separate values some of them take must not be mistaken for a filter.
    const FLAGS_WITH_VALUE: &[&str] = &[
        "--test-threads",
        "--skip",
        "--format",
        "--color",
        "--logfile",
    ];
    let mut previous = "";
    let mut filter = None;
    for arg in &args {
        if !arg.starts_with('-') && !FLAGS_WITH_VALUE.contains(&previous) {
            filter = Some(arg);
        }
        previous = arg;
    }
    let _installation = install_servers();
    launch_once();
    let running: Vec<_> = tests
        .iter()
        .filter(|(name, _)| filter.is_none_or(|f| name.contains(f.as_str())))
        .map(|&(name, test)| {
            let thread = std::thread::Builder::new()
                .name(name.to_string())
                .spawn(test)
                .expect("spawn test thread");
            (name, thread)
        })
        .collect();

    println!("\nrunning {} tests", running.len());
    let mut failed = 0;
    for (name, thread) in running {
        let passed = thread.join().is_ok();
        println!("test {name} ... {}", if passed { "ok" } else { "FAILED" });
        failed += usize::from(!passed);
    }
    if failed > 0 {
        println!("\ntest result: FAILED. {failed} failed\n");
        return ExitCode::FAILURE;
    }
    println!("\ntest result: ok. 0 failed\n");
    ExitCode::SUCCESS
}

/// Virus scanners may hold up the first start of a new program for many seconds, which would count
/// as time that a server takes.
fn launch_once() {
    let this = std::env::current_exe().expect("test binary path");
    for program in [this.as_path(), Path::new(env!("CARGO_BIN_EXE_callwake"))] {
        let output = Command::new(program).arg("--version").output();
        assert!(output.expect("launch").status.success());
    }
}

/// The environment of this process, one variable per line.
fn environment() -> String {
    std::env::vars_os()
        .map(|(name, value)| format!("{}={}\n", name.to_string_lossy(), value.to_string_lossy()))
        .collect()
}

/// Puts the scripted server on the `PATH` like a globally installed one, and hides the
/// configuration of the user. Both end with the returned directory.
fn install_servers() -> TempDir {
    let dir = TempDir::new().expect("create installation");
    let bin = dir.path().join("bin");
    for name in ["vtsls", "pyright-langserver", "clangd"] {
        install_server(&bin, name, None);
    }
    let config = dir.path().join("config");
    fs::create_dir_all(&config).expect("create config dir");
    let own_path = std::env::var_os("PATH").unwrap_or_default();
    let path = std::iter::once(bin).chain(std::env::split_paths(&own_path));
    // No other thread is running yet that could read the environment.
    std::env::set_var("PATH", std::env::join_paths(path).expect("join PATH"));
    std::env::set_var("APPDATA", &config);
    std::env::set_var("XDG_CONFIG_HOME", &config);
    dir
}

/// Installs a launcher for this binary, which adds the argument that not all servers are
/// started with. It first creates the file `trace`, if any, to show that it was run.
pub fn install_server(bin: &Path, name: &str, trace: Option<&Path>) -> PathBuf {
    fs::create_dir_all(bin).expect("create bin dir");
    let this = std::env::current_exe().expect("test binary path");
    #[cfg(windows)]
    {
        let trace = trace.map_or(String::new(), |path| {
            format!("@echo x> \"{}\"\r\n", display_path(path))
        });
        let path = bin.join(name).with_extension("cmd");
        let launcher = format!("{trace}@\"{}\" --stdio %*\r\n", this.display());
        fs::write(&path, launcher).expect("install server");
        path
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let trace = trace.map_or(String::new(), |path| {
            format!("echo x > '{}'\n", path.display())
        });
        let path = bin.join(name);
        let launcher = format!(
            "#!/bin/sh\n{trace}exec '{}' --stdio \"$@\"\n",
            this.display()
        );
        fs::write(&path, launcher).expect("install server");
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).expect("make executable");
        path
    }
}

// --- Fixtures ----------------------------------------------------------------

/// Temporary project whose language server is this test binary.
pub struct Workspace {
    /// Contains the workspace and, next to it, whatever must not be a part of it.
    dir: Arc<TempDir>,
    root: PathBuf,
}

impl Workspace {
    /// TypeScript project checked with `vtsls`.
    pub fn new(behavior: &str) -> Self {
        let workspace = Self::empty(behavior);
        workspace.write("tsconfig.json", "{}\n");
        // Select the fake explicitly in case the user prefers another server.
        workspace.write(
            "callwake.toml",
            "[servers.typescript]\npreset = \"vtsls\"\n",
        );
        workspace
    }

    /// TypeScript project checked with TypeScript 7 itself, which is in the returned directory.
    pub fn native_typescript() -> (Self, PathBuf) {
        let workspace = Self::empty("native");
        workspace.write("tsconfig.json", "{}\n");
        workspace.write("callwake.toml", "[servers.typescript]\npreset = \"tsc\"\n");
        let package = workspace.outside("typescript");
        let bin = package.join("bin");
        install_server(&bin, "tsc", None);
        let manifest = "{ \"name\": \"typescript\", \"version\": \"7.1.2\" }";
        fs::write(package.join("package.json"), manifest).expect("write manifest");
        (workspace, bin)
    }

    /// Python project checked with `pyright`.
    pub fn python(behavior: &str) -> Self {
        let workspace = Self::empty(behavior);
        workspace.write("pyproject.toml", "[project]\nname = \"demo\"\n");
        workspace.write("callwake.toml", "[servers.python]\npreset = \"pyright\"\n");
        workspace
    }

    /// C++ project checked with `clangd`.
    pub fn cpp(behavior: &str) -> Self {
        let workspace = Self::empty(behavior);
        workspace.write("compile_flags.txt", "-std=c++17\n");
        workspace.write("callwake.toml", "[servers.cpp]\npreset = \"clangd\"\n");
        workspace
    }

    /// Rust project. Its server is in the returned directory, where nothing looks for it.
    pub fn rust(behavior: &str) -> (Self, PathBuf) {
        let workspace = Self::empty(behavior);
        workspace.write("Cargo.toml", "[package]\nname = \"demo\"\n");
        workspace.write(
            "callwake.toml",
            "[servers.rust]\npreset = \"rust-analyzer\"\n",
        );
        let bin = workspace.outside("tools");
        install_server(&bin, "rust-analyzer", None);
        (workspace, bin)
    }

    /// Rust package `demo` with the crate `base` beside it, for the real Cargo. While it is
    /// compiled, `base` is already done. The test can hold that up with `hold` and make it fail
    /// with `fail-build`, and finds a line in `compiler-runs` for each time.
    pub fn cargo() -> Self {
        let workspace = Self::empty("");
        let package = |name: &str| {
            format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n")
        };
        let base = "base = { path = \"base\" }\n";
        let manifest = format!(
            "{}[workspace]\n[dependencies]\n{base}[build-dependencies]\n{base}",
            package("demo")
        );
        workspace.write("Cargo.toml", &manifest);
        workspace.write("base/Cargo.toml", &package("base"));
        workspace.write("base/src/lib.rs", "pub fn rate() -> u32 {\n    1\n}\n");
        workspace.write("src/lib.rs", "");
        let script = r#"
            use std::{env, fs, io::Write, path::Path, thread, time::Duration};
            fn append(file: &Path, text: &str) {
                let file = fs::File::options().create(true).append(true).open(file);
                file.unwrap().write_all(text.as_bytes()).unwrap();
            }
            fn main() {
                // Does not exist, so that Cargo never skips this.
                println!("cargo:rerun-if-changed=missing");
                let state = Path::new(STATE);
                let vars = env::vars_os().map(|(name, value)| format!("{}={}\n", name.to_string_lossy(), value.to_string_lossy()));
                fs::write(state.join("environment"), vars.collect::<String>()).unwrap();
                append(&state.join("compiler-runs"), "run\n");
                while state.join("hold").exists() {
                    append(&state.join("heartbeat"), "x");
                    thread::sleep(Duration::from_millis(20));
                }
                assert!(!state.join("fail-build").exists(), "the test wants it to fail");
            }
        "#;
        let state = fake_server::state_dir(workspace.root());
        let state = format!("{:?}", display_path(&state).to_string());
        workspace.write("build.rs", &script.replace("STATE", &state));
        workspace
    }

    /// How often `demo` was compiled.
    pub fn compiler_runs(&self) -> usize {
        self.state("compiler-runs").lines().count()
    }

    /// Project without anything that tells its language.
    pub fn empty(behavior: &str) -> Self {
        let dir = TempDir::new().expect("create workspace");
        let root = dir.path().join("workspace");
        Self::at(Arc::new(dir), &root, behavior)
    }

    fn at(dir: Arc<TempDir>, root: &Path, behavior: &str) -> Self {
        fs::create_dir_all(root).expect("create root");
        let root = fs::canonicalize(root).expect("canonicalize workspace");
        let workspace = Self { dir, root };
        fs::create_dir_all(fake_server::state_dir(workspace.root())).expect("create state dir");
        workspace.set_state("behavior", behavior);
        workspace
    }

    /// Turns this TypeScript project into a git repository, and adds a linked worktree of it at
    /// `path`, like `git worktree add` does.
    pub fn add_worktree(&self, path: &Path, behavior: &str) -> Self {
        let name = path.file_name().expect("worktree name");
        let git_dir = self.root().join(".git");
        let linked = git_dir.join("worktrees").join(name);
        fs::create_dir_all(&linked).expect("create git dir");
        for dir in [&git_dir, &linked] {
            fs::write(dir.join("HEAD"), "ref: refs/heads/main\n").expect("write HEAD");
        }
        let worktree = Self::at(Arc::clone(&self.dir), path, behavior);
        worktree.write(".git", &format!("gitdir: {}\n", display_path(&linked)));
        worktree.write("tsconfig.json", "{}\n");
        worktree.write(
            "callwake.toml",
            "[servers.typescript]\npreset = \"vtsls\"\n",
        );
        worktree
    }

    /// Returns a path next to the workspace.
    pub fn outside(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn write(&self, name: &str, content: &str) -> PathBuf {
        let path = self.root().join(name);
        fs::create_dir_all(path.parent().expect("parent")).expect("create directory");
        fs::write(&path, content).expect("write workspace file");
        path
    }

    pub fn set_state(&self, name: &str, content: &str) {
        fs::write(fake_server::state_dir(self.root()).join(name), content).expect("write state");
    }

    pub fn signal(&self, name: &str) {
        self.set_state(name, "");
    }

    pub fn state(&self, name: &str) -> String {
        fs::read_to_string(fake_server::state_dir(self.root()).join(name)).unwrap_or_default()
    }

    pub fn clear_signal(&self, name: &str) {
        fs::remove_file(fake_server::state_dir(self.root()).join(name)).expect("clear signal");
    }

    /// Counts how often any server instance received `method`.
    pub fn count(&self, method: &str) -> usize {
        self.state("received")
            .lines()
            .filter(|line| *line == method)
            .count()
    }

    /// Returns true while the helper process of a `starts-helper` server or a compiler that is held
    /// up is running.
    pub fn helper_is_running(&self) -> bool {
        let beats = self.state("heartbeat").len();
        std::thread::sleep(Duration::from_millis(500));
        self.state("heartbeat").len() > beats
    }

    /// Asserts how often `method` was received, after waiting for the server to get there.
    ///
    /// Needed for notifications that no later response depends on: the daemon does not wait
    /// until the server has read them.
    #[track_caller]
    pub fn expect_notified(&self, method: &str, times: usize) {
        wait_until(method, || self.count(method) >= times);
        assert_eq!(self.count(method), times, "{method}");
    }
}

/// In-process daemon, which allows shorter limits than the installed binary.
pub struct Daemon {
    pub runtime: tokio::runtime::Runtime,
    pub state: Arc<DaemonState>,
}

impl Daemon {
    pub fn new() -> Self {
        Self::with_config(DaemonConfig::default())
    }

    /// Uses a shorter limit for loading a project.
    pub fn with_cold_start(limit: Duration) -> Self {
        Self::with_config(DaemonConfig {
            wait_limits: WaitLimits {
                cold_start: Some(limit),
                ..WaitLimits::default()
            },
            ..DaemonConfig::default()
        })
    }

    pub fn with_config(config: DaemonConfig) -> Self {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("build runtime");
        let (state, _shutdown) = DaemonState::new(config, FileLogger::noop());
        Self { runtime, state }
    }

    pub fn request(&self, method: &str, params: Value) -> IpcResponse {
        let response = self.start(method, params);
        self.runtime.block_on(response).expect("request task")
    }

    /// Sends a request in the background. Aborting the returned task cancels it.
    pub fn start(&self, method: &str, params: Value) -> tokio::task::JoinHandle<IpcResponse> {
        self.start_from(None, method, params)
    }

    /// Sends a request in the background as a client with the given `PATH`. The directory of the
    /// file is the workspace unless `params` name another one.
    pub fn start_from(
        &self,
        client_path: Option<&Path>,
        method: &str,
        mut params: Value,
    ) -> tokio::task::JoinHandle<IpcResponse> {
        let dir = params["file"].as_str().and_then(|f| Path::new(f).parent());
        if let Some(dir) = dir.map(Path::to_path_buf) {
            if params["workspace_root"].is_null() {
                params["workspace_root"] = json!(dir);
            }
        }
        self.start_exactly(client_path, method, params)
    }

    /// Like [`Self::start_from`], but sends `params` as they are.
    pub fn start_exactly(
        &self,
        client_path: Option<&Path>,
        method: &str,
        params: Value,
    ) -> tokio::task::JoinHandle<IpcResponse> {
        self.send(IpcRequest {
            client_path: client_path.map(|path| path.display().to_string()),
            ..IpcRequest::new(1, method, params)
        })
    }

    /// Sends a request about `file` in the background, after `change` has added what else a client
    /// may say in it.
    pub fn start_as(
        &self,
        method: &str,
        file: &Path,
        change: impl FnOnce(&mut IpcRequest),
    ) -> tokio::task::JoinHandle<IpcResponse> {
        let params = json!({ "file": file, "workspace_root": file.parent() });
        let mut request = IpcRequest::new(1, method, params);
        change(&mut request);
        self.send(request)
    }

    fn send(&self, request: IpcRequest) -> tokio::task::JoinHandle<IpcResponse> {
        let state = Arc::clone(&self.state);
        self.runtime
            .spawn(async move { state.handle_rpc(request).await })
    }

    pub fn start_check(&self, file: &Path) -> tokio::task::JoinHandle<IpcResponse> {
        self.start("lsp/check", json!({ "file": file }))
    }

    pub fn expect_ok(&self, method: &str, params: Value) -> Value {
        let response = self.request(method, params);
        assert!(response.error.is_none(), "{method} failed: {response:?}");
        response.result.expect("result")
    }

    pub fn check(&self, file: &Path) -> DiagnosticsSummary {
        let result = self.expect_ok("lsp/check", json!({ "file": file }));
        serde_json::from_value(result).expect("diagnostics summary")
    }

    pub fn check_workspace(&self, file: &Path) -> DiagnosticsSummary {
        let params = json!({ "file": file, "workspace_wide": true });
        let result = self.expect_ok("lsp/check", params);
        serde_json::from_value(result).expect("diagnostics summary")
    }

    /// What a daemon does every 5 seconds.
    pub fn enforce_limits(&self) {
        self.runtime.block_on(self.state.run_watchdog_tick());
    }

    pub fn server_pids(&self) -> Vec<u32> {
        let status = self.expect_ok("daemon/status", json!({}));
        status["active_workspaces"]
            .as_array()
            .expect("active workspaces")
            .iter()
            .map(|ws| ws["pid"].as_u64().expect("pid") as u32)
            .collect()
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        self.runtime.block_on(self.state.shutdown_all_sessions());
    }
}

/// Runs the hook like Claude Code does, which writes the event to stdin.
pub fn run_claude_hook(mut command: Command, event: &str) -> Output {
    let mut child = command
        .stdin(Stdio::piped())
        .spawn()
        .expect("spawn callwake hook");
    let mut stdin = child.stdin.take().expect("stdin");
    // The hook may end before it has read everything.
    let _ = stdin.write_all(event.as_bytes());
    drop(stdin);
    child.wait_with_output().expect("wait for the hook")
}

pub fn edit_of(file: &Path) -> String {
    json!({
        "session_id": "s",
        "hook_event_name": "PostToolUse",
        "tool_name": "Edit",
        "tool_input": { "file_path": file, "old_string": "a", "new_string": "b" },
        "tool_response": { "filePath": file },
    })
    .to_string()
}

/// Returns what the model gets to read. Claude Code ignores everything but JSON with code 0.
#[track_caller]
pub fn context_of(hook: &Output) -> String {
    assert_eq!(hook.status.code(), Some(0), "{hook:?}");
    assert!(hook.stderr.is_empty(), "{hook:?}");
    let answer: Value = serde_json::from_slice(&hook.stdout).expect("JSON answer");
    let output = &answer["hookSpecificOutput"];
    assert_eq!(output["hookEventName"], "PostToolUse", "{answer}");
    let context = output["additionalContext"].as_str().expect("context");
    context.to_string()
}

/// Runs the real binary against a background daemon private to this test.
pub struct Cli {
    pub home: TempDir,
    root: PathBuf,
    indexing_timeout_secs: u64,
}

impl Cli {
    pub fn new(workspace: &Workspace) -> Self {
        Self::with_indexing_timeout(workspace, 60)
    }

    pub fn with_indexing_timeout(workspace: &Workspace, secs: u64) -> Self {
        Self {
            home: TempDir::new().expect("create home"),
            root: workspace.root().to_path_buf(),
            indexing_timeout_secs: secs,
        }
    }

    pub fn command(&self, args: &[&str]) -> Command {
        let home = self.home.path();
        // The IPC endpoint is derived from the user name on Windows and from the runtime
        // directory on Unix.
        let user = format!("callwake-{}", home.display());
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_callwake"));
        cmd.args(args)
            .current_dir(&self.root)
            .env("USERNAME", &user)
            .env("USER", &user)
            .env("CALLWAKE_STATS_PATH", home.join("stats.json"))
            // No test depends on the network, or leaves a request behind.
            .env("CALLWAKE_NO_UPDATE_CHECK", "1")
            .env(
                "CALLWAKE_INDEXING_TIMEOUT_SECS",
                self.indexing_timeout_secs.to_string(),
            )
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        for dir in ["HOME", "XDG_RUNTIME_DIR", "LOCALAPPDATA", "APPDATA"] {
            cmd.env(dir, home);
        }
        for dir in ["XDG_CONFIG_HOME", "XDG_CACHE_HOME"] {
            cmd.env_remove(dir);
        }
        // The toolchains are in the home directory of the user.
        for (name, dir) in [("RUSTUP_HOME", ".rustup"), ("CARGO_HOME", ".cargo")] {
            if let (None, Some(home)) = (std::env::var_os(name), std::env::var_os("HOME")) {
                cmd.env(name, Path::new(&home).join(dir));
            }
        }
        cmd
    }

    /// Writes the global configuration of the user.
    pub fn configure(&self, config: &str) {
        let dir = if cfg!(windows) {
            "callwake"
        } else {
            ".config/callwake"
        };
        let dir = self.home.path().join(dir);
        fs::create_dir_all(&dir).expect("create config dir");
        fs::write(dir.join("config.toml"), config).expect("write config");
    }

    pub fn trust(&self, workspace: &Path) {
        let workspace = display_path(workspace);
        self.configure(&format!(
            "[security]\ntrusted_workspaces = ['{workspace}']\n"
        ));
    }

    pub fn spawn(&self, args: &[&str]) -> std::process::Child {
        self.command(args).spawn().expect("spawn callwake")
    }

    pub fn run(&self, args: &[&str]) -> Output {
        self.command(args).output().expect("run callwake")
    }

    /// Checks with a server that only pushes, which cannot tell that a report is the last one.
    #[track_caller]
    pub fn expect_partial_check(&self, file: &str) {
        let check = self.run(&["check", file]);
        assert_eq!(check.status.code(), Some(3), "{check:?}");
    }

    pub fn status(&self) -> Value {
        let out = self.run(&["daemon", "--status", "--json"]);
        serde_json::from_slice(&out.stdout).expect("status JSON")
    }

    pub fn active_workspaces(&self) -> Vec<Value> {
        self.status()["status"]["active_workspaces"]
            .as_array()
            .expect("daemon running")
            .clone()
    }

    #[cfg(unix)]
    pub fn daemon_pid(&self) -> Option<libc::pid_t> {
        let pid = self.status()["status"]["pid"].as_u64()?;
        libc::pid_t::try_from(pid).ok()
    }
}

impl Drop for Cli {
    fn drop(&mut self) {
        let _ = self.command(&["stop"]).output();
    }
}

/// `callwake mcp` child process driven over its standard streams.
pub struct Mcp {
    child: std::process::Child,
    pub stdin: Option<ChildStdin>,
    pub stdout: BufReader<ChildStdout>,
}

impl Mcp {
    pub fn start(cli: &Cli) -> Self {
        Self::start_with(cli.command(&["mcp"]))
    }

    /// Runs `command`, which may have another directory or environment than those of its `Cli`.
    pub fn start_with(mut command: Command) -> Self {
        let mut child = command
            .stdin(Stdio::piped())
            .spawn()
            .expect("spawn callwake mcp");
        Self {
            stdin: child.stdin.take(),
            stdout: BufReader::new(child.stdout.take().expect("stdout")),
            child,
        }
    }

    pub fn send(&mut self, mut message: Value) {
        message["jsonrpc"] = json!("2.0");
        let stdin = self.stdin.as_mut().expect("open stdin");
        writeln!(stdin, "{message}").expect("send message");
    }

    pub fn receive(&mut self) -> Value {
        let mut line = String::new();
        self.stdout.read_line(&mut line).expect("read response");
        serde_json::from_str(&line).expect("JSON response")
    }

    /// Calls a tool and returns without waiting for the answer.
    pub fn call(&mut self, id: &str, tool: &str, arguments: Value) {
        self.send(json!({
            "id": id,
            "method": "tools/call",
            "params": { "name": tool, "arguments": arguments }
        }));
    }

    pub fn expect_check(&mut self, diagnostic: &str) {
        self.send(json!({
            "id": 1,
            "method": "tools/call",
            "params": { "name": "check", "arguments": { "path": "main.ts" } }
        }));
        let response = self.receive();
        let text = response["result"]["content"][0]["text"].to_string();
        assert!(text.contains(diagnostic), "{response}");
    }

    pub fn finish(mut self) {
        drop(self.stdin.take());
        assert!(self.child.wait().expect("wait for mcp").success());
    }
}

impl Drop for Mcp {
    /// Calls in progress would be repeated on a daemon that nobody stops after the test.
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

pub fn messages(summary: &DiagnosticsSummary) -> Vec<&str> {
    summary
        .diagnostics
        .iter()
        .map(|d| d.message.as_str())
        .collect()
}

/// Polls until `done`. The limit only catches hangs: a busy machine can take many seconds to
/// launch a test binary that was just built.
pub fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(60);
    while !done() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(25));
    }
}

pub fn kill_process(pid: u32) {
    #[cfg(windows)]
    callwake::ipc::windows::terminate_process_tree(pid);
    #[cfg(unix)]
    {
        let pid = libc::pid_t::try_from(pid).expect("valid pid");
        // SAFETY: signals a language server started by this test.
        assert_eq!(unsafe { libc::kill(pid, libc::SIGKILL) }, 0);
    }
    // Termination is asynchronous; let the operating system finish it.
    std::thread::sleep(Duration::from_millis(300));
}

/// Kills `pid` but none of its child processes, like a crash.
pub fn crash_process(pid: u32) {
    #[cfg(windows)]
    {
        let killed = Command::new("taskkill")
            .args(["/F", "/PID", &pid.to_string()])
            .output()
            .expect("run taskkill");
        assert!(killed.status.success(), "{killed:?}");
    }
    #[cfg(unix)]
    kill_process(pid);
}

// --- Fake language server ----------------------------------------------------

pub mod fake_server {
    use super::*;

    pub const PUSH_DELAY: Duration = Duration::from_millis(350);

    /// Script and log of the server. The daemon does not watch `node_modules`.
    pub fn state_dir(root: &Path) -> PathBuf {
        root.join("node_modules").join(".fake-server")
    }

    pub fn run() {
        let state = state_dir(&std::env::current_dir().expect("server working directory"));
        let behavior = fs::read_to_string(state.join("behavior")).expect("server behavior");
        fs::write(state.join("environment"), environment()).expect("write environment");
        let mut received = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(state.join("received"))
            .expect("open message log");
        let mut server = FakeServer {
            behavior,
            state,
            instance: 0,
            pulls: 0,
            held: Vec::new(),
        };

        let mut stdin = BufReader::new(std::io::stdin());
        while let Some(message) = read_message(&mut stdin) {
            // Only requests and notifications carry a method.
            let Some(method) = message["method"].as_str() else {
                server.append("responses", &message["result"].to_string());
                continue;
            };
            received
                .write_all(format!("{method}\n").as_bytes())
                .expect("log message");
            if method == "exit" {
                return;
            }
            server.handle(method, &message);
        }
        if server.behavior == "ignores-eof" {
            std::thread::sleep(Duration::from_secs(60));
        }
    }

    /// Child process of a `starts-helper` server. Reports as long as it is alive, and cannot be
    /// ended by asking for it.
    pub fn run_helper(heartbeat: &Path) {
        #[cfg(unix)]
        // SAFETY: ignores a signal, without a handler that could do anything wrong.
        unsafe {
            libc::signal(libc::SIGTERM, libc::SIG_IGN);
        }
        let deadline = Instant::now() + Duration::from_secs(120);
        while Instant::now() < deadline {
            let mut file = fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(heartbeat)
                .expect("open heartbeat");
            file.write_all(b".").expect("write heartbeat");
            drop(file);
            std::thread::sleep(Duration::from_millis(25));
        }
    }

    struct FakeServer {
        behavior: String,
        state: PathBuf,
        /// One-based count of servers started in this workspace so far.
        instance: usize,
        pulls: usize,
        /// Requests that get no answer until the server is told to stop.
        held: Vec<Value>,
    }

    impl FakeServer {
        fn append(&self, log: &str, line: &str) {
            let mut file = fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(self.state.join(log))
                .expect("open log");
            file.write_all(format!("{line}\n").as_bytes())
                .expect("write log");
        }

        /// Blocks until the test creates the state file `name`.
        fn await_signal(&self, name: &str) {
            let deadline = Instant::now() + Duration::from_secs(60);
            while !self.state.join(name).exists() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(10));
            }
        }

        fn handle(&mut self, method: &str, message: &Value) {
            let id = &message["id"];
            let document = &message["params"]["textDocument"];
            let uri = document["uri"].as_str().unwrap_or_default();
            let version = document["version"].as_i64();

            if let Some((_, name)) = uri.rsplit_once('/') {
                let language = document["languageId"].as_str().unwrap_or_default();
                let entry = format!("{method} {name} {language}");
                self.append("documents", entry.trim_end());
            }

            // Like real servers, which reject what they have not finished.
            if self.behavior == "rejects-at-shutdown" {
                if self.instance == 1 && self.state.join(method.replace('/', "-")).exists() {
                    self.held.push(id.clone());
                    return;
                }
                if method == "shutdown" {
                    for id in self.held.drain(..) {
                        let error = json!({ "code": -32800, "message": "cancelled by shutdown" });
                        send(&json!({ "jsonrpc": "2.0", "id": id, "error": error }));
                    }
                }
            }

            match method {
                "initialize" if self.state.join("fail-start").exists() => {
                    self.await_signal("exit-now");
                    std::process::exit(1);
                }
                "initialize" => {
                    fs::write(self.state.join("pid"), std::process::id().to_string())
                        .expect("write pid");
                    if self.behavior == "slow-start" {
                        self.await_signal("finish-start");
                    }
                    if self.behavior == "starts-helper" {
                        let this = std::env::current_exe().expect("test binary path");
                        let mut helper = Command::new(this)
                            .arg("--helper")
                            .arg(self.state.join("heartbeat"))
                            .stdin(Stdio::null())
                            .stdout(Stdio::null())
                            .stderr(Stdio::null())
                            .spawn()
                            .expect("start helper");
                        std::thread::spawn(move || helper.wait());
                    }
                    self.instance = fs::read_to_string(self.state.join("received"))
                        .expect("read message log")
                        .lines()
                        .filter(|line| *line == "initialize")
                        .count();
                    let pull = matches!(
                        self.behavior.as_str(),
                        "native"
                            | "indexing"
                            | "hybrid"
                            | "rejects-pull"
                            | "refreshes"
                            | "refreshes-in-flight"
                            | "rechecks"
                            | "analyzes-text"
                            | "rejects-at-shutdown"
                    );
                    respond(
                        id,
                        json!({
                            "serverInfo": { "name": "fake-server", "version": "7.1.2" },
                            "capabilities": {
                                "textDocumentSync": 1,
                                "workspace": (self.behavior == "analyzes-text").then(|| json!({
                                    "fileOperations": { "willRename": { "filters": [] } }
                                })),
                                "executeCommandProvider": (self.behavior == "reads-once")
                                    .then(|| json!({ "commands": ["typescript.tsserverRequest"] })),
                                "diagnosticProvider": pull.then(|| json!({
                                    "interFileDependencies": true,
                                    "workspaceDiagnostics": false
                                }))
                            }
                        }),
                    );
                }
                "initialized" if self.behavior == "asks-configuration" => send(&json!({
                    "jsonrpc": "2.0",
                    "id": "configuration",
                    "method": "workspace/configuration",
                    "params": { "items": [
                        { "section": "formattingOptions" },
                        { "section": "vtsls.autoUseWorkspaceTsdk" },
                        { "section": "unknown" }
                    ]}
                })),
                // Leaves whatever comes next in the pipe.
                "initialized" if self.behavior == "stops-reading" && self.instance == 1 => {
                    hang();
                }
                "initialized" if self.behavior == "reads-late" => self.await_signal("go-on"),
                // Nothing waits for what it is loading.
                "initialized" if self.behavior == "native" => progress("begin"),
                "initialized" => self.start_loading(),
                "textDocument/didOpen" | "textDocument/didChange" => {
                    self.report(uri, version);
                }
                "workspace/executeCommand" => {
                    let body = self.answer_tsserver_request(&message["params"]["arguments"]);
                    respond(id, json!({ "body": body }));
                }
                "textDocument/diagnostic" if self.behavior == "rejects-pull" => send(&json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "error": { "code": -32601, "message": "unhandled method" }
                })),
                // Answers the first pull too early and announces so, after or before the answer.
                "textDocument/diagnostic" if self.behavior.starts_with("refreshes") => {
                    self.pulls += 1;
                    if self.pulls == 1 {
                        let early = json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": { "kind": "full", "resultId": "early", "items": [] }
                        });
                        let refresh = json!({
                            "jsonrpc": "2.0",
                            "id": "refresh",
                            "method": "workspace/diagnostic/refresh"
                        });
                        // At once, because nobody waits for an announcement after an answer.
                        if self.behavior == "refreshes" {
                            send_all(&[&early, &refresh]);
                        } else {
                            send_all(&[&refresh, &early]);
                        }
                        return;
                    }
                    let previous = &message["params"]["previousResultId"];
                    let text = format!("pull {} after {previous}", self.pulls);
                    respond(id, json!({ "kind": "full", "items": [diagnostic(&text)] }));
                }
                // Withdraws its report while the compiler runs again, and announces the end of
                // that run just before the results.
                "textDocument/diagnostic" if self.behavior == "rechecks" => {
                    self.pulls += 1;
                    if self.pulls == 2 {
                        progress("begin");
                        notify(
                            "textDocument/publishDiagnostics",
                            json!({ "uri": uri, "diagnostics": [] }),
                        );
                        let uri = uri.to_string();
                        std::thread::spawn(move || {
                            std::thread::sleep(PUSH_DELAY);
                            progress("end");
                            std::thread::sleep(Duration::from_millis(10));
                            publish(&uri, None, "second run");
                        });
                    }
                    respond(id, json!({ "kind": "full", "items": [] }));
                }
                "textDocument/diagnostic"
                    if matches!(self.behavior.as_str(), "analyzes-text" | "native") =>
                {
                    let (_, name) = uri.rsplit_once('/').expect("document URI");
                    let items: Vec<Value> = self
                        .errors()
                        .into_iter()
                        .filter(|(file, _)| file == name)
                        .map(|(_, message)| diagnostic(&message))
                        .chain(self.unused_import(name))
                        .collect();
                    respond(id, json!({ "kind": "full", "items": items }));
                    self.pulls += 1;
                    if self.behavior == "native" && self.pulls == 1 {
                        self.report_config(uri);
                    }
                }
                "textDocument/codeAction" => {
                    let context = &message["params"]["context"];
                    respond(id, self.import_actions(uri, context));
                }
                "textDocument/diagnostic" if self.behavior == "rejects-at-shutdown" => {
                    let text = format!("pulled from server {}", self.instance);
                    respond(id, json!({ "kind": "full", "items": [diagnostic(&text)] }));
                }
                "textDocument/diagnostic" => {
                    respond(id, json!({ "kind": "full", "items": [] }));
                }
                // Finds out only now that there are more projects to search.
                "textDocument/references" if self.behavior == "loads-on-demand" => {
                    let first = !self.loaded();
                    if first {
                        progress("begin");
                    }
                    respond(id, self.references(uri));
                    if first {
                        self.signal_loaded();
                        progress("end");
                    }
                }
                // Finds the name in all files but those that say that they are unknown.
                "textDocument/rename" if self.behavior == "analyzes-text" => {
                    let (folder, _) = uri.rsplit_once('/').expect("document URI");
                    let new_name = &message["params"]["newName"];
                    let changes: Vec<Value> = self
                        .files_with("price")
                        .into_iter()
                        .filter(|name| !self.files_with("unknown").contains(name))
                        .map(|name| {
                            let text = fs::read_to_string(self.root().join(&name)).expect("read");
                            let edits: Vec<Value> = text
                                .lines()
                                .enumerate()
                                .flat_map(|(line, text)| {
                                    let places = text.match_indices("price");
                                    places.map(move |(at, _)| (line, at))
                                })
                                .map(|(line, at)| {
                                    json!({
                                        "range": {
                                            "start": { "line": line, "character": at },
                                            "end": { "line": line, "character": at + 5 }
                                        },
                                        "newText": new_name
                                    })
                                })
                                .collect();
                            let uri = format!("{folder}/{name}");
                            json!({
                                "textDocument": { "uri": uri, "version": null },
                                "edits": edits
                            })
                        })
                        .collect();
                    respond(id, json!({ "documentChanges": changes }));
                }
                "textDocument/documentSymbol" if self.behavior == "analyzes-text" => {
                    let functions = self.functions(uri).into_iter();
                    let symbols: Vec<Value> = functions
                        .map(|(name, first, last, at)| {
                            json!({
                                "name": name,
                                "kind": 12,
                                "range": {
                                    "start": { "line": first, "character": 0 },
                                    "end": { "line": last, "character": 1 }
                                },
                                "selectionRange": place(first, at, name.len())
                            })
                        })
                        .collect();
                    respond(id, json!(symbols));
                }
                "textDocument/references" | "textDocument/definition"
                    if self.behavior == "analyzes-text" =>
                {
                    let found = self.places_of(uri, &message["params"]["position"]);
                    let all = method == "textDocument/references";
                    let found: Vec<Value> = found
                        .into_iter()
                        .filter(|(is_definition, _)| all || *is_definition)
                        .map(|(_, location)| location)
                        .collect();
                    respond(id, json!(found));
                }
                // Changes the paths in the imports of the files next to it.
                "workspace/willRenameFiles" => {
                    let file = &message["params"]["files"][0];
                    let module = |uri: &Value| {
                        let (_, name) = uri.as_str().expect("URI").rsplit_once('/').expect("path");
                        format!("'./{}'", name.trim_end_matches(".ts"))
                    };
                    let (old, new) = (module(&file["oldUri"]), module(&file["newUri"]));
                    let old_uri = file["oldUri"].as_str().expect("URI");
                    let (folder, _) = old_uri.rsplit_once('/').expect("path");
                    let mut changes = serde_json::Map::new();
                    for name in self.files_with(&old) {
                        let edits: Vec<Value> = self
                            .occurrences(&name, &old)
                            .into_iter()
                            .map(|(line, at)| {
                                json!({ "range": place(line, at, old.len()), "newText": new })
                            })
                            .collect();
                        changes.insert(format!("{folder}/{name}"), json!(edits));
                    }
                    respond(id, json!({ "changes": changes }));
                }
                "textDocument/references" if self.loads() => respond(id, self.references(uri)),
                "textDocument/hover" if self.behavior == "rejects-at-shutdown" => {
                    let contents = format!("hover from server {}", self.instance);
                    respond(id, json!({ "contents": contents }));
                }
                "textDocument/documentSymbol" | "textDocument/references"
                    if self.behavior == "rejects-at-shutdown" =>
                {
                    let mut found = json!({
                        "name": "a",
                        "kind": 12,
                        "range": range(0),
                        "selectionRange": range(0)
                    });
                    if method == "textDocument/references" {
                        found = json!({ "uri": uri, "range": range(0) });
                    }
                    respond(id, json!([found]));
                }
                "textDocument/references" | "textDocument/definition"
                    if self.behavior == "points-elsewhere" =>
                {
                    let elsewhere = fs::read_to_string(self.state.join("elsewhere"));
                    let uri = elsewhere.expect("read URI");
                    respond(id, json!([{ "uri": uri, "range": range(0) }]));
                }
                "textDocument/documentSymbol" if self.loads() => {
                    let symbol = json!({
                        "name": "shared",
                        "kind": 12,
                        "range": range(0),
                        "selectionRange": range(0)
                    });
                    let symbols = if self.loaded() { vec![symbol] } else { vec![] };
                    respond(id, json!(symbols));
                }
                "textDocument/documentSymbol" if self.behavior == "crash-once" => {
                    if self.instance == 1 {
                        std::process::exit(1);
                    }
                    respond(id, json!([]));
                }
                "textDocument/documentSymbol"
                    if self.behavior == "hangs-once" && self.instance == 1 =>
                {
                    hang();
                }
                // Goes on with other messages.
                "textDocument/documentSymbol" if self.behavior == "ignores-symbols" => {}
                "textDocument/documentSymbol" if self.behavior == "slow-symbols" => {
                    self.await_signal("finish-symbols");
                    respond(id, json!([]));
                }
                _ if !id.is_null() => respond(id, Value::Null),
                _ => {}
            }
        }

        /// Like `tsserver` when its file watchers miss a change: goes on with the content of
        /// `rates.ts` that it read first, until it is asked to read the file again. An error in
        /// there is one of every file.
        fn answer_tsserver_request(&self, arguments: &Value) -> Value {
            let root = self.state.ancestors().nth(2).expect("workspace root");
            let known = self.state.join("known-rates");
            let request = arguments[0].as_str().unwrap_or_default();
            let file = arguments[1]["file"].as_str().unwrap_or_default();
            if request == "configure" {
                let is_prompt = &arguments[1]["watchOptions"]["synchronousWatchDirectory"];
                assert_eq!(is_prompt, true, "{arguments}");
                return Value::Null;
            }
            if !known.exists() || (request == "reload" && file.ends_with("/rates.ts")) {
                fs::copy(root.join("rates.ts"), &known).expect("read rates.ts");
            }
            let text = fs::read_to_string(&known).expect("known content");
            match request {
                "status" => json!({ "version": "5.9.2" }),
                "projectInfo" => json!({ "languageServiceDisabled": false }),
                "reload" => json!({ "reloadFinished": true }),
                "semanticDiagnosticsSync" if text.contains("broken") => json!([{
                    "start": { "line": 1, "offset": 1 },
                    "end": { "line": 1, "offset": 2 },
                    "category": "error",
                    "text": "rates.ts is broken"
                }]),
                _ => json!([]),
            }
        }

        /// Like TypeScript 7: reports on the configuration once, a moment after the first answer.
        fn report_config(&self, uri: &str) {
            let root = self.state.ancestors().nth(2).expect("workspace root");
            let text = fs::read_to_string(root.join("tsconfig.json")).expect("read tsconfig.json");
            let (folder, _) = uri.rsplit_once('/').expect("document URI");
            std::thread::sleep(Duration::from_millis(20));
            let problem = diagnostic("Unknown compiler option 'strikt'.");
            let problems: Vec<Value> = text
                .contains("strikt")
                .then_some(problem)
                .into_iter()
                .collect();
            notify(
                "textDocument/publishDiagnostics",
                json!({ "uri": format!("{folder}/tsconfig.json"), "diagnostics": problems }),
            );
        }

        /// The files in the workspace that contain the word `broken` or use `tax` without an import,
        /// and what is wrong.
        fn errors(&self) -> Vec<(String, String)> {
            let broken = self.files_with("broken").into_iter();
            let mut errors: Vec<_> = broken
                .map(|name| (name.clone(), format!("{name} is broken")))
                .collect();
            for name in self.files_with("tax();") {
                if !self.files_with("{ tax }").contains(&name) {
                    errors.push((name, "Cannot find name 'tax'.".to_string()));
                }
            }
            errors
        }

        /// The hint for a file with an import of `unused`.
        fn unused_import(&self, name: &str) -> Option<Value> {
            let text = fs::read_to_string(self.root().join(name)).ok()?;
            let is_import = |line: &str| line.starts_with("import { unused }");
            let line = text.lines().position(is_import)?;
            let mut hint = diagnostic("'unused' is declared but its value is never read.");
            hint["severity"] = json!(4);
            hint["range"]["start"]["line"] = json!(line);
            hint["range"]["end"]["line"] = json!(line);
            Some(hint)
        }

        /// Offers an import from each file with a function `tax`, the removal of what is not used,
        /// and what nobody has asked for.
        fn import_actions(&self, uri: &str, context: &Value) -> Value {
            let action = |start: u64, end: u64, text: &str| {
                let at = |line: u64| json!({ "line": line, "character": 0 });
                let range = json!({ "start": at(start), "end": at(end) });
                let edits = json!([{ "range": range, "newText": text }]);
                json!({ "title": "Change it", "edit": { "changes": { uri: edits } } })
            };
            if context["only"][0] == "source.removeUnusedImports" {
                let (_, name) = uri.rsplit_once('/').expect("document URI");
                let hint = self.unused_import(name);
                let line = hint.and_then(|hint| hint["range"]["start"]["line"].as_u64());
                let removal = line.map(|line| action(line, line + 1, ""));
                return Value::Array(removal.into_iter().collect());
            }
            let message = context["diagnostics"][0]["message"].as_str();
            if !message.is_some_and(|message| message.contains("'tax'")) {
                return json!([]);
            }
            let mut actions = vec![action(0, 0, "declare function tax();\n")];
            for name in self.files_with("export function tax") {
                let module = name.trim_end_matches(".ts");
                actions.push(action(
                    0,
                    0,
                    &format!("import {{ tax }} from './{module}';\n"),
                ));
            }
            Value::Array(actions)
        }

        fn root(&self) -> &Path {
            self.state.ancestors().nth(2).expect("workspace root")
        }

        /// The source files directly in the workspace that contain `word`.
        fn files_with(&self, word: &str) -> Vec<String> {
            let mut found: Vec<_> = fs::read_dir(self.root())
                .expect("list workspace")
                .filter_map(|entry| {
                    let entry = entry.ok()?;
                    let name = entry.file_name().into_string().ok()?;
                    let text = fs::read_to_string(entry.path()).ok()?;
                    let extensions = [".rs", ".ts", ".fluff"];
                    let is_source = extensions.iter().any(|end| name.ends_with(end));
                    (is_source && text.contains(word)).then_some(name)
                })
                .collect();
            found.sort();
            found
        }

        /// Where `word` is in a file, as pairs of line and column.
        fn occurrences(&self, name: &str, word: &str) -> Vec<(usize, usize)> {
            let text = fs::read_to_string(self.root().join(name)).expect("read");
            let mut found = Vec::new();
            for (line, text) in text.lines().enumerate() {
                let places = text.match_indices(word);
                found.extend(places.map(|(at, _)| (line, at)));
            }
            found
        }

        /// The functions of a document with their first and last lines, and where the names start.
        fn functions(&self, uri: &str) -> Vec<(String, usize, usize, usize)> {
            let (_, file) = uri.rsplit_once('/').expect("document URI");
            let text = fs::read_to_string(self.root().join(file)).expect("read");
            let lines: Vec<&str> = text.lines().collect();
            let mut found = Vec::new();
            for (first, line) in lines.iter().enumerate() {
                let Some((before, rest)) = line.split_once("function ") else {
                    continue;
                };
                let (name, _) = rest.split_once('(').expect("function");
                let end = lines[first..].iter().position(|line| line.ends_with('}'));
                let last = first + end.expect("end of function");
                found.push((name.to_string(), first, last, before.len() + 9));
            }
            found
        }

        /// The places of the name at `position` in the files next to the document, and whether it
        /// is defined there.
        fn places_of(&self, uri: &str, position: &Value) -> Vec<(bool, Value)> {
            let (folder, file) = uri.rsplit_once('/').expect("document URI");
            let text = fs::read_to_string(self.root().join(file)).expect("read");
            let number = |name: &str| position[name].as_u64().expect("position") as usize;
            let line = text.lines().nth(number("line")).unwrap_or_default();
            let is_word = |char: char| char.is_alphanumeric() || char == '_';
            let (before, after) = line.split_at(number("character"));
            let start = before.rfind(|char| !is_word(char)).map_or(0, |at| at + 1);
            let end = after.find(|char| !is_word(char)).unwrap_or(after.len());
            let word = &line[start..before.len() + end];
            let mut found = Vec::new();
            for name in self.files_with(word) {
                let text = fs::read_to_string(self.root().join(&name)).expect("read");
                let lines: Vec<&str> = text.lines().collect();
                for (line, at) in self.occurrences(&name, word) {
                    let (before, after) = lines[line].split_at(at);
                    let is_whole =
                        !before.ends_with(is_word) && !after[word.len()..].starts_with(is_word);
                    let is_comment = before.contains("//") || before.contains(";;");
                    if is_whole && !is_comment {
                        let uri = format!("{folder}/{name}");
                        let location = json!({ "uri": uri, "range": place(line, at, word.len()) });
                        found.push((before.ends_with("function "), location));
                    }
                }
            }
            found
        }

        /// Whether the server knows only part of the project until it has loaded it.
        fn loads(&self) -> bool {
            self.behavior.starts_with("loads")
        }

        fn loaded(&self) -> bool {
            self.state.join("loaded").exists()
        }

        fn signal_loaded(&self) {
            fs::write(self.state.join("loaded"), "").expect("write state");
        }

        /// Announces that a project is being loaded in the way of the server being imitated,
        /// and the end of it once the test creates `finish-indexing`.
        fn start_loading(&self) {
            if !matches!(self.behavior.as_str(), "indexing" | "loads") {
                return;
            }
            let root = self.state.ancestors().nth(2).expect("workspace root");
            let status = |quiescent: bool| {
                let params = json!({ "health": "ok", "quiescent": quiescent });
                notify("experimental/serverStatus", params);
            };
            let is_rust = root.join("Cargo.toml").exists();
            let is_python = root.join("pyproject.toml").exists();
            if is_rust {
                status(false);
                // A phase that ends is not the end of loading.
                progress("begin");
                progress("end");
            } else if !is_python {
                progress("begin");
            }

            let waiting = Self {
                behavior: self.behavior.clone(),
                state: self.state.clone(),
                instance: self.instance,
                pulls: self.pulls,
                held: Vec::new(),
            };
            std::thread::spawn(move || {
                waiting.await_signal("finish-indexing");
                waiting.signal_loaded();
                if is_rust {
                    status(true);
                } else if is_python {
                    let message = json!({ "type": 3, "message": "Found 3 source files" });
                    notify("window/logMessage", message);
                } else {
                    progress("end");
                }
            });
        }

        /// The definition and, once the project is loaded, its uses in other files.
        fn references(&self, uri: &str) -> Value {
            let (folder, _) = uri.rsplit_once('/').expect("document URI");
            let mut found = vec![json!({ "uri": uri, "range": range(0) })];
            if self.loaded() {
                for (file, line) in [("tests/uses", 3), ("src/uses", 1), ("src/uses", 2)] {
                    let uri = format!("{folder}/{file}");
                    found.push(json!({ "uri": uri, "range": range(line) }));
                }
            }
            json!(found)
        }

        fn report(&self, uri: &str, version: Option<i64>) {
            let (folder, name) = uri.rsplit_once('/').expect("document URI");
            match self.behavior.as_str() {
                "indexing" | "refreshes" | "refreshes-in-flight" | "analyzes-text" => {}
                // Takes its time, and answers nothing until it is done.
                "mentions-only-errors" => {
                    std::thread::sleep(PUSH_DELAY);
                    let config = fs::read_to_string(self.root().join("fluff.conf"));
                    if config.is_ok_and(|config| config.contains("broken")) {
                        // Says so to the user, and looks at nothing.
                        let message = "fluff.conf is broken\nand nothing is looked at";
                        notify(
                            "window/showMessage",
                            json!({ "type": 1, "message": message }),
                        );
                        return;
                    }
                    for (file, message) in self.errors() {
                        if file == name {
                            publish(uri, version, &message);
                        }
                    }
                }
                // Says everything once, whether the document stays open or not.
                "mentions-only-news" => {
                    let said = fs::read_to_string(self.state.join("said")).unwrap_or_default();
                    let text = fs::read_to_string(self.root().join(name)).unwrap_or_default();
                    if text.contains("broken") && !said.contains(name) {
                        self.append("said", name);
                        publish(uri, version, &format!("{name} is broken"));
                    }
                }
                // Like a server that has not got to the file yet.
                "loads" | "native" => {}
                "rejects-at-shutdown" => {}
                "reads-once" => notify(
                    "textDocument/publishDiagnostics",
                    json!({ "uri": uri, "diagnostics": [] }),
                ),
                "hybrid" => {
                    publish(uri, None, "borrow of moved value");
                    publish(&format!("{folder}/sibling.ts"), None, "sibling error");
                    publish("file:///outside/lib.d.ts", None, "outside error");
                }
                "delayed" if version > Some(1) => {
                    // A late report on the previous version must not be mistaken for news.
                    publish(uri, Some(1), "version 1");
                    let uri = uri.to_string();
                    std::thread::spawn(move || {
                        std::thread::sleep(PUSH_DELAY);
                        let text = format!("version {}", version.unwrap_or_default());
                        publish(&uri, version, &text);
                    });
                }
                "delayed" => publish(uri, version, "version 1"),
                // Like Pyright: publishes what it knew before under the new version, and only
                // then announces that it is not done.
                "analyzes-in-slices" => {
                    let version = version.unwrap_or_default();
                    publish(uri, Some(version), &format!("stale version {version}"));
                    send(&json!({
                        "jsonrpc": "2.0",
                        "id": "progress",
                        "method": "window/workDoneProgress/create",
                        "params": { "token": "analysis" }
                    }));
                    let uri = uri.to_string();
                    let is_stuck = self.state.join("stuck").exists();
                    std::thread::spawn(move || {
                        let progress = |kind: &str| {
                            let value = json!({ "kind": kind, "title": "" });
                            notify("$/progress", json!({ "token": "analysis", "value": value }));
                        };
                        std::thread::sleep(Duration::from_millis(20));
                        progress("begin");
                        if !is_stuck {
                            std::thread::sleep(PUSH_DELAY);
                            publish(&uri, Some(version), &format!("version {version}"));
                            progress("end");
                        }
                    });
                }
                // Like `clangd` on a busy machine, where the thread that reads the headers again
                // only wakes up after the first report and the word that there is nothing to do.
                "reads-headers-late" => {
                    let (uri, version) = (uri.to_string(), version.unwrap_or_default());
                    let status = {
                        let uri = uri.clone();
                        move |state: &str| {
                            let params = json!({ "uri": uri, "state": state });
                            notify("textDocument/clangd.fileStatus", params);
                        }
                    };
                    if version > 1 {
                        publish(&uri, Some(version), "old headers");
                        status("idle");
                    }
                    std::thread::spawn(move || {
                        std::thread::sleep(Duration::from_millis(100));
                        status("parsing includes");
                        publish(&uri, Some(version), &format!("version {version}"));
                        status("idle");
                    });
                }
                _ => publish(
                    uri,
                    version,
                    &format!("{name} from server {}", self.instance),
                ),
            }
        }
    }

    /// Runs without doing anything, like a server in a deadlock.
    fn hang() {
        std::thread::sleep(Duration::from_secs(300));
    }

    fn progress(kind: &str) {
        notify(
            "$/progress",
            json!({ "token": "index", "value": { "kind": kind, "title": "Indexing" } }),
        );
    }

    fn publish(uri: &str, version: Option<i64>, message: &str) {
        let mut params = json!({ "uri": uri, "diagnostics": [diagnostic(message)] });
        if let Some(version) = version {
            params["version"] = json!(version);
        }
        notify("textDocument/publishDiagnostics", params);
    }

    fn range(line: u32) -> Value {
        json!({
            "start": { "line": line, "character": 0 },
            "end": { "line": line, "character": 6 }
        })
    }

    fn place(line: usize, at: usize, len: usize) -> Value {
        json!({
            "start": { "line": line, "character": at },
            "end": { "line": line, "character": at + len }
        })
    }

    fn diagnostic(message: &str) -> Value {
        json!({
            "range": range(0),
            "severity": 1,
            "code": "E0382",
            "source": "fake",
            "message": message
        })
    }

    fn notify(method: &str, params: Value) {
        send(&json!({ "jsonrpc": "2.0", "method": method, "params": params }));
    }

    fn respond(id: &Value, result: Value) {
        send(&json!({ "jsonrpc": "2.0", "id": id, "result": result }));
    }

    fn send(message: &Value) {
        send_all(&[message]);
    }

    fn send_all(messages: &[&Value]) {
        let frames = messages.iter().map(|message| {
            let body = message.to_string();
            format!("Content-Length: {}\r\n\r\n{body}", body.len())
        });
        let mut stdout = std::io::stdout().lock();
        // The daemon may already be gone, in which case the server is about to stop too.
        let _ = stdout.write_all(frames.collect::<String>().as_bytes());
        let _ = stdout.flush();
    }

    fn read_message(input: &mut impl BufRead) -> Option<Value> {
        let mut length = 0;
        loop {
            let mut line = String::new();
            if input.read_line(&mut line).ok()? == 0 {
                return None;
            }
            match line.trim_end().split_once(": ") {
                Some(("Content-Length", value)) => length = value.parse().ok()?,
                Some(_) => {}
                None => break,
            }
        }
        let mut body = vec![0; length];
        input.read_exact(&mut body).ok()?;
        serde_json::from_slice(&body).ok()
    }
}
