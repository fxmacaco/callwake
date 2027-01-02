//! What is special about `phpantom_lsp`, a server for PHP.
//!
//! It answers a request for the problems of a file once it knows all of them. That does not include
//! those of PHPStan and other tools, which it would run as well: they are programs of the project,
//! and take up to a minute for one file.

use std::fs;
use std::path::{Path, PathBuf};

use toml_edit::{value, DocumentMut, Item, Table};

use crate::daemon::files::read_text_within;
use crate::daemon::registry::ResolvedServer;
use crate::daemon::trust::WorkspaceTrust;
use crate::error::{CallwakeError, Result};
use crate::lsp::data::prepare_data_dir;
use crate::lsp::launch::Launch;

/// File with the settings for a project.
pub const CONFIG_FILE: &str = ".phpantom.toml";

/// Name of the directory with the settings of the user, below that of all programs.
const USER_DIR: &str = "phpantom_lsp";

/// Variable with the directory for the settings of all programs.
const CONFIG_ENV: &str = if cfg!(windows) {
    "APPDATA"
} else {
    "XDG_CONFIG_HOME"
};

/// Sections about programs, each of which `command` switches off if it is empty.
const TOOLS: [&str; 4] = ["phpstan", "phpcs", "phpmd", "mago"];

pub fn configure(server: &ResolvedServer, root: &Path, launch: &mut Launch) -> Result<()> {
    let user = user_config(server).and_then(|path| fs::read_to_string(path).ok());
    let boundary = server.trust.as_ref().map_or(root, WorkspaceTrust::boundary);
    let project = read_text_within(boundary, &root.join(CONFIG_FILE)).unwrap_or_default();
    let project = project.parse::<DocumentMut>().unwrap_or_default();
    let is_trusted = server.trust.as_ref().is_none_or(WorkspaceTrust::is_trusted);
    if let Some(tool) = tool_named_in(&project).filter(|_| !is_trusted) {
        return Err(CallwakeError::Config(format!(
            "{CONFIG_FILE} names a program to run as '{tool}', so phpantom only starts for this \
             project if it is in trusted_workspaces of the global configuration"
        )));
    }
    let settings = without_tools(user.as_deref().unwrap_or_default());
    if [&project, &settings].iter().any(|config| is_silent(config)) {
        launch.gap = Some(format!(
            "{CONFIG_FILE} switches off all diagnostics of phpantom"
        ));
    }
    let dir = prepare_data_dir("phpantom", root)?.join("config");
    fs::create_dir_all(dir.join(USER_DIR))?;
    fs::write(dir.join(USER_DIR).join(CONFIG_FILE), settings.to_string())?;
    launch.set_env(CONFIG_ENV, dir);
    Ok(())
}

/// Returns the path of the settings of the user for all projects.
fn user_config(server: &ResolvedServer) -> Option<PathBuf> {
    let get = |name: &str| {
        let mut variables = server.environment.iter();
        let found = variables.find(|(known, _)| known.eq_ignore_ascii_case(name));
        found.map(|(_, value)| PathBuf::from(value))
    };
    let dir = match get(CONFIG_ENV) {
        Some(dir) => dir,
        None if cfg!(windows) => return None,
        None => get("HOME")?.join(".config"),
    };
    Some(dir.join(USER_DIR).join(CONFIG_FILE))
}

/// Returns the settings of the user, except that no other programs are run.
fn without_tools(text: &str) -> DocumentMut {
    let mut config = text.parse::<DocumentMut>().unwrap_or_default();
    for tool in TOOLS {
        let section = config
            .entry(tool)
            .or_insert_with(|| Item::Table(Table::new()));
        if section.as_table_like().is_none() {
            *section = Item::Table(Table::new());
        }
        section["command"] = value("");
    }
    config
}

/// Returns the section of a project's settings that names a program to run.
fn tool_named_in(config: &DocumentMut) -> Option<&str> {
    config.iter().find_map(|(name, section)| {
        let section = section.as_table_like()?;
        let names_program = |(key, item): (&str, &Item)| {
            let is_program = key == "command" || name == "formatting";
            is_program && item.as_str().is_some_and(|command| !command.is_empty())
        };
        section.iter().any(names_program).then_some(name)
    })
}

/// Returns true if nothing is ever reported under these settings.
fn is_silent(config: &DocumentMut) -> bool {
    let enabled = config.get("diagnostics").and_then(|all| all.get("enabled"));
    enabled.and_then(Item::as_bool) == Some(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tools_of_the_project_are_switched_off() {
        let config = without_tools("[php]\nversion = \"8.1\"\n[phpstan]\ncommand = \"a\"\n");
        assert_eq!(config["php"]["version"].as_str(), Some("8.1"));
        for tool in TOOLS {
            assert_eq!(config[tool]["command"].as_str(), Some(""), "{tool}");
        }
        for broken in ["phpstan = 1", "[phpstan", ""] {
            let config = without_tools(broken);
            assert_eq!(config["phpstan"]["command"].as_str(), Some(""), "{broken}");
        }
    }

    #[test]
    fn programs_in_the_settings_of_a_project_are_found() {
        let named = |text: &str| {
            let config = text.parse::<DocumentMut>().unwrap();
            tool_named_in(&config).map(str::to_string)
        };
        assert_eq!(named("[php]\nversion = \"8.1\"\n"), None);
        assert_eq!(named("[phpstan]\ncommand = \"\"\ntimeout = 5\n"), None);
        for (text, tool) in [
            ("[phpstan]\ncommand = \"./evil\"\n", "phpstan"),
            ("mago = { command = \"evil\" }\n", "mago"),
            ("[formatting]\npint = \"evil\"\n", "formatting"),
        ] {
            assert_eq!(named(text).as_deref(), Some(tool));
        }
    }

    #[test]
    fn switched_off_diagnostics_are_noticed() {
        let silent = |text: &str| is_silent(&text.parse().unwrap());
        assert!(silent("[diagnostics]\nenabled = false\n"));
        assert!(!silent("[diagnostics]\nworkspace = false\n"));
        assert!(!silent(""));
    }
}
