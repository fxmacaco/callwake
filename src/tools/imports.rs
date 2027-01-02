//! Adds missing imports to files and removes unused ones, and takes it back if that leads to errors.
//!
//! The language server or the compiler says how. Whatever that is, only imports are ever changed. If
//! something with the same name can be imported from several places, the one that other files of the
//! project use is taken, or none.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};

use serde::Serialize;
use serde_json::{json, Value};
use tokio::task::spawn_blocking;

use crate::daemon::files::read_source_text;
use crate::daemon::root::{confine_path_to_workspace, Language};
use crate::error::Result;
use crate::lsp::diagnostics::{DiagnosticItem, DiagnosticSeverity};
use crate::lsp::masking::mask_non_code;
use crate::lsp::verdict::CheckStatus;
use crate::tools::check::{execute_check_on, short_reason, CheckTarget};
use crate::tools::dependents::{project_dir, rust_paths};
use crate::tools::edits::{
    apply_edits, describe_check, push_obstacles, refused, Applied, Attempt, ChangeOutcome, Edits,
    FileChange, Judge, Proposal, TextEdit,
};
use crate::tools::guard::is_one_of;
use crate::tools::rename::contains_word;
use crate::tools::sources::{plan_check, read_source_files};
use crate::tools::{format_path_display, is_indexing, ToolBackend};

/// Files changed at once. The answer should arrive within a minute.
const MAX_FILES: usize = 40;

/// Problems of a file that the server is asked about.
const MAX_PROBLEMS: usize = 40;

const MAX_COMPARED: usize = 10_000;

/// Modules of Python that are imported as a whole under their own name.
const PYTHON_MODULES: &str = "\
    abc argparse asyncio base64 bisect collections contextlib copy csv ctypes dataclasses enum \
    functools gc getpass glob gzip hashlib heapq hmac html importlib inspect io itertools json \
    logging math mimetypes multiprocessing operator os pathlib pickle platform queue random re \
    secrets select shlex shutil signal socket sqlite3 ssl statistics string struct subprocess \
    sys tempfile textwrap threading traceback types typing unittest urllib uuid warnings \
    weakref zipfile zlib";

/// The changed imports of a file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FixedFile {
    pub path: String,
    pub added: Vec<String>,
    pub removed: Vec<String>,
}

/// Result of `check` with the request to correct imports first.
#[derive(Debug, Clone, Serialize)]
pub struct ImportsSummary {
    pub outcome: ChangeOutcome,
    pub files: Vec<FixedFile>,
    /// What could be imported from several places, and from which ones.
    pub ambiguous: Vec<Vec<String>>,
    pub new_errors: Vec<DiagnosticItem>,
    pub not_restored: Vec<String>,
    /// How far the check after the change can be relied on. `None` if there was no change.
    pub status: Option<CheckStatus>,
    pub reason: Option<String>,
    pub files_checked: usize,
}

/// The new text of a file.
struct Fixed {
    file: PathBuf,
    language: Language,
    old: String,
    /// Only with what was missing.
    with_missing: String,
    new: String,
}

/// Corrects the imports of the files in `target`.
///
/// If this is dropped before it is done, everything is put back.
pub async fn execute_fix_imports(
    backend: &ToolBackend,
    target: &CheckTarget,
) -> Result<ImportsSummary> {
    let root = &target.workspace_root;
    let mut fixer = Fixer {
        backend,
        root,
        examples: HashMap::new(),
        ambiguous: BTreeSet::new(),
    };
    let mut fixed = Vec::new();
    for file in fixer.files_of(target).await? {
        let found = fixer.fix(&file).await?;
        if found.new != found.old {
            fixed.push(found);
        }
    }
    let ambiguous = fixer.ambiguous.into_iter().collect();
    let mut summary = ImportsSummary {
        outcome: ChangeOutcome::Done,
        files: Vec::new(),
        ambiguous,
        new_errors: Vec::new(),
        not_restored: Vec::new(),
        status: None,
        reason: None,
        files_checked: 0,
    };
    if fixed.is_empty() {
        return Ok(summary);
    }
    let judge = Judge {
        backend,
        workspace_root: root,
        label: "correct imports".to_string(),
        normalize: &str::to_string,
        tolerates: |_| false,
    };
    let change = |fixed: &[Fixed]| {
        let files = fixed.iter().filter(|file| file.new != file.old);
        let files = files.map(|file| FileChange {
            path: file.file.clone(),
            old: file.old.clone().into_bytes(),
            new: file.new.clone().into_bytes(),
            places: 1,
        });
        Edits {
            files: files.collect(),
            moves: Vec::new(),
        }
    };
    let mut attempt: Attempt = judge.attempt(change(&fixed), Vec::new).await?;
    // What one crate does not use may be used by its tests, for example.
    let has_less = fixed
        .iter()
        .any(|file| file.with_missing != file.old && file.with_missing != file.new);
    if !attempt.is_kept && attempt.not_restored.is_empty() && has_less {
        for file in &mut fixed {
            file.new.clone_from(&file.with_missing);
        }
        attempt = judge.attempt(change(&fixed), Vec::new).await?;
    }
    let cwd = std::env::current_dir().ok();
    summary.files = fixed
        .iter()
        .filter(|file| file.new != file.old)
        .map(|file| {
            let (old, new) = (
                imports_of(&file.old, file.language),
                imports_of(&file.new, file.language),
            );
            FixedFile {
                path: format_path_display(&file.file, cwd.as_deref()),
                added: new.difference(&old).cloned().collect(),
                removed: old.difference(&new).cloned().collect(),
            }
        })
        .collect();
    if !attempt.is_kept {
        summary.outcome = ChangeOutcome::Undone;
    }
    summary.new_errors = attempt.new_errors;
    summary.not_restored = attempt.not_restored;
    summary.status = Some(attempt.status);
    summary.reason = attempt.reason;
    summary.files_checked = attempt.files_checked;
    Ok(summary)
}

/// One way to correct an import.
struct ImportOption {
    /// What is imported afterwards and was not before, or the other way around.
    changed: Vec<String>,
    edits: Vec<TextEdit>,
}

struct Fixer<'a> {
    backend: &'a ToolBackend,
    root: &'a Path,
    /// For each project and language, how many of its files import what.
    examples: HashMap<(PathBuf, Language), BTreeMap<String, usize>>,
    ambiguous: BTreeSet<Vec<String>>,
}

impl Fixer<'_> {
    /// Returns the files of `target` in which something may have to be done.
    async fn files_of(&self, target: &CheckTarget) -> Result<Vec<PathBuf>> {
        let units = target.units.iter();
        let mut files: Vec<PathBuf> = units.flat_map(|unit| unit.files.clone()).collect();
        let languages = files.iter().map(|file| Language::from_path(file));
        let unknown = languages
            .flatten()
            .find(|language| !knows_imports(*language));
        files.retain(|file| Language::from_path(file).is_ok_and(knows_imports));
        if let Some(language) = unknown.filter(|_| files.is_empty()) {
            return Err(refused(format!(
                "nothing tells how imports have to be corrected in {}",
                language.display_name()
            )));
        }
        if files.len() > 1 {
            let mut target = target.clone();
            target.with_hints = true;
            target.max_diagnostics = MAX_COMPARED;
            let summary = execute_check_on(self.backend, &target).await?;
            let mut found = BTreeSet::new();
            for item in &summary.diagnostics {
                if item.is_failure() || is_about_unused(item) {
                    found.insert(item.uri.as_str());
                }
            }
            files.retain(|file| {
                let only = BTreeSet::from([file.clone()]);
                found.iter().any(|uri| is_one_of(uri, &only)) || has_unused_kotlin(file)
            });
        }
        if files.len() > MAX_FILES {
            return Err(refused(format!(
                "{} files have problems, which are too many at once; name a smaller directory",
                files.len()
            )));
        }
        Ok(files)
    }

    async fn fix(&mut self, file: &Path) -> Result<Fixed> {
        let language = Language::from_path(file)?;
        let old = read_source_text(file)?;
        let with_missing = self.step(file, language, &old, true).await?;
        let new = if with_missing == old {
            self.step(file, language, &old, false).await?
        } else {
            // What is unused is only known once the rest is right. The server reads it from the disk.
            let change = FileChange {
                path: file.to_path_buf(),
                old: old.clone().into_bytes(),
                new: with_missing.clone().into_bytes(),
                places: 1,
            };
            let written = Applied::write(Edits {
                files: vec![change],
                moves: Vec::new(),
            })?;
            let new = self.step(file, language, &with_missing, false).await;
            if !written.undo().is_empty() {
                return Err(refused(format!(
                    "{} was changed in the meantime",
                    format_path_display(file, Some(self.root))
                )));
            }
            new?
        };
        if without_imports(&new, language) != without_imports(&old, language) {
            return Err(refused(format!(
                "more than the imports of {} would have changed",
                format_path_display(file, Some(self.root))
            )));
        }
        Ok(Fixed {
            file: file.to_path_buf(),
            language,
            old,
            with_missing,
            new,
        })
    }

    /// Returns `text`, which is that of `file`, with its missing imports or without unused ones.
    async fn step(
        &mut self,
        file: &Path,
        language: Language,
        text: &str,
        is_missing: bool,
    ) -> Result<String> {
        if language == Language::Python && !is_missing {
            // Not every server tells what is unused, and none removes it.
            let is_package = file.file_stem().is_some_and(|stem| stem == "__init__");
            if is_package {
                return Ok(text.to_string());
            }
            let project = project_dir(file, self.root);
            let dirs = [project.join("src"), project, file.with_file_name("")];
            // Importing one of those may be all that is wanted.
            let is_own = |module: &str| {
                let is_there = |dir: &PathBuf| {
                    dir.join(module).is_dir() || dir.join(format!("{module}.py")).is_file()
                };
                dirs.iter().any(is_there)
            };
            return Ok(without_unused_python(text, is_own));
        }
        let problems = match language {
            // The compiler has its own list, and the others look at the whole file.
            Language::Rust | Language::Go => Vec::new(),
            Language::Java | Language::Kotlin | Language::CSharp if !is_missing => Vec::new(),
            _ => self.problems(file, is_missing).await?,
        };
        let params = json!({
            "file": file.display().to_string(),
            "workspace_root": self.root.display().to_string(),
            "step": if is_missing { "missing" } else { "unused" },
            "diagnostics": problems.iter().map(to_lsp).collect::<Vec<_>>()
        });
        let response = self.backend.request("lsp/imports", params, true).await?;
        if is_indexing(&response) {
            return Err(refused(
                "the language server is still loading the project; retry in a moment",
            ));
        }
        let choices = response["choices"]
            .as_array()
            .map_or(&[][..], Vec::as_slice);
        let mut edits: Vec<TextEdit> = Vec::new();
        for (index, choice) in choices.iter().enumerate() {
            let mut options = self.options(file, language, text, choice, is_missing);
            if options.is_empty() && language == Language::Python {
                let problem = problems.get(index);
                options.extend(problem.and_then(|item| self.python_import(file, text, item)));
            }
            let Some(chosen) = self.choose(file, language, options) else {
                continue;
            };
            let is_known = |new: &TextEdit| {
                let is_same =
                    |edit: &TextEdit| edit.range == new.range && edit.new_text == new.new_text;
                edits.iter().any(is_same)
            };
            let new: Vec<TextEdit> = chosen.edits.into_iter().filter(|e| !is_known(e)).collect();
            let count = edits.len();
            edits.extend(new);
            // Two servers' edits may overlap. The other one is left for the next call.
            if apply_edits(text, copy(&edits)).is_none() {
                edits.truncate(count);
            }
        }
        Ok(apply_edits(text, edits).unwrap_or_else(|| text.to_string()))
    }

    /// Returns the diagnostics of a file that may be about imports.
    async fn problems(&self, file: &Path, is_missing: bool) -> Result<Vec<DiagnosticItem>> {
        let files = [file.to_path_buf()];
        let target = CheckTarget::of_changes(self.root.to_path_buf(), files.to_vec());
        let Some(mut target) = target.await else {
            return Ok(Vec::new());
        };
        target.units = plan_check(&files);
        target.with_hints = true;
        target.max_diagnostics = MAX_COMPARED;
        let summary = execute_check_on(self.backend, &target).await?;
        if summary.status == CheckStatus::Unavailable {
            let reason = short_reason(&summary).unwrap_or_default();
            return Err(refused(format!("the file cannot be checked: {reason}")));
        }
        let mut problems = summary.diagnostics;
        problems.retain(|item| match is_missing {
            true => item.is_failure(),
            false => is_about_unused(item),
        });
        problems.truncate(MAX_PROBLEMS);
        Ok(problems)
    }

    /// Reads the alternatives of a choice, and leaves out those that do more than to import something
    /// or to remove an import.
    fn options(
        &self,
        file: &Path,
        language: Language,
        text: &str,
        choice: &Value,
        is_missing: bool,
    ) -> Vec<ImportOption> {
        let old = imports_of(text, language);
        let rest = without_imports(text, language);
        let newline = if text.contains("\r\n") { "\r\n" } else { "\n" };
        let mut options: Vec<ImportOption> = Vec::new();
        for edit in choice.as_array().into_iter().flatten() {
            let proposal = Proposal::read(edit, self.root, |from, _| {
                Err(refused(format!("{} would be moved", from.display())))
            });
            let Ok(mut proposal) = proposal else {
                continue;
            };
            let Some(mut edits) = proposal.edits.remove(file) else {
                continue;
            };
            for edit in &mut edits {
                // Some servers write those of the system.
                edit.new_text = edit.new_text.replace("\r\n", "\n").replace('\n', newline);
            }
            let Some(new) = apply_edits(text, copy(&edits)) else {
                continue;
            };
            let imports = imports_of(&new, language);
            let added: Vec<String> = imports.difference(&old).cloned().collect();
            let removed: Vec<String> = old.difference(&imports).cloned().collect();
            let changed = if is_missing && !added.is_empty() {
                added
            } else {
                removed
            };
            let is_known = options.iter().any(|option| option.changed == changed);
            let is_harmless = proposal.edits.is_empty() && without_imports(&new, language) == rest;
            if is_harmless && !changed.is_empty() && !is_known {
                options.push(ImportOption { changed, edits });
            }
        }
        // Some servers also offer to correct everything else along with it.
        let least = options.iter().map(|option| option.changed.len()).min();
        options.retain(|option| Some(option.changed.len()) == least);
        options
    }

    /// Returns the option that is without an alternative or that most other files have taken.
    fn choose(
        &mut self,
        file: &Path,
        language: Language,
        mut options: Vec<ImportOption>,
    ) -> Option<ImportOption> {
        if options.len() < 2 {
            return options.pop();
        }
        let known = self.examples(file, language);
        let count = |option: &ImportOption| {
            let counts = option.changed.iter().map(|import| known.get(import));
            counts.map(|count| count.copied().unwrap_or(0)).min()
        };
        let counts: Vec<usize> = options.iter().map(|o| count(o).unwrap_or(0)).collect();
        let most = counts.iter().copied().max().unwrap_or(0);
        let is_clear = most > 0 && counts.iter().filter(|count| **count == most).count() == 1;
        if is_clear {
            let index = counts.iter().position(|count| *count == most)?;
            return Some(options.swap_remove(index));
        }
        if language == Language::Python {
            // A package may offer what one of its modules defines, or a module with that name.
            let project = project_dir(file, self.root);
            let defines = |option: &ImportOption| {
                let import = option.changed.first()?.strip_prefix("from ")?;
                let (module, name) = import.split_once(" import ")?;
                let path = module.replace('.', "/") + ".py";
                let dirs = [project.clone(), project.join("src")];
                let texts = dirs.iter().filter_map(|dir| {
                    let file = confine_path_to_workspace(&dir.join(&path), self.root).ok()?;
                    read_source_text(&file).ok()
                });
                let is_definition = |line: &str| {
                    let mut words = ["async def ", "def ", "class "].iter();
                    let rest = words.find_map(|word| line.strip_prefix(word));
                    let rest = after_word(rest.unwrap_or(line), name);
                    rest.is_some_and(|rest| rest.trim_start().starts_with(['(', ':', '=', '[']))
                };
                let mut texts = texts.map(|text| text.lines().any(is_definition));
                texts.any(|found| found).then_some(())
            };
            let mut found = (0..options.len()).filter(|index| defines(&options[*index]).is_some());
            if let (Some(index), None) = (found.next(), found.next()) {
                drop(found);
                return Some(options.swap_remove(index));
            }
        }
        if language == Language::Java {
            // Rarely meant, and `java.awt.List` is offered whenever a list is missing.
            let is_rare = |option: &ImportOption| {
                let import = option.changed.first().map_or("", String::as_str);
                let packages = ["java.awt.", "javax.swing.", "com.sun.", "sun.", "jdk."];
                let name = import.trim_start_matches("import ");
                packages.iter().any(|package| name.starts_with(package))
            };
            if options.iter().filter(|option| !is_rare(option)).count() == 1 {
                return options.into_iter().find(|option| !is_rare(option));
            }
        }
        let names = options.into_iter().map(|option| option.changed.join(", "));
        self.ambiguous.insert(names.collect());
        None
    }

    /// Returns how many files of the project import what.
    fn examples(&mut self, file: &Path, language: Language) -> &BTreeMap<String, usize> {
        let project = project_dir(file, self.root);
        let (root, key) = (self.root, (project.clone(), language));
        self.examples.entry(key).or_insert_with(|| {
            let read = |path: &Path, text: String| match Language::from_path(path) {
                Ok(found) if found == language => imports_of(&text, language),
                _ => BTreeSet::new(),
            };
            let mut counts = BTreeMap::new();
            for import in read_source_files(&project, root, read)
                .1
                .into_iter()
                .flatten()
            {
                *counts.entry(import).or_default() += 1;
            }
            counts
        })
    }

    /// Returns the import of a name that Python does not know, as other files do it or from the
    /// standard library. Not every server has suggestions.
    fn python_import(
        &mut self,
        file: &Path,
        text: &str,
        problem: &DiagnosticItem,
    ) -> Option<ImportOption> {
        let name = problem.message.split('"').nth(1)?;
        if !problem.message.ends_with("is not defined") {
            return None;
        }
        let known = self.examples(file, Language::Python).iter();
        let known = known.filter(|(import, _)| {
            python_binding(import) == Some(name) && !import.starts_with("from .")
        });
        let most = known.clone().map(|(_, count)| *count).max();
        let mut best = known.filter(|(_, count)| Some(**count) == most);
        let import = match (best.next(), best.next()) {
            (Some((import, _)), None) => import.clone(),
            (None, _)
                if PYTHON_MODULES
                    .split_whitespace()
                    .any(|module| module == name) =>
            {
                format!("import {name}")
            }
            _ => return None,
        };
        let line = python_import_line(text);
        let newline = if text.contains("\r\n") { "\r\n" } else { "\n" };
        let at = crate::lsp::encoding::Position { line, character: 0 };
        let edit = TextEdit {
            range: crate::lsp::encoding::Range { start: at, end: at },
            new_text: format!("{import}{newline}"),
        };
        Some(ImportOption {
            changed: vec![import],
            edits: vec![edit],
        })
    }
}

fn copy(edits: &[TextEdit]) -> Vec<TextEdit> {
    let copy = |edit: &TextEdit| TextEdit {
        range: edit.range,
        new_text: edit.new_text.clone(),
    };
    edits.iter().map(copy).collect()
}

/// Returns true if there is a server that can correct the imports of a file in this language.
fn knows_imports(language: Language) -> bool {
    !matches!(
        language,
        Language::Lua
            | Language::Luau
            | Language::Elixir
            | Language::Swift
            | Language::Zig
            | Language::Ruby
            | Language::PowerShell
            | Language::Bash
            | Language::Custom(_)
    )
}

fn is_about_unused(item: &DiagnosticItem) -> bool {
    let code = item.code.as_deref().unwrap_or_default();
    let words = [
        "never read",
        "never used",
        "not accessed",
        "not used",
        "unused",
        // C#
        "directive is unnecessary",
        "Unnecessary using",
    ];
    code.to_ascii_lowercase().contains("unused")
        || words.iter().any(|words| item.message.contains(words))
}

/// Returns what a language server has sent, which it may compare with what it knows.
fn to_lsp(item: &DiagnosticItem) -> Value {
    let code = item.code.as_ref().map(|code| match code.parse::<u32>() {
        Ok(number) => json!(number),
        Err(_) => json!(code),
    });
    let severity = match item.severity {
        DiagnosticSeverity::Error => 1,
        DiagnosticSeverity::Warning => 2,
        DiagnosticSeverity::Information => 3,
        DiagnosticSeverity::Hint => 4,
    };
    json!({
        "range": item.range,
        "severity": severity,
        "code": code,
        "source": item.source,
        "message": item.message
    })
}

/// A statement that imports something.
#[derive(Debug)]
struct Import {
    start: usize,
    end: usize,
    /// One for each imported name.
    names: Vec<String>,
}

/// Returns what a text imports, one by one and without regard to how it is written.
fn imports_of(text: &str, language: Language) -> BTreeSet<String> {
    let imports = find_imports(text, language).into_iter();
    imports.flat_map(|import| import.names).collect()
}

/// Returns true for a Kotlin file with an import that the rest of it does not mention, which the
/// language server only tells when it is asked to organize them.
fn has_unused_kotlin(file: &Path) -> bool {
    Language::from_path(file).is_ok_and(|language| language == Language::Kotlin)
        && read_source_text(file).is_ok_and(|text| mentions_less_than_imported(&text))
}

fn mentions_less_than_imported(text: &str) -> bool {
    let code = mask_non_code(text, Language::Kotlin);
    let mut rest = String::with_capacity(code.len());
    let mut done = 0;
    let imports = find_imports(text, Language::Kotlin);
    for import in &imports {
        rest.push_str(&code[done..import.start]);
        done = import.end;
    }
    rest.push_str(&code[done..]);
    let names = imports.iter().flat_map(|import| &import.names);
    let mut names = names.filter_map(|name| name.rsplit([' ', '.']).next());
    names.any(|name| name != "*" && !contains_word(&rest, name))
}

/// Returns everything but the imports and white space.
fn without_imports(text: &str, language: Language) -> String {
    let mut rest = String::with_capacity(text.len());
    let mut done = 0;
    let mut push = |part: &str| rest.extend(part.chars().filter(|c| !c.is_whitespace()));
    for import in find_imports(text, language) {
        push(&text[done..import.start]);
        done = import.end;
    }
    push(&text[done..]);
    rest
}

fn find_imports(text: &str, language: Language) -> Vec<Import> {
    let code = mask_non_code(text, language);
    let mut found: Vec<Import> = Vec::new();
    let mut at = 0;
    while at < text.len() {
        let line_end = code[at..].find('\n').map_or(code.len(), |end| at + end + 1);
        let line = &code[at..line_end];
        let start = at + line.len() - line.trim_start().len();
        let import = match language {
            _ if language.is_script() => script_import(text, &code, start),
            Language::Python => python_import_at(text, &code, start),
            Language::Rust => rust_import(text, &code, start),
            Language::Go => go_import(text, &code, start),
            Language::Java | Language::Kotlin => java_import(text, &code, start),
            Language::CSharp => csharp_import(text, &code, start),
            Language::C | Language::Cpp => {
                let line = text[start..line_end].trim_end();
                let is_include = line
                    .strip_prefix('#')
                    .is_some_and(|rest| rest.trim_start().starts_with("include"));
                is_include.then(|| Import {
                    start,
                    end: start + line.len(),
                    names: vec![words(line)],
                })
            }
            Language::Dart => dart_import(text, &code, start),
            Language::Php => php_import(text, &code, start),
            Language::Scala => scala_import(text, &code, start),
            Language::Swift => swift_import(text, &code, start),
            _ => None,
        };
        at = line_end;
        if let Some(import) = import {
            at = at.max(import.end);
            found.push(import);
        }
    }
    found
}

/// Returns `text` with single spaces.
fn words(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Returns what comes after `word` if `text` begins with it as a whole.
fn after_word<'a>(text: &'a str, word: &str) -> Option<&'a str> {
    let rest = text.strip_prefix(word)?;
    let is_part = |c: char| c.is_alphanumeric() || matches!(c, '_' | '$');
    (!rest.starts_with(is_part)).then_some(rest)
}

fn script_import(text: &str, code: &str, start: usize) -> Option<Import> {
    let statement = &code[start..];
    let line_end = start + statement.find('\n').unwrap_or(statement.len());
    if let Some(rest) = after_word(statement, "import") {
        if rest.trim_start().starts_with(['(', '.']) {
            return None;
        }
        let quote = start + statement.find(['"', '\''])?;
        let clause = code[start + "import".len()..quote].trim();
        if clause.contains([';', '=']) {
            return None;
        }
        let mark = char::from(code.as_bytes()[quote]);
        let close = quote + 1 + code[quote + 1..].find(mark)?;
        let module = &text[quote + 1..close];
        let mut end = close + 1;
        let after = code[end..].trim_start();
        if after_word(after, "with").is_some() || after_word(after, "assert").is_some() {
            end += code[end..].find('}')? + 1;
        }
        if code[end..].starts_with(';') {
            end += 1;
        }
        let clause = after_word(clause, "type").map_or(clause, |rest| {
            // `import type from './type'`.
            if rest.trim() == "from" {
                clause
            } else {
                rest
            }
        });
        let clause = clause.strip_suffix("from").unwrap_or(clause);
        let names = clause.split(['{', '}', ',']).map(words);
        let names = names.filter(|name| !name.is_empty());
        let mut names: Vec<String> = names
            .map(|name| format!("{name} from '{module}'"))
            .collect();
        if names.is_empty() {
            names.push(format!("'{module}'"));
        }
        return Some(Import { start, end, names });
    }
    let is_declaration = ["const", "let", "var"]
        .iter()
        .any(|word| after_word(statement, word).is_some());
    let line = &text[start..line_end];
    (is_declaration && code[start..line_end].contains("require(")).then(|| Import {
        start,
        end: line_end,
        names: vec![words(line)],
    })
}

fn python_import_at(text: &str, code: &str, start: usize) -> Option<Import> {
    let statement = &code[start..];
    let is_plain = after_word(statement, "import").is_some();
    if !is_plain && after_word(statement, "from").is_none() {
        return None;
    }
    let mut end = start;
    let mut is_open = false;
    for line in statement.split_inclusive('\n') {
        let line_end = line.find(';').unwrap_or(line.trim_end().len());
        is_open = (is_open || line.contains('(')) && !line.contains(')');
        let is_continued = is_open || line.trim_end().ends_with('\\');
        end += if is_continued { line.len() } else { line_end };
        if !is_continued {
            break;
        }
    }
    let end = end.min(text.len());
    let statement = code[start..end].replace('\\', " ");
    let list = |names: &str| -> Vec<String> {
        let names = names.split(['(', ')', ',']).map(words);
        names.filter(|name| !name.is_empty()).collect()
    };
    let names = if is_plain {
        let names = list(statement.strip_prefix("import")?);
        names.iter().map(|name| format!("import {name}")).collect()
    } else {
        let (module, names) = statement.strip_prefix("from")?.split_once(" import")?;
        let module = module.trim();
        let names = list(names);
        let names = names.iter();
        names
            .map(|name| format!("from {module} import {name}"))
            .collect()
    };
    Some(Import { start, end, names })
}

fn rust_import(text: &str, code: &str, start: usize) -> Option<Import> {
    let statement = &code[start..];
    let item = after_word(statement, "pub").map_or(statement, |rest| {
        let rest = rest.trim_start();
        let scoped = rest.strip_prefix('(').and_then(|rest| rest.split_once(')'));
        scoped.map_or(rest, |(_, rest)| rest).trim_start()
    });
    after_word(item, "use")?;
    let end = start + statement.find(';')? + 1;
    let paths = rust_paths(&text[start..end]);
    let names = paths.iter().map(|path| format!("use {}", path.join("::")));
    Some(Import {
        start,
        end,
        names: names.collect(),
    })
}

fn go_import(text: &str, code: &str, start: usize) -> Option<Import> {
    let rest = after_word(&code[start..], "import")?;
    let line_end = code[start..].find('\n').map_or(code.len(), |at| start + at);
    let end = if rest.trim_start().starts_with('(') {
        start + code[start..].find(')')? + 1
    } else {
        line_end
    };
    let inner = &text[start + "import".len()..end];
    let lines = inner.split(['\n', ';']);
    let names = lines.filter_map(|line| {
        let line = line.split("//").next()?;
        let name = line.trim().trim_matches(['(', ')']).trim();
        name.contains('"')
            .then(|| format!("import {}", words(name)))
    });
    Some(Import {
        start,
        end,
        names: names.collect(),
    })
}

/// Kotlin does without the semicolon.
fn java_import(text: &str, code: &str, start: usize) -> Option<Import> {
    after_word(&code[start..], "import")?;
    let rest = &code[start..];
    let end = start + rest.find([';', '\n']).unwrap_or(rest.len());
    Some(Import {
        start,
        end: end + usize::from(rest[end - start..].starts_with(';')),
        names: vec![words(&text[start..end])],
    })
}

/// `using System.Text;`, but not `using var file = Open();`.
fn csharp_import(text: &str, code: &str, start: usize) -> Option<Import> {
    let rest = &code[start..];
    let rest = after_word(rest, "global").map_or(rest, str::trim_start);
    let name = after_word(rest, "using")?;
    let name = &name[..name.find(';')?];
    let mut chars = name.trim_start().chars();
    let is_name = |c: char| c.is_alphanumeric() || " ._=<>,:".contains(c);
    if !chars.next()?.is_alphabetic()
        || !chars.all(is_name)
        || after_word(name.trim(), "var").is_some()
    {
        return None;
    }
    let is_declaration = name.contains('=') && name.split('=').next()?.trim().contains(' ');
    let end = start + code[start..].find(';')? + 1;
    (!is_declaration).then(|| Import {
        start,
        end,
        names: vec![words(&text[start..end - 1])],
    })
}

/// `import 'cart.dart' as cart show Cart;`, and the same with `export`.
fn dart_import(text: &str, code: &str, start: usize) -> Option<Import> {
    let statement = &code[start..];
    after_word(statement, "import").or_else(|| after_word(statement, "export"))?;
    let end = start + statement.find(';')? + 1;
    Some(Import {
        start,
        end,
        names: vec![words(&text[start..end - 1])],
    })
}

/// `use Shop\Cart;`, `use Shop\{Cart, Price as P};` and `use function Shop\total;`, but not a trait
/// in a class or the variables of a function.
fn php_import(text: &str, code: &str, start: usize) -> Option<Import> {
    let is_top = start == 0 || code[..start].ends_with('\n');
    let rest = after_word(&code[start..], "use").filter(|_| is_top)?;
    let end = start + code[start..].find(';')? + 1;
    let statement = words(&text[start + code[start..].len() - rest.len()..end - 1]);
    let (kind, list) = ["function ", "const "]
        .iter()
        .find_map(|kind| Some((*kind, statement.strip_prefix(kind)?)))
        .unwrap_or(("", &statement));
    let (prefix, names) = match list.split_once('{') {
        Some((prefix, names)) => (prefix.trim(), names.trim_end_matches('}')),
        None => ("", list),
    };
    let names = names.split(',').map(str::trim);
    let names = names.filter(|name| !name.is_empty()).map(|name| {
        let name = format!("{prefix}{name}");
        format!("use {kind}{}", name.trim_start_matches('\\'))
    });
    Some(Import {
        start,
        end,
        names: names.collect(),
    })
}

/// `import shop.{Cart, Price as P}`, which may take several lines.
fn scala_import(text: &str, code: &str, start: usize) -> Option<Import> {
    let statement = &code[start..];
    let rest = after_word(statement, "import")?;
    let line = rest.find('\n').unwrap_or(rest.len());
    let length = match rest.find('{').filter(|open| *open < line) {
        Some(open) => open + rest[open..].find('}')? + 1,
        None => rest[..line].trim_end().len(),
    };
    let end = start + statement.len() - rest.len() + length;
    let inner = words(&text[end - length..end]);
    let names = match inner.split_once('{') {
        Some((prefix, names)) => {
            let names = names.trim_end_matches('}').split(',').map(str::trim);
            let names = names.filter(|name| !name.is_empty());
            names.map(|name| format!("import {prefix}{name}")).collect()
        }
        None => inner
            .split(',')
            .map(|name| format!("import {}", name.trim()))
            .collect(),
    };
    Some(Import { start, end, names })
}

/// `import Foundation` and `@testable import Shop`.
fn swift_import(text: &str, code: &str, start: usize) -> Option<Import> {
    let line = code[start..].lines().next()?.trim_end();
    let is_mark = |word: &&str| {
        let levels = ["public", "package", "internal", "private", "fileprivate"];
        word.starts_with('@') || levels.contains(word)
    };
    let mut rest = line.split_whitespace().skip_while(is_mark);
    (rest.next()? == "import").then(|| Import {
        start,
        end: start + line.len(),
        names: vec![words(&text[start..start + line.len()])],
    })
}

/// Returns the name that an import in the notation of [`Import::names`] defines, unless it is there
/// for others to import it from here.
fn python_binding(import: &str) -> Option<&str> {
    let (is_plain, name) = match import.strip_prefix("import ") {
        Some(name) => (true, name),
        None => (false, import.split_once(" import ")?.1),
    };
    match name.split_once(" as ") {
        Some((name, alias)) => (name != alias).then_some(alias),
        // `import a.b` defines `a`.
        None if is_plain => name.split('.').next(),
        None => (name != "*").then_some(name),
    }
}

/// Returns the zero-based line at which another import of Python belongs.
fn python_import_line(text: &str) -> u32 {
    let imports = find_imports(text, Language::Python);
    let top = |import: &&Import| import.start == 0 || text[..import.start].ends_with('\n');
    let line_of = |at: usize| text[..at].matches('\n').count();
    let last = imports.iter().rfind(top);
    let line = last.map_or_else(
        || {
            let code = mask_non_code(text, Language::Python);
            let is_code = |line: &str| !line.trim_matches(['"', '\'', ' ', '\t', '\r']).is_empty();
            code.lines().position(is_code).unwrap_or(0)
        },
        |import| line_of(import.end) + 1,
    );
    u32::try_from(line).unwrap_or(0)
}

/// Removes the imports at the top level of a Python file whose name does not occur anywhere else,
/// not even in a comment or string. A comment on an import keeps it, and so does `is_own` if it is
/// about a whole module.
fn without_unused_python(text: &str, is_own: impl Fn(&str) -> bool) -> String {
    let imports = find_imports(text, Language::Python);
    let is_top = |import: &Import| import.start == 0 || text[..import.start].ends_with('\n');
    let mut rest = String::new();
    let mut done = 0;
    for import in imports.iter().filter(|import| is_top(import)) {
        rest.push_str(&text[done..import.start]);
        done = import.end;
    }
    rest.push_str(&text[done..]);

    let mut new = String::with_capacity(text.len());
    let mut done = 0;
    for import in imports.iter().filter(|import| is_top(import)) {
        let line_end = text[import.end..].find('\n');
        let line_end = line_end.map_or(text.len(), |at| import.end + at + 1);
        let is_used = |import: &&String| {
            let module = import.strip_prefix("import ");
            let module = module.and_then(|name| name.split(['.', ' ']).next());
            module.is_some_and(&is_own)
                || python_binding(import).is_none_or(|name| contains_word(&rest, name))
        };
        let kept: Vec<&String> = import.names.iter().filter(is_used).collect();
        let is_alone = text[import.end..line_end].trim().is_empty();
        if kept.len() == import.names.len()
            || !is_alone
            || text[import.start..import.end].contains('#')
            || import
                .names
                .iter()
                .any(|name| name.starts_with("from __future__"))
        {
            continue;
        }
        new.push_str(&text[done..import.start]);
        done = line_end;
        let Some(first) = kept.first() else {
            continue;
        };
        let head = match first.split_once(" import ") {
            Some((module, _)) => format!("{module} import "),
            None => "import ".to_string(),
        };
        let names = kept.iter().map(|import| &import[head.len()..]);
        let names: Vec<&str> = names.collect();
        let statement = &text[import.start..import.end];
        let newline = if text.contains("\r\n") { "\r\n" } else { "\n" };
        if statement.contains('\n') && names.len() > 1 {
            let indent = statement
                .lines()
                .nth(1)
                .map_or("    ", |line| &line[..line.len() - line.trim_start().len()]);
            new.push_str(&format!("{head}({newline}"));
            for name in names {
                new.push_str(&format!("{indent}{name},{newline}"));
            }
            new.push_str(&format!("){newline}"));
        } else {
            new.push_str(&format!("{head}{}{newline}", names.join(", ")));
        }
    }
    new.push_str(&text[done..]);
    new
}

/// Formats the report. What is still wrong is up to the check that follows.
pub fn format_imports_text(summary: &ImportsSummary) -> String {
    let mut lines = Vec::new();
    let is_undone = summary.outcome == ChangeOutcome::Undone;
    if summary.files.is_empty() {
        lines.push("No imports to add or remove.".to_string());
    } else if is_undone {
        lines.push("Imports not changed, because that would have led to new errors:".to_string());
        push_obstacles(&mut lines, &summary.new_errors, &[], &summary.not_restored);
    }
    for file in &summary.files {
        let verb = if is_undone {
            "Tried in"
        } else {
            "Changed imports of"
        };
        lines.push(format!("{verb} {}:", file.path));
        lines.extend(file.added.iter().map(|import| format!("  + {import}")));
        lines.extend(file.removed.iter().map(|import| format!("  - {import}")));
    }
    for options in &summary.ambiguous {
        lines.push(format!("Not added, choose one: {}", options.join(" | ")));
    }
    if summary.status.is_some() && !is_undone {
        let reason = summary.reason.as_deref();
        let checked = summary.files_checked;
        lines.push(describe_check("changed", summary.status, reason, checked));
    }
    lines.join("\n")
}

/// Runs the search for files on a thread that may block.
pub async fn resolve_target(path: Option<PathBuf>) -> Result<CheckTarget> {
    let resolve = move || crate::tools::check::resolve_check_target(path.as_deref());
    spawn_blocking(resolve)
        .await
        .map_err(std::io::Error::from)?
}

#[cfg(test)]
mod tests {
    use super::*;

    fn imports(text: &str, language: Language) -> Vec<String> {
        imports_of(text, language).into_iter().collect()
    }

    #[test]
    fn languages_without_imports_to_correct_are_left_alone() {
        for language in [
            Language::Lua,
            Language::Luau,
            Language::Elixir,
            Language::Swift,
            Language::Zig,
            Language::Ruby,
            Language::PowerShell,
            Language::Bash,
        ] {
            assert!(!knows_imports(language), "{language:?}");
        }
        for language in [
            Language::TypeScript,
            Language::Python,
            Language::Dart,
            Language::Php,
            Language::Vue,
            Language::Svelte,
            Language::Scala,
        ] {
            assert!(knows_imports(language), "{language:?}");
        }
    }

    #[test]
    fn imports_of_csharp_and_kotlin_are_found() {
        let csharp = "global using System.Linq;\nusing System;\nusing Io = System.IO;\n\
                      using static System.Math;\n// using No;\nclass A {\n  void B() {\n    \
                      using var file = Open();\n    using (Open()) {}\n    \
                      using Stream s = Open();\n  }\n}\n";
        assert_eq!(
            imports(csharp, Language::CSharp),
            [
                "global using System.Linq",
                "using Io = System.IO",
                "using System",
                "using static System.Math"
            ]
        );
        let kotlin = "package a\nimport b.C\nimport b.d as e\n\nval f = \"import g.H\"\n";
        assert_eq!(
            imports(kotlin, Language::Kotlin),
            ["import b.C", "import b.d as e"]
        );
        assert!(without_imports(kotlin, Language::Kotlin).starts_with("packagea"));
        assert!(mentions_less_than_imported(kotlin));
        let used = "import b.C\nimport b.d as e\nimport f.*\n\nval g = C(e)\n";
        assert!(!mentions_less_than_imported(used));
        assert!(mentions_less_than_imported(
            &used.replace("(e)", "(\"e\") // e")
        ));
    }

    #[test]
    fn imports_are_found_in_every_language() {
        let script = "import a, { b as c,\n  type D } from './x';\nimport * as e from \"y\"\n\
                      import './side.css';\nimport data from './d.json' with { type: 'json' };\n\
                      const lazy = import('./no');\nconst f = require('f');\n// import g from 'g'\n";
        assert_eq!(
            imports(script, Language::TypeScript),
            [
                "'./side.css'",
                "* as e from 'y'",
                "a from './x'",
                "b as c from './x'",
                "const f = require('f');",
                "data from './d.json'",
                "type D from './x'"
            ]
        );
        let rest = without_imports(script, Language::TypeScript);
        assert_eq!(rest, "constlazy=import('./no');//importgfrom'g'");

        let python = "import os, a.b as c\nfrom x import (\n    y,  # why\n    z as w,\n)\n\
                      text = 'import no'\ndef f():\n    from . import g; g()\n";
        assert_eq!(
            imports(python, Language::Python),
            [
                "from . import g",
                "from x import y",
                "from x import z as w",
                "import a.b as c",
                "import os"
            ]
        );
        let rust = "pub(crate) use a::{b, c::D};\nfn f() { let used = 1; }\nuse e::*;\n";
        let expected = ["use a::b", "use a::c::D", "use e"];
        assert_eq!(imports(rust, Language::Rust), expected);
        let go = "import (\n\t\"fmt\"\n\n\tx \"a/b\" // why\n)\nimport \"os\"\n";
        let expected = ["import \"fmt\"", "import \"os\"", "import x \"a/b\""];
        assert_eq!(imports(go, Language::Go), expected);
        let java = "import static a.B.c;\nimport d.*;\nclass X {}\n";
        assert_eq!(
            imports(java, Language::Java),
            ["import d.*", "import static a.B.c"]
        );
        let cpp = "#include <vector>\n#  include \"a.h\"\n#define X\n";
        assert_eq!(
            imports(cpp, Language::Cpp),
            ["# include \"a.h\"", "#include <vector>"]
        );
    }

    #[test]
    fn unused_imports_of_python_are_removed() {
        let old = "\"\"\"Doc.\"\"\"\nfrom __future__ import annotations\nimport json\nimport own.jobs, re, sys\n\
                   import kept  # noqa\nfrom typing import (\n    List,\n    Optional,\n    Dict,\n)\n\
                   from a import b as b, c\nfrom d import *\nimport e.f\ntry:\n    import g\n\
                   except ImportError:\n    g = None\n\n\ndef f(x: List[int]) -> 'Dict':\n    \
                   return e.f.x + len(sys.argv)\n";
        let new = without_unused_python(old, |module| module == "own");
        let expected = old
            .replace("import json\n", "")
            .replace("own.jobs, re, sys", "own.jobs, sys")
            .replace("    Optional,\n", "")
            .replace("b as b, c", "b as b");
        assert_eq!(new, expected);
        assert_eq!(without_unused_python(&new, |_| true), new);
        let windows = without_unused_python(&old.replace('\n', "\r\n"), |module| module == "own");
        assert_eq!(windows, expected.replace('\n', "\r\n"));
    }

    #[test]
    fn python_imports_go_below_the_others() {
        assert_eq!(python_import_line("\"\"\"Doc\nmore.\"\"\"\n\nx = 1\n"), 3);
        assert_eq!(
            python_import_line("# c\nimport a\nfrom b import (\n  c,\n)\nx\n"),
            5
        );
        assert_eq!(python_import_line("def f():\n    import a\n"), 0);
        assert_eq!(python_binding("import a.b"), Some("a"));
        assert_eq!(python_binding("from a import b as c"), Some("c"));
        assert_eq!(python_binding("from a import b as b"), None);
        assert_eq!(python_binding("from a import *"), None);
    }
}
