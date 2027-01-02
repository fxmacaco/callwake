//! What Sorbet looks at, and how it is told about changed files.
//!
//! Without a word it leaves out what `sorbet/config` excludes, and checks no types in files that are
//! not marked for it. Uses of a method in such files are missing in its answers.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use serde_json::{json, Value};

use crate::daemon::files::read_source_text;
use crate::daemon::root::Language;
use crate::lsp::masking::mask_non_code;
use crate::lsp::ruby::SORBET_CONFIG;
use crate::lsp::uri::{display_path, uri_to_path};
use crate::tools::dependents::project_dir;
use crate::tools::rename::{find_word, is_word_char};
use crate::tools::sources::read_source_files;

/// Notification about changed files. Sorbet knows none of the usual ones, and normally gets this one
/// from the program Watchman.
pub const CHANGED_FILES_METHOD: &str = "sorbet/watchmanFileChange";

/// Returns the message that the files at `uris` were created, changed or deleted. Sorbet looks at
/// them itself to see which.
pub fn changed_files<'a>(uris: impl Iterator<Item = &'a str>, root: &Path) -> Value {
    let relative = |uri: &str| {
        let path = uri_to_path(uri).ok()?;
        Some(with_slashes(path.strip_prefix(root).ok()?))
    };
    let files: Vec<String> = uris.filter_map(relative).collect();
    json!({ "version": "", "clock": "", "is_fresh_instance": false, "files": files })
}

fn with_slashes(path: &Path) -> String {
    display_path(path).replace('\\', "/")
}

/// How closely Sorbet looks at a file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Level {
    Nothing,
    /// Only the syntax, and names of classes and constants.
    Names,
    Types,
}

impl Level {
    /// Reads the mark of a file, such as `# typed: true`.
    fn of(text: &str) -> Self {
        let comments = text
            .lines()
            .filter_map(|line| line.trim().strip_prefix('#'));
        let mut marks = comments.filter_map(|comment| comment.trim().strip_prefix("typed:"));
        match marks.next().map(str::trim) {
            Some("ignore") => Self::Nothing,
            None | Some("false") => Self::Names,
            Some(_) => Self::Types,
        }
    }
}

/// The part of `sorbet/config` that is about which files are checked.
#[derive(Debug, Default)]
struct Config {
    root: PathBuf,
    /// Files and directories to check.
    inputs: Vec<PathBuf>,
    /// What is left out, from `root` on.
    ignored: Vec<String>,
    /// What is left out wherever it is.
    ignored_anywhere: Vec<String>,
    extensions: Vec<String>,
    /// All files are checked alike, whatever their marks say.
    has_own_level: bool,
}

impl Config {
    /// Returns the configuration that applies to `file`.
    fn of(file: &Path, workspace_root: &Path) -> Option<Self> {
        let dirs = file.ancestors().skip(1);
        let mut dirs = dirs.take_while(|dir| dir.starts_with(workspace_root));
        let root = dirs.find(|dir| dir.join(SORBET_CONFIG).is_file())?;
        let text = read_source_text(&root.join(SORBET_CONFIG)).ok()?;
        Some(Self::parse(root, &text))
    }

    /// Every line of the file is an argument.
    fn parse(root: &Path, text: &str) -> Self {
        let mut config = Self {
            root: root.to_path_buf(),
            ..Self::default()
        };
        let lines = text.lines().map(str::trim);
        let mut lines = lines.filter(|line| !line.is_empty() && !line.starts_with('#'));
        while let Some(line) = lines.next() {
            let Some(option) = line.strip_prefix("--") else {
                if !line.starts_with('-') {
                    config.inputs.push(root.join(line));
                }
                continue;
            };
            let (name, value) = match option.split_once('=') {
                Some((name, value)) => (name, value),
                None if matches!(option, "dir" | "file" | "ignore" | "allowed-extension") => {
                    (option, lines.next().unwrap_or_default())
                }
                None => (option, ""),
            };
            match name {
                "dir" | "file" => config.inputs.push(root.join(value)),
                "ignore" => {
                    let pattern = value.trim_end_matches('/');
                    if pattern.starts_with('/') {
                        config.ignored.push(pattern.to_string());
                    } else if !pattern.is_empty() {
                        config.ignored_anywhere.push(format!("/{pattern}"));
                    }
                }
                "allowed-extension" => {
                    let all = value.split(',').map(|end| end.trim_start_matches('.'));
                    config.extensions.extend(all.map(str::to_string));
                }
                "typed" => config.has_own_level = true,
                _ => {}
            }
        }
        if config.extensions.is_empty() {
            config.extensions = vec!["rb".to_string(), "rbi".to_string()];
        }
        config
    }

    fn covers(&self, file: &Path) -> bool {
        let Ok(relative) = file.strip_prefix(&self.root) else {
            return false;
        };
        let extension = file.extension().and_then(|extension| extension.to_str());
        let is_known = extension.is_some_and(|own| self.extensions.iter().any(|end| end == own));
        // `dir/.` is the same as `dir` for paths.
        let is_wanted =
            self.inputs.is_empty() || self.inputs.iter().any(|input| file.starts_with(input));
        let relative = format!("/{}", with_slashes(relative));
        let ends_well = |rest: &str| rest.is_empty() || rest.starts_with('/');
        let is_ignored = self.ignored.iter().any(|pattern| {
            let rest = relative.strip_prefix(pattern.as_str());
            rest.is_some_and(ends_well)
        });
        let is_ignored = is_ignored
            || self.ignored_anywhere.iter().any(|pattern| {
                let mut places = relative.match_indices(pattern.as_str());
                places.any(|(at, _)| ends_well(&relative[at + pattern.len()..]))
            });
        is_known && is_wanted && !is_ignored
    }

    fn level_of(&self, file: &Path, text: &str) -> Level {
        if !self.covers(file) {
            Level::Nothing
        } else if self.has_own_level {
            Level::Types
        } else {
            Level::of(text)
        }
    }
}

/// What the result for some files does not say.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Gaps {
    /// Files that Sorbet does not look at.
    pub left_out: Vec<PathBuf>,
    /// Why, for the first of them.
    pub reason: &'static str,
    /// Files whose types are not checked.
    pub untyped: usize,
}

impl Gaps {
    pub fn of(files: &[PathBuf], workspace_root: &Path) -> Self {
        let mut gaps = Self::default();
        let Some(config) = files
            .first()
            .and_then(|file| Config::of(file, workspace_root))
        else {
            return gaps;
        };
        for file in files {
            let Ok(text) = read_source_text(file) else {
                continue;
            };
            match config.level_of(file, &text) {
                Level::Types => {}
                Level::Names => gaps.untyped += 1,
                Level::Nothing => {
                    if gaps.left_out.is_empty() {
                        gaps.reason = match config.covers(file) {
                            true => {
                                "Sorbet does not look at it because of its mark `typed: ignore`"
                            }
                            false => "Sorbet does not look at it because of sorbet/config",
                        };
                    }
                    gaps.left_out.push(file.clone());
                }
            }
        }
        gaps
    }

    /// Tells about files whose types are not checked, if there are any.
    pub fn limits(&self, files: usize) -> Option<String> {
        let which = match (self.untyped, files) {
            (0, _) => return None,
            (_, 1) => "this file".to_string(),
            (1, _) => "1 of these files".to_string(),
            (count, _) => format!("{count} of these files"),
        };
        Some(format!(
            "Sorbet checks no types in {which}, without a mark like `# typed: true`"
        ))
    }
}

/// Returns where the project around `file` has `name` in code that Sorbet does not check, with the
/// 1-based line. It is unknown whether the same is meant.
pub fn unchecked_uses(file: &Path, workspace_root: &Path, name: &str) -> Vec<(PathBuf, u32)> {
    let Some(config) = Config::of(file, workspace_root) else {
        return Vec::new();
    };
    let ends_name = |c: char| !is_word_char(c) && !matches!(c, '?' | '!' | '=');
    let name = name.rsplit(ends_name).next().unwrap_or(name);
    let look = |path: &Path, text: String| {
        let is_ruby = Language::from_path(path).is_ok_and(|language| language == Language::Ruby);
        if name.is_empty() || !is_ruby || find_word(&text, name).next().is_none() {
            return Vec::new();
        }
        if config.level_of(path, &text) == Level::Types {
            return Vec::new();
        }
        let code = mask_non_code(&text, Language::Ruby);
        let lines = (1..).zip(code.lines());
        let lines = lines.filter(|(_, line)| find_word(line, name).next().is_some());
        lines.map(|(number, _)| number).collect::<Vec<u32>>()
    };
    let project = project_dir(file, workspace_root);
    let (found, lines) = read_source_files(&project, workspace_root, look);
    let places = found.files.into_iter().zip(lines);
    places
        .flat_map(|(path, lines)| lines.into_iter().map(move |line| (path.clone(), line)))
        .collect()
}

/// Returns the lines that `references` are in, which a server has found.
pub fn known_places(references: &Value) -> HashSet<(PathBuf, u32)> {
    let place = |location: &Value| {
        let path = uri_to_path(location["uri"].as_str()?).ok()?;
        let line = location.pointer("/range/start/line")?.as_u64()?;
        Some((path, u32::try_from(line).ok()? + 1))
    };
    let all = references.as_array().into_iter().flatten();
    all.filter_map(place).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn marks_tell_how_closely_a_file_is_checked() {
        let level = |text: &str| Level::of(text);
        assert_eq!(level("# typed: true\nx"), Level::Types);
        assert_eq!(level("#!/usr/bin/ruby\n#typed:strict\n"), Level::Types);
        assert_eq!(level("# frozen_string_literal: true\n"), Level::Names);
        assert_eq!(level("# typed: false\n# typed: true\n"), Level::Names);
        assert_eq!(level("# typed: ignore\n"), Level::Nothing);
    }

    #[test]
    fn the_configuration_tells_what_is_left_out() {
        let root = Path::new(if cfg!(windows) { "C:/p" } else { "/p" });
        let covers = |text: &str, file: &str| Config::parse(root, text).covers(&root.join(file));
        let usual = "--dir\n.\n# Text\n--ignore=/vendor/\n--ignore=tmp\n";
        assert!(covers(usual, "lib/a.rb"));
        assert!(covers(usual, "lib/vendor/a.rb"));
        assert!(covers(usual, "vendored/a.rb"));
        assert!(!covers(usual, "vendor/a.rb"));
        assert!(!covers(usual, "lib/tmp/a.rb"));
        assert!(covers(usual, "lib/tmps/a.rb"));
        assert!(!covers(usual, "lib/a.rake"));
        assert!(covers("lib\n--allowed-extension=.rb,.rake", "lib/a.rake"));
        assert!(!covers("lib\n--ignore\n/lib/b.rb", "bin/a.rb"));
        assert!(!covers("lib\n--ignore\n/lib/b.rb", "lib/b.rb"));
        assert!(covers("", "bin/a.rb"));
    }

    #[test]
    fn what_sorbet_does_not_check_is_told() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        for dir in ["sorbet", "lib", "test"] {
            fs::create_dir_all(root.join(dir)).unwrap();
        }
        fs::write(root.join("Gemfile"), "").unwrap();
        fs::write(root.join(SORBET_CONFIG), ".\n--ignore=/test/\n").unwrap();
        let write = |name: &str, text: &str| {
            let path = root.join(name);
            fs::write(&path, text).unwrap();
            path
        };
        let a = write("lib/a.rb", "# typed: true\ndef add_tax(x) = x\n");
        let b = write("lib/b.rb", "# add_tax\nputs 1\nM.add_tax(1)\n");
        let c = write("test/c.rb", "# typed: true\nputs 'add_tax'; M.add_tax 1\n");
        let files = [a.clone(), b.clone(), c.clone()];
        let gaps = Gaps::of(&files, &root);
        assert_eq!(gaps.left_out, std::slice::from_ref(&c));
        assert!(gaps.reason.ends_with("sorbet/config"));
        assert!(gaps.limits(3).unwrap().contains(" 1 of these files,"));
        assert_eq!(Gaps::of(std::slice::from_ref(&a), &root).limits(1), None);

        let uses = unchecked_uses(&a, &root, "M.add_tax");
        assert_eq!(uses, [(b, 3), (c, 2)]);
        fs::remove_file(root.join(SORBET_CONFIG)).unwrap();
        assert_eq!(unchecked_uses(&a, &root, "add_tax"), []);
        assert_eq!(Gaps::of(&files, &root), Gaps::default());
    }

    #[test]
    fn changed_files_are_named_from_the_root_on() {
        let (root, uri) = match cfg!(windows) {
            true => ("C:\\p", "file:///C:/p/lib/a.rb"),
            false => ("/p", "file:///p/lib/a.rb"),
        };
        let message = changed_files([uri, "file:///other/b.rb"].into_iter(), Path::new(root));
        assert_eq!(message["files"], json!(["lib/a.rb"]));
    }
}
