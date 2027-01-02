//! What is special about `bash-language-server`.
//!
//! It finds out where names are used, and leaves the problems to ShellCheck, which Callwake runs
//! itself.

use serde_json::json;

use crate::lsp::launch::Launch;

/// The program that finds the problems.
pub const CHECKER: &str = "shellcheck";

/// Most scripts of a project in which the server looks for uses of a name.
const MAX_SCRIPTS: u32 = 10_000;

/// What the server logs after it has read all scripts of a project.
const SCRIPTS_READ: &str = "BackgroundAnalysis: Completed after";

pub fn configure(launch: &mut Launch) {
    launch.set_settings(json!({
        "bashIde": {
            "shellcheckPath": "",
            "shfmt": { "path": "" },
            "backgroundAnalysisMaxFiles": MAX_SCRIPTS
        }
    }));
}

/// Returns true if a message in the log tells that all scripts were read.
pub fn has_read_scripts(message: &str) -> bool {
    message.contains(SCRIPTS_READ)
}
