//! Changes files of a project, and takes it back if that leads to errors.
//!
//! What has to change is known from a language server or was worked out here, and either may miss a
//! place. So the changed files are checked before and afterwards, together with all that depend on
//! them.

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::task::spawn_blocking;

use crate::daemon::root::confine_path_in_workspace;
use crate::error::{CallwakeError, Result};
use crate::lsp::diagnostics::DiagnosticItem;
use crate::lsp::encoding::{Position, Range};
use crate::lsp::uri::uri_to_path;
use crate::lsp::verdict::CheckStatus;
use crate::tools::check::{
    describe_files, execute_check_on, failed_check, format_diagnostic_line, short_reason,
    CheckTarget,
};
use crate::tools::sources::is_own_source;
use crate::tools::undo::{self, Change};
use crate::tools::{format_path_display, ToolBackend};

/// Time for each of the two checks, so that both fit into the minute that MCP clients commonly allow
/// for a call.
const CHECK_LIMIT: Duration = Duration::from_secs(25);

/// Diagnostics compared. More than are ever shown, because all of them count here.
const MAX_COMPARED: usize = 10_000;

/// Errors and places listed in a report.
const MAX_LISTED: usize = 10;

/// What became of a request to change something.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ChangeOutcome {
    Done,
    /// All files are as before.
    Undone,
    /// Nothing was changed, as requested.
    Planned,
}

/// The new text of a file.
#[derive(Debug)]
pub(crate) struct FileChange {
    pub path: PathBuf,
    pub old: Vec<u8>,
    pub new: Vec<u8>,
    /// Number of places that differ.
    pub places: usize,
}

/// All changes that belong together.
#[derive(Debug, Default)]
pub(crate) struct Edits {
    pub files: Vec<FileChange>,
    /// Files and directories with their new name, which they get after the files have their new
    /// text.
    pub moves: Vec<(PathBuf, PathBuf)>,
}

/// Returns where `path` is after the `moves`.
pub(crate) fn new_path(moves: &[(PathBuf, PathBuf)], path: &Path) -> PathBuf {
    let mut path = path.to_path_buf();
    for (from, to) in moves {
        if path == *from {
            path.clone_from(to);
        } else if let Ok(rest) = path.strip_prefix(from) {
            path = to.join(rest);
        }
    }
    path
}

/// A change to a part of a file in the notation of language servers.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct TextEdit {
    pub range: Range,
    pub new_text: String,
}

/// What a language server wants to change, before anybody has looked at it.
#[derive(Debug, Default)]
pub(crate) struct Proposal {
    pub edits: BTreeMap<PathBuf, Vec<TextEdit>>,
    pub moves: Vec<(PathBuf, PathBuf)>,
}

impl Proposal {
    /// Reads a `WorkspaceEdit`, which may only be about files of the project in `root` itself.
    /// `check_move` returns where a file or directory may go.
    pub fn read(
        edit: &Value,
        root: &Path,
        check_move: impl Fn(PathBuf, &Path) -> Result<(PathBuf, PathBuf)>,
    ) -> Result<Self> {
        let own_path = |uri: &Value| {
            let path = uri_to_path(uri.as_str().unwrap_or_default())?;
            let path = confine_path_in_workspace(&path, root, root)?;
            if is_own_source(&path, root) {
                Ok(path)
            } else {
                Err(refused(format!(
                    "{} would have to change as well, which is not part of the project itself",
                    format_path_display(&path, Some(root))
                )))
            }
        };
        let mut found = Self::default();
        let mut add = |uri: &Value, list: &Value, moves: &[(PathBuf, PathBuf)]| -> Result<()> {
            // The file may already go by its new name.
            let new = uri_to_path(uri.as_str().unwrap_or_default())?;
            let plain = |path: &Path| format_path_display(path, None);
            let old = moves.iter().find(|(_, to)| plain(to) == plain(&new));
            let path = match old {
                Some((from, _)) => from.clone(),
                None => own_path(uri)?,
            };
            let list: Vec<TextEdit> = serde_json::from_value(list.clone())?;
            if !list.is_empty() {
                found.edits.entry(path).or_default().extend(list);
            }
            Ok(())
        };
        if let Some(changes) = edit["documentChanges"].as_array() {
            for change in changes {
                match change["kind"].as_str() {
                    None => add(
                        &change["textDocument"]["uri"],
                        &change["edits"],
                        &found.moves,
                    )?,
                    Some("rename") => {
                        let from = own_path(&change["oldUri"])?;
                        let to = uri_to_path(change["newUri"].as_str().unwrap_or_default())?;
                        found.moves.push(check_move(from, &to)?);
                    }
                    Some(kind) => {
                        return Err(refused(format!(
                            "the language server also wants to {kind} files"
                        )))
                    }
                }
            }
        } else if let Some(changes) = edit["changes"].as_object() {
            for (uri, list) in changes {
                add(&Value::from(uri.as_str()), list, &found.moves)?;
            }
        }
        Ok(found)
    }
}

pub(crate) fn refused(reason: impl std::fmt::Display) -> CallwakeError {
    CallwakeError::Refused(reason.to_string())
}

/// What became of the changes.
#[derive(Debug)]
pub(crate) struct Attempt {
    /// If this is false, all files are as before.
    pub is_kept: bool,
    /// Errors that were not there before.
    pub new_errors: Vec<DiagnosticItem>,
    /// Those that do not matter enough to take the changes back.
    pub tolerated: Vec<DiagnosticItem>,
    /// Problems that no language server reports.
    pub problems: Vec<String>,
    /// Files that somebody else has changed in the meantime, so that they were not restored.
    pub not_restored: Vec<String>,
    /// How far the check after the change can be relied on.
    pub status: CheckStatus,
    pub reason: Option<String>,
    /// Number of files that were checked: the changed ones and all that depend on them.
    pub files_checked: usize,
}

/// How changes are judged.
pub(crate) struct Judge<'a> {
    pub backend: &'a ToolBackend,
    pub workspace_root: &'a Path,
    /// What is done, such as `rename a -> b`.
    pub label: String,
    /// Returns what a message is like if it does not say more than before.
    pub normalize: &'a (dyn Fn(&str) -> String + Sync),
    /// Tells which diagnostics are only reported, whatever their severity is.
    pub tolerates: fn(&DiagnosticItem) -> bool,
}

/// The errors in some files and all that depend on them.
struct Checked {
    errors: Vec<DiagnosticItem>,
    status: CheckStatus,
    reason: Option<String>,
    files: Vec<PathBuf>,
}

impl Judge<'_> {
    /// Makes the changes, and takes them back if there are new errors, or problems that `inspect`
    /// finds. If this is dropped before it is done, everything is put back as well.
    pub async fn attempt(
        &self,
        edits: Edits,
        inspect: impl FnOnce() -> Vec<String> + Send + 'static,
    ) -> Result<Attempt> {
        let moves = edits.moves.clone();
        let moved = moves.iter().map(|(from, _)| from.clone());
        let mut files: Vec<PathBuf> = edits.files.iter().map(|file| file.path.clone()).collect();
        files.extend(moved.filter(|path| path.is_file()));
        files.sort();
        files.dedup();
        let before = self.check(files).await;
        // Those that depended on a file before may be the ones that no longer find it.
        let files = before.files.iter().map(|file| new_path(&moves, file));
        let files = files.collect();
        let write = move || {
            let applied = Applied::write(edits)?;
            Ok::<_, CallwakeError>((applied, inspect()))
        };
        let (applied, problems) = spawn_blocking(write)
            .await
            .map_err(std::io::Error::from)??;
        let after = if problems.is_empty() {
            self.check(files).await
        } else {
            Checked::unavailable("the changes were taken back")
        };

        let new = self.new_errors(before.errors, after.errors, &moves);
        let (tolerated, new_errors): (Vec<_>, Vec<_>) = new.into_iter().partition(self.tolerates);
        let is_kept = new_errors.is_empty() && problems.is_empty();
        let mut not_restored = Vec::new();
        if is_kept {
            let (root, label) = (self.workspace_root.to_path_buf(), self.label.clone());
            let kept = applied.keep();
            let remember = move || match kept.into_change(&root, label) {
                Some(change) => undo::record(&change),
                None => undo::forget(&root),
            };
            let _ = spawn_blocking(remember).await;
        } else {
            let left = applied.undo();
            not_restored.extend(left.iter().map(|path| format_path_display(path, None)));
        }
        Ok(Attempt {
            is_kept,
            new_errors,
            tolerated,
            problems,
            not_restored,
            status: after.status,
            reason: after.reason,
            files_checked: after.files.len(),
        })
    }

    /// Checks `files` and all that depend on them.
    async fn check(&self, files: Vec<PathBuf>) -> Checked {
        let root = self.workspace_root.to_path_buf();
        let Some(mut target) = CheckTarget::of_changes(root, files).await else {
            return Checked::unavailable("the changed files cannot be read");
        };
        target.time_limit = CHECK_LIMIT;
        target.max_diagnostics = MAX_COMPARED;
        let summary = execute_check_on(self.backend, &target)
            .await
            .unwrap_or_else(|err| failed_check(None, &err));
        let reason = short_reason(&summary);
        let counts = |item: &DiagnosticItem| item.is_failure() || (self.tolerates)(item);
        let units = target.units.into_iter();
        Checked {
            status: summary.status,
            reason,
            files: units.flat_map(|unit| unit.files).collect(),
            errors: summary.diagnostics.into_iter().filter(counts).collect(),
        }
    }

    /// Returns the errors that were not there `before`, not even in another line or with a message
    /// that only differs in what was changed.
    fn new_errors(
        &self,
        before: Vec<DiagnosticItem>,
        after: Vec<DiagnosticItem>,
        moves: &[(PathBuf, PathBuf)],
    ) -> Vec<DiagnosticItem> {
        let key = |item: &DiagnosticItem, path: Option<PathBuf>| {
            (path, item.code.clone(), (self.normalize)(&item.message))
        };
        let mut known: HashMap<_, usize> = HashMap::new();
        for item in &before {
            let path = uri_to_path(&item.uri).ok();
            let path = path.map(|path| new_path(moves, &path));
            *known.entry(key(item, path)).or_default() += 1;
        }
        let mut new = after;
        new.retain(|item| {
            let count = known.get_mut(&key(item, uri_to_path(&item.uri).ok()));
            match count {
                Some(count) if *count > 0 => {
                    *count -= 1;
                    false
                }
                _ => true,
            }
        });
        new
    }
}

impl Checked {
    fn unavailable(reason: &str) -> Self {
        Self {
            errors: Vec::new(),
            status: CheckStatus::Unavailable,
            reason: Some(reason.to_string()),
            files: Vec::new(),
        }
    }
}

/// Returns `text` with the `edits`, or `None` if they do not fit to it.
pub(crate) fn apply_edits(text: &str, mut edits: Vec<TextEdit>) -> Option<String> {
    edits.sort_by_key(|edit| (edit.range.start, edit.range.end));
    let mut starts = vec![0];
    let bytes = text.as_bytes();
    for (at, byte) in bytes.iter().enumerate() {
        if *byte == b'\n' || (*byte == b'\r' && bytes.get(at + 1) != Some(&b'\n')) {
            starts.push(at + 1);
        }
    }
    let offset = |position: Position| {
        let start = *starts.get(usize::try_from(position.line).ok()?)?;
        let mut left = position.character;
        for (at, c) in text[start..].char_indices() {
            if left == 0 {
                return Some(start + at);
            }
            left = left.checked_sub(u32::try_from(c.len_utf16()).ok()?)?;
        }
        (left == 0).then_some(text.len())
    };
    let mut new = String::with_capacity(text.len());
    let mut done = 0;
    for edit in &edits {
        let (start, end) = (offset(edit.range.start)?, offset(edit.range.end)?);
        new.push_str(text.get(done..start)?);
        new.push_str(&edit.new_text);
        done = end.max(start);
    }
    new.push_str(text.get(done..)?);
    Some(new)
}

/// Files that were changed. They are put back when this is dropped, unless they shall be kept.
pub(crate) struct Applied {
    written: Vec<FileChange>,
    moved: Vec<(PathBuf, PathBuf)>,
    /// Directories that did not exist before, the outermost first.
    created: Vec<PathBuf>,
}

/// What [`Applied`] has done.
pub(crate) struct Kept {
    written: Vec<FileChange>,
    moved: Vec<(PathBuf, PathBuf)>,
    created: Vec<PathBuf>,
}

impl Kept {
    /// Returns what is needed to take it back later, unless that is too much.
    pub fn into_change(self, root: &Path, label: String) -> Option<Change> {
        Change::new(root, label, self.written, self.moved, self.created)
    }
}

/// Directories that were missing above a file. Dropping it removes those that are still empty.
#[derive(Debug, Default)]
pub(super) struct NewDirs(Vec<PathBuf>);

impl NewDirs {
    pub(super) fn above(file: &Path) -> Result<Self> {
        let missing = file.ancestors().skip(1).take_while(|dir| !dir.exists());
        let missing: Vec<PathBuf> = missing.map(Path::to_path_buf).collect();
        let mut created = Self::default();
        for dir in missing.into_iter().rev() {
            fs::create_dir(&dir).map_err(|err| CallwakeError::file_access(&dir, err))?;
            created.0.push(dir);
        }
        Ok(created)
    }

    /// From the outermost to the innermost.
    pub(super) fn paths(&self) -> &[PathBuf] {
        &self.0
    }

    fn keep(mut self) -> Vec<PathBuf> {
        std::mem::take(&mut self.0)
    }
}

impl Drop for NewDirs {
    fn drop(&mut self) {
        while let Some(dir) = self.0.pop() {
            // Fails if something else is in there by now.
            let _ = fs::remove_dir(dir);
        }
    }
}

impl Applied {
    pub fn write(edits: Edits) -> Result<Self> {
        let mut applied = Self {
            written: Vec::new(),
            moved: Vec::new(),
            created: Vec::new(),
        };
        // If any of this fails, dropping it restores the others.
        for file in edits.files {
            // Somebody else may have changed it since it was read.
            if fs::read(&file.path)? != file.old {
                return Err(refused(format!(
                    "{} was changed in the meantime",
                    file.path.display()
                )));
            }
            let path = file.path.clone();
            applied.written.push(file);
            let file = &applied.written[applied.written.len() - 1];
            fs::write(&path, &file.new).map_err(|err| CallwakeError::file_access(&path, err))?;
        }
        for (from, to) in edits.moves {
            applied.created.extend(NewDirs::above(&to)?.keep());
            fs::rename(&from, &to).map_err(|err| CallwakeError::file_access(&from, err))?;
            applied.moved.push((from, to));
        }
        Ok(applied)
    }

    pub fn keep(mut self) -> Kept {
        Kept {
            written: std::mem::take(&mut self.written),
            moved: std::mem::take(&mut self.moved),
            created: std::mem::take(&mut self.created),
        }
    }

    /// Puts everything back, and returns the files that somebody else has changed since.
    pub fn undo(mut self) -> Vec<PathBuf> {
        self.restore()
    }

    fn restore(&mut self) -> Vec<PathBuf> {
        while let Some((from, to)) = self.moved.pop() {
            let _ = fs::rename(&to, &from);
        }
        while let Some(dir) = self.created.pop() {
            // Fails if something else is in there by now.
            let _ = fs::remove_dir(dir);
        }
        let mut left = Vec::new();
        for file in self.written.drain(..) {
            let is_ours = fs::read(&file.path).is_ok_and(|now| {
                // Only a part of it may have been written.
                now == file.new || file.new.starts_with(&now)
            });
            if !is_ours || fs::write(&file.path, &file.old).is_err() {
                left.push(file.path);
            }
        }
        left
    }
}

impl Drop for Applied {
    fn drop(&mut self) {
        self.restore();
    }
}

/// Adds what kept a change from being made: `errors` and `problems`, and files that others have
/// changed.
pub(crate) fn push_obstacles(
    lines: &mut Vec<String>,
    errors: &[DiagnosticItem],
    problems: &[String],
    not_restored: &[String],
) {
    let cwd = std::env::current_dir().ok();
    let errors = errors
        .iter()
        .map(|item| format_diagnostic_line(item, cwd.as_deref()));
    push_limited(lines, problems.iter().cloned().chain(errors).collect());
    for path in not_restored {
        lines.push(format!(
            "WARNING: {path} was changed by something else in the meantime and not restored"
        ));
    }
}

/// Adds the first of `items`, and how many there are more.
pub(crate) fn push_limited(lines: &mut Vec<String>, items: Vec<String>) {
    let more = items.len().saturating_sub(MAX_LISTED);
    lines.extend(items.into_iter().take(MAX_LISTED));
    if more > 0 {
        lines.push(format!("...and {more} more"));
    }
}

/// Lists the first `items` in a single line, and how many there are more.
pub(crate) fn describe_list(items: &[String]) -> String {
    let count = items.len();
    let mut listed = items[..count.min(MAX_LISTED)].join(", ");
    if count > MAX_LISTED {
        listed.push_str(&format!(" and {} more", count - MAX_LISTED));
    }
    listed
}

/// Lists `lines` for the end of a path, such as `10,12`.
pub(crate) fn describe_lines(lines: &[u32]) -> String {
    const MAX_LINES: usize = 40;
    let listed: Vec<String> = lines.iter().take(MAX_LINES).map(u32::to_string).collect();
    let mut listed = listed.join(",");
    if lines.len() > MAX_LINES {
        listed.push_str(&format!(" and {} more", lines.len() - MAX_LINES));
    }
    listed
}

/// Describes how far a change was checked that has led to no new errors. `done` says what happened.
pub(crate) fn describe_check(
    done: &str,
    status: Option<CheckStatus>,
    reason: Option<&str>,
    files_checked: usize,
) -> String {
    let checked = describe_files(files_checked);
    match status {
        None => "[status: dry run, nothing was changed]".to_string(),
        Some(CheckStatus::Complete) => format!(
            "[status: complete | no new errors in {checked}: the changed ones and all that depend \
             on them]"
        ),
        Some(status) => format!(
            "[status: {} | {done} without new errors in {checked}, but not everything could be \
             checked: {}]",
            status.label(),
            reason.unwrap_or("unknown reason")
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn directories_for_a_question_are_gone_afterwards() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("a/b/c.java");
        fs::create_dir(tmp.path().join("a")).unwrap();
        let dirs = NewDirs::above(&file).unwrap();
        assert!(tmp.path().join("a/b").exists());
        assert_eq!(dirs.paths().len(), 1);
        drop(dirs);
        assert!(tmp.path().join("a").exists());
        assert!(!tmp.path().join("a/b").exists());

        // What somebody else has put there stays.
        let dirs = NewDirs::above(&file).unwrap();
        fs::write(&file, "").unwrap();
        drop(dirs);
        assert!(file.exists());
        assert!(NewDirs::above(&file).unwrap().paths().is_empty());
    }
}
