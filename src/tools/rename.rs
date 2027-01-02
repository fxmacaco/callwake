//! Renames a symbol in the whole project, and takes it back if that leads to errors.
//!
//! The language server says what has to change. It can miss places that it does not know, for example
//! in a part of the project that it has not loaded, so the files are checked before and afterwards,
//! together with all that depend on them. Nothing but the name is ever changed, whatever the server
//! asks for, and only in files of the project itself.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::task::spawn_blocking;

use crate::daemon::files::{read_file, read_source_text, MAX_FILE_BYTES};
use crate::daemon::root::Language;
use crate::error::Result;
use crate::lsp::diagnostics::DiagnosticItem;
use crate::lsp::encoding::Position;
use crate::lsp::fuzzy::defined_names;
use crate::lsp::masking::mask_non_code;
use crate::lsp::sorbet::unchecked_uses;
use crate::lsp::symbols::is_name_in;
use crate::lsp::verdict::CheckStatus;
use crate::tools::check::describe_files;
use crate::tools::dependents::project_dir;
use crate::tools::edits::{
    apply_edits, describe_check, describe_lines, describe_list, push_obstacles, refused, Edits,
    FileChange, Judge, Proposal, TextEdit,
};
use crate::tools::sources::read_source_files;
use crate::tools::{
    confine_symbol_query, format_path_display, is_indexing, resolved_symbol, ToolBackend,
};

/// What became of the request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RenameOutcome {
    Renamed,
    /// All files are as before, because there would be new errors.
    Undone,
    /// Nothing was changed, as requested.
    Planned,
}

/// A file in which `rename` changes something.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RenamedFile {
    pub path: String,
    /// Number of changed places.
    pub count: usize,
    /// The lines that these places are in.
    pub lines: Vec<u32>,
}

/// Result of `rename`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RenameSummary {
    pub symbol: String,
    pub new_name: String,
    pub outcome: RenameOutcome,
    pub files: Vec<RenamedFile>,
    /// Files and directories that are named after the symbol, with their new name.
    pub moved: Vec<(String, String)>,
    /// Errors that were not there before.
    pub new_errors: Vec<DiagnosticItem>,
    /// Places in comments and strings that still have the old name, as `path:line`.
    pub mentions: Vec<String>,
    /// Places in code that the server does not check, so that it is unknown whether they mean the
    /// same.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unchecked: Vec<String>,
    /// Files that somebody else has changed in the meantime, so that they were not restored.
    pub not_restored: Vec<String>,
    /// How far the check after the change can be relied on. `None` if there was no change.
    pub status: Option<CheckStatus>,
    pub reason: Option<String>,
    /// Number of files that were checked: the changed ones and all that depend on them.
    pub files_checked: usize,
}

/// Renames `symbol` in `file` and everywhere else to `new_name`. With `dry_run`, only tells where.
///
/// If this is dropped before it is done, everything is put back.
pub async fn execute_rename(
    backend: &ToolBackend,
    file: &Path,
    symbol: &str,
    new_name: &str,
    line_hint: Option<u32>,
    dry_run: bool,
) -> Result<RenameSummary> {
    let (file, workspace_root) = confine_symbol_query(file, symbol)?;
    let language = Language::from_path(&file)?;
    check_name(new_name, language)?;
    let response = backend
        .request(
            "lsp/rename",
            json!({
                "file": file.display().to_string(),
                "workspace_root": workspace_root.display().to_string(),
                "symbol": symbol,
                "line_hint": line_hint,
                "new_name": new_name
            }),
            true,
        )
        .await?;
    if is_indexing(&response) {
        return Err(refused(
            "the language server does not know the whole project yet, so that places may be missing; \
             retry in a moment, and look at the build files if that does not help",
        ));
    }
    let (symbol, _) = resolved_symbol(&response, symbol)?;
    if symbol == new_name {
        return Err(refused("it already has this name"));
    }
    let plan = plan(&response["edit"], &workspace_root, &symbol, new_name)?;

    let cwd = std::env::current_dir().ok();
    let display = |path: &Path| format_path_display(path, cwd.as_deref());
    if language.may_define_twice() {
        let taken = plan.files.iter().find_map(|file| {
            let old = String::from_utf8_lossy(&file.old);
            let defined = defined_names(&old, language);
            let (_, line) = defined.into_iter().find(|(name, _)| name == new_name)?;
            Some(format!("{}:{}", display(&file.path), line + 1))
        });
        if let Some(place) = taken {
            return Err(refused(format!("{place} already defines '{new_name}'")));
        }
    }
    let mut summary = RenameSummary {
        files: plan
            .files
            .iter()
            .map(|file| RenamedFile {
                path: display(&file.path),
                count: file.places,
                lines: changed_lines(&file.old, &file.new),
            })
            .collect(),
        moved: plan
            .moves
            .iter()
            .map(|(from, to)| (display(from), display(to)))
            .collect(),
        symbol: symbol.clone(),
        new_name: new_name.to_string(),
        outcome: RenameOutcome::Planned,
        new_errors: Vec::new(),
        mentions: Vec::new(),
        unchecked: Vec::new(),
        not_restored: Vec::new(),
        status: None,
        reason: None,
        files_checked: 0,
    };
    if !dry_run {
        let judge = Judge {
            backend,
            workspace_root: &workspace_root,
            label: format!("rename {symbol} -> {new_name}"),
            normalize: &|message| replace_word(message, &symbol, new_name),
            tolerates: |_| false,
        };
        let attempt = judge.attempt(plan, Vec::new).await?;
        summary.outcome = if attempt.is_kept {
            RenameOutcome::Renamed
        } else {
            RenameOutcome::Undone
        };
        summary.new_errors = attempt.new_errors;
        summary.not_restored = attempt.not_restored;
        summary.status = Some(attempt.status);
        summary.reason = attempt.reason;
        summary.files_checked = attempt.files_checked;
    }
    if summary.outcome != RenameOutcome::Undone {
        let project = project_dir(&file, &workspace_root);
        let search = move || {
            let unchecked = match Language::from_path(&file) {
                Ok(Language::Ruby) => unchecked_uses(&file, &workspace_root, &symbol),
                _ => Vec::new(),
            };
            (mentions(&project, &workspace_root, &symbol), unchecked)
        };
        let (found, unchecked) = spawn_blocking(search).await.map_err(std::io::Error::from)?;
        let found = found.iter();
        summary.mentions = found
            .map(|(path, line)| format!("{}:{line}", display(path)))
            .collect();
        let unchecked = unchecked.iter();
        let mut unchecked: Vec<String> = unchecked
            .map(|(path, line)| format!("{}:{line}", display(path)))
            .collect();
        if dry_run {
            let changed = |place: &String| {
                summary.files.iter().any(|file| {
                    let mut lines = file.lines.iter();
                    lines.any(|line| *place == format!("{}:{line}", file.path))
                })
            };
            unchecked.retain(|place| !changed(place));
        }
        summary.unchecked = unchecked;
    }
    Ok(summary)
}

/// Makes sure that `name` is a single word. Whether it is allowed depends on the language, which its
/// server knows best.
fn check_name(name: &str, language: Language) -> Result<()> {
    let starts_well = name.starts_with(|c: char| c.is_alphabetic() || matches!(c, '_' | '$'));
    // Only destructors have a `~`, which belongs to the name of their class.
    if starts_well && is_name_in(name, language) && !name.contains('~') {
        Ok(())
    } else {
        Err(refused(format!("'{name}' is not a name")))
    }
}

pub(crate) fn is_word_char(c: char) -> bool {
    c.is_alphanumeric() || matches!(c, '_' | '$')
}

/// Counts the names that `edits` change. Some servers combine what is close to each other into one
/// edit, and others only change the letters that differ.
fn count_places(text: &str, edits: &[TextEdit], new_name: &str) -> usize {
    let mut edits: Vec<&TextEdit> = edits.iter().collect();
    edits.sort_by_key(|edit| (edit.range.start, edit.range.end));
    let lines: Vec<&str> = text.lines().collect();
    let mut changed: Vec<String> = Vec::new();
    let mut last = None;
    for edit in edits {
        let (start, end) = (edit.range.start, edit.range.end);
        // What stays between two edits of the same name.
        let between = last
            .and_then(|last: Position| {
                if last.line != start.line {
                    return None;
                }
                let units = lines.get(start.line as usize)?.encode_utf16();
                let length = start.character.checked_sub(last.character)?;
                let units = units.skip(last.character as usize).take(length as usize);
                String::from_utf16(&units.collect::<Vec<_>>()).ok()
            })
            .filter(|between| between.chars().all(is_word_char));
        match (between, changed.last_mut()) {
            (Some(between), Some(name)) => {
                name.push_str(&between);
                name.push_str(&edit.new_text);
            }
            _ => changed.push(edit.new_text.clone()),
        }
        last = Some(end);
    }
    let count = |text: &String| find_word(text, new_name).count().max(1);
    changed.iter().map(count).sum()
}

/// Reads what the language server wants to change, and makes sure that this is only the name.
fn plan(edit: &Value, root: &Path, symbol: &str, new_name: &str) -> Result<Edits> {
    let proposal = Proposal::read(edit, root, |from, to| {
        checked_move(from, to, symbol, new_name)
    })?;
    let mut files = Vec::new();
    for (path, list) in proposal.edits {
        let old = read_file(&path, MAX_FILE_BYTES)?;
        let text = read_source_text(&path)?;
        let places = count_places(&text, &list, new_name);
        let new = apply_edits(&text, list)
            .filter(|new| differ_only_in_name(&text, new, symbol, new_name))
            .ok_or_else(|| {
                refused(format!(
                    "the language server wants to change more than the name in {}, or its view of \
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
    if files.is_empty() {
        return Err(refused(format!(
            "the language server knows no place where '{symbol}' could be changed"
        )));
    }
    Ok(Edits {
        files,
        moves: proposal.moves,
    })
}

/// Makes sure that `from` is only renamed from `symbol` to `new_name`, and that nothing is in the way.
fn checked_move(
    from: PathBuf,
    to: &Path,
    symbol: &str,
    new_name: &str,
) -> Result<(PathBuf, PathBuf)> {
    let name = from.file_name().unwrap_or_default().to_string_lossy();
    let expected = match name.split_once('.') {
        Some((stem, end)) if stem == symbol => format!("{new_name}.{end}"),
        None if name == symbol => new_name.to_string(),
        _ => String::new(),
    };
    if expected.is_empty() || to.file_name().is_none_or(|name| *name != *expected) {
        return Err(refused(format!(
            "the language server also wants to move {name}"
        )));
    }
    let new = from.with_file_name(&expected);
    // Only the case of letters may differ, which is the same file on many systems.
    if new.exists() && !expected.eq_ignore_ascii_case(&name) {
        return Err(refused(format!("there already is a file named {expected}")));
    }
    Ok((from, new))
}

/// Returns the one-based numbers of the lines that differ. A new name leaves their number as it is.
fn changed_lines(old: &[u8], new: &[u8]) -> Vec<u32> {
    let lines = |text| <[u8]>::split(text, |&byte| byte == b'\n');
    let pairs = (1..).zip(lines(old).zip(lines(new)));
    let changed = pairs.filter(|(_, (old, new))| old != new);
    changed.map(|(line, _)| line).collect()
}

/// Compares everything but the two names, and what it takes to keep the old one for others, such as
/// `{ price: cost }` or `price as cost`.
fn differ_only_in_name(old: &str, new: &str, symbol: &str, new_name: &str) -> bool {
    let rest = |text: &str| {
        let mut rest: Vec<String> = Vec::new();
        let mut word = String::new();
        for c in text.chars().chain([' ']) {
            if is_word_char(c) {
                word.push(c);
                continue;
            }
            if !word.is_empty() {
                let word = std::mem::take(&mut word);
                if ![symbol, new_name, "as"].contains(&word.as_str()) {
                    rest.push(word);
                }
            }
            if !c.is_whitespace() && c != ':' {
                rest.push(c.to_string());
            }
        }
        rest
    };
    rest(old) == rest(new)
}

/// Replaces `word` where it is not just a part of another one.
fn replace_word(text: &str, word: &str, by: &str) -> String {
    let mut replaced = String::with_capacity(text.len());
    let mut done = 0;
    for at in find_word(text, word) {
        replaced.push_str(&text[done..at]);
        replaced.push_str(by);
        done = at + word.len();
    }
    replaced.push_str(&text[done..]);
    replaced
}

/// Returns true if `text` contains `word` as a whole.
pub(crate) fn contains_word(text: &str, word: &str) -> bool {
    find_word(text, word).next().is_some()
}

/// Returns the offsets at which `word` is in `text` as a whole.
pub(crate) fn find_word<'a>(text: &'a str, word: &'a str) -> impl Iterator<Item = usize> + 'a {
    let found = text.match_indices(word).map(|(at, _)| at);
    found.filter(move |at| {
        !text[..*at].ends_with(is_word_char) && !text[at + word.len()..].starts_with(is_word_char)
    })
}

/// Returns the places in comments and strings of `project` that mention `symbol`, with their 1-based
/// line.
pub(crate) fn mentions(
    project: &Path,
    workspace_root: &Path,
    symbol: &str,
) -> Vec<(PathBuf, usize)> {
    let (found, lines) = read_source_files(project, workspace_root, |path, text| {
        let mut lines = Vec::new();
        let mut places = find_word(&text, symbol).peekable();
        if places.peek().is_none() {
            return lines;
        }
        if let Ok(language) = Language::from_path(path) {
            let code = mask_non_code(&text, language);
            for at in places {
                if code.get(at..at + symbol.len()) != Some(symbol) {
                    lines.push(text[..at].matches('\n').count() + 1);
                }
            }
        }
        lines.dedup();
        lines
    });
    let places = found.files.into_iter().zip(lines);
    places
        .flat_map(|(path, lines)| lines.into_iter().map(move |line| (path.clone(), line)))
        .collect()
}

/// Formats the report. Its last line says what happened, and how far that was checked.
pub fn format_rename_text(summary: &RenameSummary) -> String {
    let (old, new) = (&summary.symbol, &summary.new_name);
    let places: usize = summary.files.iter().map(|file| file.count).sum();
    let noun = if places == 1 { "place" } else { "places" };
    let extent = format!("{places} {noun} in {}", describe_files(summary.files.len()));
    let mut lines = Vec::new();
    if summary.outcome == RenameOutcome::Undone {
        let count = summary.new_errors.len();
        let noun = if count == 1 { "error" } else { "errors" };
        lines.push(format!(
            "Not renamed: {old} -> {new} would have led to {count} new {noun}, so all files are as \
             before."
        ));
        push_obstacles(&mut lines, &summary.new_errors, &[], &summary.not_restored);
        lines.push("[status: undone]".to_string());
        return lines.join("\n");
    }
    let verb = match summary.outcome {
        RenameOutcome::Planned => "Would rename",
        _ => "Renamed",
    };
    lines.push(format!("{verb} {old} -> {new}: {extent}."));
    let files = summary.files.iter();
    lines.extend(files.map(|file| format!("  {}:{}", file.path, describe_lines(&file.lines))));
    let moved = summary.moved.iter();
    lines.extend(moved.map(|(from, to)| format!("  {from} -> {to}")));
    if !summary.mentions.is_empty() {
        let listed = describe_list(&summary.mentions);
        lines.push(format!("Still in comments or strings: {listed}"));
    }
    if !summary.unchecked.is_empty() {
        let listed = describe_list(&summary.unchecked);
        lines.push(format!(
            "Still in code that Sorbet does not check: {listed}"
        ));
    }
    let reason = summary.reason.as_deref();
    lines.push(describe_check(
        "renamed",
        summary.status,
        reason,
        summary.files_checked,
    ));
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;
    use crate::lsp::uri::path_to_uri;
    use crate::tools::edits::{new_path, Applied};

    fn edit(line: u32, from: u32, to: u32, text: &str) -> Value {
        json!({
            "range": {
                "start": { "line": line, "character": from },
                "end": { "line": line, "character": to }
            },
            "newText": text
        })
    }

    fn apply(text: &str, edits: Vec<Value>) -> Option<String> {
        let edits = edits.into_iter().map(serde_json::from_value);
        apply_edits(text, edits.collect::<std::result::Result<_, _>>().unwrap())
    }

    #[test]
    fn places_are_counted_and_not_edits() {
        let count = |text: &str, edits: Vec<Value>| {
            let edits = edits.into_iter().map(serde_json::from_value);
            let edits: Vec<TextEdit> = edits.collect::<std::result::Result<_, _>>().unwrap();
            count_places(text, &edits, "taxRate")
        };
        let text = "rate(rate, \u{1F600}rate)\nrate";
        let whole = [(0, 0, 4), (0, 5, 9), (0, 13, 17), (1, 0, 4)];
        let whole = whole.map(|(line, from, to)| edit(line, from, to, "taxRate"));
        assert_eq!(count(text, whole.to_vec()), 4);
        // Only what differs, as `kotlin-lsp` does it.
        let starts = [(0, 0), (0, 5), (0, 13), (1, 0)];
        let split = starts.map(|(line, at)| {
            [
                edit(line, at, at + 1, "t"),
                edit(line, at + 2, at + 2, "xRa"),
            ]
        });
        assert_eq!(count(text, split.concat()), 4);
        let combined = edit(0, 0, 9, "taxRate(taxRate");
        assert_eq!(count(text, vec![combined]), 2);
    }

    /// A project with `price.ts` and `cart.ts`, and its canonical root.
    fn project() -> (tempfile::TempDir, PathBuf) {
        let tmp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        fs::write(root.join("price.ts"), "export const price = 1;\r\n").unwrap();
        fs::write(root.join("cart.ts"), "import { price } from './price';\n").unwrap();
        (tmp, root)
    }

    fn change(root: &Path, name: &str, edits: Vec<Value>) -> Value {
        let uri = path_to_uri(&root.join(name)).unwrap();
        json!({ "textDocument": { "uri": uri, "version": null }, "edits": edits })
    }

    #[test]
    fn edits_are_applied_by_utf16_position() {
        let text = "a\u{1F600}price;\r\nprice\rprice";
        let edits = vec![
            edit(2, 0, 5, "cost"),
            edit(0, 3, 8, "cost"),
            edit(1, 0, 5, "cost"),
        ];
        assert_eq!(apply(text, edits).unwrap(), "a\u{1F600}cost;\r\ncost\rcost");
        // Outside of the text, within a character, and one on top of the other.
        assert_eq!(apply(text, vec![edit(9, 0, 1, "x")]), None);
        assert_eq!(apply(text, vec![edit(0, 0, 99, "x")]), None);
        assert_eq!(apply(text, vec![edit(0, 2, 3, "x")]), None);
        let overlapping = vec![edit(0, 3, 8, "x"), edit(0, 4, 8, "x")];
        assert_eq!(apply(text, overlapping), None);
    }

    #[test]
    fn only_the_name_may_change() {
        let same = |old, new| differ_only_in_name(old, new, "price", "cost");
        assert!(same("let price = price2;", "let cost = price2;"));
        assert!(same("f({ price })", "f({ price: cost })"));
        assert!(same("export { price };", "export { cost as price };"));
        assert!(!same("let price = price2;", "let cost = cost2;"));
        assert!(!same("let price = 1;", "let cost = 2;"));
        assert!(!same("let price = 1;", "let cost = 1; run()"));
        assert!(!same("// price", "price()"));
    }

    #[test]
    fn plan_covers_both_forms_of_an_edit_and_renamed_files() {
        let (_tmp, root) = project();
        let uri = |name: &str| path_to_uri(&root.join(name)).unwrap();
        let old = json!({ "changes": { uri("price.ts"): [edit(0, 13, 18, "cost")] } });
        let found = plan(&old, &root, "price", "cost").unwrap();
        assert_eq!(found.files[0].new, b"export const cost = 1;\r\n");

        let new = json!({ "documentChanges": [
            change(&root, "price.ts", vec![edit(0, 13, 18, "cost")]),
            { "kind": "rename", "oldUri": uri("price.ts"), "newUri": uri("cost.ts") },
            change(&root, "cart.ts", vec![edit(0, 9, 14, "cost"), edit(0, 25, 30, "cost")]),
        ] });
        let found = plan(&new, &root, "price", "cost").unwrap();
        assert_eq!(found.files.len(), 2);
        assert_eq!(
            new_path(&found.moves, &root.join("price.ts")),
            root.join("cost.ts")
        );

        let applied = Applied::write(found).unwrap();
        let read = |name: &str| fs::read_to_string(root.join(name)).unwrap_or_default();
        assert_eq!(read("cost.ts"), "export const cost = 1;\r\n");
        assert_eq!(read("cart.ts"), "import { cost } from './cost';\n");
        assert_eq!(read("price.ts"), "");
        drop(applied);
        assert_eq!(read("price.ts"), "export const price = 1;\r\n");
        assert_eq!(read("cart.ts"), "import { price } from './price';\n");
        assert!(!root.join("cost.ts").exists());
    }

    #[test]
    fn edits_beyond_the_name_or_the_project_are_refused() {
        let (tmp, root) = project();
        let refuse = |edit: Value| {
            let err = plan(&edit, &root, "price", "cost").unwrap_err();
            err.to_string()
        };
        let changes = |changes: Vec<Value>| json!({ "documentChanges": changes });
        let wrong = vec![edit(0, 0, 0, "import 'evil';")];
        let text = refuse(changes(vec![change(&root, "cart.ts", wrong)]));
        assert!(text.contains("more than the name in cart.ts"), "{text}");
        assert!(refuse(json!(null)).contains("knows no place"));
        assert!(refuse(changes(vec![json!({ "kind": "delete" })])).contains("delete files"));

        fs::create_dir_all(root.join("node_modules/lib")).unwrap();
        fs::write(root.join("node_modules/lib/a.ts"), "price").unwrap();
        let edits = || vec![edit(0, 0, 5, "cost")];
        let text = refuse(changes(vec![change(
            &root,
            "node_modules/lib/a.ts",
            edits(),
        )]));
        assert!(text.contains("not part of the project"), "{text}");
        let outside = tempfile::tempdir().unwrap();
        fs::write(outside.path().join("a.ts"), "price").unwrap();
        refuse(changes(vec![change(outside.path(), "a.ts", edits())]));

        let uri = |name: &str| path_to_uri(&root.join(name)).unwrap();
        let rename =
            |to: &str| json!({ "kind": "rename", "oldUri": uri("price.ts"), "newUri": uri(to) });
        assert!(refuse(changes(vec![rename("other.ts")])).contains("move price.ts"));
        fs::write(root.join("cost.ts"), "").unwrap();
        assert!(refuse(changes(vec![rename("cost.ts")])).contains("already is a file"));
        drop(tmp);
    }

    #[test]
    fn files_changed_by_others_are_not_overwritten() {
        let (_tmp, root) = project();
        let edits = |text| {
            json!({ "documentChanges": [
                change(&root, "cart.ts", vec![edit(0, 9, 14, text)]),
                change(&root, "price.ts", vec![edit(0, 13, 18, text)]),
            ] })
        };
        let found = plan(&edits("cost"), &root, "price", "cost").unwrap();
        let (cart, price) = (root.join("cart.ts"), root.join("price.ts"));
        // Fails at the second file, and restores the first one.
        fs::write(&price, "new").unwrap();
        assert!(Applied::write(found).is_err());
        assert_eq!(
            fs::read_to_string(&cart).unwrap(),
            "import { price } from './price';\n"
        );
        assert_eq!(fs::read_to_string(&price).unwrap(), "new");

        fs::write(&price, "export const price = 1;\r\n").unwrap();
        let found = plan(&edits("cost"), &root, "price", "cost").unwrap();
        let applied = Applied::write(found).unwrap();
        fs::write(&cart, "newer").unwrap();
        assert_eq!(applied.undo(), std::slice::from_ref(&cart));
        assert_eq!(fs::read_to_string(&cart).unwrap(), "newer");
        assert_eq!(
            fs::read_to_string(&price).unwrap(),
            "export const price = 1;\r\n"
        );
    }

    #[test]
    fn mentions_are_only_searched_in_comments_and_strings() {
        let (_tmp, root) = project();
        let text = "// The price.\nconst a = 'price' + `${price}`;\n// price2\nprice();\n";
        fs::write(root.join("cart.ts"), text).unwrap();
        let found = mentions(&root, &root, "price");
        let cart = root.join("cart.ts");
        assert_eq!(found, [(cart.clone(), 1), (cart, 2)]);
    }

    #[test]
    fn names_are_single_words() {
        for name in ["cost", "_a1", "$x", "größe"] {
            assert!(check_name(name, Language::JavaScript).is_ok(), "{name}");
        }
        for name in ["", "1a", "a b", "a-b", "a~b", "a.b", "a;"] {
            assert!(check_name(name, Language::JavaScript).is_err(), "{name}");
        }
        assert!(check_name("add-tax", Language::Bash).is_ok());
        assert!(check_name("-tax", Language::Bash).is_err());
    }
}
