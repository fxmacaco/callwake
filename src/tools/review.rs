//! Sums up what was changed since the last commit: which functions, who uses them, what is wrong
//! with the code now, and which tests to run.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::ops::RangeInclusive;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::Serialize;
use tokio::task::spawn_blocking;
use tokio::time::Instant;

use crate::daemon::files::read_text_within;
use crate::daemon::root::Language;
use crate::error::Result;
use crate::lsp::diagnostics::{DiagnosticItem, DiagnosticsSummary};
use crate::lsp::fuzzy::{defined_names, strongest_mention, Mention};
use crate::lsp::uri::{display_path, uri_to_path};
use crate::tools::affected::{execute_tests_in, format_tests_text, AffectedTests, TestOutcome};
use crate::tools::callers::{is_import, uses_of};
use crate::tools::changes::{changes_since, ChangedFile, FileState, Hunk};
use crate::tools::check::{describe_files, execute_check_on, format_check_text, CheckTarget};
use crate::tools::delete::Definition;
use crate::tools::outline::{format_lines, symbols_of_all, OutlineSymbol};
use crate::tools::path_filter::is_production_path;
use crate::tools::sources::read_source_files;
use crate::tools::unused::is_entry_point;
use crate::tools::{
    ask_for_all, confine_to_current_workspace, format_path_display, SourceLines, ToolBackend,
    INDEXING_WARNING,
};

/// What changes are compared with unless a request names something else.
pub const DEFAULT_BASE: &str = "HEAD";

/// Time for finding out what was changed and who uses it, see [`crate::tools::find`].
const TIME_LIMIT: Duration = Duration::from_secs(40);

/// Changed files whose functions are looked at.
const MAX_FILES: usize = 40;

/// Changed functions whose uses are counted.
const MAX_COUNTED: usize = 60;

/// Changes listed for each file.
const MAX_LISTED: usize = 15;

/// Names of files listed that contain no source code.
const MAX_OTHERS: usize = 10;

/// Longest signature that is compared.
const MAX_SIGNATURE_LINES: u32 = 15;

/// A review of all changes since a commit.
#[derive(Debug, Default, Serialize)]
pub struct ReviewSummary {
    pub files: Vec<FileReview>,
    /// Changed files without source code.
    pub others: Vec<String>,
    /// Errors in the changed files and those that depend on them.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub check: Option<DiagnosticsSummary>,
    /// Warnings that are not in `check` because nobody touched their lines.
    pub older_warnings: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tests: Option<AffectedTests>,
    /// What is missing here.
    pub notes: Vec<String>,
    /// A server had not loaded its project yet.
    pub indexing: bool,
    /// Whether the tests were supposed to run.
    #[serde(skip)]
    run: bool,
}

#[derive(Debug, Serialize)]
pub struct FileReview {
    pub path: String,
    pub state: &'static str,
    pub changes: Vec<SymbolChange>,
}

#[derive(Debug, Clone, Serialize)]
pub struct SymbolChange {
    pub name: String,
    pub kind: String,
    pub what: What,
    /// 1-based lines in the new file.
    pub start_line: u32,
    pub end_line: u32,
    /// Places that use it, except for imports, and in how many files. None if that is unknown.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub uses: Option<(usize, usize)>,
    /// Where code still mentions something that is gone.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub mentions: Vec<String>,
    /// It is part of a test, which nothing has to use.
    pub is_test: bool,
    /// It is called by a runtime or through what it overrides, so that a server may know no uses.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub is_indirect: bool,
    #[serde(skip)]
    name_line: u32,
}

/// The first ones are the most dangerous.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum What {
    Removed,
    /// Its name, parameters or type.
    Signature,
    Changed,
    New,
}

/// Reviews what was changed below `path` since the commit `base`, and runs the affected tests if
/// `run` is set.
pub async fn execute_review(
    backend: &ToolBackend,
    path: Option<&Path>,
    base: &str,
    run: bool,
) -> Result<ReviewSummary> {
    let (path, workspace_root) = confine_to_current_workspace(path.unwrap_or(Path::new(".")))?;
    let changes = changes_since(base, &path, &workspace_root).await?;
    let root = changes.root;
    let cwd = std::env::current_dir().ok();
    let (sources, others): (Vec<ChangedFile>, Vec<ChangedFile>) = changes
        .files
        .into_iter()
        .partition(|file| Language::from_path(&file.path).is_ok());
    let others = others.iter();
    let others = others.map(|file| format_path_display(&file.path, cwd.as_deref()));
    let mut summary = ReviewSummary {
        others: others.collect(),
        run,
        ..ReviewSummary::default()
    };
    if sources.is_empty() {
        return Ok(summary);
    }

    let files: Vec<PathBuf> = sources.iter().map(|file| file.path.clone()).collect();
    let check = async {
        let (root, files) = (root.clone(), files.clone());
        match CheckTarget::of_changes(root, files).await {
            Some(target) => execute_check_on(backend, &target).await.map(Some),
            None => Ok(None),
        }
    };
    let look = look_at(backend, &sources, &root, &mut summary);
    let (check, ()) = tokio::join!(Box::pin(check), Box::pin(look));
    match check {
        Ok(check) => {
            summary.check = check;
            if let Some(check) = &mut summary.check {
                let all = check.diagnostics.len();
                check
                    .diagnostics
                    .retain(|item| item.is_failure() || is_on_changed_line(item, &sources));
                summary.older_warnings = all - check.diagnostics.len();
            }
        }
        Err(err) => summary
            .notes
            .push(format!("nothing was checked: {}", err.user_message())),
    }
    summary.tests = Some(Box::pin(execute_tests_in(root, &files, run)).await?);
    Ok(summary)
}

fn is_on_changed_line(item: &DiagnosticItem, sources: &[ChangedFile]) -> bool {
    let Ok(path) = uri_to_path(&item.uri) else {
        return true;
    };
    let path = display_path(&path);
    let file = sources.iter().find(|file| display_path(&file.path) == path);
    let (start, end) = (item.range.start.line + 1, item.range.end.line + 1);
    file.is_some_and(|file| file.hunks.iter().any(|hunk| hunk.touches(start, end)))
}

/// Finds out which symbols were changed in `sources`, and who uses them.
async fn look_at(
    backend: &ToolBackend,
    sources: &[ChangedFile],
    root: &Path,
    summary: &mut ReviewSummary,
) {
    let deadline = Instant::now() + TIME_LIMIT;
    let cwd = std::env::current_dir().ok();
    let present = sources
        .iter()
        .filter(|file| file.state != FileState::Deleted);
    let present: Vec<PathBuf> = present
        .take(MAX_FILES)
        .map(|file| file.path.clone())
        .collect();
    let outlines = symbols_of_all(backend, &present, root, deadline).await;
    let mut outlines: HashMap<PathBuf, _> = present.into_iter().zip(outlines).collect();

    let mut unknown = 0;
    let mut reviews: Vec<(&ChangedFile, Vec<SymbolChange>)> = Vec::new();
    for file in sources {
        let text = read_text_within(root, &file.path).unwrap_or_default();
        let is_test = !is_production_path(&format_path_display(&file.path, Some(root)));
        let changes = match outlines.remove(&file.path) {
            Some(Some(Ok((symbols, indexing)))) => {
                summary.indexing |= indexing;
                symbol_changes(file, &symbols, &text, is_test)
            }
            None if file.state == FileState::Deleted => symbol_changes(file, &[], "", is_test),
            _ => {
                unknown += 1;
                Vec::new()
            }
        };
        reviews.push((file, changes));
    }
    if unknown > 0 {
        summary.notes.push(format!(
            "it is unknown which functions changed in {}",
            describe_files(unknown)
        ));
    }
    forget_moved(&mut reviews);
    add_mentions(&mut reviews, root, cwd.as_deref()).await;
    let (left_out, gaps) =
        add_uses(backend, &mut reviews, root, deadline, &mut summary.indexing).await;
    summary.notes.extend(gaps);
    if left_out > 0 {
        summary
            .notes
            .push(format!("the uses of {left_out} more were not counted"));
    }
    summary.files = reviews
        .into_iter()
        .map(|(file, mut changes)| {
            changes.sort_by_key(|change| (change.what, change.start_line));
            FileReview {
                path: format_path_display(&file.path, cwd.as_deref()),
                state: match file.state {
                    FileState::Added => "new",
                    FileState::Modified => "changed",
                    FileState::Deleted => "deleted",
                },
                changes,
            }
        })
        .collect();
}

/// Returns the symbols that are not the same as before.
fn symbol_changes(
    file: &ChangedFile,
    symbols: &[OutlineSymbol],
    text: &str,
    is_test: bool,
) -> Vec<SymbolChange> {
    let Ok(language) = Language::from_path(&file.path) else {
        return Vec::new();
    };
    let lines: Vec<&str> = text.lines().collect();
    let gone = removed_names(&file.removed, language);
    let mut changes = Vec::new();
    for symbol in symbols {
        add_changes(symbol, file, &lines, &gone, is_test, false, &mut changes);
    }
    for change in &mut changes {
        let definition = Definition::find(symbols, &change.name, change.name_line);
        change.is_indirect = is_entry_point(&change.name)
            || definition.is_some_and(|found| found.is_replacement(&lines, language));
    }
    // The server does not list all that is defined in a file.
    let mut known: BTreeSet<String> = BTreeSet::new();
    for symbol in symbols {
        symbol.walk(&mut Vec::new(), &mut |symbol, _| {
            known.insert(symbol.bare_name().to_string());
        });
    }
    known.extend(
        defined_names(text, language)
            .into_iter()
            .map(|(name, _)| name),
    );
    for name in gone.difference(&known) {
        changes.push(SymbolChange {
            name: name.clone(),
            kind: String::new(),
            what: What::Removed,
            start_line: 0,
            end_line: 0,
            uses: None,
            mentions: Vec::new(),
            is_test: false,
            is_indirect: false,
            name_line: 0,
        });
    }
    changes
}

/// Returns the names of what `removed` lines defined, except for variables in functions.
fn removed_names(removed: &str, language: Language) -> BTreeSet<String> {
    let lines: Vec<&str> = removed.lines().collect();
    let is_variable = |line: &str| {
        let mut words = line.split(|c: char| !c.is_alphanumeric());
        line.starts_with(char::is_whitespace)
            && words.any(|word| matches!(word, "let" | "var" | "const"))
    };
    let names = defined_names(removed, language).into_iter();
    names
        .filter(|(_, line)| {
            let line = lines.get(*line as usize).copied().unwrap_or_default();
            !is_variable(line)
        })
        .map(|(name, _)| name)
        .collect()
}

/// Adds `symbol`, or else those in it, if they were changed. `is_member` tells whether it is part of a
/// class, module or the like.
fn add_changes(
    symbol: &OutlineSymbol,
    file: &ChangedFile,
    lines: &[&str],
    gone: &BTreeSet<String>,
    is_test: bool,
    is_member: bool,
    out: &mut Vec<SymbolChange>,
) {
    let (start, end) = (symbol.start_line, symbol.end_line);
    if !file.hunks.iter().any(|hunk| hunk.touches(start, end)) {
        return;
    }
    let name = symbol.bare_name();
    let is_test = is_test || symbol.is_container() && matches!(name, "test" | "tests");
    let was_known = gone.contains(name);
    // The lines within it may look like some that were there before.
    let is_new = file.hunks.iter().any(|hunk| {
        hunk.added > 0 && hunk.touches(symbol.name_line, symbol.name_line) && !was_known
    });
    let signature = symbol.name_line..=signature_end(symbol, lines);
    let has_new_signature = file.hunks.iter().any(|hunk| {
        hunk.removed > 0
            && hunk.touches(*signature.start(), *signature.end())
            && !keeps_signature(hunk, signature.clone(), lines, &file.removed)
    });
    let what = if is_new {
        What::New
    } else if has_new_signature {
        What::Signature
    } else {
        What::Changed
    };
    // Servers for JavaScript also list variables in blocks, and the properties of any object.
    let is_indented = lines
        .get(symbol.name_line as usize - 1)
        .is_some_and(|line| line.starts_with(char::is_whitespace));
    let is_value = ["var", "const", "prop", "field"].contains(&symbol.kind.as_str());
    if is_value && !is_member && (symbol.kind == "prop" || what == What::New && is_indented) {
        return;
    }
    if !symbol.is_container() || what == What::New {
        if symbol.has_name() {
            out.push(SymbolChange {
                name: name.to_string(),
                kind: symbol.kind.clone(),
                what,
                start_line: start,
                end_line: end,
                uses: None,
                mentions: Vec::new(),
                is_test,
                is_indirect: false,
                name_line: symbol.name_line,
            });
        }
        if !symbol.is_container() || symbol.has_name() {
            return;
        }
    }
    for child in &symbol.children {
        add_changes(
            child,
            file,
            lines,
            gone,
            is_test,
            symbol.is_container(),
            out,
        );
    }
}

/// Returns true if `hunk` only changes what follows the `signature` in the same line, such as the
/// value in `int Total() => 3;`.
fn keeps_signature(
    hunk: &Hunk,
    signature: RangeInclusive<u32>,
    lines: &[&str],
    removed: &str,
) -> bool {
    let head = |line: &str| {
        let end = line.find("=>").or_else(|| line.find('{'))?;
        Some(line[..end].trim().to_string()).filter(|head| !head.is_empty())
    };
    let old: Vec<_> = removed.lines().filter_map(head).collect();
    let mut changed = signature.filter(|line| hunk.touches(*line, *line));
    hunk.added == hunk.removed
        && changed.all(|line| {
            let head = lines.get(line as usize - 1).and_then(|line| head(line));
            head.is_some_and(|head| old.contains(&head))
        })
}

/// Returns the last line of the part that tells how to use `symbol`.
fn signature_end(symbol: &OutlineSymbol, lines: &[&str]) -> u32 {
    let last = symbol.end_line.min(symbol.name_line + MAX_SIGNATURE_LINES);
    let ends = |line: u32| {
        let line = lines
            .get(line as usize - 1)
            .map_or("", |line| line.trim_end());
        line.ends_with(['{', ':', ';']) || line.contains("=>") || line.contains(" {")
    };
    (symbol.name_line..=last)
        .find(|line| ends(*line))
        .unwrap_or(last)
}

/// Turns what is gone from one file and new in another into a new symbol that is not reported as
/// removed.
fn forget_moved(reviews: &mut [(&ChangedFile, Vec<SymbolChange>)]) {
    let new: BTreeSet<String> = reviews
        .iter()
        .flat_map(|(_, changes)| changes)
        .filter(|change| change.what == What::New)
        .map(|change| change.name.clone())
        .collect();
    for (_, changes) in reviews {
        changes.retain(|change| change.what != What::Removed || !new.contains(&change.name));
    }
}

/// Looks for code that still mentions what was removed.
async fn add_mentions(
    reviews: &mut [(&ChangedFile, Vec<SymbolChange>)],
    root: &Path,
    cwd: Option<&Path>,
) {
    let changes = reviews.iter().flat_map(|(_, changes)| changes);
    let removed = changes.filter(|change| change.what == What::Removed);
    let removed: BTreeSet<String> = removed.map(|change| change.name.clone()).collect();
    if removed.is_empty() {
        return;
    }
    let root = root.to_path_buf();
    let search = move || {
        let read = |path: &Path, text: String| {
            let language = Language::from_path(path).ok();
            let find = |name: &String| {
                let (mention, line) = strongest_mention(&text, name, language?)?;
                (mention == Mention::Use).then(|| (name.clone(), path.to_path_buf(), line + 1))
            };
            removed.iter().filter_map(find).collect::<Vec<_>>()
        };
        read_source_files(&root, &root, read).1
    };
    let mut mentions: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (name, path, line) in spawn_blocking(search).await.into_iter().flatten().flatten() {
        let place = format!("{}:{line}", format_path_display(&path, cwd));
        mentions.entry(name).or_default().push(place);
    }
    for (_, changes) in reviews {
        for change in changes
            .iter_mut()
            .filter(|change| change.what == What::Removed)
        {
            change.mentions = mentions.get(&change.name).cloned().unwrap_or_default();
        }
    }
}

/// Counts the uses of what was changed. Returns how many there was no answer for, and why there may be
/// more uses.
async fn add_uses(
    backend: &ToolBackend,
    reviews: &mut [(&ChangedFile, Vec<SymbolChange>)],
    root: &Path,
    deadline: Instant,
    indexing: &mut bool,
) -> (usize, BTreeSet<String>) {
    let mut asked: Vec<(What, usize, usize)> = Vec::new();
    for (file, (_, changes)) in reviews.iter().enumerate() {
        let present = changes.iter().enumerate();
        let present = present.filter(|(_, change)| change.what != What::Removed);
        asked.extend(present.map(|(index, change)| (change.what, file, index)));
    }
    asked.sort_unstable();
    let total = asked.len();
    asked.truncate(MAX_COUNTED);
    let started = Instant::now();
    let answers = {
        let reviews = &*reviews;
        let ask = |at: usize| {
            let (_, file, index) = asked[at];
            let (file, changes) = &reviews[file];
            let change = &changes[index];
            uses_of(
                backend,
                &file.path,
                &change.name,
                Some(change.name_line),
                root,
                started,
            )
        };
        ask_for_all(asked.len(), deadline, ask).await
    };
    let mut source = SourceLines::new(root);
    let mut answered = 0;
    let mut gaps = BTreeSet::new();
    for ((_, file, index), answer) in asked.into_iter().zip(answers) {
        let Some(Ok(found)) = answer else {
            continue;
        };
        answered += 1;
        *indexing |= found.indexing;
        gaps.extend(found.gap);
        let (file, changes) = &mut reviews[file];
        let change = &mut changes[index];
        let mut files = BTreeSet::new();
        let mut count = 0;
        for place in found.uses {
            let own = change.start_line..=change.end_line;
            let is_own = place.file == file.path && own.contains(&place.line);
            if is_own || is_import(source.lines(&place.file), place.line as usize - 1) {
                continue;
            }
            count += 1;
            files.insert(place.file);
        }
        change.uses = Some((count, files.len()));
    }
    (total - answered, gaps)
}

impl ReviewSummary {
    /// Returns true if tests were run and did not pass.
    pub fn has_failed(&self) -> bool {
        let outcome = self.tests.as_ref().map(AffectedTests::outcome);
        self.run && outcome == Some(TestOutcome::Failed)
    }

    /// Returns true if everything was checked.
    pub fn is_complete(&self) -> bool {
        let is_checked = self
            .check
            .as_ref()
            .is_none_or(DiagnosticsSummary::is_complete);
        is_checked && self.notes.is_empty() && !self.indexing
    }
}

/// Formats the review: the changes of each file, then the errors, then the tests.
pub fn format_review_text(summary: &ReviewSummary) -> String {
    let cwd = std::env::current_dir().ok();
    let total = summary.files.len() + summary.others.len();
    if total == 0 {
        return "Nothing was changed.".to_string();
    }
    let mut lines = vec![format!("Changes in {}:", describe_files(total))];
    for file in &summary.files {
        let state = match file.state {
            "changed" => String::new(),
            state => format!(" ({state})"),
        };
        lines.push(format!("{}{state}", file.path));
        let (new, others): (Vec<_>, Vec<_>) = file
            .changes
            .iter()
            .partition(|change| change.what == What::New);
        let shown = others.iter().take(MAX_LISTED);
        lines.extend(shown.map(|change| format!("  {}", describe_change(change))));
        if others.len() > MAX_LISTED {
            let more = others.len() - MAX_LISTED;
            lines.push(format!("  ...and {more} more"));
        }
        lines.extend(describe_new(&new));
        if file.changes.is_empty() && file.state == "changed" && summary.notes.is_empty() {
            lines.push("  changed outside of functions and types".to_string());
        }
    }
    if !summary.others.is_empty() {
        let mut names = summary.others.clone();
        names.truncate(MAX_OTHERS);
        let more = summary.others.len() - names.len();
        if more > 0 {
            names.push(format!("+{more} more"));
        }
        lines.push(format!("No source code: {}", names.join(", ")));
    }
    lines.extend(summary.notes.iter().map(|note| format!("Note: {note}")));
    if summary.indexing {
        lines.push(INDEXING_WARNING.to_string());
    }
    if let Some(check) = &summary.check {
        lines.push(String::new());
        let mut check = check.clone();
        if let Some(scope) = &mut check.scope {
            // It only names the first of the changed files.
            scope.path = String::new();
        }
        if summary.older_warnings > 0 {
            let noun = describe_count(summary.older_warnings, "warning");
            lines.push(format!("[{noun} on unchanged lines not shown]"));
        }
        lines.push(format_check_text(&check, cwd.as_deref()));
    }
    if let Some(tests) = &summary.tests {
        lines.push(String::new());
        lines.push(format_tests_text(tests, summary.run));
    }
    lines.join("\n")
}

fn describe_count(count: usize, noun: &str) -> String {
    let plural = if count == 1 { "" } else { "s" };
    format!("{count} {noun}{plural}")
}

/// Lists new symbols on a single line, if there are any.
fn describe_new(changes: &[&SymbolChange]) -> Option<String> {
    let names = changes.iter().take(MAX_LISTED).map(|change| {
        let is_unused = !change.is_test
            && !change.is_indirect
            && change.kind != "mod"
            && change.uses.is_some_and(|(count, _)| count == 0);
        format!(
            "{}{}",
            change.name,
            if is_unused { " (not used)" } else { "" }
        )
    });
    let names: Vec<String> = names.collect();
    let more = match changes.len() - names.len() {
        0 => String::new(),
        more => format!(" and {more} more"),
    };
    (!names.is_empty()).then(|| format!("  new: {}{more}", names.join(", ")))
}

fn describe_change(change: &SymbolChange) -> String {
    let name = &change.name;
    if change.what == What::Removed {
        let mentions = match change.mentions.as_slice() {
            [] => String::new(),
            [first, second, rest @ ..] if rest.len() > 1 => format!(
                ", but still mentioned in {first}, {second} and {} more files",
                rest.len()
            ),
            places => format!(", but still mentioned in {}", places.join(", ")),
        };
        return format!("removed {name}{mentions}");
    }
    let what = match change.what {
        What::Signature => "changed signature of",
        _ => "changed",
    };
    let lines = format_lines(change.start_line, change.end_line);
    let uses = match change.uses {
        None => String::new(),
        Some((0, _)) if change.is_test || change.is_indirect => String::new(),
        Some((0, _)) => ", not used".to_string(),
        Some((1, _)) => ", used once".to_string(),
        Some((count, 1)) => format!(", used {count} times in 1 file"),
        Some((count, files)) => format!(", used {count} times in {files} files"),
    };
    format!("{what} {} {name} ({lines}){uses}", change.kind)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::changes::Hunk;
    use crate::tools::outline::Word;

    fn symbol(
        kind: &str,
        name: &str,
        lines: (u32, u32),
        children: &[OutlineSymbol],
    ) -> OutlineSymbol {
        OutlineSymbol {
            word: Word::of(name, kind, Language::TypeScript),
            name: name.to_string(),
            kind: kind.to_string(),
            detail: None,
            start_line: lines.0,
            end_line: lines.1,
            name_line: lines.0,
            children: children.to_vec(),
        }
    }

    fn hunk(start: u32, added: u32, removed: u32) -> Hunk {
        Hunk {
            start,
            added,
            removed,
        }
    }

    #[test]
    fn changes_are_attributed_to_symbols() {
        let text = "\
def total(items, tip):
    return sum(items)

def tax(items):
    a = 1
    return total(items)

class Cart:
    size = 1

    def add(self):
        pass

    def clear(self):
        pass

def same():
    pass
";
        let symbols = [
            symbol("fn", "total", (1, 2), &[]),
            symbol("fn", "tax", (4, 6), &[symbol("var", "a", (5, 5), &[])]),
            symbol(
                "class",
                "Cart",
                (8, 15),
                &[
                    symbol("var", "size", (9, 9), &[]),
                    symbol("method", "add", (11, 12), &[]),
                    symbol("method", "clear", (14, 15), &[]),
                ],
            ),
            symbol("fn", "same", (17, 18), &[]),
        ];
        let file = ChangedFile {
            path: PathBuf::from("cart.py"),
            state: FileState::Modified,
            // The last one removed lines between two functions.
            hunks: vec![hunk(1, 1, 1), hunk(5, 1, 0), hunk(13, 3, 0), hunk(16, 0, 4)],
            removed: "def total(items):\ndef old():\n    local = 1\ndef moved():\n".to_string(),
        };
        let changes = symbol_changes(&file, &symbols, text, false);
        let found: Vec<(&str, What)> = changes
            .iter()
            .map(|change| (change.name.as_str(), change.what))
            .collect();
        assert_eq!(
            found,
            [
                ("total", What::Signature),
                ("tax", What::Changed),
                ("clear", What::New),
                ("moved", What::Removed),
                ("old", What::Removed),
            ]
        );

        let mut other = changes[2].clone();
        other.name = "moved".to_string();
        let mut reviews = [(&file, changes), (&file, vec![other])];
        forget_moved(&mut reviews);
        assert_eq!(reviews[0].1.len(), 4);
    }

    #[test]
    fn a_new_value_is_no_new_signature() {
        let text = "int Total(int a) => a + 1;\n";
        let symbols = [symbol("method", "Total", (1, 1), &[])];
        let what = |removed: &str| {
            let file = ChangedFile {
                path: PathBuf::from("A.cs"),
                state: FileState::Modified,
                hunks: vec![hunk(1, 1, removed.lines().count() as u32)],
                removed: removed.to_string(),
            };
            symbol_changes(&file, &symbols, text, false)[0].what
        };
        assert_eq!(what("int Total(int a) => a;\n"), What::Changed);
        assert_eq!(what("int Total(int b) => b;\n"), What::Signature);
        assert_eq!(what("int Total(\n  int a) => a;\n"), What::Signature);
    }

    #[test]
    fn local_values_in_scripts_are_left_out() {
        let text = "\
const page = open({ path: '/' });
if (page) {
  const button = page.find();
}
page.on('close', () => {
  const left = 1;
});
class Shop {
  size = 1;
}
";
        let callback = &[symbol("var", "left", (6, 6), &[])];
        let symbols = [
            symbol("var", "page", (1, 1), &[]),
            symbol("prop", "path", (1, 1), &[]),
            symbol("var", "button", (3, 3), &[]),
            symbol("fn", "page.on() callback", (5, 7), callback),
            symbol(
                "class",
                "Shop",
                (8, 10),
                &[symbol("prop", "size", (9, 9), &[])],
            ),
        ];
        let names = |hunks| {
            let file = ChangedFile {
                path: PathBuf::from("a.js"),
                state: FileState::Modified,
                hunks,
                removed: String::new(),
            };
            let changes = symbol_changes(&file, &symbols, text, false).into_iter();
            changes.map(|change| change.name).collect::<Vec<_>>()
        };
        assert_eq!(names(vec![hunk(1, 10, 0)]), ["page", "Shop"]);
        assert_eq!(names(vec![hunk(9, 1, 0)]), ["size"]);
    }

    #[test]
    fn overriding_methods_need_no_uses() {
        let text = "class A extends B {\n  @Override\n  void run() {}\n  void load() {}\n}\n";
        let methods = [
            symbol("method", "run", (2, 3), &[]),
            symbol("method", "load", (4, 4), &[]),
        ];
        let mut symbols = [symbol("class", "A", (1, 5), &methods)];
        symbols[0].children[0].name_line = 3;
        let file = ChangedFile {
            path: PathBuf::from("A.java"),
            state: FileState::Modified,
            hunks: vec![hunk(3, 2, 2)],
            removed: "  void run() {\n  void load() {\n".to_string(),
        };
        let mut changes = symbol_changes(&file, &symbols, text, false);
        for change in &mut changes {
            change.uses = Some((0, 0));
        }
        let described: Vec<String> = changes.iter().map(describe_change).collect();
        assert!(!described[0].contains("not used"), "{described:?}");
        assert!(described[1].ends_with("not used"), "{described:?}");
    }

    #[test]
    fn variables_in_functions_are_not_missed() {
        let removed = "const a = 1\n  const b = 2\n  load(c) {\nfunction d() {\n";
        let names = removed_names(removed, Language::TypeScript);
        assert_eq!(names.into_iter().collect::<Vec<_>>(), ["a", "d", "load"]);
    }

    #[test]
    fn the_report_starts_with_what_can_break_others() {
        let change = |name: &str, what: What, uses: Option<(usize, usize)>| SymbolChange {
            name: name.to_string(),
            kind: "fn".to_string(),
            what,
            start_line: 1,
            end_line: 2,
            uses,
            mentions: Vec::new(),
            is_test: false,
            is_indirect: false,
            name_line: 1,
        };
        let mut removed = change("old", What::Removed, None);
        removed.mentions = vec!["b.py:1".to_string(), "c.py:2".to_string()];
        let summary = ReviewSummary {
            files: vec![FileReview {
                path: "a.py".to_string(),
                state: "changed",
                changes: vec![
                    removed,
                    change("total", What::Signature, Some((3, 2))),
                    change("tax", What::Changed, Some((0, 0))),
                    change("load", What::New, Some((1, 1))),
                    change("save", What::New, Some((0, 0))),
                ],
            }],
            others: vec!["notes.md".to_string()],
            ..ReviewSummary::default()
        };
        assert_eq!(
            format_review_text(&summary),
            "Changes in 2 files:
a.py
  removed old, but still mentioned in b.py:1, c.py:2
  changed signature of fn total (L1-L2), used 3 times in 2 files
  changed fn tax (L1-L2), not used
  new: load, save (not used)
No source code: notes.md"
        );
        assert!(summary.is_complete() && !summary.has_failed());
        assert_eq!(
            format_review_text(&ReviewSummary::default()),
            "Nothing was changed."
        );
    }
}
