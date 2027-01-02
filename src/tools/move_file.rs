//! Moves a file or gives it another name, and changes what imports it.
//!
//! Most language servers know what has to change. Those for C, C++ and Python do not, or not always,
//! but there the imports themselves say all that is needed.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fs;
use std::path::{Component, Path, PathBuf};

use serde::Serialize;
use serde_json::{json, Value};
use tokio::task::spawn_blocking;

use crate::daemon::files::{read_file, read_source_text, read_text_within, MAX_FILE_BYTES};
use crate::daemon::root::{confine_path_to_workspace, Language};
use crate::error::Result;
use crate::lsp::diagnostics::DiagnosticItem;
use crate::lsp::fuzzy::defined_names;
use crate::lsp::masking::mask_non_code;
use crate::lsp::verdict::CheckStatus;
use crate::tools::check::describe_files;
use crate::tools::dependents::{broken_script_imports, importers_of, project_dir};
use crate::tools::edits::{
    apply_edits, describe_check, describe_list, push_obstacles, refused, ChangeOutcome, Edits,
    FileChange, Judge, NewDirs, Proposal,
};
use crate::tools::impact::FileReferenceCount;
use crate::tools::path_moves::PathMove;
use crate::tools::python_moves::MovedModule;
use crate::tools::rename::{find_word, is_word_char};
use crate::tools::sources::{is_own_source, read_other_files, read_source_files};
use crate::tools::{confine_to_current_workspace, format_path_display, is_indexing, ToolBackend};

/// Files that are opened so that the server knows that they import the moved one. There are rarely
/// that many, and the check finds what is wrong with the others.
const MAX_OPENED: usize = 40;

const STILL_LOADING: &str =
    "the language server does not know the whole project yet, so that imports may be missing; \
     retry in a moment, and look at the build files if that does not help";

/// Result of `move`.
#[derive(Debug, Serialize)]
pub struct MoveSummary {
    pub from: String,
    pub to: String,
    pub outcome: ChangeOutcome,
    /// Number of changed places in each file, by its path before.
    pub files: Vec<FileReferenceCount>,
    /// Errors that were not there before.
    pub new_errors: Vec<DiagnosticItem>,
    /// Imports that would lead nowhere.
    pub problems: Vec<String>,
    /// Places that still have the old path and were not changed, as `path:line`.
    pub mentions: Vec<String>,
    /// Files that somebody else has changed in the meantime, so that they were not restored.
    pub not_restored: Vec<String>,
    /// How far the check after the change can be relied on. `None` if there was no change.
    pub status: Option<CheckStatus>,
    pub reason: Option<String>,
    /// Number of files that were checked: the moved one and all that depend on it.
    pub files_checked: usize,
}

/// Moves the file `from` to `to`, which may be a directory. With `dry_run`, only tells what would
/// change.
///
/// If this is dropped before it is done, everything is put back.
pub async fn execute_move(
    backend: &ToolBackend,
    from: &Path,
    to: &Path,
    dry_run: bool,
) -> Result<MoveSummary> {
    let (from, root) = confine_to_current_workspace(from)?;
    let to = target(&from, to, &std::env::current_dir()?, &root)?;
    let language = checked_language(&from, &to, &root)?;
    let project = project_dir(&from, &root);
    let plan = {
        let (from, to, root) = (from.clone(), to.clone(), root.clone());
        let project = project.clone();
        match language {
            Language::C | Language::Cpp => {
                let plan = move || include_edits(&project, &root, &from, &to);
                spawn_blocking(plan).await.map_err(std::io::Error::from)??
            }
            Language::Python => {
                let plan = move || python_edits(&project, &root, &from, &to);
                spawn_blocking(plan).await.map_err(std::io::Error::from)??
            }
            // The code does not depend on where a file is.
            Language::Kotlin | Language::CSharp | Language::Elixir | Language::Swift => Edits {
                files: Vec::new(),
                moves: vec![(from, to)],
            },
            Language::Php => {
                let edits = class_edits(backend, &project, &from, &to, &root).await?;
                let plan = move || path_edits(language, &project, &root, &from, &to, edits);
                spawn_blocking(plan).await.map_err(std::io::Error::from)??
            }
            Language::Zig
            | Language::Ruby
            | Language::Lua
            | Language::Luau
            | Language::PowerShell
            | Language::Bash => {
                let plan = move || path_edits(language, &project, &root, &from, &to, Vec::new());
                spawn_blocking(plan).await.map_err(std::io::Error::from)??
            }
            Language::Vue | Language::Svelte => {
                let plan = move || path_edits(language, &project, &root, &from, &to, Vec::new());
                spawn_blocking(plan).await.map_err(std::io::Error::from)??
            }
            _ => {
                let edits = server_edits(backend, language, &from, &to, &root).await?;
                if language.is_script() {
                    // The server does not know those in components, or only some of them.
                    let plan = move || component_edits(&project, &root, &from, &to, edits);
                    spawn_blocking(plan).await.map_err(std::io::Error::from)??
                } else if language == Language::Scala {
                    let plan = move || {
                        let edits = change_left_out_users(&project, &root, &from, edits);
                        import_neighbors(&project, &root, &from, edits)
                    };
                    spawn_blocking(plan).await.map_err(std::io::Error::from)?
                } else {
                    edits
                }
            }
        }
    };

    let cwd = std::env::current_dir().ok();
    let display = |path: &Path| format_path_display(path, cwd.as_deref());
    let mut summary = MoveSummary {
        from: display(&from),
        to: display(&to),
        outcome: ChangeOutcome::Planned,
        files: plan
            .files
            .iter()
            .map(|file| FileReferenceCount {
                path: display(&file.path),
                count: file.places,
            })
            .collect(),
        new_errors: Vec::new(),
        problems: Vec::new(),
        mentions: Vec::new(),
        not_restored: Vec::new(),
        status: None,
        reason: None,
        files_checked: 0,
    };
    if !dry_run {
        let names = Names::new(&project, &from, &to);
        let judge = Judge {
            backend,
            workspace_root: &root,
            label: format!("move {} -> {}", summary.from, summary.to),
            normalize: &|message| names.without_paths(message),
            tolerates: |_| false,
        };
        let inspect = {
            let (from, to, root) = (from.clone(), to.clone(), root.clone());
            let importers = importers_of(&root, &from);
            move || {
                let broken = broken_script_imports(&root, &from, &to, &importers);
                let broken = broken.into_iter().map(|(file, import)| {
                    format!(
                        "{} would no longer find \"{import}\"",
                        format_path_display(&file, Some(&root))
                    )
                });
                broken.collect()
            }
        };
        let attempt = judge.attempt(plan, inspect).await?;
        summary.outcome = if attempt.is_kept {
            ChangeOutcome::Done
        } else {
            ChangeOutcome::Undone
        };
        summary.new_errors = attempt.new_errors;
        summary.problems = attempt.problems;
        summary.not_restored = attempt.not_restored;
        summary.status = Some(attempt.status);
        summary.reason = attempt.reason;
        summary.files_checked = attempt.files_checked;
    }
    if summary.outcome != ChangeOutcome::Undone {
        let search = move || mentions(&project, &root, &from, &to);
        let found = spawn_blocking(search).await.map_err(std::io::Error::from)?;
        let found = found.iter();
        summary.mentions = found
            .map(|(path, line)| format!("{}:{line}", display(path)))
            .collect();
    }
    Ok(summary)
}

/// Returns where `from` goes if `to` is meant relative to `cwd`.
fn target(from: &Path, to: &Path, cwd: &Path, root: &Path) -> Result<PathBuf> {
    let outside = || {
        refused(format!(
            "{} is not a place in the project",
            format_path_display(to, None)
        ))
    };
    let wanted = cwd.join(to);
    // Only what exists can have links in it.
    let existing = wanted.ancestors().find(|path| path.exists());
    let existing = existing.ok_or_else(outside)?;
    let rest = wanted.strip_prefix(existing).map_err(|_| outside())?;
    if !rest
        .components()
        .all(|part| matches!(part, Component::Normal(_)))
    {
        return Err(outside());
    }
    let mut target = confine_path_to_workspace(existing, root)?;
    if !rest.as_os_str().is_empty() {
        if !target.is_dir() {
            return Err(outside());
        }
        target.push(rest);
        // `src/new/` names a directory, even if there is none yet.
        if to.to_string_lossy().ends_with(['/', '\\']) {
            target.push(from.file_name().unwrap_or_default());
        }
    } else if target.is_dir() {
        target.push(from.file_name().unwrap_or_default());
    } else if target == *from {
        // Only the case of letters may differ, which is the same file on many systems.
        target = from.with_file_name(wanted.file_name().unwrap_or_default());
    }
    if target == *from {
        return Err(refused("the file already is there"));
    }
    let is_same = fs::canonicalize(&target).is_ok_and(|path| path == *from);
    if target.exists() && !is_same {
        return Err(refused(format!(
            "there already is a file {}",
            format_path_display(&target, Some(root))
        )));
    }
    if !is_own_source(&target, root) {
        return Err(refused(format!(
            "{} is not part of the project itself",
            format_path_display(&target, Some(root))
        )));
    }
    Ok(target)
}

/// Returns the language of the file, unless it cannot be moved like that.
fn checked_language(from: &Path, to: &Path, root: &Path) -> Result<Language> {
    if !from.is_file() {
        return Err(refused("only single files can be moved"));
    }
    if !is_own_source(from, root) {
        return Err(refused("the file is not part of the project itself"));
    }
    let language = Language::from_path(from)?;
    let is_same = Language::from_path(to)
        .is_ok_and(|other| other.session_language() == language.session_language());
    if !is_same {
        return Err(refused("the new name belongs to another language"));
    }
    if language == Language::Java && from.file_name() != to.file_name() {
        return Err(refused(
            "a Java file has the name of its class; rename the class, which takes the file along",
        ));
    }
    Ok(language)
}

/// Asks the language server what has to change.
async fn server_edits(
    backend: &ToolBackend,
    language: Language,
    from: &Path,
    to: &Path,
    root: &Path,
) -> Result<Edits> {
    let mut importers = importers_of(root, from);
    importers.truncate(MAX_OPENED);
    // The server for Java says nothing about a package that it does not know.
    let new_dirs = match language {
        Language::Java => NewDirs::above(to)?,
        _ => NewDirs::default(),
    };
    let response = backend
        .request(
            "lsp/move",
            json!({
                "file": from.display().to_string(),
                "workspace_root": root.display().to_string(),
                "to": to.display().to_string(),
                "importers": importers,
                "new_dirs": new_dirs.paths()
            }),
            true,
        )
        .await?;
    drop(new_dirs);
    if is_indexing(&response) {
        return Err(refused(STILL_LOADING));
    }
    let (from, to, root) = (from.to_path_buf(), to.to_path_buf(), root.to_path_buf());
    let read = move || checked_edits(&response["edit"], language, &from, &to, &root);
    spawn_blocking(read).await.map_err(std::io::Error::from)?
}

/// Asks the server for PHP what has to change. A class is found by its name, which tells where its
/// file is, so that it gets the name that belongs to the new place. Other files have no such name.
async fn class_edits(
    backend: &ToolBackend,
    project: &Path,
    from: &Path,
    to: &Path,
    root: &Path,
) -> Result<Vec<FileChange>> {
    let class = from.file_stem().unwrap_or_default().to_string_lossy();
    let new_class = to.file_stem().unwrap_or_default().to_string_lossy();
    let config = read_text_within(root, &project.join("composer.json")).unwrap_or_default();
    let text = read_source_text(from)?;
    let has_class = psr4_namespace(&config, &relative(from, project)).is_some_and(|namespace| {
        let mut lines = text.lines().map(str::trim_start);
        let declared = format!("namespace {namespace}");
        let is_there = namespace.is_empty()
            || lines.any(|line| line.trim_end_matches([';', '{', ' ']) == declared);
        let kinds = ["class", "interface", "trait", "enum"];
        let mut kinds = kinds.iter().map(|kind| format!("{kind} {class}"));
        is_there && kinds.any(|kind| find_word(&text, &kind).next().is_some())
    });
    if !has_class {
        return Ok(Vec::new());
    }
    let namespace = psr4_namespace(&config, &relative(to, project)).ok_or_else(|| {
        refused(format!(
            "composer.json has no PSR-4 rule for {}, so nothing tells in which namespace it would be",
            format_path_display(to, Some(root))
        ))
    })?;
    let response = backend
        .request(
            "lsp/rename",
            json!({
                "file": from.display().to_string(),
                "workspace_root": root.display().to_string(),
                "symbol": class,
                "new_name": format!("{namespace}\\{new_class}")
            }),
            true,
        )
        .await?;
    if is_indexing(&response) {
        return Err(refused(STILL_LOADING));
    }
    let (from, to, root) = (from.to_path_buf(), to.to_path_buf(), root.to_path_buf());
    let read = move || checked_edits(&response["edit"], Language::Php, &from, &to, &root);
    let edits = spawn_blocking(read).await.map_err(std::io::Error::from)??;
    Ok(edits.files)
}

/// Returns the package of a file of Scala, and the offset behind its clauses. `None` for one that has
/// no package, or several with braces.
fn scala_package(code: &str) -> Option<(String, usize)> {
    let mut names: Vec<&str> = Vec::new();
    let mut end = 0;
    let mut at = 0;
    for line in code.split_inclusive('\n') {
        at += line.len();
        let Some(name) = line.strip_prefix("package ") else {
            if line.trim().is_empty() {
                continue;
            }
            break;
        };
        let name = name.trim();
        let is_name = |c: char| is_word_char(c) || matches!(c, '.' | '`');
        if name.is_empty() || !name.chars().all(is_name) {
            return None;
        }
        names.push(name);
        end = at;
    }
    (!names.is_empty()).then(|| (names.join("."), end))
}

/// Adds imports of what the moved file of Scala used without one, because it was in the same package.
/// The server only thinks of those who use the file.
fn import_neighbors(project: &Path, root: &Path, from: &Path, mut edits: Edits) -> Edits {
    let Some(change) = edits.files.iter_mut().find(|file| file.path == from) else {
        return edits;
    };
    let (Ok(old), Ok(new)) = (
        String::from_utf8(change.old.clone()),
        String::from_utf8(change.new.clone()),
    ) else {
        return edits;
    };
    let mask = |text: &str| mask_non_code(text, Language::Scala);
    let code = mask(&new);
    let (Some((old_package, _)), Some((new_package, end))) =
        (scala_package(&mask(&old)), scala_package(&code))
    else {
        return edits;
    };
    if old_package == new_package {
        return edits;
    }
    let definitions = |path: &Path, text: String| -> Vec<String> {
        let code = mask_non_code(&text, Language::Scala);
        let is_neighbor = path != from
            && matches!(Language::from_path(path), Ok(Language::Scala))
            && scala_package(&code).is_some_and(|(package, _)| package == old_package);
        if !is_neighbor {
            return Vec::new();
        }
        let lines: Vec<&str> = code.lines().collect();
        let is_outside = |line: u32| {
            let line = lines.get(line as usize).copied().unwrap_or_default();
            !line.starts_with([' ', '\t'])
        };
        let names = defined_names(&text, Language::Scala).into_iter();
        let names = names.filter(|(_, line)| is_outside(*line));
        names.map(|(name, _)| name).collect()
    };
    let (_, found) = read_source_files(project, root, definitions);
    let is_import = |at: usize| {
        let line = code[..at].rfind('\n').map_or(0, |at| at + 1);
        code[line..].trim_start().starts_with("import ")
    };
    let own = defined_names(&new, Language::Scala);
    let is_needed = |name: &String| {
        let is_own = own.iter().any(|(own, _)| own == name);
        let mut places = find_word(&code, name).peekable();
        // Members of others can have the same name.
        let is_used = places.any(|at| at >= end && !code[..at].ends_with('.') && !is_import(at));
        let mut places = find_word(&code, name);
        is_used && !is_own && !places.any(is_import)
    };
    let names: BTreeSet<String> = found.into_iter().flatten().filter(is_needed).collect();
    let names: Vec<&str> = names.iter().map(String::as_str).collect();
    let import = match names.as_slice() {
        [] => return edits,
        [name] => format!("import {old_package}.{name}"),
        names => format!("import {old_package}.{{{}}}", names.join(", ")),
    };
    change.new = with_import(&new, end, &import).into_bytes();
    change.places += 1;
    edits
}

/// Puts an `import` behind the clauses of the package, which end at `end`.
fn with_import(text: &str, end: usize, import: &str) -> String {
    let line_end = if text.contains("\r\n") { "\r\n" } else { "\n" };
    let rest = text[end..].trim_start_matches(['\r', '\n']);
    let gap = if rest.starts_with("import ") {
        ""
    } else {
        line_end
    };
    format!("{}{line_end}{import}{line_end}{gap}{rest}", &text[..end])
}

/// Changes the users of the moved file of Scala that are missing in the answer of the server. It
/// leaves out those that it has not read the index of since they were compiled.
fn change_left_out_users(project: &Path, root: &Path, from: &Path, mut edits: Edits) -> Edits {
    let Some(change) = edits.files.iter().find(|file| file.path == from) else {
        return edits;
    };
    let old = String::from_utf8_lossy(&change.old);
    let new = String::from_utf8_lossy(&change.new);
    let package_in = |text: &str| Some(scala_package(&mask_non_code(text, Language::Scala))?.0);
    let (Some(before), Some(after)) = (package_in(&old), package_in(&new)) else {
        return edits;
    };
    if before == after {
        return edits;
    }
    let lines: Vec<&str> = old.lines().collect();
    let is_outside = |line: u32| {
        let line = lines.get(line as usize).copied().unwrap_or_default();
        !line.starts_with([' ', '\t'])
    };
    let names = defined_names(&old, Language::Scala).into_iter();
    let names = names.filter(|(_, line)| is_outside(*line));
    let moved = MovedNames {
        before,
        after,
        names: names.map(|(name, _)| name).collect(),
    };
    let known: HashSet<&PathBuf> = edits.files.iter().map(|file| &file.path).collect();
    let change_user = |path: &Path, text: String| {
        let is_user = matches!(Language::from_path(path), Ok(Language::Scala));
        if !is_user || known.contains(&path.to_path_buf()) {
            return None;
        }
        let (new, places) = moved.update(&text)?;
        Some(FileChange {
            path: path.to_path_buf(),
            old: text.into_bytes(),
            new: new.into_bytes(),
            places,
        })
    };
    let (_, found) = read_source_files(project, root, change_user);
    edits.files.extend(found.into_iter().flatten());
    edits
}

/// What a file of Scala defines that gets into another package.
struct MovedNames {
    before: String,
    after: String,
    names: BTreeSet<String>,
}

impl MovedNames {
    /// Returns the text of a user with the new package, and the number of changed places. `None` if
    /// nothing has to change.
    fn update(&self, text: &str) -> Option<(String, usize)> {
        let (mut text, mut places) = (text.to_string(), 0);
        let prefix = format!("{}.", self.before);
        let code = mask_non_code(&text, Language::Scala);
        let is_start = |at: usize| {
            let previous = code[..at].chars().next_back();
            !previous.is_some_and(|c| is_word_char(c) || c == '.')
        };
        // From the end, so that the other places stay where they are.
        let found: Vec<usize> = code.match_indices(&prefix).map(|(at, _)| at).collect();
        for at in found.into_iter().rev().filter(|&at| is_start(at)) {
            let rest = &code[at + prefix.len()..];
            let package_end = at + self.before.len();
            let name: String = rest.chars().take_while(|&c| is_word_char(c)).collect();
            if self.names.contains(&name) {
                text.replace_range(at..package_end, &self.after);
                places += 1;
            } else if let Some(end) = rest.strip_prefix('{').and_then(|rest| rest.find('}')) {
                let (start, end) = (at + prefix.len() + 1, at + prefix.len() + 1 + end);
                let (gone, left): (Vec<&str>, Vec<&str>) =
                    code[start..end].split(',').map(str::trim).partition(|one| {
                        let word = one.split(|c| !is_word_char(c)).next().unwrap_or_default();
                        self.names.contains(word)
                    });
                if gone.is_empty() {
                    continue;
                }
                let line = code[..at].rfind('\n').map_or(0, |at| at + 1);
                let import = format!("{}{}.{{{}}}", &code[line..at], self.after, gone.join(", "));
                let import = import.replace(".{}", "");
                if left.is_empty() {
                    text.replace_range(at..package_end, &self.after);
                } else {
                    text.replace_range(start..end, &left.join(", "));
                    text.insert_str(line, &format!("{import}\n"));
                }
                places += 1;
            }
        }
        let code = mask_non_code(&text, Language::Scala);
        let (package, end) = scala_package(&code).unwrap_or_default();
        let sees = |other: &str| {
            let all = ["*", "_"].map(|all| format!("import {other}.{all}"));
            let clauses = code[..end].lines().map(str::trim_end);
            let mut visible = String::new();
            let is_clause = clauses
                .filter_map(|line| line.strip_prefix("package "))
                .any(|name| {
                    let dot = if visible.is_empty() { "" } else { "." };
                    visible = format!("{visible}{dot}{}", name.trim());
                    visible == other
                });
            is_clause
                || code
                    .lines()
                    .any(|line| all.iter().any(|all| line.trim() == all))
        };
        if package != self.after && sees(&self.before) && !sees(&self.after) {
            let own = defined_names(&text, Language::Scala);
            let is_import = |at: usize| {
                let line = code[..at].rfind('\n').map_or(0, |at| at + 1);
                code[line..].trim_start().starts_with("import ")
            };
            let is_needed = |name: &&String| {
                let is_type = name.starts_with(char::is_uppercase);
                let is_used = |at: usize| {
                    let is_called = code[at + name.len()..].starts_with('(');
                    !code[..at].ends_with('.') && !is_import(at) && (is_type || is_called)
                };
                let mut all = find_word(&code, name).filter(|&at| at >= end);
                !own.iter().any(|(own, _)| own == *name)
                    && !find_word(&code, name).any(is_import)
                    && all.any(is_used)
            };
            let needed: Vec<&str> = self.names.iter().filter(is_needed).map(|n| &**n).collect();
            let import = match needed.as_slice() {
                [] => None,
                [name] => Some(format!("import {}.{name}", self.after)),
                names => Some(format!("import {}.{{{}}}", self.after, names.join(", "))),
            };
            if let Some(import) = import {
                text = with_import(&text, end, &import);
                places += 1;
            }
        }
        (places > 0).then_some((text, places))
    }
}

/// Adds what has to change in the components that import the script `from` to `edits`.
fn component_edits(
    project: &Path,
    root: &Path,
    from: &Path,
    to: &Path,
    edits: Edits,
) -> Result<Edits> {
    let is_component = |path: &PathBuf| {
        matches!(
            Language::from_path(path),
            Ok(Language::Vue | Language::Svelte)
        )
    };
    if !importers_of(root, from).iter().any(is_component) {
        return Ok(edits);
    }
    path_edits(Language::TypeScript, project, root, from, to, edits.files)
}

/// Works out how the paths in a project have to change. There may already be other `changes`.
fn path_edits(
    language: Language,
    project: &Path,
    root: &Path,
    from: &Path,
    to: &Path,
    changes: Vec<FileChange>,
) -> Result<Edits> {
    let is_wanted = |path: &Path| {
        Language::from_path(path).is_ok_and(|other| match language {
            Language::Lua | Language::Luau => matches!(other, Language::Lua | Language::Luau),
            Language::Vue | Language::Svelte => other.is_script(),
            // The server has done the rest.
            Language::TypeScript => matches!(other, Language::Vue | Language::Svelte),
            _ => other == language,
        })
    };
    let (found, texts) =
        read_source_files(project, root, |path, text| is_wanted(path).then_some(text));
    if found.truncated {
        return Err(refused("the project is too large to look at all paths"));
    }
    let names = found
        .files
        .iter()
        .filter(|path| is_wanted(path) || language == Language::TypeScript);
    let names = names.map(|path| relative(path, project)).collect();
    let (old, new) = (relative(from, project), relative(to, project));
    let paths = PathMove::new(language, project, old, new, names);
    let mut changes: BTreeMap<PathBuf, FileChange> = changes
        .into_iter()
        .map(|change| (change.path.clone(), change))
        .collect();
    for (path, text) in found.files.iter().zip(texts) {
        let Some(text) = text else {
            continue;
        };
        let change = changes.remove(path).unwrap_or_else(|| FileChange {
            path: path.clone(),
            old: text.clone().into_bytes(),
            new: text.into_bytes(),
            places: 0,
        });
        let text = String::from_utf8_lossy(&change.new);
        let (new, places) = paths.update(&relative(path, project), &text)?;
        if change.places + places > 0 {
            let change = FileChange {
                new: new.into_bytes(),
                places: change.places + places,
                ..change
            };
            changes.insert(path.clone(), change);
        }
    }
    Ok(Edits {
        files: changes.into_values().collect(),
        moves: vec![(from.to_path_buf(), to.to_path_buf())],
    })
}

/// Returns the namespace that the classes in the directory of `file` have under the rules of a
/// `composer.json`, all relative to its directory.
fn psr4_namespace(config: &str, file: &str) -> Option<String> {
    let config: Value = serde_json::from_str(config).ok()?;
    let mut best: Option<(usize, String)> = None;
    for section in ["autoload", "autoload-dev"] {
        let rules = config[section]["psr-4"].as_object().into_iter().flatten();
        for (prefix, dirs) in rules {
            let dirs = match dirs {
                Value::Array(dirs) => dirs.as_slice(),
                dir => std::slice::from_ref(dir),
            };
            for dir in dirs.iter().filter_map(Value::as_str) {
                let dir = dir.trim_start_matches("./").trim_end_matches('/');
                let rest = match dir {
                    "" | "." => Some(file),
                    _ => file
                        .strip_prefix(dir)
                        .and_then(|rest| rest.strip_prefix('/')),
                };
                let Some(rest) = rest else {
                    continue;
                };
                if best.as_ref().is_none_or(|(length, _)| dir.len() > *length) {
                    let inner = rest.rsplit_once('/').map_or("", |(inner, _)| inner);
                    let parts = [prefix.trim_matches('\\'), &inner.replace('/', "\\")];
                    let parts = parts.into_iter().filter(|part| !part.is_empty());
                    best = Some((dir.len(), parts.collect::<Vec<_>>().join("\\")));
                }
            }
        }
    }
    best.map(|(_, namespace)| namespace)
}

/// Reads what a language server wants to change, and makes sure that this is only about paths.
fn checked_edits(
    edit: &Value,
    language: Language,
    from: &Path,
    to: &Path,
    root: &Path,
) -> Result<Edits> {
    let same = |a: &Path, b: &Path| format_path_display(a, None) == format_path_display(b, None);
    let proposal = Proposal::read(edit, root, |old, new| {
        // Some include the move itself.
        if same(&old, from) && same(new, to) {
            Ok((from.to_path_buf(), to.to_path_buf()))
        } else {
            Err(refused(
                "the language server also wants to move other files",
            ))
        }
    })?;
    let names = Names::new(root, from, to);
    let mut files = Vec::new();
    for (path, list) in proposal.edits {
        let old = read_file(&path, MAX_FILE_BYTES)?;
        let text = read_source_text(&path)?;
        let places = list.len();
        let new = apply_edits(&text, list)
            .filter(|new| names.differ_only_in_paths(&text, new, language))
            .ok_or_else(|| {
                refused(format!(
                    "the language server wants to change more than imports in {}, or its view of \
                     the file is outdated",
                    format_path_display(&path, Some(root))
                ))
            })?;
        if new.as_bytes() != old {
            files.push(FileChange {
                path,
                old,
                new: new.into_bytes(),
                places,
            });
        }
    }
    Ok(Edits {
        files,
        moves: vec![(from.to_path_buf(), to.to_path_buf())],
    })
}

/// The words that the old and the new path consist of.
struct Names {
    words: HashSet<String>,
}

impl Names {
    fn new(root: &Path, from: &Path, to: &Path) -> Self {
        /// What modules are imported as, whatever the file is.
        const EXTENSIONS: [&str; 9] = [
            "js", "jsx", "mjs", "cjs", "ts", "tsx", "mts", "cts", "index",
        ];
        let paths = [from, to].map(|path| relative(path, root));
        let words = paths
            .iter()
            .flat_map(|path| path.split(|c| !is_word_char(c)));
        Self {
            words: words
                .chain(EXTENSIONS)
                .filter(|word| !word.is_empty())
                .map(str::to_string)
                .collect(),
        }
    }

    /// Compares everything but the paths of modules and what it takes to import them.
    fn differ_only_in_paths(&self, old: &str, new: &str, language: Language) -> bool {
        let rest = |text: &str| {
            let is_import = |line: &&str| {
                let line = line.trim_start();
                let starts: &[&str] = match language {
                    Language::Java => &["import ", "package "],
                    Language::Php => &["use ", "namespace "],
                    _ => &[],
                };
                starts.iter().any(|start| line.starts_with(start))
            };
            let lines = text.lines().filter(|line| !is_import(line));
            let lines: Vec<&str> = lines.collect();
            self.without(&lines.join("\n"), &["import", "from", "package", "use"])
        };
        rest(old) == rest(new)
    }

    fn without_paths(&self, text: &str) -> String {
        self.without(text, &[]).join(" ")
    }

    /// Returns the words and signs of `text`, except for the words of the paths, `others`, and the
    /// signs around them.
    fn without(&self, text: &str, others: &[&str]) -> Vec<String> {
        let mut rest = Vec::new();
        let mut word = String::new();
        for c in text.chars().chain([' ']) {
            if is_word_char(c) {
                word.push(c);
                continue;
            }
            if !word.is_empty() {
                let word = std::mem::take(&mut word);
                if !self.words.contains(&word) && !others.contains(&word.as_str()) {
                    rest.push(word);
                }
            }
            if !c.is_whitespace() && !"./\\:-,();".contains(c) {
                rest.push(c.to_string());
            }
        }
        rest
    }
}

/// Returns the path of `path` below `dir`, with forward slashes.
fn relative(path: &Path, dir: &Path) -> String {
    let path = path.strip_prefix(dir).unwrap_or(path);
    path.to_string_lossy().replace('\\', "/")
}

/// Returns the path that leads from the directory `dir` to `file`, both of which are in the same
/// project.
fn path_between(dir: &Path, file: &Path) -> String {
    let common = dir.components().zip(file.components());
    let common = common.take_while(|(a, b)| a == b).count();
    let up = "../".repeat(dir.components().count() - common);
    let down: PathBuf = file.components().skip(common).collect();
    format!("{up}{}", down.to_string_lossy().replace('\\', "/"))
}

/// Works out how the imports of a Python project have to change.
fn python_edits(project: &Path, root: &Path, from: &Path, to: &Path) -> Result<Edits> {
    let module = MovedModule::new(&relative(from, project), &relative(to, project));
    let module = module.ok_or_else(|| {
        refused("__init__.py stands for the whole package, which cannot be moved like this")
    })?;
    let (found, changes) = read_source_files(project, root, |path, text| {
        if !matches!(Language::from_path(path), Ok(Language::Python)) {
            return None;
        }
        let (new, places) = module.update(&relative(path, project), &text);
        (places > 0).then(|| FileChange {
            path: path.to_path_buf(),
            old: text.into_bytes(),
            new: new.into_bytes(),
            places,
        })
    });
    if found.truncated {
        return Err(refused("the project is too large to look at all imports"));
    }
    Ok(Edits {
        files: changes.into_iter().flatten().collect(),
        moves: vec![(from.to_path_buf(), to.to_path_buf())],
    })
}

/// Works out how the `#include` lines of a project have to change.
fn include_edits(project: &Path, root: &Path, from: &Path, to: &Path) -> Result<Edits> {
    let (found, texts) = read_source_files(project, root, |path, text| {
        let is_c = matches!(Language::from_path(path), Ok(Language::C | Language::Cpp));
        (is_c && text.contains("include")).then_some(text)
    });
    if found.truncated {
        return Err(refused("the project is too large to look at all includes"));
    }
    let known: HashSet<&Path> = found.files.iter().map(PathBuf::as_path).collect();
    let mut files = Vec::new();
    for (path, text) in found.files.iter().zip(texts) {
        let Some(text) = text else {
            continue;
        };
        let dir = path.parent().unwrap_or(project);
        // The moved file itself is read from elsewhere.
        let new_dir = if *path == *from {
            to.parent().unwrap_or(project)
        } else {
            dir
        };
        let mut places = 0;
        let mut new = String::with_capacity(text.len());
        for line in text.split_inclusive('\n') {
            let change = included(line).and_then(|(name, start)| {
                let clean = name.replace('\\', "/");
                let is_quoted = line[..start].ends_with('"');
                let beside = joined(dir, &clean).filter(|_| is_quoted);
                let is_beside = |file: &Path| beside.as_deref() == Some(file);
                let replacement = if is_beside(from) {
                    path_between(new_dir, to)
                } else if let Some(beside) = beside.filter(|file| known.contains(file.as_path())) {
                    // It includes another file, which only looks different from elsewhere.
                    if dir == new_dir {
                        return None;
                    }
                    path_between(new_dir, &beside)
                } else {
                    let base = include_dir(from, &clean)?;
                    match to.strip_prefix(base) {
                        Ok(rest) => rest.to_string_lossy().replace('\\', "/"),
                        Err(_) => path_between(new_dir, to),
                    }
                };
                (replacement != clean).then_some((start, start + name.len(), replacement))
            });
            if let Some((start, end, replacement)) = change {
                places += 1;
                new.push_str(&line[..start]);
                new.push_str(&replacement);
                new.push_str(&line[end..]);
            } else {
                new.push_str(line);
            }
        }
        if places > 0 {
            files.push(FileChange {
                path: path.clone(),
                old: text.into_bytes(),
                new: new.into_bytes(),
                places,
            });
        }
    }
    Ok(Edits {
        files,
        moves: vec![(from.to_path_buf(), to.to_path_buf())],
    })
}

/// Returns what a line includes, and at which offset the name starts.
fn included(line: &str) -> Option<(&str, usize)> {
    let directive = line.trim_start().strip_prefix('#')?.trim_start();
    let rest = directive.strip_prefix("include")?.trim_start();
    let end = if rest.starts_with('<') { '>' } else { '"' };
    let name = rest.strip_prefix(['<', '"'])?;
    let start = line.len() - name.len();
    let (name, _) = name.split_once(end)?;
    (!name.is_empty()).then_some((name, start))
}

/// Returns `dir/name` without `..` in it.
fn joined(dir: &Path, name: &str) -> Option<PathBuf> {
    let mut path = dir.to_path_buf();
    for part in name.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                path.pop().then_some(())?;
            }
            part => path.push(part),
        }
    }
    Some(path)
}

/// Returns the directory in which `file` is found by `name`.
fn include_dir<'a>(file: &'a Path, name: &str) -> Option<&'a Path> {
    let mut dir = file;
    for part in name.split('/').rev() {
        if dir.file_name()?.to_str()? != part {
            return None;
        }
        dir = dir.parent()?;
    }
    Some(dir)
}

/// Returns the places that name `from` by its path, with their 1-based line. Those are in build
/// files, documentation and the like, which nobody has changed.
fn mentions(project: &Path, root: &Path, from: &Path, to: &Path) -> Vec<(PathBuf, usize)> {
    let old = relative(from, project);
    let name = old.rsplit('/').next().unwrap_or(&old).to_string();
    let keeps_name = from.file_name() == to.file_name();
    let find = |path: &Path, text: String| {
        let is_beside = path.parent() == from.parent();
        let mut lines = Vec::new();
        for at in find_word(&text, &name) {
            let before = text[..at].replace('\\', "/");
            let before = before
                .rsplit(|c: char| !is_word_char(c) && !"./-@".contains(c))
                .next()
                .unwrap_or_default();
            // The same name in another directory is another file, or the new place.
            let written = format!("{before}{name}");
            let written = written.trim_start_matches("./").trim_start_matches("../");
            let is_old = if written.contains('/') {
                old.ends_with(written) || written.ends_with(&old)
            } else {
                !keeps_name || is_beside
            };
            if is_old {
                lines.push(text[..at].matches('\n').count() + 1);
            }
        }
        lines.dedup();
        lines
    };
    let (sources, found) = read_source_files(project, root, find);
    let (others, more) = read_other_files(project, root, find);
    let files = sources.files.into_iter().chain(others);
    files
        .zip(found.into_iter().chain(more))
        .flat_map(|(path, lines)| lines.into_iter().map(move |line| (path.clone(), line)))
        .collect()
}

/// Formats the report. Its last line says what happened, and how far that was checked.
pub fn format_move_text(summary: &MoveSummary) -> String {
    let (from, to) = (&summary.from, &summary.to);
    let mut lines = Vec::new();
    if summary.outcome == ChangeOutcome::Undone {
        let count = summary.new_errors.len() + summary.problems.len();
        let noun = if count == 1 { "error" } else { "errors" };
        lines.push(format!(
            "Not moved: {from} -> {to} would have led to {count} new {noun}, so all files are as \
             before."
        ));
        let errors = &summary.new_errors;
        push_obstacles(&mut lines, errors, &summary.problems, &summary.not_restored);
        lines.push("[status: undone]".to_string());
        return lines.join("\n");
    }
    let (verb, change) = match summary.outcome {
        ChangeOutcome::Planned => ("Would move", "change"),
        _ => ("Moved", "changed"),
    };
    let places: usize = summary.files.iter().map(|file| file.count).sum();
    lines.push(if places == 0 {
        format!("{verb} {from} -> {to}. Nothing else has to change.")
    } else {
        let noun = if places == 1 { "place" } else { "places" };
        let files = describe_files(summary.files.len());
        format!("{verb} {from} -> {to}, and {change} {places} {noun} in {files}.")
    });
    let files = summary.files.iter();
    lines.extend(files.map(|file| format!("  {} ({})", file.path, file.count)));
    if !summary.mentions.is_empty() {
        let listed = describe_list(&summary.mentions);
        lines.push(format!("The old path is still in: {listed}"));
    }
    let reason = summary.reason.as_deref();
    lines.push(describe_check(
        "moved",
        summary.status,
        reason,
        summary.files_checked,
    ));
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn project(files: &[(&str, &str)]) -> (tempfile::TempDir, PathBuf) {
        let tmp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        for (name, text) in files {
            let path = joined(&root, name).unwrap();
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, text).unwrap();
        }
        (tmp, root)
    }

    #[test]
    fn places_of_php_files_tell_their_namespaces() {
        let config = r#"{
            "autoload": { "psr-4": { "Shop\\": "src/", "Shop\\Admin\\": ["admin", "src/Admin/"] } },
            "autoload-dev": { "psr-4": { "Shop\\Tests\\": "./tests/" } }
        }"#;
        for (file, namespace) in [
            ("src/Money.php", Some("Shop")),
            ("src/Base/Core/Money.php", Some("Shop\\Base\\Core")),
            ("src/Admin/Page.php", Some("Shop\\Admin")),
            ("admin/Users/Page.php", Some("Shop\\Admin\\Users")),
            ("tests/MoneyTest.php", Some("Shop\\Tests")),
            ("bin/Money.php", None),
            ("srcs/Money.php", None),
        ] {
            assert_eq!(psr4_namespace(config, file).as_deref(), namespace, "{file}");
        }
        let flat = r#"{ "autoload": { "psr-4": { "": "" } } }"#;
        assert_eq!(psr4_namespace(flat, "a/B.php").as_deref(), Some("a"));
        assert_eq!(psr4_namespace("{", "a/B.php"), None);
    }

    #[test]
    fn target_is_a_free_place_in_the_project() {
        let (_tmp, root) = project(&[("src/a.ts", ""), ("src/b.ts", ""), ("lib/c.ts", "")]);
        let from = root.join("src").join("a.ts");
        let find = |to: &str| target(&from, Path::new(to), &root, &root);
        let expect = |to: &str, path: &str| {
            assert_eq!(find(to).unwrap(), joined(&root, path).unwrap(), "{to}");
        };
        expect("lib", "lib/a.ts");
        expect("lib/d.ts", "lib/d.ts");
        expect("new/deep/d.ts", "new/deep/d.ts");
        expect("new/", "new/a.ts");
        expect("src/A.ts", "src/A.ts");
        for (to, reason) in [
            ("src/b.ts", "already is a file"),
            ("src", "already is there"),
            ("node_modules/x/a.ts", "not part of the project"),
            ("src/b.ts/a.ts", "not a place"),
            ("new/../../a.ts", ""),
            ("..", ""),
        ] {
            let err = find(to).unwrap_err().to_string();
            assert!(err.contains(reason), "{to}: {err}");
        }
    }

    #[test]
    fn languages_and_classes_keep_their_files() {
        let (_tmp, root) = project(&[("a.ts", ""), ("A.java", ""), ("node_modules/x/a.ts", "")]);
        let check = |from: &str, to: &str| {
            let (from, to) = (joined(&root, from).unwrap(), joined(&root, to).unwrap());
            checked_language(&from, &to, &root).map_err(|err| err.to_string())
        };
        assert_eq!(check("a.ts", "lib/b.tsx"), Ok(Language::TypeScript));
        assert_eq!(check("A.java", "lib/A.java"), Ok(Language::Java));
        assert!(check("a.ts", "a.py").unwrap_err().contains("language"));
        assert!(check("A.java", "B.java").unwrap_err().contains("class"));
        assert!(check("node_modules/x/a.ts", "b.ts").is_err());
    }

    #[test]
    fn only_paths_may_change() {
        let names = |from: &str, to: &str| Names::new(Path::new(""), from.as_ref(), to.as_ref());
        let script = names("src/price.ts", "src/lib/cost.ts");
        let same = |old, new| script.differ_only_in_paths(old, new, Language::TypeScript);
        assert!(same(
            "import { a } from './price.js';",
            "import { a } from './lib/cost.js';"
        ));
        assert!(!same(
            "import { a } from './price';",
            "import { b } from './lib/cost';"
        ));
        assert!(!same("import './price';", "import './lib/cost'; run()"));
        let python = names("pkg/price.py", "other/price.py");
        assert!(python.differ_only_in_paths(
            "from pkg import price, tax\nprint(pkg.price.a)",
            "from pkg import tax\nfrom other import price\nprint(other.price.a)",
            Language::Python
        ));
        let java = names("a/Price.java", "b/Price.java");
        assert!(java.differ_only_in_paths(
            "package a;\n\nclass Price { Tax t; }",
            "package b;\n\nimport a.Tax;\n\nclass Price { Tax t; }",
            Language::Java
        ));
        // The same error with the new path is no new one.
        let message = |path: &str| script.without_paths(&format!("no 'x' in \"{path}\""));
        assert_eq!(message("./price"), message("./lib/cost"));
    }

    #[test]
    fn what_was_in_the_same_package_is_imported() {
        let feature = "package shop.f3\n\n/** Cart, Left. */\nobject Feature:\n  \
                       val a = Cart.total + helper(1) + x.Other + Own.b\n";
        let (_tmp, root) = project(&[
            ("src/f3/Feature.scala", feature),
            (
                "src/f3/Cart.scala",
                "package shop.f3\n\nobject Cart:\n  def total = 1\n",
            ),
            (
                "src/f3/Rest.scala",
                "package shop\npackage f3\n\ndef helper(a: Int) = a\nclass Other\nclass Left\n\
                 class Own\nobject Deep { class Inner }\n",
            ),
            ("src/f4/Cart.scala", "package shop.f4\n\nclass Own\n"),
        ]);
        let from = joined(&root, "src/f3/Feature.scala").unwrap();
        let moved = |text: &str| {
            let old = feature.to_string();
            let edits = Edits {
                files: vec![FileChange {
                    path: from.clone(),
                    old: old.into_bytes(),
                    new: text.to_string().into_bytes(),
                    places: 1,
                }],
                moves: Vec::new(),
            };
            let edits = import_neighbors(&root, &root, &from, edits);
            String::from_utf8(edits.files[0].new.clone()).unwrap()
        };
        let own = "import shop.f4.Own\n";
        let new = feature.replace("shop.f3\n\n", &format!("shop.extra\n\n{own}"));
        let expected =
            "package shop.extra\n\nimport shop.f3.{Cart, helper}\nimport shop.f4.Own\n/**";
        assert!(moved(&new).starts_with(expected), "{}", moved(&new));
        let new = feature
            .replace("shop.f3", "shop.extra")
            .replace("Own.b", "1");
        let new = new.replace("helper(1)", "2").replace('\n', "\r\n");
        let expected = "package shop.extra\r\n\r\nimport shop.f3.Cart\r\n\r\n/**";
        assert!(moved(&new).starts_with(expected), "{}", moved(&new));
        // It has everything as long as it stays in the package.
        assert_eq!(moved(feature), feature);
        assert_eq!(scala_package("package a {\n}\n"), None);
        assert_eq!(scala_package("object A\n"), None);
    }

    #[test]
    fn users_that_the_server_has_left_out_follow_as_well() {
        let moved = MovedNames {
            before: "shop.core".to_string(),
            after: "shop.base".to_string(),
            names: ["Money", "addTax"].map(str::to_string).into(),
        };
        let changed = |text: &str| moved.update(text).map_or(String::new(), |(new, _)| new);
        let code = "package shop\n\nimport shop.core.Money\nimport shop.core.Money.total\n\n\
                    val a = shop.core.addTax(1) // shop.core.Money\n\
                    val b = my.shop.core.Money\nval c = shop.core.Moneys\n";
        assert_eq!(
            changed(code),
            "package shop\n\nimport shop.base.Money\nimport shop.base.Money.total\n\n\
             val a = shop.base.addTax(1) // shop.core.Money\n\
             val b = my.shop.core.Money\nval c = shop.core.Moneys\n"
        );
        assert_eq!(
            changed("import shop.core.{Cart, Money, addTax as tax}\n\nval a = Money\n"),
            "import shop.base.{Money, addTax as tax}\nimport shop.core.{Cart}\n\nval a = Money\n"
        );
        assert_eq!(
            changed("import shop.core.{Money}\n"),
            "import shop.base.{Money}\n"
        );
        // Nobody needed an import before.
        let neighbor = "package shop.core\n\nobject Cart:\n  val a = Money.total\n";
        assert_eq!(
            changed(neighbor),
            neighbor.replace("core\n\n", "core\n\nimport shop.base.Money\n\n")
        );
        let chained = "package shop\npackage core\npackage deep\n\nval a = addTax(Money.a)\n";
        assert!(changed(chained).contains("deep\n\nimport shop.base.{Money, addTax}\n\nval"));
        let all = "package shop.a\n\nimport shop.core.*\n\nval a = Money\n";
        assert!(changed(all).contains("import shop.base.Money\nimport shop.core.*\n"));
        for same in [
            "package shop.core\n\nval a = x.Money\n",
            "package shop.core\n\nobject Money\nval a = Money\n",
            "package shop.core\n\ndef a(addTax: Int) = addTax + 1\n",
            "package shop.core\n\nimport x.Money\n\nval a = Money\n",
            "package shop.core.deep\n\nval a = Money\n",
            "package shop.base\n\nval a = Money\n",
        ] {
            assert_eq!(changed(same), "", "{same}");
        }
    }

    #[test]
    fn includes_follow_the_file() {
        let (_tmp, root) = project(&[
            (
                "src/price.h",
                "#include \"tax.h\"\n#include <vector>\r\nint a;\n",
            ),
            ("src/tax.h", ""),
            (
                "src/price.cpp",
                "#include \"price.h\"\n#include \"tax.h\"\n",
            ),
            ("src/deep/a.cpp", "# include \"..\\price.h\" // price.h\n"),
            ("test/a.cpp", "#include <price.h>\n#include \"x/price.h\"\n"),
            ("test/x/price.h", ""),
        ]);
        let edits = |to: &str| {
            let from = joined(&root, "src/price.h").unwrap();
            let edits = include_edits(&root, &root, &from, &joined(&root, to).unwrap()).unwrap();
            let files = edits.files.into_iter().map(|file| {
                let name = relative(&file.path, &root);
                (name, file.places, String::from_utf8(file.new).unwrap())
            });
            files.collect::<Vec<_>>()
        };
        let expected = [
            (
                "src/deep/a.cpp",
                1,
                "# include \"../shop/cost.h\" // price.h\n",
            ),
            (
                "src/price.cpp",
                1,
                "#include \"shop/cost.h\"\n#include \"tax.h\"\n",
            ),
            (
                "src/price.h",
                1,
                "#include \"../tax.h\"\n#include <vector>\r\nint a;\n",
            ),
            (
                "test/a.cpp",
                1,
                "#include <shop/cost.h>\n#include \"x/price.h\"\n",
            ),
        ];
        let expected = expected.map(|(name, places, text)| (name.into(), places, text.into()));
        assert_eq!(edits("src/shop/cost.h"), expected);
        // Out of the directory in which it was found.
        let outside = edits("include/price.h");
        assert_eq!(
            outside[3].2,
            "#include <../include/price.h>\n#include \"x/price.h\"\n"
        );
    }

    #[test]
    fn mentions_are_found_by_path() {
        let (_tmp, root) = project(&[
            ("src/price.cpp", ""),
            (
                "CMakeLists.txt",
                "add_library(a src/price.cpp)\nadd_library(b lib/price.cpp)\n",
            ),
            ("src/CMakeLists.txt", "# x\nadd_library(price price.cpp)\n"),
            (
                "README.md",
                "See `./src/price.cpp`, price and price.cpp.o\n",
            ),
            ("package-lock.json", "src/price.cpp"),
        ]);
        let find = |to: &str| {
            let (from, to) = (
                joined(&root, "src/price.cpp").unwrap(),
                joined(&root, to).unwrap(),
            );
            let found = mentions(&root, &root, &from, &to).into_iter();
            let found = found.map(|(path, line)| format!("{}:{line}", relative(&path, &root)));
            found.collect::<Vec<_>>()
        };
        let all = ["CMakeLists.txt:1", "README.md:1", "src/CMakeLists.txt:2"];
        assert_eq!(find("lib/price.cpp"), all);
        assert_eq!(find("src/cost.cpp"), all);
    }
}
