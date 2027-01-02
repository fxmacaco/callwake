//! What is special about `zls`, the language server for Zig.
//!
//! It knows the syntax, and where names are used. Types are left to the compiler, see
//! `daemon::zig`.

use serde_json::json;

use crate::daemon::registry::ResolvedServer;
use crate::daemon::root::Language;
use crate::lsp::launch::Launch;
use crate::lsp::masking::mask_comments;
use crate::lsp::uri::display_path;

/// The compiler.
pub const COMPILER: &str = "zig";

pub fn configure(server: &ResolvedServer, launch: &mut Launch) {
    let mut settings = json!({ "enable_build_on_save": false });
    if let Some(compiler) = server.find_in_path(COMPILER) {
        settings["zig_exe_path"] = json!(display_path(&compiler));
    }
    launch.set_settings(json!({ "zls": settings }));
}

/// Returns the names of files and modules that a file imports, and of the data in it.
pub fn imports(text: &str) -> Vec<String> {
    let code = mask_comments(text, Language::Zig);
    let mut found = Vec::new();
    for call in ["@import(", "@embedFile("] {
        for (at, _) in code.match_indices(call) {
            let argument = code[at + call.len()..].trim_start();
            let name = argument
                .strip_prefix('"')
                .and_then(|rest| rest.split('"').next());
            found.extend(name.map(str::to_string));
        }
    }
    found
}
