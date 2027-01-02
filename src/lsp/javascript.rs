//! Tells where the compiler of TypeScript only looks at the syntax of JavaScript, and where a
//! configuration does not say what it seems to.
//!
//! Without `checkJs`, neither a server nor `tsc` says anything about a name that does not exist or a
//! module that is gone, which is not the same as having found nothing.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use serde_json::Value;

use crate::daemon::files::read_text_within;
use crate::daemon::root::{is_file_on_disk, is_path_within_root};
use crate::lsp::masking::only_scripts;
use crate::tools::tsconfig::parse_jsonc;

const LIMITS: &str = "only the syntax of JavaScript is checked without checkJs";

/// Options that make the compiler report more.
const STRICT_OPTIONS: &[&str] = &[
    "allowUnreachableCode",
    "allowUnusedLabels",
    "checkJs",
    "exactOptionalPropertyTypes",
    "noFallthroughCasesInSwitch",
    "noImplicitAny",
    "noImplicitOverride",
    "noImplicitReturns",
    "noImplicitThis",
    "noPropertyAccessFromIndexSignature",
    "noUncheckedIndexedAccess",
    "noUnusedLocals",
    "noUnusedParameters",
    "strict",
    "strictBindCallApply",
    "strictBuiltinIteratorReturn",
    "strictFunctionTypes",
    "strictNullChecks",
    "strictPropertyInitialization",
    "useUnknownInCatchVariables",
];

/// How many files may extend each other. They could do so in a circle.
const MAX_EXTENDED: usize = 16;

/// Returns what was not checked in any of the `files` of the project in `root`.
pub fn limits(files: &[PathBuf], root: &Path) -> Option<String> {
    let mut settings = HashMap::new();
    let mut is_unchecked = |file: &PathBuf| {
        let Some(text) = javascript_in(file, root) else {
            return false;
        };
        let dir = file.parent().unwrap_or(root).to_path_buf();
        let setting = *settings
            .entry(dir)
            .or_insert_with_key(|dir| checks_javascript(dir, root));
        // What a file says about itself counts first.
        setting == Some(false) && !text.contains("@ts-check")
    };
    let is_limited = files.iter().any(&mut is_unchecked);
    is_limited.then(|| LIMITS.to_string())
}

/// Returns the text of a script or a component that is written in JavaScript.
fn javascript_in(file: &Path, root: &Path) -> Option<String> {
    let extension = file.extension()?.to_str()?.to_ascii_lowercase();
    let is_component = matches!(extension.as_str(), "vue" | "svelte");
    if !is_component && !matches!(extension.as_str(), "js" | "jsx" | "mjs" | "cjs") {
        return None;
    }
    let text = read_text_within(root, file).ok()?;
    let is_javascript = || {
        let (scripts, language) = only_scripts(&text);
        language.starts_with("javascript") && !scripts.trim().is_empty()
    };
    (!is_component || is_javascript()).then_some(text)
}

/// Returns true if the settings for the files in `dir` ask for the types in scripts, and `None` if
/// that cannot be told.
fn checks_javascript(dir: &Path, root: &Path) -> Option<bool> {
    let Some(config) = config_for(dir, root) else {
        return Some(false);
    };
    let mut left = MAX_EXTENDED;
    Some(setting_in(&config, root, &mut left)?.unwrap_or(false))
}

/// Returns the configuration for the files in `dir`.
fn config_for(dir: &Path, root: &Path) -> Option<PathBuf> {
    let dirs = dir
        .ancestors()
        .take_while(|dir| is_path_within_root(dir, root));
    let mut files = dirs.flat_map(|dir| ["tsconfig.json", "jsconfig.json"].map(|n| dir.join(n)));
    files.find(|file| is_file_on_disk(file))
}

/// Returns why the options for `file` are not those in its configuration, which the server for
/// Svelte keeps to itself. It goes on with others then, and may miss errors.
pub fn config_problem(file: &Path, root: &Path) -> Option<String> {
    let mut configs = vec![config_for(file.parent()?, root)?];
    for at in 0..MAX_EXTENDED {
        let config = configs.get(at)?.clone();
        let name = config.file_name().unwrap_or_default().to_string_lossy();
        // One in a package may be a link to anywhere, and is looked at by nobody else.
        let Ok(text) = read_text_within(root, &config) else {
            continue;
        };
        if text.trim_matches('\u{feff}').trim().is_empty() {
            continue;
        }
        let Some(settings) = parse_jsonc(&text) else {
            return Some(format!("{name} is not valid JSON"));
        };
        let options = &settings["compilerOptions"];
        let is_wrong = |option: &&&str| !matches!(options[**option], Value::Null | Value::Bool(_));
        if let Some(option) = STRICT_OPTIONS.iter().find(is_wrong) {
            return Some(format!("{name}: '{option}' has to be true or false"));
        }
        let extended = &settings["extends"];
        let several = extended.as_array().into_iter().flatten();
        for other in several.chain([extended]).filter_map(Value::as_str) {
            match extended_file(&config, other) {
                Some(found) => configs.push(found),
                // A package may say on its own where it has the file.
                None if !is_path(other) => {}
                None => return Some(format!("{name} extends '{other}', which is not there")),
            }
        }
    }
    None
}

/// Returns what the `config` or the files that it extends say. The outer `None` stands for a file
/// that cannot be read.
fn setting_in(config: &Path, root: &Path, left: &mut usize) -> Option<Option<bool>> {
    *left = left.checked_sub(1)?;
    let settings = parse_jsonc(&read_text_within(root, config).ok()?)?;
    if let Some(own) = settings["compilerOptions"]["checkJs"].as_bool() {
        return Some(Some(own));
    }
    let extended = &settings["extends"];
    let several = extended.as_array().into_iter().flatten().rev();
    for name in several.chain([extended]).filter_map(Value::as_str) {
        let found = setting_in(&extended_file(config, name)?, root, left)?;
        if found.is_some() {
            return Some(found);
        }
    }
    Some(None)
}

fn is_path(name: &str) -> bool {
    name.starts_with('.') || Path::new(name).is_absolute()
}

/// Returns the file that the `config` extends by this `name`.
fn extended_file(config: &Path, name: &str) -> Option<PathBuf> {
    let dir = config.parent()?;
    let candidates = |path: PathBuf| {
        let mut with_end = path.clone().into_os_string();
        with_end.push(".json");
        [path.clone(), with_end.into(), path.join("tsconfig.json")]
    };
    if is_path(name) {
        return candidates(dir.join(name))
            .into_iter()
            .find(|file| is_file_on_disk(file));
    }
    let packages = dir
        .ancestors()
        .map(|dir| dir.join("node_modules").join(name));
    packages
        .flat_map(candidates)
        .find(|file| is_file_on_disk(file))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    /// Returns the files among `names` that are not checked with these files in the project.
    fn unchecked(files: &[(&str, &str)], names: &[&str]) -> Vec<String> {
        let dir = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(dir.path()).unwrap();
        for (name, text) in files {
            let path = root.join(name);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, text).unwrap();
        }
        let is_limited = |name: &&&str| limits(&[root.join(name)], &root).is_some();
        let found = names.iter().filter(is_limited);
        found.map(|name| name.to_string()).collect()
    }

    #[test]
    fn scripts_are_only_checked_if_somebody_asks_for_it() {
        let files = [
            ("src/a.js", "missing();\n"),
            ("src/b.js", "// @ts-check\nmissing();\n"),
            ("src/c.ts", "missing();\n"),
            ("src/d.vue", "<script setup>\nmissing()\n</script>\n"),
            (
                "src/e.vue",
                "<script>\n</script>\n<script setup lang=\"ts\">\nmissing()\n</script>\n",
            ),
            ("src/f.svelte", "<script>\n  missing();\n</script>\n"),
            ("src/g.svelte", "<script module lang='ts'>\n</script>\n"),
            ("src/h.svelte", "<scripts />\n"),
        ];
        let names = files.map(|(name, _)| name);
        let with = |more: &[(&str, &str)]| unchecked(&[&files[..], more].concat(), &names);
        let scripts = ["src/a.js", "src/d.vue", "src/f.svelte"];
        assert_eq!(with(&[]), scripts);
        let on = r#"{ "compilerOptions": { "checkJs": true /* all */, } }"#;
        let off = r#"{ "compilerOptions": { "checkJs": false } }"#;
        assert_eq!(with(&[("jsconfig.json", "{}")]), scripts);
        assert!(with(&[("tsconfig.json", on)]).is_empty());
        assert_eq!(
            with(&[("tsconfig.json", on), ("src/jsconfig.json", off)]),
            scripts
        );
    }

    #[test]
    fn options_that_do_not_count_are_a_problem() {
        let problem = |files: &[(&str, &str)]| {
            let dir = tempfile::tempdir().unwrap();
            let root = fs::canonicalize(dir.path()).unwrap();
            fs::create_dir(root.join("src")).unwrap();
            for (name, text) in files {
                fs::write(root.join(name), text).unwrap();
            }
            config_problem(&root.join("src/a.svelte"), &root).unwrap_or_default()
        };
        let main = |text: &str| problem(&[("tsconfig.json", text)]);
        let good = "\u{feff}{ \"compilerOptions\": { \"strict\": true, /* a */ }, }";
        for text in ["", " \n", "{}", good] {
            assert_eq!(main(text), "", "{text}");
        }
        assert_eq!(problem(&[]), "");
        assert_eq!(main("{{"), "tsconfig.json is not valid JSON");
        assert_eq!(
            main(r#"{ "compilerOptions": { "strict": "yes" } }"#),
            "tsconfig.json: 'strict' has to be true or false"
        );
        let extends = r#"{ "extends": ["./base.json"] }"#;
        assert_eq!(
            main(extends),
            "tsconfig.json extends './base.json', which is not there"
        );
        assert_eq!(main(r#"{ "extends": "@tsconfig/svelte" }"#), "");
        let base = |text| problem(&[("src/tsconfig.json", extends), ("src/base.json", text)]);
        assert_eq!(base("{ 1 }"), "base.json is not valid JSON");
        // One in itself ends.
        assert_eq!(base(extends), "");
    }

    #[test]
    fn settings_are_looked_up_in_the_files_that_are_extended() {
        let on = r#"{ "compilerOptions": { "checkJs": true } }"#;
        let base = |extends: &str, more: &[(&str, &str)]| {
            let config = format!(r#"{{ "extends": {extends} }}"#);
            let files = [("a.js", ""), ("tsconfig.json", config.as_str())];
            !unchecked(&[&files[..], more].concat(), &["a.js"]).is_empty()
        };
        assert!(!base(r#""./base""#, &[("base.json", on)]));
        assert!(base(r#""./base.json""#, &[("base.json", "{}")]));
        assert!(!base(
            r#"["./base.json", "./on.json"]"#,
            &[("base.json", "{}"), ("on.json", on)]
        ));
        assert!(!base(
            r#""@a/b""#,
            &[("node_modules/@a/b/tsconfig.json", on)]
        ));
        assert!(!base(r#""@a/b/c""#, &[("node_modules/@a/b/c.json", on)]));
        // Nothing is claimed about what cannot be read.
        assert!(!base(r#""@a/b""#, &[]));
        assert!(!base(r#""./tsconfig.json""#, &[]));
    }
}
