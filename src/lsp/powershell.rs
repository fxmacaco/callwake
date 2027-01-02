//! What is special about PowerShell Editor Services.
//!
//! It is a module that runs in PowerShell. It is only asked about symbols: the problems of scripts
//! are found by the analyzer that comes with it, see [`crate::daemon::powershell`].

use std::path::{Path, PathBuf};
use std::{env, fs};

use serde_json::json;

use crate::daemon::files::read_text_within;
use crate::daemon::registry::ResolvedServer;
use crate::daemon::trust::WorkspaceTrust;
use crate::error::{CallwakeError, Result};
use crate::lsp::data::prepare_data_dir;
use crate::lsp::launch::Launch;
use crate::lsp::uri::display_path;

/// The programs that can run the module, best first.
pub const PROGRAMS: &[&str] = if cfg!(windows) {
    &["pwsh", "powershell"]
} else {
    &["pwsh"]
};

/// File with the rules that a project wants to have checked.
pub const RULES_FILE: &str = "PSScriptAnalyzerSettings.psd1";

/// Characters that end a string in single quotes.
const QUOTES: [char; 5] = ['\'', '\u{2018}', '\u{2019}', '\u{201a}', '\u{201b}'];

/// Returns where the extension of VS Code for PowerShell keeps the module, latest version first.
pub fn extension_dirs() -> Vec<PathBuf> {
    let home = env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" });
    let Some(home) = home.map(PathBuf::from) else {
        return Vec::new();
    };
    let entries = fs::read_dir(home.join(".vscode/extensions"));
    let mut found: Vec<(Vec<u32>, PathBuf)> = entries
        .ok()
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name();
            let version = name.to_str()?.strip_prefix("ms-vscode.powershell-")?;
            let numbers = version.split(['.', '-']).map_while(|n| n.parse().ok());
            let dir = entry.path().join("modules/PowerShellEditorServices");
            Some((numbers.collect(), dir))
        })
        .collect();
    found.sort_by(|a, b| b.cmp(a));
    found.into_iter().map(|(_, dir)| dir).collect()
}

/// Arguments with which PowerShell runs the command that follows them, and nothing of the user.
pub const SHELL_ARGS: [&str; 6] = [
    "-NoLogo",
    "-NoProfile",
    "-NonInteractive",
    "-ExecutionPolicy",
    "Bypass",
    "-Command",
];

/// Returns the program that runs `server`.
pub fn shell(server: &ResolvedServer) -> Result<PathBuf> {
    let shell = PROGRAMS.iter().find_map(|name| server.find_in_path(name));
    shell.ok_or_else(|| {
        CallwakeError::Config(format!(
            "PowerShell Editor Services needs PowerShell ({}), which is not in PATH",
            PROGRAMS.join(" or ")
        ))
    })
}

/// Returns the directory with the modules that come with `server`, among them itself.
pub fn bundled_modules(server: &ResolvedServer) -> &Path {
    let script = &server.executable;
    script.parent().and_then(Path::parent).unwrap_or(script)
}

pub fn configure(server: &ResolvedServer, root: &Path, launch: &mut Launch) -> Result<()> {
    launch.program = shell(server)?;
    let script = &server.executable;
    let modules = bundled_modules(server);
    let data = prepare_data_dir("powershell-editor-services", root)?;
    let version = env!("CARGO_PKG_VERSION").split('-').next();
    let command = format!(
        "& {} -HostName callwake -HostProfileId callwake -HostVersion {} -BundledModulesPath {} \
         -LogPath {} -LogLevel Warning -SessionDetailsPath {} -Stdio",
        quoted(script),
        version.unwrap_or("1.0.0"),
        quoted(modules),
        quoted(&data.join("logs")),
        quoted(&data.join("session.json")),
    );
    let args = SHELL_ARGS.iter().copied().chain([command.as_str()]);
    launch.args = args.map(str::to_string).collect();
    launch.set_settings(json!({
        "powershell": { "enableProfileLoading": false, "scriptAnalysis": { "enable": false } }
    }));
    Ok(())
}

/// Which rules apply to the scripts of a project.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Rules {
    /// The file with those that the project has chosen.
    pub file: Option<PathBuf>,
    /// Why that file is not used.
    pub gap: Option<String>,
}

pub fn rules_of(server: &ResolvedServer, root: &Path) -> Rules {
    let file = root.join(RULES_FILE);
    let boundary = server.trust.as_ref().map_or(root, WorkspaceTrust::boundary);
    let Ok(text) = read_text_within(boundary, &file) else {
        return Rules::default();
    };
    let is_trusted = server.trust.as_ref().is_none_or(WorkspaceTrust::is_trusted);
    if is_trusted || !loads_rules(&text) {
        return Rules {
            file: Some(file),
            gap: None,
        };
    }
    Rules {
        file: None,
        gap: Some(format!(
            "the rules that {RULES_FILE} loads were not used, because the project is not in \
             trusted_workspaces"
        )),
    }
}

/// Returns true if settings for the analysis name rules of their own, which are scripts.
fn loads_rules(text: &str) -> bool {
    // A backtick before a letter means nothing in a name.
    let text = text.replace('`', "").to_ascii_lowercase();
    text.contains("customrulepath")
}

/// Returns `path` as a string that PowerShell takes as it is.
fn quoted(path: &Path) -> String {
    let mut text = String::from("'");
    for c in display_path(path).chars() {
        if QUOTES.contains(&c) {
            text.push(c);
        }
        text.push(c);
    }
    text.push('\'');
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_cannot_end_the_string_they_are_in() {
        for (path, text) in [
            ("/home/a b/$x", "'/home/a b/$x'"),
            ("/home/it's", "'/home/it''s'"),
            ("/home/it\u{2019}s", "'/home/it\u{2019}\u{2019}s'"),
        ] {
            assert_eq!(quoted(Path::new(path)), text);
        }
    }

    #[test]
    fn rules_of_untrusted_projects_cannot_run() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let rules = |is_trusted: bool| {
            let server = ResolvedServer::for_tests("powershell-editor-services", root, is_trusted);
            rules_of(&server, root)
        };
        assert_eq!(rules(false), Rules::default());
        let file = root.join(RULES_FILE);
        std::fs::write(&file, "@{ Severity = 'Error' }").unwrap();
        assert_eq!(rules(false).file, Some(file.clone()));
        std::fs::write(&file, "@{ CustomRulePath = './rules' }").unwrap();
        assert_eq!(rules(true).file, Some(file));
        let refused = rules(false);
        assert_eq!(refused.file, None);
        assert!(refused.gap.unwrap().contains("trusted_workspaces"));
    }

    #[test]
    fn settings_with_rules_of_their_own_are_recognized() {
        assert!(loads_rules("@{ CustomRulePath = './rules' }"));
        assert!(loads_rules("@{ \"custom`RulePath\" = './rules' }"));
        assert!(!loads_rules(
            "@{ ExcludeRules = @('PSAvoidUsingWriteHost') }"
        ));
    }
}
