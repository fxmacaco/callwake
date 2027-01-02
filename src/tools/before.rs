//! Answers the event that Claude Code sends before it uses a tool.
//!
//! Before the first edit of a file, the errors in it and in all files that depend on it are noted,
//! so that Claude is only held back for those that it has caused. Once other files were changed, an
//! error may come from there, so the first look at a file is the one that counts.
//!
//! Before a long file is read as a whole, Claude gets an outline instead of it, once in a session.

use std::collections::{BTreeSet, HashMap};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::task::spawn_blocking;
use tokio::time::timeout;

use crate::daemon::root::Language;
use crate::error::{CallwakeError, Result};
use crate::lsp::diagnostics::{DiagnosticItem, DiagnosticSeverity};
use crate::lsp::verdict::CheckStatus;
use crate::stats::record_for_client;
use crate::tools::check::{execute_check_on, CheckTarget};
use crate::tools::claude_hook::CLIENT;
use crate::tools::confine_to_workspace_of;
use crate::tools::guard::{is_one_of, written_files, Problem, Session, MAX_COMPARED};
use crate::tools::outline::{format_outline_text, summarize_outline, symbols_of};
use crate::tools::{format_path_display, ToolBackend};

/// The edit has to wait for this. Without an answer, all errors count as new.
const CHECK_LIMIT: Duration = Duration::from_secs(4);

/// Without an outline by then, the file is read as usual.
const OUTLINE_LIMIT: Duration = Duration::from_secs(2);

/// Shorter files are read as a whole without a word.
const MIN_LINES: usize = 500;

/// Longer files are generated.
const MAX_FILE_BYTES: u64 = 4 * 1024 * 1024;

/// Symbols in the outline, the outer ones first.
const MAX_SYMBOLS: usize = 120;

/// How many times shorter than the file its outline has to be.
const MIN_SAVING: usize = 5;

/// Something to remember for the rest of a turn or session. There is one per line in a file that is
/// only appended to, since several hooks can run at the same time.
#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Note {
    /// The errors in some files before Claude changed any of them.
    Errors {
        files: BTreeSet<PathBuf>,
        errors: Vec<Problem>,
    },
    /// Claude got the outline of this file.
    Outlined(PathBuf),
}

/// What was wrong before Claude changed anything.
#[derive(Debug, Default)]
pub(crate) struct KnownErrors {
    /// Files that somebody has looked at in time.
    files: BTreeSet<PathBuf>,
    /// How often there was which error.
    counts: HashMap<Problem, usize>,
}

impl KnownErrors {
    /// Removes the errors from `items` that were there before, and returns how many these are.
    pub fn take_from(&self, items: &mut Vec<DiagnosticItem>) -> usize {
        let mut left = self.counts.clone();
        let before = items.len();
        items.retain(|item| {
            let count = match item.severity {
                DiagnosticSeverity::Error => left.get_mut(&Problem::of(item)),
                _ => None,
            };
            match count {
                Some(count) if *count > 0 => {
                    *count -= 1;
                    false
                }
                _ => true,
            }
        });
        before - items.len()
    }
}

/// Appends to the notes of a session.
fn append(session: &Session, note: &Note) -> Result<()> {
    if let Some(dir) = session.notes.parent() {
        fs::create_dir_all(dir)?;
    }
    let mut line = serde_json::to_string(note)?;
    line.push('\n');
    let mut notes = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&session.notes)?;
    notes.write_all(line.as_bytes())?;
    Ok(())
}

fn notes_of(session: &Session) -> Vec<Note> {
    let notes = fs::read_to_string(&session.notes).unwrap_or_default();
    let notes = notes.lines();
    notes
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect()
}

/// Returns the errors that were there before Claude changed anything.
pub(crate) fn known_errors(session: &Session) -> KnownErrors {
    let mut known = KnownErrors::default();
    for note in notes_of(session) {
        if let Note::Errors { files, errors } = note {
            known.files.extend(files);
            for error in errors {
                *known.counts.entry(error).or_default() += 1;
            }
        }
    }
    known
}

/// Forgets the errors, because whatever is there now was there before what comes next.
pub(crate) fn forget_errors(session: &Session) -> Result<()> {
    if !session.notes.exists() {
        return Ok(());
    }
    let mut kept = String::new();
    for note in notes_of(session) {
        if matches!(note, Note::Outlined(_)) {
            kept.push_str(&serde_json::to_string(&note)?);
            kept.push('\n');
        }
    }
    fs::write(&session.notes, kept)?;
    Ok(())
}

/// Prepares the use of a tool on `file`, and returns the answer to `event` unless there is nothing to
/// say. `base` is the directory whose workspace the file is in, and `dirs` those that the session
/// works in.
pub(crate) async fn prepare(
    event: &Value,
    file: &Path,
    base: &Path,
    dirs: &[PathBuf],
) -> Option<Value> {
    let session = Session::of(event)?;
    if event["tool_name"] == "Read" {
        let input = &event["tool_input"];
        let is_whole = input["offset"].is_null() && input["limit"].is_null();
        let outline = is_whole.then(|| outline_instead(&session, file, base))?;
        return outline.await.map(|reason| {
            json!({
                "hookSpecificOutput": {
                    "hookEventName": "PreToolUse",
                    "permissionDecision": "deny",
                    "permissionDecisionReason": reason,
                }
            })
        });
    }
    // The edit is worth more than what is noted about it.
    let _ = note_errors(&session, file, base, dirs).await;
    None
}

/// Notes the errors in `file` and in those that depend on it, unless that is too late.
async fn note_errors(session: &Session, file: &Path, base: &Path, dirs: &[PathBuf]) -> Result<()> {
    let known = known_errors(session);
    let (file, root) = match confine_to_workspace_of(base, file) {
        Err(CallwakeError::FileNotFound(_)) => {
            // Whatever will be wrong in it, Claude has written it.
            if let (Some(dir), Some(name)) = (file.parent(), file.file_name()) {
                let (dir, _) = confine_to_workspace_of(base, dir)?;
                let files = BTreeSet::from([dir.join(name)]);
                let errors = Vec::new();
                append(session, &Note::Errors { files, errors })?;
            }
            return Ok(());
        }
        confined => confined?,
    };
    if known.files.contains(&file) {
        return Ok(());
    }
    let started = Instant::now();
    let check = errors_before(session, &file, root, dirs, &known);
    // If the check was too slow, the next one would take what this edit breaks for an old error.
    let nothing = || (BTreeSet::from([file.clone()]), Vec::new());
    let found = timeout(CHECK_LIMIT, check).await.ok().flatten();
    let (files, errors) = found.unwrap_or_else(nothing);
    append(session, &Note::Errors { files, errors })?;
    record_for_client("hook", Some(&file), started.elapsed(), 0, CLIENT);
    Ok(())
}

/// Returns the files that nobody has looked at before, with their errors. `None` if there is no telling
/// since when these are there.
async fn errors_before(
    session: &Session,
    file: &Path,
    root: PathBuf,
    dirs: &[PathBuf],
    known: &KnownErrors,
) -> Option<(BTreeSet<PathBuf>, Vec<Problem>)> {
    {
        let (since, edited) = session.changes_so_far();
        let (root, dirs, file) = (root.clone(), dirs.to_vec(), file.to_path_buf());
        let is_clean = spawn_blocking(move || {
            // By a command, for example, before which nobody has looked.
            let project = BTreeSet::from([file.clone()]);
            let written = written_files(&project, std::slice::from_ref(&root), &dirs, since);
            written.iter().all(|written| edited.contains(written))
        });
        if !is_clean.await.ok()? {
            return None;
        }
    }
    let mut target = CheckTarget::of_changes(root.clone(), vec![file.to_path_buf()]).await?;
    target.time_limit = CHECK_LIMIT.mul_f32(0.8);
    target.max_diagnostics = MAX_COMPARED;
    let summary = execute_check_on(&ToolBackend::cli(), &target).await.ok()?;
    // What was not found counts as new later. A partial result may only lack a file that is not
    // compiled on this system.
    if !matches!(summary.status, CheckStatus::Complete | CheckStatus::Partial) {
        return None;
    }
    let files = target.units.into_iter().flat_map(|unit| unit.files);
    let files: BTreeSet<PathBuf> = files.filter(|file| !known.files.contains(file)).collect();
    let errors = summary
        .diagnostics
        .iter()
        .filter(|item| item.is_failure() && is_one_of(&item.uri, &files));
    let errors = errors.map(Problem::of).collect();
    Some((files, errors))
}

/// Returns what Claude gets instead of the text of `file`, if that saves enough.
async fn outline_instead(session: &Session, file: &Path, base: &Path) -> Option<String> {
    Language::from_path(file).ok()?;
    let (file, root) = confine_to_workspace_of(base, file).ok()?;
    let metadata = fs::metadata(&file).ok()?;
    if !metadata.is_file() || metadata.len() > MAX_FILE_BYTES {
        return None;
    }
    let text = fs::read(&file).ok()?;
    let lines = text.split(|byte| *byte == b'\n').count();
    let is_known = |note: &Note| matches!(note, Note::Outlined(known) if *known == file);
    if lines < MIN_LINES || notes_of(session).iter().any(is_known) {
        return None;
    }
    let started = Instant::now();
    let backend = ToolBackend::cli();
    let symbols = timeout(OUTLINE_LIMIT, symbols_of(&backend, &file, &root, None));
    let (symbols, is_indexing) = symbols.await.ok()?.ok()?;
    if symbols.is_empty() || is_indexing {
        return None;
    }
    let path = format_path_display(&file, Some(base));
    let outline = summarize_outline(String::new(), path, symbols, MAX_SYMBOLS);
    let outline = format_outline_text(&outline);
    if outline.len() * MIN_SAVING > text.len() {
        return None;
    }
    // Otherwise the file could never be read.
    append(session, &Note::Outlined(file.clone())).ok()?;
    let answer = format!(
        "[callwake] This file has {lines} lines. Read only those that you need, with offset and \
         limit. If you need all of them, repeat the call.\n{outline}"
    );
    let length = answer.len() as u64;
    record_for_client("hook", Some(&file), started.elapsed(), length, CLIENT);
    Some(answer)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lsp::encoding::{Position, Range};

    fn item(uri: &str, message: &str, severity: DiagnosticSeverity) -> DiagnosticItem {
        let start = Position {
            line: 0,
            character: 0,
        };
        DiagnosticItem {
            uri: uri.to_string(),
            range: Range { start, end: start },
            severity,
            code: None,
            source: None,
            message: message.to_string(),
        }
    }

    #[test]
    fn only_what_was_there_before_is_left_out() {
        let tmp = tempfile::tempdir().unwrap();
        let session = Session::in_dir(tmp.path(), "s").unwrap();
        let error = |message| item("file:///a.ts", message, DiagnosticSeverity::Error);
        let warning = item("file:///a.ts", "old", DiagnosticSeverity::Warning);
        let note = Note::Errors {
            files: BTreeSet::from([PathBuf::from("a.ts")]),
            errors: vec![Problem::of(&error("old"))],
        };
        append(&session, &note).unwrap();
        append(&session, &Note::Outlined(PathBuf::from("b.ts"))).unwrap();

        let known = known_errors(&session);
        let mut items = vec![error("new"), error("old"), warning.clone(), error("old")];
        assert_eq!(known.take_from(&mut items), 1);
        // Claude has added another one of the same kind.
        assert_eq!(items, [error("new"), warning, error("old")]);

        forget_errors(&session).unwrap();
        assert!(known_errors(&session).counts.is_empty());
        assert_eq!(notes_of(&session).len(), 1);
    }
}
