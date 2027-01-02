//! What is special about Pyright and the servers based on it.
//!
//! They take files that the configuration of the project does not include for libraries. After a
//! change of one of these, they wait until there was none for five seconds, and answer for the old
//! content in the meantime. Some new ones they never notice. They never report anything about a
//! library that was imported by another file before it was opened.

use std::collections::HashMap;
use std::path::{Component, Path, PathBuf};
use std::time::Duration;

use serde_json::Value;
use toml_edit::{DocumentMut, Item};

use super::client::DEFAULT_EXCLUDE_GLOBS;
use crate::daemon::files::read_text_within;
use crate::daemon::root::{find_nearest_manifest, resolve_parent_dirs, Language};
use crate::tools::tsconfig::parse_jsonc;

/// Time after which the server has read changed libraries again.
pub const LIBRARY_DELAY: Duration = Duration::from_secs(7);

/// Time for the server to send the report of an analysis that it has finished.
pub const REPORT_DELAY: Duration = Duration::from_millis(500);

/// Why a file without errors may have some, see [`Sources::ignores`].
pub(crate) const IGNORED: &str =
    "the configuration of the project has the language server report nothing in this file";

/// The files that a project includes.
#[derive(Debug)]
pub struct Sources {
    /// The project says itself which these are.
    is_configured: bool,
    include: Vec<Vec<String>>,
    exclude: Vec<Vec<String>>,
    /// Files in which nothing is reported.
    ignore: Vec<Vec<String>>,
}

impl Sources {
    /// Reads the configuration of the project in `root`.
    pub fn of(root: &Path) -> Self {
        let read = |name: &str| read_text_within(root, &root.join(name)).ok();
        let config = match read("pyrightconfig.json") {
            Some(text) => parse_jsonc(&text).map(|config| from_json(&config)),
            None => read("pyproject.toml")
                .and_then(|text| text.parse::<DocumentMut>().ok())
                .and_then(|document| {
                    let tool = document.get("tool")?;
                    let config = tool.get("basedpyright").or_else(|| tool.get("pyright"));
                    config.map(from_toml)
                }),
        };
        let Patterns {
            include,
            exclude,
            ignore,
        } = config.unwrap_or_default();
        let is_configured = include.is_some() || exclude.is_some() || ignore.is_some();
        let to_parts = |patterns: Vec<String>| {
            let patterns = patterns.iter();
            patterns
                .filter_map(|pattern| parts(&root.join(pattern)))
                .collect()
        };
        let default_exclude = || {
            let hidden = ["**/.*".to_string()];
            let others = DEFAULT_EXCLUDE_GLOBS.iter().map(ToString::to_string);
            others.chain(hidden).collect()
        };
        Self {
            is_configured,
            include: to_parts(include.unwrap_or_else(|| vec![String::new()])),
            exclude: to_parts(exclude.unwrap_or_else(default_exclude)),
            ignore: to_parts(ignore.unwrap_or_default()),
        }
    }

    /// Returns true if the server keeps the errors in the file at `path` to itself.
    pub fn ignores(&self, path: &Path) -> bool {
        let path = parts(path).filter(|_| !self.ignore.is_empty());
        path.is_some_and(|path| self.ignore.iter().any(|it| matches(it, &path)))
    }

    /// Returns true if the server takes the file at `path` for a part of the project.
    pub fn contain(&self, path: &Path) -> bool {
        let Some(path) = parts(path) else {
            return false;
        };
        let is_any = |patterns: &[Vec<String>]| patterns.iter().any(|it| matches(it, &path));
        is_any(&self.include) && !is_any(&self.exclude)
    }
}

/// Takes the files out of `files` that the configuration of their project excludes, as the compiler
/// would. They stay if a project includes none of them, because then, they are what was asked for.
pub fn without_excluded(mut files: Vec<PathBuf>) -> Vec<PathBuf> {
    let is_module = |file: &Path| matches!(Language::from_path(file), Ok(Language::Python));
    let mut projects: HashMap<PathBuf, Option<PathBuf>> = HashMap::new();
    let mut project_of = |file: &Path| {
        let dir = file.parent()?.to_path_buf();
        let found = projects.entry(dir);
        let found = found.or_insert_with_key(|dir| find_nearest_manifest(dir, Language::Python));
        found.clone()
    };
    let mut configured: HashMap<PathBuf, (Sources, bool)> = HashMap::new();
    for file in files.iter().filter(|file| is_module(file)) {
        if let Some(project) = project_of(file) {
            let (sources, has_any) = configured
                .entry(project)
                .or_insert_with_key(|project| (Sources::of(project), false));
            *has_any = *has_any || (sources.contain(file) && !sources.ignores(file));
        }
    }
    configured.retain(|_, (sources, has_any)| sources.is_configured && *has_any);
    if !configured.is_empty() {
        files.retain(|file| {
            let project = is_module(file).then(|| project_of(file)).flatten();
            let sources = project.and_then(|project| configured.get(&project));
            sources.is_none_or(|(sources, _)| sources.contain(file) && !sources.ignores(file))
        });
    }
    files
}

/// Lists of files in a configuration.
#[derive(Default)]
struct Patterns {
    include: Option<Vec<String>>,
    exclude: Option<Vec<String>>,
    ignore: Option<Vec<String>>,
}

fn from_json(config: &Value) -> Patterns {
    let list = |key: &str| {
        let values = config.get(key)?.as_array()?.iter();
        Some(values.filter_map(|it| Some(it.as_str()?.to_string())))
    };
    Patterns {
        include: list("include").map(Iterator::collect),
        exclude: list("exclude").map(Iterator::collect),
        ignore: list("ignore").map(Iterator::collect),
    }
}

fn from_toml(config: &Item) -> Patterns {
    let list = |key: &str| {
        let values = config.get(key)?.as_array()?.iter();
        Some(values.filter_map(|it| Some(it.as_str()?.to_string())))
    };
    Patterns {
        include: list("include").map(Iterator::collect),
        exclude: list("exclude").map(Iterator::collect),
        ignore: list("ignore").map(Iterator::collect),
    }
}

/// Returns the names that an absolute path or pattern consists of.
fn parts(path: &Path) -> Option<Vec<String>> {
    let path: PathBuf = resolve_parent_dirs(path)?;
    let names = path.components().filter_map(|part| match part {
        Component::RootDir => None,
        part => Some(part.as_os_str().to_string_lossy().into_owned()),
    });
    Some(names.collect())
}

/// Returns true if `pattern` matches the file or any directory that it is in.
fn matches(pattern: &[String], path: &[String]) -> bool {
    match (pattern, path) {
        ([], _) => true,
        ([first, rest @ ..], _) if first == "**" => {
            (0..=path.len()).any(|skipped| matches(rest, &path[skipped..]))
        }
        ([first, rest @ ..], [name, below @ ..]) => {
            matches_name(first.as_bytes(), name.as_bytes()) && matches(rest, below)
        }
        (_, []) => false,
    }
}

fn matches_name(pattern: &[u8], name: &[u8]) -> bool {
    match (pattern, name) {
        ([], []) => true,
        ([b'*', rest @ ..], _) => {
            (0..=name.len()).any(|skipped| matches_name(rest, &name[skipped..]))
        }
        ([b'?', rest @ ..], [_, below @ ..]) => matches_name(rest, below),
        ([first, rest @ ..], [c, below @ ..]) => first == c && matches_name(rest, below),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    #[test]
    fn libraries_are_told_from_the_files_of_the_project() {
        let tmp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap().join("build");
        fs::create_dir(&root).unwrap();
        let sources = |name: &str, text: &str| {
            fs::write(root.join(name), text).unwrap();
            let sources = Sources::of(&root);
            fs::remove_file(root.join(name)).unwrap();
            sources
        };
        let of = |sources: &Sources, files: &[&str]| -> Vec<bool> {
            let files = files.iter();
            files
                .map(|file| sources.contain(&parts_of(&root, file)))
                .collect()
        };

        let files = [
            "a.py",
            "src/a.py",
            "src/gen/a.py",
            "dist/a.py",
            ".x/a.py",
            "../lib/a.py",
        ];
        let all = sources("pyproject.toml", "[project]\nname = \"a\"\n");
        assert_eq!(of(&all, &files), [true, true, true, false, false, false]);

        let some = sources(
            "pyproject.toml",
            "[tool.pyright]\ninclude = [\"./src\", \"../lib\"]\nexclude = [\"src/gen\"]\n",
        );
        assert_eq!(of(&some, &files), [false, true, false, false, false, true]);

        let based = sources(
            "pyproject.toml",
            "[tool.pyright]\ninclude = [\"x\"]\n[tool.basedpyright]\nexclude = [\"**/ge?\"]\n",
        );
        assert_eq!(of(&based, &files), [true, true, false, true, true, false]);

        let json = sources(
            "pyrightconfig.json",
            "{\n  // Generated\n  \"include\": [\"s*/**/a.py\"],\n}",
        );
        assert_eq!(of(&json, &files), [false, true, true, false, false, false]);
    }

    #[test]
    fn files_that_a_project_excludes_are_left_out() {
        let tmp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        let write = |name: &str, text: &str| {
            let file = root.join(name);
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(&file, text).unwrap();
            file
        };
        let config = "[tool.pyright]\ninclude = [\"src\"]\n";
        write("a/pyproject.toml", config);
        write("b/pyproject.toml", "[project]\nname = \"b\"\n");
        let source = write("a/src/main.py", "");
        let test = write("a/tests/test_main.py", "");
        let script = write("a/tests/run.ts", "");
        let other = write("b/dist/gen.py", "");

        let all = vec![source.clone(), test.clone(), script.clone(), other.clone()];
        assert_eq!(
            without_excluded(all),
            [source, script.clone(), other.clone()]
        );
        let tests = vec![test, script, other];
        assert_eq!(without_excluded(tests.clone()), tests);
    }

    /// Resolves the path like the operating system does when it reports a change.
    fn parts_of(root: &Path, file: &str) -> PathBuf {
        resolve_parent_dirs(&root.join(file)).unwrap()
    }
}
