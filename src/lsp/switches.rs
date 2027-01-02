//! Comments and settings that have a language server report nothing in a file, whatever is in it.
//!
//! Its command line counterpart stays silent as well. But a file in which nothing was looked for is
//! not the same as one without errors.

use std::path::{Path, PathBuf};

use serde_json::Value;

use crate::daemon::files::read_text_within;
use crate::daemon::root::{is_path_within_root, Language};
use crate::lsp::lua;
use crate::lsp::masking::only_scripts;
use crate::tools::tsconfig::parse_jsonc;

/// Settings of Luau for a directory and all below it.
const LUAU_CONFIG: &str = ".luaurc";

/// Returns what is not checked in at least one of the `files` of the project in `root`.
pub fn limits(files: &[PathBuf], root: &Path) -> Option<String> {
    switched_off(files, root).or_else(|| {
        let is_lua = |file: &PathBuf| Language::from_path(file).ok() == Some(Language::Lua);
        files.iter().any(is_lua).then(|| lua_setting(root))?
    })
}

fn switched_off(files: &[PathBuf], root: &Path) -> Option<String> {
    let switch = files.iter().find_map(|file| {
        let language = Language::from_path(file).ok()?;
        switch_of(language)?;
        let text = read_text_within(root, file).ok()?;
        let switch = switch_in(&text, language).map(str::to_string);
        switch.or_else(|| luau_setting(&text, file, root).filter(|_| language == Language::Luau))
    })?;
    Some(match files.len() {
        1 => format!("{switch} switches off the checks of this file"),
        _ => format!("{switch} switches off the checks of at least one file"),
    })
}

/// Returns the comment that switches everything off, and how comments start.
fn switch_of(language: Language) -> Option<(&'static str, &'static str)> {
    Some(match language {
        Language::TypeScript | Language::JavaScript | Language::Vue | Language::Svelte => {
            ("@ts-nocheck", "//")
        }
        Language::Python => ("# type: ignore", "#"),
        Language::Luau => ("--!nocheck", "--"),
        Language::Lua => ("---@diagnostic disable", "--"),
        _ => return None,
    })
}

/// Returns the comment at the top of `text` that switches everything off.
fn switch_in(text: &str, language: Language) -> Option<&'static str> {
    let (switch, comment) = switch_of(language)?;
    if !text.contains(switch) {
        return None;
    }
    let is_component = matches!(language, Language::Vue | Language::Svelte);
    let scripts = is_component.then(|| only_scripts(text).0);
    let mut is_in_block = false;
    for line in scripts.as_deref().unwrap_or(text).lines() {
        let line = line.trim().trim_start_matches('\u{feff}');
        if is_in_block || (line.starts_with("/*") && comment == "//") {
            is_in_block = !line.contains("*/");
        } else if line.starts_with(comment) {
            let is_switch = match language {
                // These take the names of rules, and only count for everything without any.
                Language::Python | Language::Lua => line == switch,
                Language::Luau => line.starts_with(switch),
                _ => {
                    let comment = line.trim_start_matches('/').trim_start();
                    comment.starts_with(switch)
                }
            };
            if is_switch {
                return Some(switch);
            }
        } else if !line.is_empty() {
            return None;
        }
    }
    None
}

/// Returns the configuration that switches off the checks for a file with this `text`.
fn luau_setting(text: &str, file: &Path, root: &Path) -> Option<String> {
    // What a file says about itself counts first.
    let says_itself =
        |line: &str| line.starts_with("--!strict") || line.starts_with("--!nonstrict");
    if text.lines().any(says_itself) {
        return None;
    }
    let dirs = file.ancestors().skip(1);
    let mut dirs = dirs.take_while(|dir| is_path_within_root(dir, root));
    let mode = dirs.find_map(|dir| {
        let config = parse_jsonc(&read_text_within(root, &dir.join(LUAU_CONFIG)).ok()?)?;
        config["languageMode"].as_str().map(str::to_string)
    });
    (mode? == "nocheck").then(|| format!("{LUAU_CONFIG} (nocheck)"))
}

/// Returns what to say about a project for Lua that leaves out the files it ignores. Which ones these
/// are depends on settings and on git.
fn lua_setting(root: &Path) -> Option<String> {
    const SETTING: &str = "ignoredFiles";
    let configs = lua::CONFIG_FILES.iter().filter_map(|name| {
        let config = parse_jsonc(&read_text_within(root, &root.join(name)).ok()?)?;
        Some((name, config))
    });
    let dotted = format!("diagnostics.{SETTING}");
    let is_off = |config: &Value| {
        let values = [&config["diagnostics"][SETTING], &config[&dotted]];
        values.contains(&&Value::from("Disable"))
    };
    let mut configs = configs.filter(|(_, config)| is_off(config) || is_off(&config["Lua"]));
    let (name, _) = configs.next()?;
    Some(format!(
        "{name} switches off the checks of all files that the project ignores ({dotted})"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn switches_only_count_at_the_top() {
        let found = |language, text: &str| switch_in(text, language).is_some();
        use Language::{JavaScript, Lua, Luau, Python, Svelte, TypeScript};
        for (language, text) in [
            (TypeScript, "// @ts-nocheck\nlet a: number = '';\n"),
            (
                TypeScript,
                "/*\n * License\n */\n\n//@ts-nocheck\nlet a = 1;\n",
            ),
            (JavaScript, "/* eslint */\n// @ts-nocheck old code\na();\n"),
            (
                Svelte,
                "<script>\n// @ts-nocheck\nlet a;\n</script>\n<p>a</p>\n",
            ),
            (Python, "# License\n# type: ignore\nimport a\n"),
            (Luau, "--!nocheck\nlocal a = 1\n"),
            (Lua, "---@diagnostic disable\nlocal a = 1\n"),
        ] {
            assert!(found(language, text), "{text}");
        }
        for (language, text) in [
            (TypeScript, "let a = 1;\n// @ts-nocheck\n"),
            (TypeScript, "// Do not use @ts-nocheck here.\nlet a = 1;\n"),
            (Python, "import a\n# type: ignore\n"),
            (Python, "# type: ignore[import]\nimport a\n"),
            (Lua, "---@diagnostic disable: undefined-global\na()\n"),
            (Luau, "--!strict\nlocal a = '--!nocheck'\n"),
            (Language::Go, "// @ts-nocheck\n"),
        ] {
            assert!(!found(language, text), "{text}");
        }
    }

    #[test]
    fn files_without_checks_are_named() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join("old")).unwrap();
        fs::write(
            root.join("old/.luaurc"),
            "{ \"languageMode\": \"nocheck\" }",
        )
        .unwrap();
        let file = |name: &str, text: &str| {
            fs::write(root.join(name), text).unwrap();
            root.join(name)
        };
        let good = file("a.ts", "let a = 1;\n");
        let switched = file("b.ts", "// @ts-nocheck\n");
        assert_eq!(limits(std::slice::from_ref(&good), root), None);
        let one = limits(std::slice::from_ref(&switched), root).unwrap();
        assert_eq!(one, "@ts-nocheck switches off the checks of this file");
        let some = limits(&[good, switched], root).unwrap();
        assert!(some.ends_with("at least one file"), "{some}");

        let script = file("a.lua", "local a = 1\n");
        assert_eq!(limits(std::slice::from_ref(&script), root), None);
        file(
            ".luarc.json",
            "{ \"diagnostics\": { \"ignoredFiles\": \"Disable\" } }",
        );
        assert!(limits(&[script], root).unwrap().starts_with(".luarc.json"));

        let old = file("old/a.luau", "local a = 1\n");
        assert!(limits(&[old], root).unwrap().starts_with(".luaurc"));
        let strict = file("old/b.luau", "--!strict\nlocal a = 1\n");
        assert_eq!(limits(&[strict], root), None);
    }
}
