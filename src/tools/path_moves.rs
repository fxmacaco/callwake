//! Works out how the paths in a project have to change when one of its files moves, for languages
//! whose servers do not know that.
//!
//! What counts is where a path leads to. One that leads elsewhere, or that cannot be followed, is
//! left alone.

use std::collections::HashSet;
use std::fs;
use std::ops::Range;
use std::path::{Path, PathBuf};

use crate::daemon::root::Language;
use crate::error::Result;
use crate::tools::dependents::{module_name, normalize, script_import_places};
use crate::tools::edits::refused;

/// A file of a project that moves. All paths are relative to the project, with forward slashes.
pub(super) struct PathMove {
    language: Language,
    project: PathBuf,
    from: String,
    to: String,
    /// The source files of the project.
    files: HashSet<String>,
    /// What `@name/` stands for in Luau, for the files below a directory.
    aliases: Vec<Alias>,
}

struct Alias {
    scope: String,
    name: String,
    target: String,
}

/// Part of a text, and what to write there.
type Change = (Range<usize>, String);

impl PathMove {
    pub fn new(
        language: Language,
        project: &Path,
        from: String,
        to: String,
        files: HashSet<String>,
    ) -> Self {
        let mut aliases = Vec::new();
        if language == Language::Luau {
            let configs = files
                .iter()
                .flat_map(|file| ancestors(file))
                .collect::<HashSet<_>>();
            for dir in configs {
                let config = fs::read_to_string(project.join(join(dir, ".luaurc")));
                aliases.extend(read_aliases(&config.unwrap_or_default(), dir));
            }
        }
        Self {
            language,
            project: project.to_path_buf(),
            from,
            to,
            files,
            aliases,
        }
    }

    /// Returns the text of `file` with paths that are right after the move, and how many of them are
    /// different.
    pub fn update(&self, file: &str, text: &str) -> Result<(String, usize)> {
        let mut changes = match self.language {
            Language::Zig => self.quoted_paths(file, text, |before, path| {
                path.ends_with(".zig")
                    || before.ends_with("@import(")
                    || before.ends_with("@embedFile(")
            }),
            Language::Ruby => self.ruby(file, text)?,
            Language::Lua => self.lua(file, text)?,
            Language::Luau => self.luau(file, text)?,
            language if language.is_script() => self.scripts(file, text),
            _ => self.shell_paths(file, text),
        };
        changes.sort_by_key(|(range, _)| (range.start, range.end));
        let mut new = String::with_capacity(text.len());
        let mut at = 0;
        let mut places = 0;
        for (range, path) in changes {
            if range.start < at || text[range.clone()] == path {
                continue;
            }
            new.push_str(&text[at..range.start]);
            new.push_str(&path);
            at = range.end;
            places += 1;
        }
        new.push_str(&text[at..]);
        Ok((new, places))
    }

    fn is_moved(&self, file: &str) -> bool {
        file == self.from
    }

    fn new_place<'a>(&'a self, file: &'a str) -> &'a str {
        if self.is_moved(file) {
            &self.to
        } else {
            file
        }
    }

    fn exists(&self, path: &str) -> bool {
        self.files.contains(path) || (!path.is_empty() && self.project.join(path).exists())
    }

    /// Returns how a path that leads from the directory of `file` to `target` has to be after the
    /// move, or `None` if it may stay.
    fn relative_to_file(&self, file: &str, target: &str) -> Option<String> {
        if target == self.from {
            return Some(between(dir_of(self.new_place(file)), &self.to));
        }
        let (old, new) = (dir_of(file), dir_of(self.new_place(file)));
        (old != new && self.exists(target)).then(|| between(new, target))
    }

    /// Changes paths in quotes that are relative to the file they are in.
    fn quoted_paths(
        &self,
        file: &str,
        text: &str,
        is_path: impl Fn(&str, &str) -> bool,
    ) -> Vec<Change> {
        let mut changes = Vec::new();
        for (range, _) in strings(text, &['"']) {
            let path = &text[range.clone()];
            let line = text[..range.start - 1].rsplit('\n').next().unwrap_or("");
            if line.trim_start().starts_with("//") || !is_path(line.trim_end(), path) {
                continue;
            }
            let Some(target) = resolve(dir_of(file), path) else {
                continue;
            };
            if let Some(new) = self.relative_to_file(file, &target) {
                changes.push((range, like(path, new)));
            }
        }
        changes
    }

    /// Changes what scripts import, and the files that the markup of components names.
    fn scripts(&self, file: &str, text: &str) -> Vec<Change> {
        let is_component = [".vue", ".svelte"].iter().any(|end| file.ends_with(end));
        let sources = strings(text, &['"', '\'']).into_iter();
        let sources = sources
            .filter(|(_, quote_at)| is_component && text[..*quote_at].trim_end().ends_with("src="));
        let mut places = script_import_places(text);
        places.extend(sources.map(|(place, _)| place));
        let changes = places.into_iter().filter_map(|place| {
            let written = &text[place.clone()];
            // Bundlers take instructions after the path.
            let end = written.find(['?', '#']).filter(|end| *end > 0);
            let (path, rest) = written.split_at(end.unwrap_or(written.len()));
            let new = match path.starts_with('.') {
                true => self.script_path(file, path),
                false => self.aliased_path(path),
            };
            Some((place, new? + rest))
        });
        changes.collect()
    }

    /// Returns how a script has to write the relative `path` after the move.
    fn script_path(&self, file: &str, path: &str) -> Option<String> {
        let written = resolve(dir_of(file), path)?;
        let target = self.script_at(&written)?;
        let new = self.relative_to_file(file, &target)?;
        let new = as_written(&written, &target, new);
        Some(match new.starts_with("..") {
            true => new,
            false => format!("./{new}"),
        })
    }

    /// Returns what has to be written for `path`, which begins with a name that stands for a directory,
    /// if that is where the file was and still is.
    fn aliased_path(&self, path: &str) -> Option<String> {
        let (alias, rest) = path.split_once('/')?;
        if !alias.starts_with(['$', '@', '~', '#']) || rest.is_empty() {
            return None;
        }
        // Packages can have such names too.
        if self.project.join("node_modules").join(alias).exists() {
            return None;
        }
        let name = module_name(&self.from);
        let mut names = [self.from.as_str(), name.as_str()].into_iter();
        let (written, base) =
            names.find_map(|name| found_below(name, rest).map(|base| (name, base)))?;
        if !is_below(&self.to, base) {
            return None;
        }
        let new = as_written(written, &self.from, between(base, &self.to));
        Some(format!("{alias}/{new}"))
    }

    /// Returns the file that a script means by `path`.
    fn script_at(&self, path: &str) -> Option<String> {
        const ENDS: [&str; 14] = [
            ".ts",
            ".tsx",
            ".d.ts",
            ".js",
            ".jsx",
            ".mts",
            ".cts",
            ".mjs",
            ".cjs",
            ".svelte.ts",
            ".svelte.js",
            ".vue",
            ".svelte",
            "/index.ts",
        ];
        const INDEXES: [&str; 4] = ["/index.tsx", "/index.js", "/index.jsx", "/index.mjs"];
        if self.files.contains(path) {
            return Some(path.to_string());
        }
        let found = with_extension(path.to_string(), &ENDS, self);
        let found = match found == path {
            true => with_extension(found, &INDEXES, self),
            false => found,
        };
        if found != path {
            return Some(found);
        }
        // TypeScript is imported by the names that it has once it is compiled.
        for (compiled, source) in [
            (".js", ".ts"),
            (".js", ".tsx"),
            (".mjs", ".mts"),
            (".cjs", ".cts"),
        ] {
            let source = path
                .strip_suffix(compiled)
                .map(|name| format!("{name}{source}"));
            if let Some(source) = source.filter(|source| self.files.contains(source)) {
                return Some(source);
            }
        }
        self.exists(path).then(|| path.to_string())
    }

    fn ruby(&self, file: &str, text: &str) -> Result<Vec<Change>> {
        let mut changes = Vec::new();
        for (start, line) in lines(text) {
            let trimmed = line.trim_start();
            let calls = ["require_relative", "require", "load", "autoload"];
            let Some(call) = calls.into_iter().find(|call| {
                let rest = trimmed.strip_prefix(call);
                rest.is_some_and(|rest| rest.starts_with([' ', '(', '\t']))
            }) else {
                continue;
            };
            for (range, _) in strings(line, &['"', '\'']) {
                let path = &line[range.clone()];
                let at = start + range.start..start + range.end;
                if call == "require_relative" {
                    let target = resolve(dir_of(file), path);
                    let target = target.map(|target| with_extension(target, &[".rb"], self));
                    let new = target.and_then(|target| self.relative_to_file(file, &target));
                    if let Some(new) = new {
                        changes.push((at, like(path, same_extension(path, new, ".rb"))));
                    }
                } else if let Some(new) = self.seen_from_root(file, path, &[".rb"])? {
                    changes.push((at, new));
                }
            }
        }
        Ok(changes)
    }

    fn lua(&self, file: &str, text: &str) -> Result<Vec<Change>> {
        const ENDS: [&str; 2] = [".lua", "/init.lua"];
        let mut changes = Vec::new();
        for (range, quote_at) in strings(text, &['"', '\'']) {
            let before = text[..quote_at].trim_end().trim_end_matches('(').trim_end();
            let call = ["require", "dofile", "loadfile", "pcall(require,"];
            if !call.iter().any(|call| before.ends_with(call)) {
                continue;
            }
            let written = &text[range.clone()];
            let is_path = written.contains('/') || written.ends_with(".lua");
            let path = match is_path {
                true => written.to_string(),
                false => written.replace('.', "/"),
            };
            let new = self.seen_from_root(file, &path, &ENDS)?;
            if let Some(new) = new {
                let new = match is_path {
                    true => new,
                    false => new.replace('/', "."),
                };
                changes.push((range, new));
            }
        }
        Ok(changes)
    }

    /// Returns what a path has to be that is relative to one of the directories in which modules are
    /// looked for.
    fn seen_from_root(&self, file: &str, path: &str, ends: &[&str]) -> Result<Option<String>> {
        let path = path.trim_start_matches("./");
        let end = ends.iter().find(|end| {
            let found = self.from.strip_suffix(**end);
            path == self.from || found.is_some_and(|found| found_below(found, path).is_some())
        });
        let has_extension = ends.iter().any(|end| path.ends_with(end));
        let (found, new) = match end {
            _ if has_extension => (self.from.as_str(), self.to.as_str()),
            Some(end) => {
                let new = ends.iter().rev().find_map(|end| self.to.strip_suffix(end));
                (
                    self.from.strip_suffix(end).unwrap_or(&self.from),
                    new.unwrap_or(&self.to),
                )
            }
            None => return Ok(None),
        };
        let Some(root) = found_below(found, path) else {
            return Ok(None);
        };
        // The same name may also be found elsewhere, in the project or a library.
        let is_beside = self.language == Language::Lua && root == dir_of(file);
        let is_usual = path.contains('/') || !root.contains('/') || is_beside;
        let is_other = self.files.iter().any(|other| {
            let other = ends.iter().find_map(|end| other.strip_suffix(end));
            let other_root = other.and_then(|other| found_below(other, path));
            other_root.is_some_and(|other| other.len() < root.len())
        });
        if !is_usual || is_other {
            return Ok(None);
        }
        let below = match root {
            "" => Some(new),
            root => new.strip_prefix(root).and_then(|new| new.strip_prefix('/')),
        };
        match below {
            Some(new) => Ok(Some(new.to_string())),
            None => Err(refused(format!(
                "{file} finds it as \"{path}\" from {root}, and the new place is not below that"
            ))),
        }
    }

    fn luau(&self, file: &str, text: &str) -> Result<Vec<Change>> {
        const ENDS: [&str; 4] = [".luau", ".lua", "/init.luau", "/init.lua"];
        let mut changes = Vec::new();
        for (range, quote_at) in strings(text, &['"', '\'']) {
            let before = text[..quote_at].trim_end().trim_end_matches('(').trim_end();
            if !before.ends_with("require") {
                continue;
            }
            let written = &text[range.clone()];
            let own = luau_base(file);
            let alias = written.strip_prefix('@').map(|rest| {
                let (name, rest) = rest.split_once('/').unwrap_or((rest, ""));
                let dir = match name {
                    "self" => Some(dir_of(file)),
                    name => {
                        let aliases = self.aliases.iter().filter(|alias| {
                            alias.name.eq_ignore_ascii_case(name) && is_below(file, &alias.scope)
                        });
                        let closest = aliases.max_by_key(|alias| alias.scope.len());
                        closest.map(|alias| alias.target.as_str())
                    }
                };
                (name, dir, rest)
            });
            let target = match alias {
                Some((_, Some(dir), rest)) => resolve(dir, rest),
                Some((_, None, _)) => None,
                None if written.starts_with('.') => resolve(own, written),
                None => None,
            };
            let Some(target) = target.map(|target| with_extension(target, &ENDS, self)) else {
                continue;
            };
            let without_end = |path: &str| {
                let end = ENDS.iter().rev().find_map(|end| path.strip_suffix(end));
                end.unwrap_or(path).to_string()
            };
            let new_file = self.new_place(file);
            let new_target = match target == self.from {
                true => self.to.as_str(),
                false if self.is_moved(file) && self.files.contains(&target) => target.as_str(),
                false => continue,
            };
            let module = without_end(new_target);
            let new = match alias {
                Some((name, Some(dir), _)) if name != "self" && is_below(&module, dir) => {
                    let rest = module.strip_prefix(dir).unwrap_or(&module);
                    format!("@{name}/{}", rest.trim_start_matches('/'))
                }
                Some(("self", ..)) if is_below(&module, dir_of(new_file)) => {
                    format!("@self/{}", between(dir_of(new_file), &module))
                }
                _ => like("./", between(luau_base(new_file), &module)),
            };
            changes.push((range, new));
        }
        self.game_tree(file, text, &mut changes)?;
        Ok(changes)
    }

    /// Changes places such as `script.Parent.Cart`, which are those of the files in a game.
    fn game_tree(&self, file: &str, text: &str, changes: &mut Vec<Change>) -> Result<()> {
        let nodes: HashSet<String> = self.files.iter().map(|file| node_of(file)).collect();
        let is_dir = |node: &str| nodes.iter().any(|other| is_below(other, node));
        let own = node_of(file);
        let (from, to) = (node_of(&self.from), node_of(&self.to));
        let new_own = node_of(self.new_place(file));
        let mut followed: Vec<Range<usize>> = Vec::new();
        for (start, _) in text.match_indices("script") {
            let before = text[..start].chars().next_back();
            if before.is_some_and(|c| is_name_char(c) || c == '.' || c == ':') {
                continue;
            }
            let mut node = own.clone();
            let mut at = start + "script".len();
            let mut found = None;
            while let Some(name) = text[at..].strip_prefix('.') {
                let end = name.find(|c| !is_name_char(c)).unwrap_or(name.len());
                let name = &name[..end];
                node = match name {
                    "" => break,
                    "Parent" if node.is_empty() => break,
                    "Parent" => dir_of(&node).to_string(),
                    name => join(&node, name),
                };
                at += 1 + end;
                if nodes.contains(&node) || is_dir(&node) {
                    found = Some((at, node.clone()));
                }
            }
            let Some((end, node)) = found else {
                continue;
            };
            followed.push(start..end);
            let target = match node == from {
                true => &to,
                false if self.is_moved(file) => &node,
                false => continue,
            };
            let path = between(&new_own, target);
            let mut new = String::from("script");
            for part in path.split('/').filter(|part| !part.is_empty()) {
                let part = if part == ".." { "Parent" } else { part };
                if !part.chars().all(is_name_char) || part.starts_with(|c: char| c.is_numeric()) {
                    return Err(refused(format!(
                        "{part} is no name that {file} could write"
                    )));
                }
                new.push('.');
                new.push_str(part);
            }
            changes.push((start..end, new));
        }
        // Whatever else leads to it by its name depends on how the game is put together.
        let name = from.rsplit('/').next().unwrap_or(&from);
        let has_namesake = nodes
            .iter()
            .any(|node| *node != from && node.rsplit('/').next() == Some(name));
        if has_namesake {
            return Ok(());
        }
        for (at, call) in text.match_indices("require(") {
            let argument = &text[at + call.len()..];
            let argument = &argument[..argument.find(')').unwrap_or(argument.len())];
            let is_followed = followed
                .iter()
                .any(|range| range.contains(&(at + call.len())));
            let last = argument
                .rsplit(['.', ':', '"', '\''])
                .find(|part| !part.is_empty());
            if !argument.contains('/')
                && !is_followed
                && argument.contains(['.', ':'])
                && last == Some(name)
            {
                let line = text[..at].matches('\n').count() + 1;
                return Err(refused(format!(
                    "{file}:{line} finds it by its place in the game, which cannot be followed"
                )));
            }
        }
        Ok(())
    }

    /// Changes paths in scripts, which often begin with the directory that the script is in.
    fn shell_paths(&self, file: &str, text: &str) -> Vec<Change> {
        let has_backslashes = self.language == Language::PowerShell;
        let is_part =
            |c: char| c.is_alphanumeric() || "_-./".contains(c) || (has_backslashes && c == '\\');
        let same = |a: &str, b: &str| match has_backslashes {
            true => a.eq_ignore_ascii_case(b),
            false => a == b,
        };
        let has_moved_dir = self.is_moved(file) && dir_of(&self.from) != dir_of(&self.to);
        let mut changes = Vec::new();
        let mut rest = 0;
        while let Some(start) = text[rest..].find(is_part).map(|at| rest + at) {
            let end = text[start..].find(|c| !is_part(c));
            let end = end.map_or(text.len(), |end| start + end);
            rest = end;
            let before = text[..start].chars().next_back();
            // `$DIR/lib`, where the name of the variable is no part of the path.
            let start = match before {
                Some('$') => {
                    let name = text[start..end].find(['/', '\\']);
                    name.map_or(end, |name| start + name)
                }
                _ => start,
            };
            let written = &text[start..end];
            // A sentence may end there.
            let written = match written.strip_suffix('.') {
                Some(path) if !path.ends_with(['.', '/', '\\']) && !path.is_empty() => path,
                _ => written,
            };
            let end = start + written.len();
            let path = written.replace('\\', "/");
            let is_after_directory =
                path.starts_with('/') && matches!(before, Some('$' | '}' | ')' | '"' | '\''));
            if path.trim_matches('/').is_empty()
                || (!path.contains('/') && path.trim_matches('.').is_empty())
                || (path.starts_with('/') && !is_after_directory)
            {
                continue;
            }
            let line = text[..start].rsplit('\n').next().unwrap_or("").trim_start();
            if !path.contains('/') && !names_script(line, self.language) {
                continue;
            }
            let own = dir_of(file);
            let from_own = resolve(own, &path);
            let new = if from_own
                .as_deref()
                .is_some_and(|path| same(path, &self.from))
            {
                Some(between(dir_of(self.new_place(file)), &self.to))
            } else {
                // The directory of a variable, or the one in which the script is started.
                let mut roots: Vec<&str> = ancestors(file).collect();
                if !is_after_directory {
                    roots.retain(|root| root.is_empty());
                }
                let is_found =
                    |root: &&&str| resolve(root, &path).is_some_and(|path| same(&path, &self.from));
                if let Some(root) = roots.iter().find(is_found) {
                    Some(between(root, &self.to))
                } else if has_moved_dir {
                    let is_elsewhere = !is_after_directory && self.exists(&normalize(&path));
                    let target = from_own.filter(|target| {
                        !is_elsewhere && (self.exists(target) || (target.is_empty() && path != "."))
                    });
                    target.map(|target| between(dir_of(&self.to), &target))
                } else {
                    None
                }
            };
            let Some(new) = new else {
                continue;
            };
            let mut new = match is_after_directory {
                true => format!("/{new}"),
                false => like(&path, new),
            };
            if written.contains('\\') {
                new = new.replace('/', "\\");
            }
            changes.push((start..end, new));
        }
        changes
    }
}

/// Returns true if a word that follows `line` may be the name of a script.
fn names_script(line: &str, language: Language) -> bool {
    let line = line.to_lowercase();
    let words: &[&str] = match language {
        Language::PowerShell => &["import-module", "using module", "join-path", "rootmodule"],
        Language::Php => &["include", "require"],
        _ => &["source", "bash", "sh"],
    };
    line.starts_with(". ") || words.iter().any(|word| line.contains(word))
}

/// Writes the path `new` of a script like `written`, which stands for `target`: with the same
/// extension, if any, and without the name of a file that stands for its directory.
fn as_written(written: &str, target: &str, new: String) -> String {
    if written == target {
        return new;
    }
    let name = match new.ends_with(".vue") || new.ends_with(".svelte") {
        true => new
            .rsplit_once('.')
            .map_or(new.clone(), |(name, _)| name.to_string()),
        false => module_name(&new),
    };
    for end in [".js", ".mjs", ".cjs", ".jsx"] {
        if written.ends_with(end) {
            return name + end;
        }
    }
    let is_index = target
        .strip_prefix(written)
        .is_some_and(|rest| rest.starts_with("/index."));
    match name.strip_suffix("index") {
        Some(dir) if is_index && (dir.is_empty() || dir.ends_with('/')) => match dir {
            "" => ".".to_string(),
            dir => dir.trim_end_matches('/').to_string(),
        },
        _ => name,
    }
}

/// Returns the directories above `path`, closest first. The last one is the project itself.
fn ancestors(path: &str) -> impl Iterator<Item = &str> {
    let mut next = Some(path);
    std::iter::from_fn(move || {
        let path = next?;
        let dir = dir_of(path);
        next = (!path.is_empty())
            .then_some(dir)
            .filter(|_| !dir.is_empty());
        Some(dir)
    })
}

fn dir_of(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |(dir, _)| dir)
}

fn join(dir: &str, name: &str) -> String {
    match dir {
        "" => name.to_string(),
        dir => format!("{dir}/{name}"),
    }
}

fn is_below(path: &str, dir: &str) -> bool {
    dir.is_empty()
        || path
            .strip_prefix(dir)
            .is_some_and(|rest| rest.starts_with('/'))
}

/// Returns where `path` leads to from `dir`, or `None` if that is outside of the project.
fn resolve(dir: &str, path: &str) -> Option<String> {
    let mut depth = dir.split('/').filter(|part| !part.is_empty()).count();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => depth = depth.checked_sub(1)?,
            _ => depth += 1,
        }
    }
    Some(normalize(&format!("{dir}/{path}")))
}

/// Returns the path from the directory `dir` to `target`.
fn between(dir: &str, target: &str) -> String {
    let parts = |path: &str| -> Vec<String> {
        let parts = path.split('/').filter(|part| !part.is_empty());
        parts.map(str::to_string).collect()
    };
    let (dir, target) = (parts(dir), parts(target));
    let common = dir.iter().zip(&target).take_while(|(a, b)| a == b).count();
    let up = std::iter::repeat_n("..".to_string(), dir.len() - common);
    let all: Vec<String> = up.chain(target[common..].iter().cloned()).collect();
    all.join("/")
}

/// Writes `new` with `./` at its beginning if `old` has it.
fn like(old: &str, new: String) -> String {
    if old.starts_with("./") && !new.starts_with('.') {
        format!("./{new}")
    } else {
        new
    }
}

/// Adds the first of the `ends` with which there is such a file.
fn with_extension(path: String, ends: &[&str], paths: &PathMove) -> String {
    if paths.files.contains(&path) {
        return path;
    }
    let mut all = ends.iter().map(|end| format!("{path}{end}"));
    let found = all.find(|path| paths.files.contains(path));
    found.unwrap_or(path)
}

/// Leaves the extension away if `old` has none.
fn same_extension(old: &str, new: String, extension: &str) -> String {
    match new.strip_suffix(extension) {
        Some(name) if !old.ends_with(extension) => name.to_string(),
        _ => new,
    }
}

/// Returns the directory from which `name` leads to `path`.
fn found_below<'a>(path: &'a str, name: &str) -> Option<&'a str> {
    let root = path.strip_suffix(name)?;
    match root {
        "" => Some(""),
        root => root.strip_suffix('/'),
    }
}

/// Returns the directory that `./` stands for.
fn luau_base(file: &str) -> &str {
    let dir = dir_of(file);
    match file.rsplit('/').next() {
        Some("init.luau" | "init.lua") => dir_of(dir),
        _ => dir,
    }
}

/// Returns where the code of `file` is in the tree of a game.
fn node_of(file: &str) -> String {
    let name = file.strip_suffix(".luau").or(file.strip_suffix(".lua"));
    let name = name.unwrap_or(file);
    let name = name
        .strip_suffix(".server")
        .or(name.strip_suffix(".client"))
        .unwrap_or(name);
    match name.strip_suffix("/init") {
        Some(dir) => dir.to_string(),
        None => name.to_string(),
    }
}

fn is_name_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// Reads what names of `.luaurc` in `dir` stand for.
fn read_aliases(config: &str, dir: &str) -> Vec<Alias> {
    let Some((_, rest)) = config.split_once("\"aliases\"") else {
        return Vec::new();
    };
    let body = rest.split_once('{').map_or("", |(_, body)| body);
    let body = &body[..body.find('}').unwrap_or(body.len())];
    let texts: Vec<&str> = strings(body, &['"'])
        .into_iter()
        .map(|(range, _)| &body[range])
        .collect();
    let (pairs, _) = texts.as_chunks::<2>();
    pairs
        .iter()
        .filter_map(|[name, target]| {
            Some(Alias {
                scope: dir.to_string(),
                name: (*name).to_string(),
                target: resolve(dir, target)?,
            })
        })
        .collect()
}

/// Returns each line with the offset at which it starts.
fn lines(text: &str) -> impl Iterator<Item = (usize, &str)> {
    let mut start = 0;
    text.split_inclusive('\n').map(move |line| {
        let at = start;
        start += line.len();
        (at, line)
    })
}

/// Returns where the texts in quotes are, each with the offset of its first quote. None of them goes
/// over the end of a line.
fn strings(text: &str, quotes: &[char]) -> Vec<(Range<usize>, usize)> {
    let mut found = Vec::new();
    for (start, line) in lines(text) {
        let mut at = 0;
        while let Some(open) = line[at..].find(quotes).map(|open| at + open) {
            let quote = line[open..].chars().next().unwrap_or('"');
            let inner = open + quote.len_utf8();
            let Some(length) = line[inner..].find(quote) else {
                break;
            };
            found.push((start + inner..start + inner + length, start + open));
            at = inner + length + quote.len_utf8();
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Moves `from` to `to`, and returns what becomes of `text` in `file`.
    fn moved(language: Language, files: &[&str], file: &str, text: &str) -> Result<String> {
        let dir = tempfile::tempdir().unwrap();
        for file in files {
            let path = dir.path().join(file);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, "").unwrap();
        }
        if language == Language::Luau {
            let config = r#"{ "aliases": { "Shop": "./src", "tests": "tests" } }"#;
            fs::write(dir.path().join(".luaurc"), config).unwrap();
        }
        let all = files[1..].iter().map(|file| file.to_string()).collect();
        let change = PathMove::new(
            language,
            dir.path(),
            files[1].to_string(),
            files[0].to_string(),
            all,
        );
        change.update(file, text).map(|(text, _)| text)
    }

    #[test]
    fn paths_of_zig() {
        // The first file is the new place, and the second the old one.
        let files = [
            "src/base/money.zig",
            "src/core/money.zig",
            "src/core/cart.zig",
            "src/main.zig",
        ];
        let change = |file: &str, text: &str| moved(Language::Zig, &files, file, text).unwrap();
        assert_eq!(
            change("src/main.zig", "const m = @import(\"core/money.zig\");\n"),
            "const m = @import(\"base/money.zig\");\n"
        );
        assert_eq!(
            change(
                "src/core/cart.zig",
                "const m = @import(\"money.zig\").Money;\n"
            ),
            "const m = @import(\"../base/money.zig\").Money;\n"
        );
        let own = "const std = @import(\"std\");\nconst c = @import(\"cart.zig\");\n";
        assert_eq!(
            change("src/core/money.zig", own),
            own.replace("cart.zig", "../core/cart.zig")
        );
        assert_eq!(
            change(
                "build.zig",
                "b.path(\"src/core/money.zig\"), \"src/main.zig\""
            ),
            "b.path(\"src/base/money.zig\"), \"src/main.zig\""
        );
        let other = "// @import(\"money.zig\")\nconst a = @import(\"other/money.zig\");\n";
        assert_eq!(change("src/core/cart.zig", other), other);
    }

    #[test]
    fn paths_of_scripts() {
        let files = [
            "src/base/money.ts",
            "src/core/money.ts",
            "src/core/cart.ts",
            "src/ui/Price.svelte",
            "src/ui/index.ts",
            "src/main.ts",
        ];
        let change = |file: &str, text: &str| moved(Language::Svelte, &files, file, text).unwrap();
        for (file, old, new) in [
            (
                "src/ui/Price.svelte",
                "<script>import { a } from '../core/money'</script>",
                "<script>import { a } from '../base/money'</script>",
            ),
            (
                "src/main.ts",
                "import './core/money.js'; await import(\"./core/money.ts\")",
                "import './base/money.js'; await import(\"./base/money.ts\")",
            ),
            (
                "src/core/cart.ts",
                "export * from './money'; import '$lib/core/money'; import '@/core/money.ts?raw'",
                "export * from '../base/money'; import '$lib/base/money'; \
                 import '@/base/money.ts?raw'",
            ),
            // Its own ones.
            (
                "src/core/money.ts",
                "import './cart'; import '../ui'; import '../ui/Price.svelte'; import 'svelte'",
                "import '../core/cart'; import '../ui'; import '../ui/Price.svelte'; import 'svelte'",
            ),
            (
                "src/main.ts",
                "const a = './core/money'; import './core/cart'; import 'core/money'",
                "const a = './core/money'; import './core/cart'; import 'core/money'",
            ),
        ] {
            assert_eq!(change(file, old), new, "{file}");
        }

        let files = [
            "src/Row.svelte",
            "src/ui/Line.svelte",
            "src/ui/a.png",
            "src/ui/index.ts",
        ];
        let change = |file: &str, text: &str| moved(Language::Svelte, &files, file, text).unwrap();
        assert_eq!(
            change("src/ui/index.ts", "export { default } from './Line.svelte'"),
            "export { default } from '../Row.svelte'"
        );
        assert_eq!(
            change(
                "src/ui/Line.svelte",
                "<img src=\"./a.png\"><script>import '.'</script>"
            ),
            "<img src=\"./ui/a.png\"><script>import './ui'</script>"
        );
        let files = ["src/b/index.ts", "src/a/index.ts", "src/main.ts"];
        let change = |file: &str, text: &str| moved(Language::Vue, &files, file, text).unwrap();
        assert_eq!(change("src/main.ts", "import './a'"), "import './b'");
        assert_eq!(
            change("src/main.ts", "import './a/index'"),
            "import './b/index'"
        );
    }

    #[test]
    fn paths_of_ruby() {
        let files = [
            "lib/shop/base/money.rb",
            "lib/shop/money.rb",
            "lib/shop/cart.rb",
            "lib/shop.rb",
        ];
        let change = |file: &str, text: &str| moved(Language::Ruby, &files, file, text).unwrap();
        for (file, text, new) in [
            (
                "lib/shop.rb",
                "require_relative \"shop/money\"\n",
                "require_relative \"shop/base/money\"\n",
            ),
            (
                "lib/shop/cart.rb",
                "require_relative './money.rb'\n",
                "require_relative './base/money.rb'\n",
            ),
            (
                "bin/shop",
                "require \"shop/money\"\n",
                "require \"shop/base/money\"\n",
            ),
            (
                "lib/shop.rb",
                "autoload :Money, 'shop/money'\n",
                "autoload :Money, 'shop/base/money'\n",
            ),
            (
                "lib/shop/money.rb",
                "require_relative \"cart\"\nrequire \"json\"\n",
                "require_relative \"../cart\"\nrequire \"json\"\n",
            ),
            // A library of the same name, and no path at all.
            (
                "lib/shop/cart.rb",
                "require \"money\"\nputs \"shop/money\"\n",
                "require \"money\"\nputs \"shop/money\"\n",
            ),
        ] {
            assert_eq!(change(file, text), new);
        }
        let outside = ["app/money.rb", "lib/shop/money.rb", "lib/shop.rb"];
        let error = moved(
            Language::Ruby,
            &outside,
            "lib/shop.rb",
            "require \"shop/money\"\n",
        );
        assert!(error.unwrap_err().to_string().contains("not below"));
    }

    #[test]
    fn paths_of_lua() {
        let files = [
            "src/shop/base/money.lua",
            "src/shop/core/money.lua",
            "src/shop/core/cart.lua",
            "main.lua",
        ];
        let change = |file: &str, text: &str| moved(Language::Lua, &files, file, text).unwrap();
        for (text, new) in [
            (
                "local m = require(\"shop.core.money\")\n",
                "local m = require(\"shop.base.money\")\n",
            ),
            (
                "local m = require 'shop/core/money'\n",
                "local m = require 'shop/base/money'\n",
            ),
            (
                "dofile(\"src/shop/core/money.lua\")\n",
                "dofile(\"src/shop/base/money.lua\")\n",
            ),
            (
                "local ok, m = pcall(require, \"shop.core.money\")\n",
                "local ok, m = pcall(require, \"shop.base.money\")\n",
            ),
            (
                "print(\"shop.core.money\", require(\"money\"))\n",
                "print(\"shop.core.money\", require(\"money\"))\n",
            ),
        ] {
            assert_eq!(change("main.lua", text), new);
        }
        let to_init = ["shop/money/init.lua", "shop/money.lua", "main.lua"];
        let text = "require(\"shop.money\")";
        assert_eq!(
            moved(Language::Lua, &to_init, "main.lua", text).unwrap(),
            text
        );
    }

    #[test]
    fn paths_of_luau() {
        let files = [
            "src/base/Money.luau",
            "src/core/Money.luau",
            "src/core/Cart.luau",
            "src/ui/init.luau",
            "src/ui/Page.luau",
            "tests/Money.spec.luau",
        ];
        let change = |file: &str, text: &str| moved(Language::Luau, &files, file, text).unwrap();
        for (file, text, new) in [
            (
                "src/core/Cart.luau",
                "require(\"./Money\")",
                "require(\"../base/Money\")",
            ),
            (
                "src/ui/Page.luau",
                "require(\"../core/Money\")",
                "require(\"../base/Money\")",
            ),
            // Here, `./` is next to the directory.
            (
                "src/ui/init.luau",
                "require(\"./core/Money\")",
                "require(\"./base/Money\")",
            ),
            (
                "tests/Money.spec.luau",
                "require(\"@shop/core/Money\")",
                "require(\"@shop/base/Money\")",
            ),
            (
                "src/core/Money.luau",
                "require(\"./Cart\")",
                "require(\"../core/Cart\")",
            ),
            (
                "src/core/Cart.luau",
                "require(script.Parent.Money)",
                "require(script.Parent.Parent.base.Money)",
            ),
            (
                "src/ui/init.luau",
                "require(script.Parent.core.Money)",
                "require(script.Parent.base.Money)",
            ),
            (
                "src/core/Money.luau",
                "require(script.Parent.Cart)",
                "require(script.Parent.Parent.core.Cart)",
            ),
            (
                "src/ui/Page.luau",
                "script.Parent.Visible = require(\"./x\")",
                "script.Parent.Visible = require(\"./x\")",
            ),
        ] {
            assert_eq!(change(file, text), new, "{file}");
        }
        let text = "local m = 1\nlocal m = require(Storage.Shared.Money)";
        let error = moved(Language::Luau, &files, "src/ui/Page.luau", text).unwrap_err();
        assert!(error.to_string().contains("src/ui/Page.luau:2"), "{error}");
    }

    #[test]
    fn paths_in_shell_scripts() {
        let files = [
            "lib/base/money.sh",
            "lib/core/money.sh",
            "lib/core/cart.sh",
            "bin/shop.sh",
        ];
        let change = |file: &str, text: &str| moved(Language::Bash, &files, file, text).unwrap();
        for (file, text, new) in [
            (
                "bin/shop.sh",
                "source \"$DIR/../lib/core/money.sh\"\n",
                "source \"$DIR/../lib/base/money.sh\"\n",
            ),
            (
                "bin/shop.sh",
                ". \"$(dirname \"$0\")/../lib/core/money.sh\"\n",
                ". \"$(dirname \"$0\")/../lib/base/money.sh\"\n",
            ),
            (
                "bin/shop.sh",
                "source \"${ROOT}/lib/core/money.sh\"\n",
                "source \"${ROOT}/lib/base/money.sh\"\n",
            ),
            (
                "bin/shop.sh",
                "# shellcheck source=lib/core/money.sh\n",
                "# shellcheck source=lib/base/money.sh\n",
            ),
            (
                "lib/core/cart.sh",
                "source ./money.sh\n. money.sh\n",
                "source ../base/money.sh\n. ../base/money.sh\n",
            ),
            (
                "lib/core/cart.sh",
                "echo \"see money.sh\"\n",
                "echo \"see money.sh\"\n",
            ),
            // What the moved file itself needs, and the directory from which it finds that.
            (
                "lib/core/money.sh",
                "ROOT=\"$(cd \"$(dirname \"$0\")/../..\" && pwd)\"\n. \"$ROOT/bin/shop.sh\"\n",
                "ROOT=\"$(cd \"$(dirname \"$0\")/../..\" && pwd)\"\n. \"$ROOT/bin/shop.sh\"\n",
            ),
            (
                "lib/core/money.sh",
                "source \"${BASH_SOURCE%/*}/cart.sh\" > /dev/null\n",
                "source \"${BASH_SOURCE%/*}/../core/cart.sh\" > /dev/null\n",
            ),
        ] {
            assert_eq!(change(file, text), new, "{file}");
        }
        let deeper = ["money.sh", "lib/money.sh", "lib/cart.sh"];
        let text = "ROOT=\"$(dirname \"$0\")/..\"\n. \"$ROOT/lib/cart.sh\"\n";
        assert_eq!(
            moved(Language::Bash, &deeper, "lib/money.sh", text).unwrap(),
            "ROOT=\"$(dirname \"$0\")/\"\n. \"$ROOT/lib/cart.sh\"\n"
        );
    }

    #[test]
    fn paths_of_powershell_and_php() {
        let files = [
            "src/Base/Money.ps1",
            "src/Core/Money.ps1",
            "src/Core/Cart.ps1",
            "Shop.psm1",
        ];
        let change =
            |file: &str, text: &str| moved(Language::PowerShell, &files, file, text).unwrap();
        for (file, text, new) in [
            (
                "Shop.psm1",
                ". \"$PSScriptRoot\\src\\Core\\Money.ps1\"\n",
                ". \"$PSScriptRoot\\src\\Base\\Money.ps1\"\n",
            ),
            (
                "Shop.psm1",
                ". $PSScriptRoot/src/core/money.ps1\n",
                ". $PSScriptRoot/src/Base/Money.ps1\n",
            ),
            (
                "src/Core/Cart.ps1",
                ". (Join-Path $PSScriptRoot 'Money.ps1')\n",
                ". (Join-Path $PSScriptRoot '../Base/Money.ps1')\n",
            ),
            (
                "src/Core/Money.ps1",
                ". \"$PSScriptRoot\\Cart.ps1\"\n",
                ". \"$PSScriptRoot\\..\\Core\\Cart.ps1\"\n",
            ),
            (
                "src/Core/Cart.ps1",
                "$total = $Net.Value / 2\n",
                "$total = $Net.Value / 2\n",
            ),
        ] {
            assert_eq!(change(file, text), new, "{file}");
        }
        let files = [
            "inc/money.php",
            "lib/money.php",
            "lib/cart.php",
            "index.php",
        ];
        let change = |file: &str, text: &str| moved(Language::Php, &files, file, text).unwrap();
        for (file, text, new) in [
            (
                "index.php",
                "require_once __DIR__ . '/lib/money.php';",
                "require_once __DIR__ . '/inc/money.php';",
            ),
            (
                "lib/cart.php",
                "require 'money.php';",
                "require '../inc/money.php';",
            ),
            (
                "lib/cart.php",
                "require dirname(__DIR__) . '/lib/money.php';",
                "require dirname(__DIR__) . '/inc/money.php';",
            ),
            (
                "lib/money.php",
                "require __DIR__ . '/cart.php';",
                "require __DIR__ . '/../lib/cart.php';",
            ),
        ] {
            assert_eq!(change(file, text), new, "{file}");
        }
    }
}
