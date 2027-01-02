//! End-to-end tests of what `check` and `hook` claim about their own results.
//!
//! See `support` for how the scripted server works. How the results compare to real compilers
//! is the subject of `scripts/truth-harness.mjs`.

mod support;

use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{ExitCode, Output, Stdio};
use std::time::{Duration, Instant};

use callwake::lsp::diagnostics::DiagnosticsSummary;
use callwake::lsp::verdict::CheckStatus;
use callwake::tools::check::format_check_text;
use serde_json::{json, Value};
use support::{
    context_of, edit_of, install_server, run_claude_hook, wait_until, Cli, Daemon, Mcp, Workspace,
};
use tempfile::TempDir;

const TESTS: &[(&str, fn())] = &[
    (
        "an_error_is_found_and_its_correction_as_well",
        an_error_is_found_and_its_correction_as_well,
    ),
    (
        "running_compiler_is_partial_and_never_clean",
        running_compiler_is_partial_and_never_clean,
    ),
    (
        "concurrent_checks_share_a_compiler_run",
        concurrent_checks_share_a_compiler_run,
    ),
    (
        "stopped_daemon_ends_the_compiler",
        stopped_daemon_ends_the_compiler,
    ),
    (
        "broken_project_is_unavailable",
        broken_project_is_unavailable,
    ),
    (
        "failed_build_script_is_partial",
        failed_build_script_is_partial,
    ),
    (
        "broken_callers_make_the_result_partial",
        broken_callers_make_the_result_partial,
    ),
    (
        "edits_during_a_compiler_run_are_never_called_clean",
        edits_during_a_compiler_run_are_never_called_clean,
    ),
    (
        "files_outside_of_every_crate_are_partial",
        files_outside_of_every_crate_are_partial,
    ),
    (
        "directories_are_only_complete_if_every_file_was_compiled",
        directories_are_only_complete_if_every_file_was_compiled,
    ),
    (
        "errors_elsewhere_do_not_hide_a_failed_build_script",
        errors_elsewhere_do_not_hide_a_failed_build_script,
    ),
    (
        "mistakes_in_the_configuration_of_any_package_are_reported",
        mistakes_in_the_configuration_of_any_package_are_reported,
    ),
    (
        "only_the_package_of_the_file_is_compiled",
        only_the_package_of_the_file_is_compiled,
    ),
    (
        "variables_of_the_client_reach_the_compiler",
        variables_of_the_client_reach_the_compiler,
    ),
    (
        "directory_check_covers_every_file",
        directory_check_covers_every_file,
    ),
    (
        "edited_tsconfig_restarts_the_server",
        edited_tsconfig_restarts_the_server,
    ),
    (
        "closed_files_are_read_again_after_an_edit",
        closed_files_are_read_again_after_an_edit,
    ),
    (
        "native_typescript_reports_on_files_and_configuration",
        native_typescript_reports_on_files_and_configuration,
    ),
    (
        "installed_packages_restart_the_server",
        installed_packages_restart_the_server,
    ),
    #[cfg(unix)]
    (
        "socket_path_that_is_too_long_is_reported",
        socket_path_that_is_too_long_is_reported,
    ),
    (
        "hook_states_its_status_on_every_outcome",
        hook_states_its_status_on_every_outcome,
    ),
    (
        "hook_does_not_wait_longer_than_told",
        hook_does_not_wait_longer_than_told,
    ),
    (
        "claude_gets_the_result_as_context",
        claude_gets_the_result_as_context,
    ),
    (
        "claude_hook_only_speaks_about_files_it_can_check",
        claude_hook_only_speaks_about_files_it_can_check,
    ),
    (
        "claude_does_not_finish_with_errors_in_files_that_depend_on_its_edits",
        claude_does_not_finish_with_errors_in_files_that_depend_on_its_edits,
    ),
    (
        "claude_is_held_back_for_files_written_by_commands_too",
        claude_is_held_back_for_files_written_by_commands_too,
    ),
    (
        "claude_is_only_held_back_for_errors_that_it_has_caused",
        claude_is_only_held_back_for_errors_that_it_has_caused,
    ),
    (
        "claude_gets_an_outline_before_it_reads_a_long_file",
        claude_gets_an_outline_before_it_reads_a_long_file,
    ),
    (
        "rename_changes_all_files_and_nothing_else",
        rename_changes_all_files_and_nothing_else,
    ),
    (
        "added_languages_work_with_the_server_of_the_user",
        added_languages_work_with_the_server_of_the_user,
    ),
    (
        "silence_only_means_something_if_the_user_says_so",
        silence_only_means_something_if_the_user_says_so,
    ),
    (
        "errors_are_not_forgotten_when_documents_are_closed",
        errors_are_not_forgotten_when_documents_are_closed,
    ),
    (
        "servers_of_added_languages_have_to_be_there",
        servers_of_added_languages_have_to_be_there,
    ),
    (
        "rename_that_breaks_something_is_undone",
        rename_that_breaks_something_is_undone,
    ),
    (
        "moving_a_file_updates_its_imports",
        moving_a_file_updates_its_imports,
    ),
    ("only_unused_code_is_deleted", only_unused_code_is_deleted),
    (
        "code_is_found_by_its_name_and_its_users",
        code_is_found_by_its_name_and_its_users,
    ),
    (
        "one_call_can_ask_for_several_names_and_files",
        one_call_can_ask_for_several_names_and_files,
    ),
    (
        "the_last_changes_can_be_taken_back",
        the_last_changes_can_be_taken_back,
    ),
    (
        "imports_are_only_corrected_if_that_is_clear_and_right",
        imports_are_only_corrected_if_that_is_clear_and_right,
    ),
    (
        "review_tells_what_uncommitted_changes_do",
        review_tells_what_uncommitted_changes_do,
    ),
    (
        "affected_tests_are_named_and_only_run_in_trusted_projects",
        affected_tests_are_named_and_only_run_in_trusted_projects,
    ),
    (
        "claude_is_told_once_that_files_cannot_be_checked",
        claude_is_told_once_that_files_cannot_be_checked,
    ),
    (
        "setup_changes_nothing_without_consent",
        setup_changes_nothing_without_consent,
    ),
    (
        "trust_is_only_given_when_named",
        trust_is_only_given_when_named,
    ),
    (
        "dependents_are_checked_on_request",
        dependents_are_checked_on_request,
    ),
    (
        "claude_hook_also_covers_the_project_of_the_session",
        claude_hook_also_covers_the_project_of_the_session,
    ),
    (
        "failed_checks_state_that_nothing_was_checked",
        failed_checks_state_that_nothing_was_checked,
    ),
];

fn main() -> ExitCode {
    support::run(TESTS)
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

type Task = tokio::task::JoinHandle<callwake::ipc::IpcResponse>;

/// Starts a check of `file`, or of the whole workspace next to it.
fn start_check(daemon: &Daemon, workspace: &Workspace, file: &str, whole: bool) -> Task {
    let root = workspace.root();
    let params = json!({
        "file": root.join(file),
        "workspace_root": root,
        "workspace_wide": whole,
        "directory": whole.then_some(root),
        "files": [root.join(file)],
    });
    daemon.start_exactly(None, "lsp/check", params)
}

fn finish(daemon: &Daemon, task: Task) -> DiagnosticsSummary {
    let response = daemon.runtime.block_on(task).expect("request task");
    let result = response.result.as_ref();
    let result = result.unwrap_or_else(|| panic!("{response:?}"));
    serde_json::from_value(result.clone()).expect("summary")
}

fn an_error_is_found_and_its_correction_as_well() {
    let workspace = Workspace::cargo();
    let daemon = Daemon::new();
    for round in 0..2 {
        // Only the borrow checker finds this.
        let text = format!(
            "pub fn moved(text: String) -> usize {{\n    drop(text);\n    text.len() + {round}\n}}\n"
        );
        workspace.write("src/lib.rs", &text);
        let found = finish(
            &daemon,
            start_check(&daemon, &workspace, "src/lib.rs", false),
        );
        assert_eq!(found.status, CheckStatus::Complete, "{found:?}");
        assert_eq!(found.package.as_deref(), Some("demo"));
        let error = &found.diagnostics[0];
        assert_eq!(error.code.as_deref(), Some("E0382"));
        assert_eq!(
            (error.range.start.line, error.range.start.character),
            (2, 4)
        );

        workspace.write(
            "src/lib.rs",
            &text.replace("drop(text)", "drop(text.clone())"),
        );
        let fixed = finish(
            &daemon,
            start_check(&daemon, &workspace, "src/lib.rs", false),
        );
        assert_eq!(fixed.status, CheckStatus::Complete, "{fixed:?}");
        assert!(!fixed.indexing && fixed.diagnostics.is_empty(), "{fixed:?}");
    }
    // No language server is needed for this.
    assert!(daemon.server_pids().is_empty());
}

fn running_compiler_is_partial_and_never_clean() {
    let workspace = Workspace::cargo();
    workspace.write("src/lib.rs", "pub fn wrong() -> u8 {\n    \"\"\n}\n");
    workspace.signal("hold");
    let cli = Cli::with_indexing_timeout(&workspace, 1);

    let check = cli.run(&["check", "src/lib.rs"]);
    assert_eq!(check.status.code(), Some(3), "{check:?}");
    let text = stdout(&check);
    assert!(!text.contains("No diagnostics."), "{text}");
    assert!(
        text.contains(
            "[status: partial | scope: file src/lib.rs only, compiled with package demo | "
        ),
        "{text}"
    );

    let hook = cli.run(&["hook", "--file", "src/lib.rs"]);
    assert_eq!(hook.status.code(), Some(3), "{hook:?}");
    let text = stdout(&hook);
    assert!(
        text.starts_with("[callwake] partial: no verdict on src/lib.rs (only this file, compiled with package demo): "),
        "{text}"
    );

    let json = cli.run(&["check", "src/lib.rs", "--json"]);
    assert_eq!(json.status.code(), Some(3), "{json:?}");
    let report: Value = serde_json::from_slice(&json.stdout).expect("JSON report");
    assert_eq!(report["status"], "partial");
    assert_eq!(report["indexing"], true);
    assert_eq!(report["scope"]["kind"], "file");
    assert_eq!(report["scope"]["package"], "demo");

    // The compiler goes on, so that waiting pays off.
    wait_until("compiler run", || workspace.compiler_runs() == 1);
    workspace.clear_signal("hold");
    wait_until("result", || {
        let check = cli.run(&["check", "src/lib.rs"]);
        check.status.code() == Some(0) && stdout(&check).contains("mismatched types")
    });
}

fn concurrent_checks_share_a_compiler_run() {
    let workspace = Workspace::cargo();
    workspace.signal("hold");
    let daemon = Daemon::new();
    let first = start_check(&daemon, &workspace, "src/lib.rs", false);
    wait_until("compiler run", || workspace.compiler_runs() == 1);
    // This run may already have read the files, so it is of no use for those who ask now.
    workspace.write("src/lib.rs", "pub fn wrong() -> u8 {\n    \"\"\n}\n");
    let others = [(); 3].map(|()| start_check(&daemon, &workspace, "src/lib.rs", false));
    std::thread::sleep(Duration::from_millis(100));
    workspace.clear_signal("hold");
    for task in others.into_iter().chain([first]) {
        let summary = finish(&daemon, task);
        assert_eq!(summary.status, CheckStatus::Complete, "{summary:?}");
        assert!(summary.has_errors(), "{summary:?}");
    }
    // The first one may have to look again.
    let runs = workspace.compiler_runs();
    assert!((2..=3).contains(&runs), "{runs} runs");
}

fn stopped_daemon_ends_the_compiler() {
    let workspace = Workspace::cargo();
    workspace.signal("hold");
    let cli = Cli::with_indexing_timeout(&workspace, 1);
    let check = cli.run(&["check", "src/lib.rs"]);
    assert_eq!(check.status.code(), Some(3), "{check:?}");
    wait_until("compiler run", || workspace.helper_is_running());
    let stop = cli.run(&["stop"]);
    assert!(stop.status.success(), "{stop:?}");
    wait_until("end of the compiler", || !workspace.helper_is_running());
}

fn broken_project_is_unavailable() {
    let workspace = Workspace::cargo();
    workspace.write(
        "Cargo.toml",
        "[package]\nname = \"demo\"\nedition = \"1066\"\n",
    );
    let cli = Cli::new(&workspace);
    let check = cli.run(&["check", "src/lib.rs"]);
    assert_eq!(check.status.code(), Some(1), "{check:?}");
    let text = stdout(&check);
    assert!(text.contains("[status: unavailable"), "{text}");
    assert!(text.contains("failed to parse manifest"), "{text}");
    let hook = cli.run(&["hook", "--file", "src/lib.rs"]);
    assert_eq!(hook.status.code(), Some(1), "{hook:?}");
    let text = stdout(&hook);
    assert!(
        text.starts_with("[callwake] unavailable: src/lib.rs was not checked: "),
        "{text}"
    );
}

fn failed_build_script_is_partial() {
    let workspace = Workspace::cargo();
    workspace.signal("fail-build");
    let daemon = Daemon::new();
    for whole in [false, true] {
        let task = start_check(&daemon, &workspace, "src/lib.rs", whole);
        let summary = finish(&daemon, task);
        assert_eq!(summary.status, CheckStatus::Partial, "{summary:?}");
        let reason = summary.reason.expect("reason");
        assert!(reason.contains("custom build command"), "{reason}");
    }
}

/// The file itself has no error, but the compiler stopped at one of its callers.
fn broken_callers_make_the_result_partial() {
    let workspace = Workspace::cargo();
    workspace.write("src/lib.rs", "mod caller;\nmod fine;\n");
    workspace.write("src/fine.rs", "pub fn rate() {}\n");
    workspace.write(
        "src/caller.rs",
        "pub fn call() -> u8 {\n    crate::fine::rate()\n}\n",
    );
    let check = Cli::new(&workspace).run(&["check", "src/fine.rs"]);
    assert_eq!(check.status.code(), Some(3), "{check:?}");
    let text = stdout(&check);
    // Both the library and its tests are compiled, which is no second error.
    assert!(
        text.contains("[note: 1 error in other files, first "),
        "{text}"
    );
    assert!(text.contains("caller.rs"), "{text}");
    assert!(text.contains("[status: partial"), "{text}");
}

/// The run has compiled `base` before the edit, and finishes without an error.
fn edits_during_a_compiler_run_are_never_called_clean() {
    let workspace = Workspace::cargo();
    let daemon = Daemon::new();
    for whole in [false, true] {
        workspace.write("base/src/lib.rs", "pub fn rate() -> u32 {\n    1\n}\n");
        workspace.signal("hold");
        let runs = workspace.compiler_runs();
        let task = start_check(&daemon, &workspace, "src/lib.rs", whole);
        wait_until("compiler run", || workspace.compiler_runs() > runs);
        workspace.write("base/src/lib.rs", "pub fn rate() -> u32 {\n    \"\"\n}\n");
        workspace.clear_signal("hold");
        let summary = finish(&daemon, task);
        assert_eq!(summary.status, CheckStatus::Partial, "{summary:?}");
        let error = if whole {
            summary.diagnostics.first()
        } else {
            summary.first_error_elsewhere.as_ref()
        };
        let error = error.unwrap_or_else(|| panic!("no error: {summary:?}"));
        assert!(error.message.starts_with("mismatched types"), "{error:?}");
    }
}

fn files_outside_of_every_crate_are_partial() {
    let workspace = Workspace::cargo();
    workspace.write(
        "src/lib.rs",
        "#[path = \"my mod.rs\"]\nmod mine;\n#[cfg(not(any(unix, windows)))]\nmod other;\n",
    );
    workspace.write("examples/show.rs", "fn main() {}\n");
    let daemon = Daemon::new();
    for (file, status) in [
        ("src/my mod.rs", CheckStatus::Complete),
        ("examples/show.rs", CheckStatus::Complete),
        ("build.rs", CheckStatus::Complete),
        ("src/other.rs", CheckStatus::Partial),
        ("src/forgotten.rs", CheckStatus::Partial),
    ] {
        if status == CheckStatus::Partial {
            workspace.write(file, "this is no code\n");
        } else if file == "src/my mod.rs" {
            workspace.write(file, "pub fn mine() {}\n");
        }
        let summary = finish(&daemon, start_check(&daemon, &workspace, file, false));
        assert_eq!(summary.status, status, "{file}: {summary:?}");
    }
}

fn directories_are_only_complete_if_every_file_was_compiled() {
    let workspace = Workspace::cargo();
    let cli = Cli::new(&workspace);
    let check = |dir: &str, code: i32| {
        let check = cli.run(&["check", dir]);
        assert_eq!(check.status.code(), Some(code), "{check:?}");
        stdout(&check)
    };
    let text = check(".", 0);
    assert!(
        text.contains("[status: complete | scope: 3 of 3 files in "),
        "{text}"
    );

    let forgotten = workspace.write("src/forgotten.rs", "this is no code\n");
    for (dir, scope) in [(".", "3 of 4 files in "), ("src", "1 of 2 files in ")] {
        let text = check(dir, 3);
        assert!(!text.contains("No diagnostics."), "{text}");
        assert!(
            text.contains(&format!("[status: partial | scope: {scope}")),
            "{text}"
        );
        assert!(text.contains("1 file affected, first "), "{text}");
        assert!(text.contains("forgotten.rs: "), "{text}");
    }

    // An error in another file is no excuse.
    workspace.write("base/src/lib.rs", "pub fn rate() -> u32 {\n    \"\"\n}\n");
    let text = check(".", 3);
    assert!(text.contains("mismatched types"), "{text}");
    assert!(
        text.contains("[status: partial | scope: 1 of 4 files in "),
        "{text}"
    );

    std::fs::remove_file(forgotten).expect("delete file");
    // Clients of 0.7.2 do not say which files they mean, so nobody knows whether all are covered.
    let daemon = Daemon::new();
    let params = json!({
        "file": workspace.root().join("src/lib.rs"),
        "workspace_root": workspace.root(),
        "workspace_wide": true,
        "directory": workspace.root(),
    });
    let summary = finish(&daemon, daemon.start_exactly(None, "lsp/check", params));
    let reason = summary.reason.as_deref().unwrap_or_default();
    assert!(reason.contains("version of the client"), "{summary:?}");
    assert_eq!(summary.status, CheckStatus::Partial, "{summary:?}");

    workspace.write("base/src/lib.rs", "pub fn rate() -> u32 {\n    1\n}\n");
    check(".", 0);
}

/// `demo` is never compiled because of its build script, and `other` has an error.
fn errors_elsewhere_do_not_hide_a_failed_build_script() {
    let workspace = Workspace::cargo();
    let manifest = std::fs::read_to_string(workspace.root().join("Cargo.toml")).expect("read");
    let manifest = manifest.replace("[workspace]\n", "[workspace]\nmembers = [\"other\"]\n");
    workspace.write("Cargo.toml", &manifest);
    workspace.write(
        "other/Cargo.toml",
        "[package]\nname = \"other\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    let wrong = "pub fn wrong() -> u8 {\n    \"\"\n}\n";
    workspace.write("other/src/lib.rs", wrong);
    workspace.write("src/lib.rs", wrong);
    workspace.signal("fail-build");
    let check = Cli::new(&workspace).run(&["check", "."]);
    assert_eq!(check.status.code(), Some(3), "{check:?}");
    let text = stdout(&check);
    assert!(text.contains("mismatched types"), "{text}");
    assert!(text.contains("[status: partial"), "{text}");
    assert!(text.contains("custom build command"), "{text}");
}

fn mistakes_in_the_configuration_of_any_package_are_reported() {
    let workspace = Workspace::cargo();
    workspace.write("base/callwake.toml", "[servers.rust]\npresset = \"x\"\n");
    let cli = Cli::new(&workspace);
    let expect_mistake = |target: &str| {
        let check = cli.run(&["check", target]);
        assert_eq!(check.status.code(), Some(1), "{target}: {check:?}");
        let text = stdout(&check);
        assert!(text.contains("unknown key 'presset'"), "{text}");
    };
    // The first file of the directory belongs to another package.
    for target in [".", "base", "base/src/lib.rs"] {
        expect_mistake(target);
    }
    // It is not the configuration of this file.
    let other = cli.run(&["check", "src/lib.rs"]);
    assert_eq!(other.status.code(), Some(0), "{other:?}");

    // The directory of a workspace without a package of its own.
    std::fs::rename(
        workspace.root().join("base/callwake.toml"),
        workspace.root().join("callwake.toml"),
    )
    .expect("move configuration");
    workspace.write("Cargo.toml", "[workspace]\nmembers = [\"base\"]\n");
    for file in ["src/lib.rs", "build.rs"] {
        std::fs::remove_file(workspace.root().join(file)).expect("delete file");
    }
    expect_mistake(".");
}

/// `default-members` make Cargo check another package in the same directory.
fn only_the_package_of_the_file_is_compiled() {
    let workspace = Workspace::cargo();
    let manifest = std::fs::read_to_string(workspace.root().join("Cargo.toml")).expect("read");
    let manifest = manifest.replace(
        "[workspace]\n",
        "[workspace]\ndefault-members = [\"base\"]\n",
    );
    workspace.write("Cargo.toml", &manifest);
    workspace.write("base/tests/broken.rs", "this is no code\n");
    let daemon = Daemon::new();
    for (file, package, has_errors) in [
        ("src/lib.rs", "demo", false),
        ("base/tests/broken.rs", "base", true),
    ] {
        let summary = finish(&daemon, start_check(&daemon, &workspace, file, false));
        assert_eq!(summary.status, CheckStatus::Complete, "{summary:?}");
        assert_eq!(summary.package.as_deref(), Some(package));
        assert_eq!(summary.has_errors(), has_errors, "{summary:?}");
    }
    let all = finish(
        &daemon,
        start_check(&daemon, &workspace, "src/lib.rs", true),
    );
    assert_eq!(all.package, None);
    assert!(all.has_errors(), "{all:?}");
}

fn variables_of_the_client_reach_the_compiler() {
    let workspace = Workspace::cargo();
    workspace.write(
        "src/lib.rs",
        "#[cfg(strict)]\ncompile_error!(\"too strict\");\n",
    );
    let cli = Cli::new(&workspace);
    for strict in [false, true, false] {
        let mut check = cli.command(&["check", "src/lib.rs"]);
        if strict {
            let flags = std::env::var("RUSTFLAGS").unwrap_or_default();
            check.env("RUSTFLAGS", format!("{flags} --cfg strict"));
        }
        let check = check.output().expect("run callwake");
        assert_eq!(check.status.code(), Some(0), "{check:?}");
        assert_eq!(stdout(&check).contains("too strict"), strict, "{check:?}");
    }
}

fn directory_check_covers_every_file() {
    let workspace = Workspace::new("analyzes-text");
    workspace.write("a.ts", "export const a = 1;\n");
    workspace.write("b.ts", "export const b = 1;\n");
    let last = workspace.write("c.ts", "export const broken = 1;\n");
    let cli = Cli::new(&workspace);
    let check = cli.run(&["check", "."]);
    assert_eq!(check.status.code(), Some(0), "{check:?}");
    let text = stdout(&check);
    assert!(text.contains("c.ts is broken"), "{text}");
    assert!(
        text.contains("[status: complete | scope: 3 of 3 files in "),
        "{text}"
    );

    std::fs::remove_file(last).expect("delete file");
    let text = stdout(&cli.run(&["check", "."]));
    assert!(text.starts_with("No diagnostics.\n"), "{text}");
    assert!(text.contains("2 of 2 files in "), "{text}");

    // One file that cannot be checked is enough to say so.
    std::fs::write(workspace.root().join("latin1.ts"), b"// caf\xe9\n").expect("write file");
    let check = cli.run(&["check", "."]);
    assert_eq!(check.status.code(), Some(3), "{check:?}");
    let text = stdout(&check);
    assert!(!text.contains("No diagnostics."), "{text}");
    assert!(
        text.contains("[status: partial | scope: 2 of 3 files in "),
        "{text}"
    );
}

fn edited_tsconfig_restarts_the_server() {
    let workspace = Workspace::new("analyzes-text");
    workspace.write("tsconfig.json", "{}");
    workspace.write("a.ts", "export const a = 1;\n");
    let cli = Cli::new(&workspace);
    let check = || {
        let check = cli.run(&["check", "a.ts"]);
        assert_eq!(check.status.code(), Some(0), "{check:?}");
    };
    check();
    workspace.write("package.json", "{}");
    check();
    assert_eq!(workspace.count("initialize"), 1);

    workspace.write("base.json", "{}");
    workspace.write("tsconfig.json", "{ \"extends\": \"./base.json\" }");
    check();
    assert_eq!(workspace.count("initialize"), 2);
    check();
    assert_eq!(workspace.count("initialize"), 2);
}

fn native_typescript_reports_on_files_and_configuration() {
    let (workspace, bin) = Workspace::native_typescript();
    workspace.write("a.ts", "export const a = 1;\n");
    let cli = Cli::new(&workspace);
    let own_path = std::env::var_os("PATH").unwrap_or_default();
    let dirs = std::iter::once(bin).chain(std::env::split_paths(&own_path));
    let path = std::env::join_paths(dirs).expect("join PATH");
    let check = |code: i32, expected: &str| {
        let mut command = cli.command(&["check", "a.ts"]);
        let check = command.env("PATH", &path).output().expect("run check");
        assert_eq!(check.status.code(), Some(code), "{check:?}");
        let text = stdout(&check);
        assert!(text.contains(expected), "{text}");
    };
    // It is loading all the time, but whatever it answers is final.
    check(0, "status: complete");
    workspace.write("a.ts", "broken\n");
    check(0, "a.ts is broken");
    workspace.write("a.ts", "export const a = 1;\n");
    workspace.write(
        "tsconfig.json",
        "{ \"compilerOptions\": { \"strikt\": true } }",
    );
    // Of the server that replaces the one with the old configuration.
    check(3, "tsconfig.json: ");
    check(3, "Unknown compiler option 'strikt'.");
    assert_eq!(workspace.count("initialize"), 2);
}

fn installed_packages_restart_the_server() {
    let workspace = Workspace::new("analyzes-text");
    workspace.write("a.ts", "export const a = 1;\n");
    let cli = Cli::new(&workspace);
    let check = || {
        let check = cli.run(&["check", "a.ts"]);
        assert_eq!(check.status.code(), Some(0), "{check:?}");
    };
    check();
    check();
    assert_eq!(workspace.count("initialize"), 1);
    workspace.write("node_modules/dep/index.d.ts", "export {};\n");
    check();
    assert_eq!(workspace.count("initialize"), 2);
    // Its own files do not count.
    workspace.write("node_modules/dep/cache/a.json", "{}");
    check();
    assert_eq!(workspace.count("initialize"), 2);
}

fn closed_files_are_read_again_after_an_edit() {
    let workspace = Workspace::new("reads-once");
    workspace.write("rates.ts", "export const rate = 1;\n");
    workspace.write("user.ts", "import { rate } from \"./rates\";\n");
    let cli = Cli::new(&workspace);
    let check = |expected: &str| {
        let check = cli.run(&["check", "user.ts"]);
        assert_eq!(check.status.code(), Some(0), "{check:?}");
        let text = stdout(&check);
        assert!(text.contains(expected), "{text}");
    };
    check("No diagnostics.");
    workspace.write("rates.ts", "broken\n");
    check("rates.ts is broken");
    workspace.write("rates.ts", "export const rate = 2;\n");
    check("No diagnostics.");
}

/// Such as below the default `TMPDIR` of macOS.
#[cfg(unix)]
fn socket_path_that_is_too_long_is_reported() {
    let workspace = Workspace::new("analyzes-text");
    workspace.write("main.ts", "export const a = 1;\n");
    let cli = Cli::new(&workspace);
    let runtime = workspace.root().join("node_modules").join("r".repeat(120));
    for args in [
        ["check", "main.ts"].as_slice(),
        ["hook", "--file", "main.ts"].as_slice(),
    ] {
        let mut command = cli.command(args);
        let output = command.env("XDG_RUNTIME_DIR", &runtime).output();
        let output = output.expect("run callwake");
        assert_eq!(output.status.code(), Some(1), "{output:?}");
        let text = format!(
            "{}{}",
            stdout(&output),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(text.contains("unavailable"), "{text}");
        assert!(text.contains("XDG_RUNTIME_DIR"), "{text}");
        assert!(!text.contains("No diagnostics."), "{text}");
    }
    // Nothing was started that could not be reached.
    assert_eq!(workspace.count("initialize"), 0);
}

fn hook_states_its_status_on_every_outcome() {
    let workspace = Workspace::new("analyzes-text");
    workspace.write("fine.ts", "export const a = 1;\n");
    workspace.write("wrong.ts", "export const broken = 1;\n");
    workspace.write("notes.txt", "text\n");
    let cli = Cli::new(&workspace);
    for (file, code, expected) in [
        (
            "fine.ts",
            0,
            "[callwake] complete: no errors in fine.ts (only this file)",
        ),
        (
            "wrong.ts",
            0,
            "[callwake] complete: 1 error in wrong.ts (only this file)\n  L1:1 wrong.ts is broken",
        ),
        (
            "gone.ts",
            1,
            "[callwake] unavailable: gone.ts was not checked: ",
        ),
        (
            "notes.txt",
            1,
            "[callwake] unavailable: notes.txt was not checked: ",
        ),
    ] {
        let hook = cli.run(&["hook", "--file", file]);
        assert_eq!(hook.status.code(), Some(code), "{hook:?}");
        let text = stdout(&hook);
        assert!(text.starts_with(expected), "{text}");
    }

    // The server cannot be started.
    let failing = Workspace::new("echo");
    failing.write("main.ts", "export const a = 1;\n");
    failing.signal("fail-start");
    failing.signal("exit-now");
    let hook = Cli::new(&failing).run(&["hook", "--file", "main.ts"]);
    assert_eq!(hook.status.code(), Some(1), "{hook:?}");
    let text = stdout(&hook);
    assert!(
        text.starts_with("[callwake] unavailable: main.ts was not checked: "),
        "{text}"
    );
}

fn hook_does_not_wait_longer_than_told() {
    let rust = Workspace::cargo();
    rust.signal("hold");
    // This server never gets to the end of loading.
    let typescript = Workspace::new("loads");
    typescript.write("main.ts", "export const a = 1;\n");
    for (workspace, file) in [(&rust, "src/lib.rs"), (&typescript, "main.ts")] {
        let cli = Cli::new(workspace);
        let started = Instant::now();
        let hook = cli.run(&["hook", "--file", file, "--max-wait", "1"]);
        let elapsed = started.elapsed();
        assert_eq!(hook.status.code(), Some(3), "{hook:?}");
        let expected = format!(
            "[callwake] partial: no verdict on {file} (only this file): no answer within 1 s"
        );
        assert!(stdout(&hook).starts_with(&expected), "{hook:?}");
        assert!(elapsed < Duration::from_secs(15), "{elapsed:?}");
    }
}

fn claude_gets_the_result_as_context() {
    let workspace = Workspace::new("analyzes-text");
    let fine = workspace.write("fine.ts", "export const a = 1;\n");
    let wrong = workspace.write("wrong.ts", "export const broken = 1;\n");
    let cli = Cli::new(&workspace);
    for (file, expected) in [
        (
            &fine,
            "[callwake] complete: no errors in fine.ts (only this file)",
        ),
        (
            &wrong,
            "[callwake] complete: 1 error in wrong.ts (only this file)\n  L1:1 wrong.ts is broken",
        ),
        (
            &workspace.root().join("gone.ts"),
            "[callwake] unavailable: gone.ts was not checked: ",
        ),
    ] {
        let hook = run_claude_hook(cli.command(&["hook", "--claude"]), &edit_of(file));
        let context = context_of(&hook);
        assert!(context.starts_with(expected), "{context}");
    }

    // An incomplete result has another exit code outside of Claude Code.
    let loading = Workspace::new("loads");
    let main = loading.write("main.ts", "export const a = 1;\n");
    let patient = Cli::new(&loading);
    let command = patient.command(&["hook", "--claude", "--max-wait", "1"]);
    let context = context_of(&run_claude_hook(command, &edit_of(&main)));
    let expected = "[callwake] partial: no verdict on main.ts (only this file): no answer within";
    assert!(context.starts_with(expected), "{context}");

    let stats = cli.run(&["stats", "--json"]);
    let stats: Value = serde_json::from_slice(&stats.stdout).expect("statistics");
    assert_eq!(stats["by_client"]["Claude Code"]["calls"], 2, "{stats}");
}

fn claude_hook_only_speaks_about_files_it_can_check() {
    let workspace = Workspace::new("analyzes-text");
    let notes = workspace.write("notes.md", "text\n");
    let cli = Cli::new(&workspace);
    let without_file =
        json!({ "hook_event_name": "PostToolUse", "tool_input": { "command": "ls" } });
    for event in [edit_of(&notes), without_file.to_string()] {
        let hook = run_claude_hook(cli.command(&["hook", "--claude"]), &event);
        assert_eq!(hook.status.code(), Some(0), "{hook:?}");
        assert!(hook.stdout.is_empty(), "{hook:?}");
        assert!(hook.stderr.is_empty(), "{hook:?}");
    }
    assert_eq!(workspace.count("initialize"), 0);

    // A hook that is set up wrong must not look like one that has nothing to say.
    let before = json!({ "hook_event_name": "PreCompact", "tool_input": { "file_path": "a.ts" } });
    for (event, expected) in [
        ("not JSON".to_string(), "from Claude Code"),
        (String::new(), "from Claude Code"),
        (before.to_string(), "PostToolUse"),
    ] {
        let hook = run_claude_hook(cli.command(&["hook", "--claude"]), &event);
        assert_eq!(hook.status.code(), Some(1), "{hook:?}");
        assert!(hook.stdout.is_empty(), "{hook:?}");
        let error = String::from_utf8_lossy(&hook.stderr).into_owned();
        assert!(error.contains(expected), "{error}");
    }
}

/// Runs the hook for an event without a tool, and returns its answer, if any.
#[track_caller]
fn answer_to(cli: &Cli, workspace: &Workspace, name: &str, is_active: bool) -> Option<Value> {
    let event = json!({
        "session_id": "s",
        "hook_event_name": name,
        "cwd": workspace.root(),
        "stop_hook_active": is_active,
    });
    let hook = run_claude_hook(cli.command(&["hook", "--claude"]), &event.to_string());
    assert_eq!(hook.status.code(), Some(0), "{hook:?}");
    assert!(hook.stderr.is_empty(), "{hook:?}");
    (!hook.stdout.is_empty()).then(|| serde_json::from_slice(&hook.stdout).expect("JSON answer"))
}

fn claude_does_not_finish_with_errors_in_files_that_depend_on_its_edits() {
    let workspace = Workspace::new("analyzes-text");
    let lib = workspace.write("lib.ts", "export const a = 1;\n");
    workspace.write(
        "main.ts",
        "import { a } from './lib';\nexport const broken = a;\n",
    );
    workspace.write("other.ts", "export const broken = 1;\n");
    let cli = Cli::new(&workspace);
    let stop = |is_active| answer_to(&cli, &workspace, "Stop", is_active);
    assert_eq!(answer_to(&cli, &workspace, "UserPromptSubmit", false), None);
    assert_eq!(stop(false), None);
    // The server may already be starting, but there is nothing to check.
    assert_eq!(workspace.count("textDocument/diagnostic"), 0);

    let edit = |file: &Path| run_claude_hook(cli.command(&["hook", "--claude"]), &edit_of(file));
    let context = context_of(&edit(&lib));
    assert!(context.contains("no errors in lib.ts"), "{context}");
    let answer = stop(false).expect("an answer");
    assert_eq!(answer["decision"], "block", "{answer}");
    let reason = answer["reason"].as_str().expect("reason");
    let expected = "[callwake] Not finished yet: 1 error in files that you changed or that depend \
                    on them.\nmain.ts\n  L1:1 main.ts is broken\n";
    assert!(reason.starts_with(expected), "{reason}");
    assert!(!reason.contains("other.ts"), "{reason}");

    // Another edit does not help.
    context_of(&edit(&lib));
    assert_eq!(stop(true).expect("an answer")["decision"], "block");
    // It leaves the error as it is, which the user gets to know once.
    let answer = stop(true).expect("an answer");
    assert_eq!(answer.get("decision"), None, "{answer}");
    let message = answer["systemMessage"].as_str().expect("message");
    assert!(message.contains("finished with 1 error"), "{message}");
    context_of(&edit(&lib));
    assert_eq!(stop(false), None);

    // Fixed and broken again.
    workspace.write("main.ts", "import { a } from './lib';\n");
    context_of(&edit(&lib));
    assert_eq!(stop(false), None);
    let main = workspace.write("main.ts", "export const broken = 2;\n");
    context_of(&edit(&main));
    assert_eq!(stop(false).expect("an answer")["decision"], "block");
}

fn claude_is_held_back_for_files_written_by_commands_too() {
    let workspace = Workspace::new("analyzes-text");
    workspace.write("old.ts", "export const broken = 1;\n");
    let cli = Cli::new(&workspace);
    std::thread::sleep(Duration::from_millis(50));
    assert_eq!(answer_to(&cli, &workspace, "UserPromptSubmit", false), None);
    workspace.write("new.ts", "export const broken = 1;\n");
    let answer = answer_to(&cli, &workspace, "Stop", false).expect("an answer");
    let reason = answer["reason"].as_str().expect("reason");
    assert!(reason.contains("\nnew.ts\n"), "{reason}");
    assert!(!reason.contains("old.ts"), "{reason}");
    workspace.write("new.ts", "export const fixed = 1;\n");
    assert_eq!(answer_to(&cli, &workspace, "Stop", true), None);
}

/// Runs the hook that comes before Claude uses a tool, and returns its answer, if any.
#[track_caller]
fn before(cli: &Cli, tool: &str, input: Value) -> Option<Value> {
    let event = json!({
        "session_id": "s",
        "hook_event_name": "PreToolUse",
        "tool_name": tool,
        "tool_input": input,
    });
    let hook = run_claude_hook(cli.command(&["hook", "--claude"]), &event.to_string());
    assert_eq!(hook.status.code(), Some(0), "{hook:?}");
    assert!(hook.stderr.is_empty(), "{hook:?}");
    (!hook.stdout.is_empty()).then(|| serde_json::from_slice(&hook.stdout).expect("JSON answer"))
}

fn claude_is_only_held_back_for_errors_that_it_has_caused() {
    let workspace = Workspace::new("analyzes-text");
    let lib = workspace.write("lib.ts", "export const a = 1;\n");
    let old = "import { a } from './lib';\nexport const broken = a;\n";
    let main = workspace.write("main.ts", old);
    let cli = Cli::new(&workspace);
    // An edit does not wait for long, and the server may have to start first.
    assert!(cli.run(&["outline", "lib.ts"]).status.success());
    std::thread::sleep(Duration::from_millis(50));
    let stop = |is_active| answer_to(&cli, &workspace, "Stop", is_active);
    let edit = |file: &Path, text: &str| {
        let input = json!({ "file_path": file, "old_string": "a", "new_string": "b" });
        assert_eq!(before(&cli, "Edit", input), None);
        fs::write(file, text).expect("write file");
        context_of(&run_claude_hook(
            cli.command(&["hook", "--claude"]),
            &edit_of(file),
        ))
    };
    assert_eq!(answer_to(&cli, &workspace, "UserPromptSubmit", false), None);
    edit(&lib, "export const a = 2;\n");
    let answer = stop(false).expect("an answer");
    assert_eq!(answer.get("decision"), None, "{answer}");
    let message = answer["systemMessage"].as_str().expect("message");
    assert!(message.contains("1 error in files"), "{message}");
    assert!(message.contains("was there before"), "{message}");

    // The user hears of it once.
    let context = edit(&main, &format!("{old}// more\n"));
    assert!(context.contains("no new errors in main.ts"), "{context}");
    assert!(context.contains("1 more, there before"), "{context}");
    assert_eq!(stop(false), None);

    // Nobody has looked at the new file before, so it is Claude who has written the error.
    let new = workspace.root().join("new.ts");
    let context = edit(&new, "export const broken = 1;\n");
    assert!(context.contains(": 1 error in new.ts"), "{context}");
    let context = edit(&new, "export const broken = 2;\n");
    assert!(context.contains(": 1 error in new.ts"), "{context}");
    let reason = stop(false).expect("an answer")["reason"].to_string();
    assert!(reason.contains("1 error in files"), "{reason}");
    assert!(reason.contains("new.ts"), "{reason}");

    // The user sends a message in the meantime, after which the error is still not an old one.
    assert_eq!(answer_to(&cli, &workspace, "UserPromptSubmit", false), None);
    edit(&new, "export const broken = 3;\n");
    let reason = stop(false).expect("an answer")["reason"].to_string();
    assert!(reason.contains("new.ts"), "{reason}");

    // What a command does first cannot be told from what was there before.
    let other = workspace.write("other.ts", "export const broken = 1;\n");
    let context = edit(&other, "export const broken = 2;\n");
    assert!(context.contains(": 1 error in other.ts"), "{context}");
}

fn claude_gets_an_outline_before_it_reads_a_long_file() {
    let workspace = Workspace::new("analyzes-text");
    let line = "  // a comment that says nothing new about the function\n";
    let body = line.repeat(300);
    let long = format!("function first() {{\n{body}}}\nfunction second() {{\n{body}}}\n");
    let long = workspace.write("long.ts", &long);
    let short = workspace.write("short.ts", "function first() {\n}\n");
    let cli = Cli::new(&workspace);
    let read = |file: &Path| before(&cli, "Read", json!({ "file_path": file }));
    assert_eq!(read(&short), None);
    // Claude knows what it needs.
    let part = json!({ "file_path": long, "offset": 10, "limit": 20 });
    assert_eq!(before(&cli, "Read", part), None);
    // Claude does not wait for long, and the server may have to start first.
    assert!(cli.run(&["outline", "long.ts"]).status.success());

    let answer = read(&long).expect("an answer");
    let answer = &answer["hookSpecificOutput"];
    assert_eq!(answer["hookEventName"], "PreToolUse", "{answer}");
    assert_eq!(answer["permissionDecision"], "deny", "{answer}");
    let reason = answer["permissionDecisionReason"].as_str().expect("reason");
    assert!(reason.contains("605 lines"), "{reason}");
    assert!(reason.contains("  fn second (L303-L604)"), "{reason}");
    // It wants all of it nevertheless.
    assert_eq!(read(&long), None);
}

fn rename_changes_all_files_and_nothing_else() {
    let workspace = Workspace::new("analyzes-text");
    let lib = workspace.write("lib.ts", "export const price = 1;\r\n");
    let main_text = "import { price } from './lib';\nconst a = price;\nexport const broken = a;\n";
    let main = workspace.write("main.ts", main_text);
    workspace.write("other.ts", "// unknown: the price\nexport {};\n");
    let cli = Cli::new(&workspace);
    let read = |path: &Path| fs::read_to_string(path).expect("read file");

    let plan = cli.run(&["rename", "lib.ts", "price", "cost", "--dry-run"]);
    assert_eq!(plan.status.code(), Some(0), "{plan:?}");
    let text = stdout(&plan);
    assert!(
        text.starts_with("Would rename price -> cost: 3 places in 2 files."),
        "{text}"
    );
    assert_eq!(read(&main), main_text);

    let rename = cli.run(&["rename", "lib.ts", "price", "cost"]);
    assert_eq!(rename.status.code(), Some(0), "{rename:?}");
    let text = stdout(&rename);
    let expected = "Renamed price -> cost: 3 places in 2 files.\n  lib.ts:1\n  main.ts:1,2\n\
                    Still in comments or strings: other.ts:1\n\
                    [status: complete | no new errors in 2 files: ";
    // The error in `main.ts` was there before.
    assert!(text.starts_with(expected), "{text}");
    assert_eq!(read(&lib), "export const cost = 1;\r\n");
    assert_eq!(read(&main), main_text.replace("price", "cost"));

    for (symbol, new_name, expected) in [
        ("cost", "two words", "is not a name"),
        ("cost", "cost", "already has this name"),
        ("nowhere", "cost", "not found"),
    ] {
        let rename = cli.run(&["rename", "lib.ts", symbol, new_name]);
        assert_eq!(rename.status.code(), Some(1), "{rename:?}");
        let error = String::from_utf8_lossy(&rename.stderr).into_owned();
        assert!(error.contains(expected), "{error}");
    }
}

/// Written by the user, and never taken from a repository.
fn fluff(server: &Path, trusted: Option<&Path>) -> String {
    let path = |path: &Path| callwake::lsp::uri::display_path(path).to_string();
    let trusted = trusted.map(|root| format!("'{}'", path(root)));
    format!(
        "[security]\ntrusted_workspaces = [{}]\n\
         [languages.Fluff]\nextensions = ['fluff']\ncommand = ['{}', '--lsp']\n\
         manifests = ['fluff.conf']\nlanguage_id = 'fluffy'\nline_comment = ';;'\n\
         install_hint = 'fluffup install'\n",
        trusted.unwrap_or_default(),
        path(server)
    )
}

fn added_languages_work_with_the_server_of_the_user() {
    let workspace = Workspace::empty("analyzes-text");
    workspace.write("fluff.conf", "");
    let lib_text = "function price() {\n}\nfunction unneeded() {\n}\n";
    let lib = workspace.write("lib.fluff", lib_text);
    let main_text =
        "function total() {\n  price()\n  broken()\n}\ntotal()\n;; unneeded, unlike the price\n";
    let main = workspace.write("main.fluff", main_text);
    let trace = workspace.outside("was-run");
    let server = install_server(&workspace.outside("tools"), "fluffd", Some(&trace));
    let cli = Cli::new(&workspace);
    let run = |args: &[&str]| {
        let output = cli.run(args);
        let error = String::from_utf8_lossy(&output.stderr).into_owned();
        (output.status.code(), stdout(&output), error)
    };
    let read = |path: &Path| fs::read_to_string(path).expect("read file");

    // A repository has no say in which programs run.
    let own = fluff(&server, None);
    let languages = own.find("[languages").expect("languages");
    workspace.write("callwake.toml", &own[languages..]);
    let (code, _, error) = run(&["check", "main.fluff"]);
    assert_eq!(code, Some(1), "{error}");
    fs::remove_file(workspace.root().join("callwake.toml")).expect("remove file");

    cli.configure(&fluff(&server, None));
    let (code, _, error) = run(&["check", "main.fluff"]);
    assert_eq!(code, Some(1), "{error}");
    assert!(error.contains("trusted_workspaces"), "{error}");
    assert!(!trace.exists(), "the server was run");

    cli.configure(&fluff(&server, Some(workspace.root())));
    let check = |expected: &str| {
        // The daemon reads the configuration again after a moment.
        let mut last = String::new();
        wait_until(expected, || {
            let (code, text, error) = run(&["check", "main.fluff"]);
            last = format!("{code:?} {text} {error}");
            code == Some(0)
        });
        assert!(last.contains(expected), "{last}");
    };
    check("main.fluff is broken");
    assert!(trace.exists());
    let documents = workspace.state("documents");
    assert!(
        documents.contains("textDocument/didOpen main.fluff fluffy"),
        "{documents}"
    );

    let (code, text, _) = run(&["impact", "lib.fluff", "price"]);
    assert!(code == Some(0) && text.contains("main.fluff"), "{text}");
    let (code, text, error) = run(&["rename", "lib.fluff", "price", "cost"]);
    assert_eq!(code, Some(0), "{text}{error}");
    assert!(
        text.starts_with("Renamed price -> cost: 3 places in 2 files."),
        "{text}"
    );
    assert_eq!(read(&lib), lib_text.replace("price", "cost"));
    let (code, text, _) = run(&["undo"]);
    assert_eq!(code, Some(0), "{text}");
    assert_eq!(
        (read(&lib), read(&main)),
        (lib_text.into(), main_text.into())
    );
    let (code, text, error) = run(&["unused", "."]);
    assert!(
        code == Some(0) && text.contains("unneeded"),
        "{text}{error}"
    );
    let (code, text, error) = run(&["delete", "lib.fluff", "unneeded"]);
    assert_eq!(code, Some(0), "{text}{error}");
    assert_eq!(read(&lib), "function price() {\n}\n");
    let (code, text, error) = run(&["delete", "lib.fluff", "price"]);
    assert!(
        code != Some(0) && read(&lib).contains("price"),
        "{text}{error}"
    );
    workspace.write("main.fluff", &main_text.replace("broken", "fine"));
    check("No diagnostics.");

    // Another command is another server.
    let starts = workspace.count("initialize");
    let other = workspace.outside("was-run-too");
    let server = install_server(&workspace.outside("other"), "fluffd", Some(&other));
    cli.configure(&fluff(&server, Some(workspace.root())));
    wait_until("the other server", || {
        run(&["check", "main.fluff"]);
        other.exists()
    });
    check("No diagnostics.");
    assert!(workspace.count("initialize") > starts);

    // What is wrong with the configuration is said instead of that the file is unknown.
    cli.configure("[languages.fluff]\nextensions = 'fluff'\n");
    wait_until("the problem", || {
        let (code, _, error) = run(&["check", "main.fluff"]);
        code == Some(1) && error.contains("command is missing")
    });
}

fn silence_only_means_something_if_the_user_says_so() {
    let workspace = Workspace::empty("mentions-only-errors");
    workspace.write("fluff.conf", "");
    workspace.write("clean.fluff", "price()\n");
    let server = install_server(&workspace.outside("tools"), "fluffd", None);
    let config = fluff(&server, Some(workspace.root()));
    let cli = Cli::new(&workspace);
    cli.configure(&config);
    let check = |file: &str, code: i32, expected: &str| {
        let check = cli.run(&["check", file]);
        assert_eq!(check.status.code(), Some(code), "{expected}: {check:?}");
        assert!(stdout(&check).contains(expected), "{expected}: {check:?}");
    };
    let hint = "'reports_before_answers' for [languages.Fluff]";
    check("clean.fluff", 3, hint);
    cli.configure(&format!("{config}reports_before_answers = true\n"));
    check("clean.fluff", 0, "No diagnostics.");
    for _ in 0..2 {
        workspace.write("main.fluff", "broken()\n");
        check("main.fluff", 0, "main.fluff is broken");
        // A compiler may not have got to this one.
        let reason = "errors in other files keep the compiler from looking at all of this one";
        check("clean.fluff", 3, reason);
        // The server says nothing about this, either.
        workspace.write("main.fluff", "price()\n");
        check("main.fluff", 0, "No diagnostics.");
        check("clean.fluff", 0, "No diagnostics.");
    }
    // What the server only tells the user is the reason for its silence.
    for _ in 0..2 {
        workspace.write("fluff.conf", "broken");
        check(
            "clean.fluff",
            3,
            "the language server says: fluff.conf is broken",
        );
        check(".", 3, "the language server says: fluff.conf is broken");
        workspace.write("fluff.conf", "fine");
        check("clean.fluff", 0, "No diagnostics.");
    }
}

fn errors_are_not_forgotten_when_documents_are_closed() {
    let workspace = Workspace::empty("mentions-only-news");
    workspace.write("main.fluff", "broken()\n");
    // More than stay open.
    for number in 0..130 {
        workspace.write(&format!("file{number}.fluff"), "price()\n");
    }
    let server = install_server(&workspace.outside("tools"), "fluffd", None);
    let config = fluff(&server, Some(workspace.root()));
    let cli = Cli::new(&workspace);
    cli.configure(&format!("{config}reports_before_answers = true\n"));
    for path in ["main.fluff", ".", ".", "main.fluff"] {
        let check = cli.run(&["check", path]);
        let text = stdout(&check);
        assert!(text.contains("main.fluff is broken"), "{path}: {check:?}");
    }
    let [opened, closed] =
        ["didOpen", "didClose"].map(|method| workspace.count(&format!("textDocument/{method}")));
    assert!(closed > 0, "{opened} opened, none closed");
    assert_eq!(workspace.count("initialize"), 1);
}

fn servers_of_added_languages_have_to_be_there() {
    let workspace = Workspace::empty("analyzes-text");
    workspace.write("main.fluff", "price()\n");
    let cli = Cli::new(&workspace);
    let missing = workspace.outside("tools").join("fluffd");
    cli.configure(&fluff(&missing, Some(workspace.root())));
    let check = cli.run(&["check", "main.fluff"]);
    let error = String::from_utf8_lossy(&check.stderr).into_owned();
    assert_eq!(check.status.code(), Some(1), "{check:?}");
    assert!(error.contains("fluffup install"), "{error}");
    let doctor = stdout(&cli.run(&["doctor"]));
    assert!(
        doctor.contains("Fluff") && doctor.contains("fluffup install"),
        "{doctor}"
    );
}

fn rename_that_breaks_something_is_undone() {
    let workspace = Workspace::new("analyzes-text");
    let lib = workspace.write("lib.ts", "export const price = 1;\n");
    let main = workspace.write("main.ts", "import { price } from './lib';\n");
    let cli = Cli::new(&workspace);
    let rename = cli.run(&["rename", "lib.ts", "price", "broken"]);
    assert_eq!(rename.status.code(), Some(1), "{rename:?}");
    let text = stdout(&rename);
    let expected = "Not renamed: price -> broken would have led to 2 new errors";
    assert!(text.starts_with(expected), "{text}");
    assert!(text.contains("main.ts is broken"), "{text}");
    assert!(text.trim_end().ends_with("[status: undone]"), "{text}");
    let read = |path: &Path| fs::read_to_string(path).expect("read file");
    assert_eq!(read(&lib), "export const price = 1;\n");
    assert_eq!(read(&main), "import { price } from './lib';\n");
}

fn moving_a_file_updates_its_imports() {
    let workspace = Workspace::new("analyzes-text");
    let lib_text = "export function price() {\n  return 1;\n}\n";
    let main_text = "import { price } from './lib';\r\nprice();\r\n";
    let lib = workspace.write("lib.ts", lib_text);
    let main = workspace.write("main.ts", main_text);
    workspace.write("README.md", "See lib.ts\n");
    let cli = Cli::new(&workspace);
    let read = |path: &Path| fs::read_to_string(path).expect("read file");

    let plan = cli.run(&["move", "lib.ts", "shop.ts", "--dry-run"]);
    assert_eq!(plan.status.code(), Some(0), "{plan:?}");
    assert!(
        stdout(&plan).starts_with("Would move lib.ts -> shop.ts"),
        "{plan:?}"
    );
    assert_eq!(
        (read(&lib), read(&main)),
        (lib_text.into(), main_text.into())
    );

    // This name is an error for the server, like `broken` in a file.
    let undone = cli.run(&["move", "lib.ts", "broken.ts"]);
    assert_eq!(undone.status.code(), Some(1), "{undone:?}");
    assert!(stdout(&undone).ends_with("[status: undone]"), "{undone:?}");
    assert_eq!(
        (read(&lib), read(&main)),
        (lib_text.into(), main_text.into())
    );
    assert!(!workspace.root().join("broken.ts").exists());

    let moved = cli.run(&["move", "lib.ts", "shop.ts"]);
    assert_eq!(moved.status.code(), Some(0), "{moved:?}");
    let text = stdout(&moved);
    assert!(text.starts_with("Moved lib.ts -> shop.ts"), "{text}");
    assert!(text.contains("README.md"), "{text}");
    assert!(!lib.exists());
    assert_eq!(read(&workspace.root().join("shop.ts")), lib_text);
    assert_eq!(read(&main), main_text.replace("./lib", "./shop"));

    let taken = cli.run(&["move", "shop.ts", "main.ts"]);
    assert_eq!(taken.status.code(), Some(1), "{taken:?}");
    assert_eq!(read(&main), main_text.replace("./lib", "./shop"));
}

const SHOP: &str = "export function price() {\n  return rate();\n}\n\nfunction rate() {\n  \
                    return 2;\n}\n\n// Nobody needs it.\nfunction old() {\n  return 3;\n}\n";

fn only_unused_code_is_deleted() {
    let workspace = Workspace::new("analyzes-text");
    let shop = workspace.write("shop.ts", SHOP);
    workspace.write("main.ts", "import { price } from './shop';\nprice();\n");
    let cli = Cli::new(&workspace);
    let read = |path: &Path| fs::read_to_string(path).expect("read file");

    let unused = cli.run(&["unused"]);
    assert_eq!(unused.status.code(), Some(0), "{unused:?}");
    let text = stdout(&unused);
    assert!(text.contains("shop.ts:9-12  fn old"), "{text}");
    assert!(!text.contains("price") && !text.contains("rate"), "{text}");

    let used = cli.run(&["delete", "shop.ts", "rate"]);
    assert_eq!(used.status.code(), Some(1), "{used:?}");
    assert!(stdout(&used).contains("shop.ts:2"), "{used:?}");
    assert_eq!(read(&shop), SHOP);

    let plan = cli.run(&["delete", "shop.ts", "old", "--dry-run"]);
    assert_eq!(plan.status.code(), Some(0), "{plan:?}");
    assert_eq!(read(&shop), SHOP);

    let deleted = cli.run(&["delete", "shop.ts", "old"]);
    assert_eq!(deleted.status.code(), Some(0), "{deleted:?}");
    let (kept, _) = SHOP.split_once("\n// Nobody").expect("comment");
    assert_eq!(read(&shop), kept);
}

fn code_is_found_by_its_name_and_its_users() {
    let workspace = Workspace::new("analyzes-text");
    workspace.write("shop.ts", SHOP);
    workspace.write(
        "main.ts",
        "import { price } from './shop';\nfunction total() {\n  return price();\n}\ntotal();\n",
    );
    let cli = Cli::new(&workspace);
    let found = cli.run(&["find", "rate"]);
    assert_eq!(found.status.code(), Some(0), "{found:?}");
    let text = stdout(&found);
    assert!(text.contains("shop.ts:L5-L7"), "{text}");
    assert!(
        text.contains("return 2;") && !text.contains("return 3;"),
        "{text}"
    );

    let callers = cli.run(&["callers", "shop.ts", "rate"]);
    assert_eq!(callers.status.code(), Some(0), "{callers:?}");
    let text = stdout(&callers);
    let at = |name: &str| {
        text.find(name)
            .unwrap_or_else(|| panic!("no {name}: {text}"))
    };
    assert!(at("price") < at("total"), "{text}");
}

fn one_call_can_ask_for_several_names_and_files() {
    let workspace = Workspace::new("analyzes-text");
    workspace.write("shop.ts", SHOP);
    workspace.write("main.ts", "import { price } from './shop';\nprice();\n");
    let cli = Cli::new(&workspace);
    let found = cli.run(&["find", "rate, price"]);
    assert_eq!(found.status.code(), Some(0), "{found:?}");
    assert_eq!(found.stdout, cli.run(&["find", "rate", "price"]).stdout);
    let text = stdout(&found);
    assert!(text.contains("L5-L7") && text.contains("L1-L3"), "{text}");

    let outlines = cli.run(&["outline", "shop.ts", "gone.ts", "main.ts", "--json"]);
    // The others are of use nevertheless.
    assert_eq!(outlines.status.code(), Some(1), "{outlines:?}");
    let outlines: Value = serde_json::from_slice(&outlines.stdout).expect("JSON");
    assert_eq!(outlines[0]["path"], "shop.ts", "{outlines}");
    assert_eq!(outlines[1]["requested"], "gone.ts", "{outlines}");
    assert_eq!(outlines[2]["path"], "main.ts", "{outlines}");

    let mut mcp = Mcp::start(&cli);
    let mut call = |tool: &str, arguments: Value| {
        mcp.call("1", tool, arguments);
        let response = mcp.receive();
        let text = response["result"]["content"][0]["text"].as_str();
        let text = text.expect("text").to_string();
        (text, response["result"]["isError"] == true)
    };
    let (context, is_error) = call(
        "context",
        json!({ "file": "shop.ts", "symbol": "price,rate" }),
    );
    assert!(!is_error, "{context}");
    assert!(
        context.contains("price") && context.contains("rate"),
        "{context}"
    );
    let (outline, is_error) = call("outline", json!({ "file": ["shop.ts", "gone.ts"] }));
    assert!(!is_error, "{outline}");
    assert!(outline.contains("fn price (L1-L3)"), "{outline}");
    assert!(
        outline.contains("gone.ts: error: file not found"),
        "{outline}"
    );
    let (outline, is_error) = call("outline", json!({ "file": "a.ts,b.ts" }));
    assert!(is_error, "{outline}");

    let (map, is_error) = call("outline", json!({ "file": "." }));
    assert!(!is_error, "{map}");
    assert_eq!(stdout(&cli.run(&["map"])).trim_end(), map);
    assert!(map.contains("2 source files"), "{map}");
    let at = |part: &str| map.find(part).unwrap_or_else(|| panic!("no {part}: {map}"));
    assert!(at("\n  main.ts (2 lines)") < at("\n  shop.ts ("), "{map}");
    assert!(map.contains("used by 1)\n    fn price, fn "), "{map}");
    mcp.finish();
}

fn imports_are_only_corrected_if_that_is_clear_and_right() {
    let workspace = Workspace::new("analyzes-text");
    let main = workspace.write("main.ts", "import { unused } from './lib';\ntax();\n");
    workspace.write("lib.ts", "export function tax() {}\n");
    let cli = Cli::new(&workspace);
    let read = || fs::read_to_string(&main).expect("read file");

    let fixed = cli.run(&["check", "main.ts", "--fix"]);
    assert_eq!(fixed.status.code(), Some(0), "{fixed:?}");
    let text = stdout(&fixed);
    let expected = "Changed imports of main.ts:\n  + tax from './lib'\n  - unused from './lib'\n";
    assert!(text.starts_with(expected), "{text}");
    assert!(text.contains("No diagnostics."), "{text}");
    assert_eq!(read(), "import { tax } from './lib';\ntax();\n");
    let again = stdout(&cli.run(&["check", "main.ts", "--fix"]));
    assert!(
        again.starts_with("No imports to add or remove.\n"),
        "{again}"
    );

    // Several files offer it, and none of the others has made a choice yet.
    workspace.write("other.ts", "export function tax() {}\n");
    workspace.write("main.ts", "tax();\n");
    let mut mcp = Mcp::start(&cli);
    let mut fix = |path: &str| {
        mcp.call("1", "check", json!({ "path": path, "fix": true }));
        let response = mcp.receive();
        let text = response["result"]["content"][0]["text"].as_str();
        text.expect("text").to_string()
    };
    let text = fix("main.ts");
    let expected = "Not added, choose one: tax from './lib' | tax from './other'\n";
    assert!(text.contains(expected), "{text}");
    assert_eq!(read(), "tax();\n");
    workspace.write("user.ts", "import { tax } from './other';\ntax();\n");
    let text = fix(".");
    assert!(text.contains("  + tax from './other'\n"), "{text}");
    assert_eq!(read(), "import { tax } from './other';\ntax();\n");

    // Whatever leads to a new error is taken back.
    for name in ["lib.ts", "other.ts", "user.ts"] {
        workspace.write(name, "");
    }
    workspace.write("main.ts", "tax();\n");
    workspace.write("broken.ts", "export function tax() {}\n");
    let undone = stdout(&cli.run(&["check", "main.ts", "--fix"]));
    let expected = "Imports not changed, because that would have led to new errors:\n";
    assert!(undone.starts_with(expected), "{undone}");
    assert!(undone.contains("main.ts is broken"), "{undone}");
    assert_eq!(read(), "tax();\n");
    let json = stdout(&cli.run(&["check", "main.ts", "--fix", "--json"]));
    let json: Value = serde_json::from_str(&json).expect("JSON");
    assert_eq!(json["imports"]["outcome"], "undone", "{json}");
    mcp.finish();
}

fn the_last_changes_can_be_taken_back() {
    let workspace = Workspace::new("analyzes-text");
    let lib_text = "export function price() {\n  return 1;\n}\n";
    let main_text = "import { price } from './lib';\nprice();\n";
    let lib = workspace.write("lib.ts", lib_text);
    let main = workspace.write("main.ts", main_text);
    let cli = Cli::new(&workspace);
    let read = |path: &Path| fs::read_to_string(path).expect("read file");
    let nothing = cli.run(&["undo"]);
    assert_eq!(nothing.status.code(), Some(1), "{nothing:?}");

    assert!(cli
        .run(&["rename", "lib.ts", "price", "cost"])
        .status
        .success());
    let mut mcp = Mcp::start(&cli);
    let mut call = |tool: &str, arguments: Value| {
        mcp.call("1", tool, arguments);
        let response = mcp.receive();
        let text = response["result"]["content"][0]["text"].as_str();
        text.expect("text").to_string()
    };
    let moved = call(
        "rename",
        json!({ "file": "lib.ts", "new_name": "in/shop.ts" }),
    );
    assert!(moved.ends_with("\nTo take it back: undo: true"), "{moved}");
    assert!(!lib.exists());

    let plan = stdout(&cli.run(&["undo", "--dry-run"]));
    let expected = "Would take back: move lib.ts -> in/shop.ts\n  in/shop.ts -> lib.ts\n";
    assert!(plan.starts_with(expected), "{plan}");
    let undone = call("rename", json!({ "undo": true }));
    assert!(undone.starts_with("Taken back: move lib.ts"), "{undone}");
    assert!(undone.contains("1 earlier can be taken back"), "{undone}");
    assert!(!workspace.root().join("in").exists());
    assert!(read(&main).contains("cost } from './lib'"));

    // Nothing is put back over what somebody has written since.
    let mine = read(&main) + "// mine\n";
    workspace.write("main.ts", &mine);
    let refused = cli.run(&["undo"]);
    assert_eq!(refused.status.code(), Some(1), "{refused:?}");
    assert!(
        String::from_utf8_lossy(&refused.stderr).contains("main.ts"),
        "{refused:?}"
    );
    assert_eq!(read(&main), mine);
    assert!(read(&lib).contains("cost"));
    workspace.write("main.ts", mine.trim_end_matches("// mine\n"));
    assert!(cli.run(&["undo"]).status.success());
    assert_eq!(
        (read(&lib), read(&main)),
        (lib_text.into(), main_text.into())
    );
    mcp.finish();
}

fn review_tells_what_uncommitted_changes_do() {
    let workspace = Workspace::new("analyzes-text");
    workspace.write("shop.ts", SHOP);
    workspace.write("main.ts", "import { price } from './shop';\nprice();\n");
    let git = |args: &[&str]| {
        let mut git = std::process::Command::new("git");
        git.args(["-c", "user.name=test", "-c", "user.email=test@example.com"]);
        git.args(["-c", "core.autocrlf=false", "-c", "commit.gpgsign=false"]);
        let output = git.args(args).current_dir(workspace.root()).output();
        let output = output.expect("run git");
        assert!(output.status.success(), "{output:?}");
    };
    git(&["init", "--quiet"]);
    git(&["add", "shop.ts", "main.ts"]);
    git(&["commit", "--quiet", "-m", "first"]);
    let cli = Cli::new(&workspace);
    workspace.write("shop.ts", &SHOP.replace("rate();", "rate() * 2;"));
    let review = stdout(&cli.run(&["review"]));
    assert!(
        review.contains("changed fn price (L1-L3), used once"),
        "{review}"
    );
    assert!(!review.contains("old"), "{review}");

    workspace.write("shop.ts", &SHOP.replace("return 2;", "return broken;"));
    let review = cli.run(&["review"]);
    // A complete result, like that of `check`.
    assert_eq!(review.status.code(), Some(0), "{review:?}");
    assert!(stdout(&review).contains("shop.ts is broken"), "{review:?}");
}

fn affected_tests_are_named_and_only_run_in_trusted_projects() {
    let workspace = Workspace::cargo();
    let cli = Cli::new(&workspace);
    let named = stdout(&cli.run(&["tests", "base/src/lib.rs"]));
    assert!(
        named.starts_with("Run: cargo test -p base -p demo\n[status: not run"),
        "{named}"
    );
    let tests = cli.run(&["tests", "base/src/lib.rs", "--run"]);
    assert_eq!(tests.status.code(), Some(3), "{tests:?}");
    assert!(stdout(&tests).contains("trusted_workspaces"), "{tests:?}");
}

/// The server for Java runs the build of a project, so it is the same for every file of it.
fn claude_is_told_once_that_files_cannot_be_checked() {
    let workspace = Workspace::new("analyzes-text");
    let cli = Cli::new(&workspace);
    let edit = |name: &str| {
        let file = workspace.write(name, "class A {}\n");
        let mut hook = cli.command(&["hook", "--claude"]);
        // Finds no server, whatever is installed on this system.
        hook.env("PATH", "")
            .env("CALLWAKE_TOOLS_DIR", cli.home.path());
        run_claude_hook(hook, &edit_of(&file))
    };
    let first = context_of(&edit("A.java"));
    assert!(first.starts_with("[callwake] unavailable: "), "{first}");
    let second = edit("B.java");
    assert_eq!(second.status.code(), Some(0), "{second:?}");
    assert!(second.stdout.is_empty(), "{second:?}");
}

fn setup_changes_nothing_without_consent() {
    let workspace = Workspace::new("echo");
    workspace.write("app/A.java", "class A {}\n");
    workspace.write("app/pom.xml", "<project/>\n");
    let cli = Cli::new(&workspace);
    let home = cli.home.path().join("clients");
    fs::create_dir_all(home.join(".claude")).expect("create home");
    let tools = cli.home.path().join("tools");
    let run = |args: &[&str]| {
        let mut setup = cli.command(&["setup", "--home"]);
        setup.arg(&home).args(args);
        setup.env("PATH", "").env("CALLWAKE_TOOLS_DIR", &tools);
        let output = setup.output().expect("run setup");
        assert_eq!(output.status.code(), Some(0), "{output:?}");
        stdout(&output)
    };
    // The tests have no terminal to ask in.
    for args in [["--dry-run"].as_slice(), &["--dry-run", "--yes"], &[]] {
        let text = run(args);
        assert!(text.contains("download jdtls "), "{text}");
        assert!(text.contains("https://download.eclipse.org/"), "{text}");
        assert!(text.contains("settings.json"), "{text}");
        assert!(text.contains("Nothing was changed"), "{text}");
        assert!(!tools.exists());
        let entries = fs::read_dir(home.join(".claude")).expect("read home");
        assert_eq!(entries.count(), 0);
        assert!(!home.join(".claude.json").exists());
    }
    let text = run(&["--no-clients", "--dry-run"]);
    assert!(!text.contains("settings.json"), "{text}");
}

fn trust_is_only_given_when_named() {
    let workspace = Workspace::new("echo");
    workspace.write("A.java", "class A {}\n");
    let cli = Cli::new(&workspace);
    // Looks like the installed server, so that there is nothing to download.
    let tools = cli.home.path().join("tools");
    let bin = tools.join("jdtls").join("bin");
    fs::create_dir_all(&bin).expect("create tools");
    for name in ["jdtls", "jdtls.bat"] {
        fs::write(bin.join(name), "").expect("write server");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::Permissions::from_mode(0o755);
            fs::set_permissions(bin.join(name), mode).expect("make executable");
        }
    }
    let run = |args: &[&str]| {
        let mut setup = cli.command(&["setup", "--no-clients"]);
        setup.args(args).env("CALLWAKE_TOOLS_DIR", &tools);
        stdout(&setup.output().expect("run setup"))
    };
    let text = run(&["--yes"]);
    assert!(
        text.contains("not used for projects that are not in trusted_workspaces"),
        "{text}"
    );
    let text = run(&["--trust"]);
    assert!(text.contains("to trusted_workspaces in "), "{text}");
    assert!(text.contains("jdtls -> "), "{text}");
}

fn dependents_are_checked_on_request() {
    let workspace = Workspace::new("analyzes-text");
    workspace.write("lib.ts", "export const a = 1;\n");
    workspace.write("main.ts", "import './lib';\nexport const broken = 1;\n");
    workspace.write("other.ts", "export const broken = 1;\n");
    let cli = Cli::new(&workspace);
    let alone = stdout(&cli.run(&["check", "lib.ts"]));
    assert!(alone.contains("No diagnostics."), "{alone}");
    let check = cli.run(&["check", "lib.ts", "--dependents"]);
    assert_eq!(check.status.code(), Some(0), "{check:?}");
    let text = stdout(&check);
    assert!(text.contains("main.ts is broken"), "{text}");
    assert!(!text.contains("other.ts"), "{text}");
    let scope =
        "[status: complete | scope: 2 of 2 files, which are lib.ts and all that depend on it]";
    assert!(text.trim_end().ends_with(scope), "{text}");
}

/// Claude Code runs hooks in the directory that the session has moved to, while files elsewhere in
/// its project are edited as well.
fn claude_hook_also_covers_the_project_of_the_session() {
    let workspace = Workspace::new("analyzes-text");
    let main = workspace.write("main.ts", "export const a = 1;\n");
    let elsewhere = TempDir::new().expect("create directory");
    let cli = Cli::new(&workspace);
    let run = |project: Option<&Path>| {
        let mut command = cli.command(&["hook", "--claude"]);
        command.current_dir(elsewhere.path());
        command.env_remove("CLAUDE_PROJECT_DIR");
        if let Some(project) = project {
            command.env("CLAUDE_PROJECT_DIR", project);
        }
        context_of(&run_claude_hook(command, &edit_of(&main)))
    };
    let context = run(Some(workspace.root()));
    assert!(
        context.starts_with("[callwake] complete: no errors in main.ts"),
        "{context}"
    );
    for project in [None, Some(elsewhere.path())] {
        let context = run(project);
        assert!(context.starts_with("[callwake] unavailable: "), "{context}");
        let reason = "main.ts was not checked: it is outside of the project\n";
        assert!(context.ends_with(reason), "{context}");
    }
}

fn failed_checks_state_that_nothing_was_checked() {
    let workspace = Workspace::new("analyzes-text");
    workspace.write("fine.ts", "export const a = 1;\n");
    let cli = Cli::new(&workspace);
    let check = cli.run(&["check", "gone.ts"]);
    assert_eq!(check.status.code(), Some(1), "{check:?}");
    assert!(
        stdout(&check).starts_with("[status: unavailable"),
        "{check:?}"
    );
    let check = cli.run(&["check", "gone.ts", "--json"]);
    let report: Value = serde_json::from_slice(&check.stdout).expect("JSON report");
    assert_eq!(report["status"], "unavailable");

    let mut server = cli
        .command(&["mcp"])
        .stdin(Stdio::piped())
        .spawn()
        .expect("spawn MCP server");
    let mut stdin = server.stdin.take().expect("stdin");
    let mut replies = BufReader::new(server.stdout.take().expect("stdout"));
    for (path, is_error, status) in [
        (
            "fine.ts",
            false,
            "[status: complete | scope: file fine.ts only]",
        ),
        ("gone.ts", true, "[status: unavailable"),
    ] {
        let call = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": { "name": "check", "arguments": { "path": path } }
        });
        writeln!(stdin, "{call}").expect("send call");
        let mut line = String::new();
        replies.read_line(&mut line).expect("read reply");
        let reply: Value = serde_json::from_str(&line).expect("reply JSON");
        assert_eq!(reply["result"]["isError"], is_error, "{reply}");
        let text = reply["result"]["content"][0]["text"].as_str();
        assert!(text.is_some_and(|text| text.contains(status)), "{reply}");
    }
    drop(stdin);
    server.wait().expect("MCP server exits");

    // An answer of a daemon that does not know about statuses is never called clean.
    let old: DiagnosticsSummary = serde_json::from_value(
        json!({ "diagnostics": [], "total_count": 0, "truncated_count": 0 }),
    )
    .expect("summary of an earlier version");
    let text = format_check_text(&old, None);
    assert!(text.starts_with("[status: partial"), "{text}");
}
