//! Keeps Claude Code from finishing its work while the files that it changed, or those that depend
//! on them, have errors.
//!
//! Claude Code asks a `Stop` hook before it ends its turn. An error holds it back only until it had
//! the chance to deal with it: if it stops again without changing anything, the error is accepted,
//! and the user is told that it remains. What was changed is known from the edits that the
//! `PostToolUse` hook sees, and from the time at which files were written, which covers commands.

use std::collections::BTreeSet;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tokio::task::spawn_blocking;
use tokio::time::timeout;

use crate::daemon::root::{
    enclosing_checkout, has_any_manifest, leads_off_disk, resolve_workspace_root,
};
use crate::error::Result;
use crate::lsp::diagnostics::{DiagnosticItem, DiagnosticsSummary};
use crate::lsp::uri::uri_to_path;
use crate::lsp::verdict::{CheckStatus, Verdict};
use crate::stats::{default_stats_path, now_unix_ms, record_for_client};
use crate::tools::before::{forget_errors, known_errors};
use crate::tools::check::{execute_check_on, failed_check, short_reason, single_line, CheckTarget};
use crate::tools::claude_hook::{shorten, CLIENT};
use crate::tools::dependents::project_dir;
use crate::tools::sources::source_files_written_since;
use crate::tools::warm;
use crate::tools::{format_path_display, ToolBackend};

/// How often in a row Claude is held back, even if every attempt leads to other errors.
const MAX_ATTEMPTS: u32 = 5;

/// More files than this are not written by hand, but by a formatter, a generator or Git.
const MAX_WRITTEN_FILES: usize = 200;

/// Diagnostics looked at. More than are ever shown, because accepted ones are among them.
pub(crate) const MAX_COMPARED: usize = 10_000;

/// Errors listed for Claude.
const MAX_LISTED: usize = 20;

/// Time that is left to answer after the last file was checked.
const ANSWER_TIME: Duration = Duration::from_secs(5);

/// How long what is known about a session is kept after its last turn.
const KEEP_SESSIONS: Duration = Duration::from_secs(7 * 24 * 60 * 60);

/// Kinds of background tasks that may be in the middle of an edit.
const EDITING_TASKS: &[&str] = &["subagent", "teammate", "workflow"];

/// An error, no matter in which line it is, since that changes with every edit.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub(crate) struct Problem {
    uri: String,
    code: Option<String>,
    message: String,
}

impl Problem {
    pub(crate) fn of(item: &DiagnosticItem) -> Self {
        Self {
            uri: item.uri.clone(),
            code: item.code.clone(),
            message: item.message.clone(),
        }
    }
}

/// What is known about a session of Claude Code between its events.
#[derive(Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
struct State {
    /// Milliseconds since 1970 at which the user sent the last message.
    turn_started: Option<u64>,
    /// Files that were changed since the last time that nothing was wrong.
    pending: BTreeSet<PathBuf>,
    /// Errors that Claude knew about when it finished.
    accepted: BTreeSet<Problem>,
    /// Errors that Claude was held back for, and has not finished with yet.
    reported: BTreeSet<Problem>,
    /// When these were found.
    reported_at: Option<u64>,
    attempts: u32,
    /// What the user was told about files that could not be checked.
    explained: BTreeSet<String>,
    /// The last file that was changed.
    last_changed: Option<PathBuf>,
}

/// What to do when Claude wants to finish.
#[derive(Debug, PartialEq)]
enum Decision {
    Finish,
    /// Finish, but tell the user something.
    Tell(String),
    /// Go on, because of these errors.
    HoldBack(Vec<DiagnosticItem>),
}

impl State {
    fn begin_turn(&mut self, now: u64) {
        self.turn_started = Some(now);
        self.begin_attempts();
    }

    fn begin_attempts(&mut self) {
        self.attempts = 0;
        self.reported.clear();
        self.reported_at = None;
    }

    /// Notes the files that were `changed` since the last look. Returns false if there is nothing to
    /// check: either no file was changed, or Claude leaves the reported errors as they are.
    fn needs_check(&mut self, changed: BTreeSet<PathBuf>) -> bool {
        if !self.reported.is_empty() && changed.is_empty() {
            return false;
        }
        if let Some(file) = changed.last() {
            self.last_changed = Some(file.clone());
        }
        self.pending.extend(changed);
        !self.pending.is_empty()
    }

    /// Decides without a check, see [`State::needs_check`].
    fn decide_unchanged(&mut self) -> Decision {
        let left = self.reported.len();
        self.accepted.append(&mut self.reported);
        self.pending.clear();
        if left == 0 {
            return Decision::Finish;
        }
        Decision::Tell(format!(
            "callwake: Claude finished with {} in files that it changed or that depend on them.",
            count_errors(left)
        ))
    }

    /// Decides by the `errors` in the files that `covers` returns true for. `is_cut` tells that
    /// there are more than these, and `gap` why not everything was checked.
    fn decide(
        &mut self,
        errors: Vec<DiagnosticItem>,
        covers: impl Fn(&str) -> bool,
        is_cut: bool,
        gap: Option<String>,
        now: u64,
    ) -> Decision {
        let found: BTreeSet<Problem> = errors.iter().map(Problem::of).collect();
        // Once fixed, an error is a new one if it comes back.
        self.accepted
            .retain(|known| is_cut || !covers(&known.uri) || found.contains(known));
        let mut errors = errors;
        errors.retain(|item| !self.accepted.contains(&Problem::of(item)));
        self.reported.clear();
        self.reported_at = None;

        if errors.is_empty() {
            self.pending.clear();
            return match gap {
                Some(gap) if self.explained.insert(gap.clone()) => Decision::Tell(format!(
                    "callwake: not everything that Claude changed could be checked: {gap}"
                )),
                _ => Decision::Finish,
            };
        }
        if self.attempts >= MAX_ATTEMPTS {
            self.accepted.extend(errors.iter().map(Problem::of));
            self.pending.clear();
            return Decision::Tell(format!(
                "callwake: Claude finished after {MAX_ATTEMPTS} attempts, but there are still {} \
                 in files that it changed or that depend on them.",
                count_errors(errors.len())
            ));
        }
        self.attempts += 1;
        self.reported = errors.iter().map(Problem::of).collect();
        self.reported_at = Some(now);
        Decision::HoldBack(errors)
    }
}

fn count_errors(count: usize) -> String {
    let noun = if count == 1 { "error" } else { "errors" };
    format!("{count} {noun}")
}

/// The files in which the hooks of a session tell each other what happened.
pub(crate) struct Session {
    state: PathBuf,
    /// The edited files, one JSON string per line. Only ever appended to, since edits can happen at
    /// the same time.
    edits: PathBuf,
    /// See [`crate::tools::before`].
    pub(crate) notes: PathBuf,
}

impl Session {
    /// Returns the session that `event` belongs to, or `None` if it does not say.
    pub(crate) fn of(event: &Value) -> Option<Self> {
        Self::in_dir(&sessions_dir(), event["session_id"].as_str()?)
    }

    pub(crate) fn in_dir(dir: &Path, id: &str) -> Option<Self> {
        if id.is_empty() {
            return None;
        }
        // Whatever the name consists of, it stays in the directory.
        let name: String = Sha256::digest(id)
            .iter()
            .take(16)
            .map(|byte| format!("{byte:02x}"))
            .collect();
        Some(Self {
            state: dir.join(format!("{name}.json")),
            edits: dir.join(format!("{name}.edits")),
            notes: dir.join(format!("{name}.notes")),
        })
    }

    /// Returns true if nobody was told in this session that files cannot be checked for `reason`.
    /// Without a server for a language, every edit would lead to the same message.
    pub(crate) fn is_new(&self, reason: &str) -> bool {
        let mut state = self.load();
        // Without a memory it is always new.
        state.explained.insert(format!("edit: {reason}")) && {
            let _ = self.save(&state);
            true
        }
    }

    /// Remembers that `file` was edited. It has to be in a directory that the session works in.
    pub(crate) fn record_edit(&self, file: &Path) -> Result<()> {
        let file = fs::canonicalize(file)?;
        if let Some(dir) = self.edits.parent() {
            fs::create_dir_all(dir)?;
        }
        let mut line = serde_json::to_string(&file.to_string_lossy())?;
        line.push('\n');
        let mut edits = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.edits)?;
        edits.write_all(line.as_bytes())?;
        Ok(())
    }

    /// Returns the files that were edited since the last call.
    fn take_edits(&self) -> BTreeSet<PathBuf> {
        // Moved first, so that no edit is lost that is recorded just now.
        let taken = self.edits.with_extension("taken");
        if fs::rename(&self.edits, &taken).is_err() {
            return BTreeSet::new();
        }
        let edits = read_edits(&taken);
        let _ = fs::remove_file(&taken);
        edits
    }

    /// Returns when the user sent the last message, and the files that Claude has edited and that
    /// were not checked at the end yet.
    pub(crate) fn changes_so_far(&self) -> (Option<u64>, BTreeSet<PathBuf>) {
        let state = self.load();
        let mut edited = state.pending;
        edited.extend(read_edits(&self.edits));
        (state.turn_started, edited)
    }

    fn load(&self) -> State {
        let state = fs::read(&self.state).ok();
        state
            .and_then(|state| serde_json::from_slice(&state).ok())
            .unwrap_or_default()
    }

    fn save(&self, state: &State) -> Result<()> {
        if let Some(dir) = self.state.parent() {
            fs::create_dir_all(dir)?;
        }
        fs::write(&self.state, serde_json::to_vec(state)?)?;
        Ok(())
    }
}

fn read_edits(path: &Path) -> BTreeSet<PathBuf> {
    let edits = fs::read_to_string(path).unwrap_or_default();
    let files = edits.lines().filter_map(|line| {
        let file: String = serde_json::from_str(line).ok()?;
        Some(PathBuf::from(file))
    });
    files.collect()
}

/// The directory for all sessions, next to the statistics.
fn sessions_dir() -> PathBuf {
    default_stats_path().with_file_name("sessions")
}

/// Removes what is known about sessions that have not been used for a long time.
fn forget_old_sessions(dir: &Path) {
    let Some(limit) = SystemTime::now().checked_sub(KEEP_SESSIONS) else {
        return;
    };
    for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
        let written = entry.metadata().and_then(|metadata| metadata.modified());
        if written.is_ok_and(|written| written < limit) {
            let _ = fs::remove_file(entry.path());
        }
    }
}

/// Notes that the user sent a message, which is when the work begins that has to be checked, and
/// starts the server that it will probably need. `dirs` are the directories that the session works in.
pub(crate) async fn begin_turn(event: &Value, dirs: Vec<PathBuf>) -> Result<()> {
    if let Some(session) = Session::of(event) {
        let mut state = session.load();
        // Otherwise the last turn was interrupted, and errors may be left that Claude has caused.
        if session.changes_so_far().1.is_empty() {
            forget_errors(&session)?;
        }
        state.begin_turn(now_unix_ms());
        session.save(&state)?;
        forget_old_sessions(&sessions_dir());
        let message = event["prompt"].as_str().unwrap_or_default().to_string();
        warm::prepare(dirs, state.last_changed, message).await;
    }
    Ok(())
}

/// Checks what was changed since the user sent a message, and returns the answer to the `Stop` event,
/// unless there is nothing to say. `dirs` are the directories that the session works in.
pub(crate) async fn review(
    event: &Value,
    dirs: &[PathBuf],
    max_wait: Duration,
) -> Result<Option<Value>> {
    let started = Instant::now();
    let Some(session) = Session::of(event) else {
        return Ok(None);
    };
    // What they leave behind is checked once they are done, which wakes Claude up again.
    if is_being_edited(event) {
        return Ok(None);
    }
    let mut state = session.load();
    if event["stop_hook_active"] != true {
        state.begin_attempts();
    }

    let mut roots: Vec<PathBuf> = Vec::new();
    for dir in dirs {
        if let Ok(root) = resolve_workspace_root(dir) {
            if !roots.contains(&root) {
                roots.push(root);
            }
        }
    }
    let begun = now_unix_ms();
    let changed = {
        let since = state.reported_at.or(state.turn_started);
        let mut changed = session.take_edits();
        let (roots, dirs) = (roots.clone(), dirs.to_vec());
        spawn_blocking(move || {
            changed.extend(written_files(&changed, &roots, &dirs, since));
            changed.retain(|file| roots.iter().any(|root| file.starts_with(root)));
            changed
        })
        .await
        .map_err(std::io::Error::from)?
    };

    let mut old = 0;
    let decision = if state.needs_check(changed) {
        let limit = max_wait.saturating_sub(ANSWER_TIME).max(ANSWER_TIME);
        let mut found = check_changes(&state.pending, &roots, started + limit).await;
        old = known_errors(&session).take_from(&mut found.errors);
        let first = state.pending.first().map(PathBuf::as_path);
        record_for_client("hook", first, started.elapsed(), 0, CLIENT);
        let covers = |uri: &str| is_one_of(uri, &found.files);
        state.decide(found.errors, covers, found.is_cut, found.gap, begun)
    } else {
        state.decide_unchanged()
    };
    let decision = match decision {
        Decision::Finish if old > 0 => {
            let message = format!(
                "callwake: {} in files that Claude changed or that depend on them {} there before.",
                count_errors(old),
                if old == 1 { "was" } else { "were" }
            );
            if state.explained.insert(message.clone()) {
                Decision::Tell(message)
            } else {
                Decision::Finish
            }
        }
        decision => decision,
    };
    // Without a memory of it, the same errors would hold Claude back again and again.
    session.save(&state)?;
    let cwd = dirs.first().map(PathBuf::as_path);
    Ok(match decision {
        Decision::Finish => None,
        Decision::Tell(message) => Some(json!({ "systemMessage": shorten(&message).trim_end() })),
        Decision::HoldBack(errors) => Some(json!({
            "decision": "block",
            "reason": format_errors(&errors, old, cwd),
        })),
    })
}

/// Tells whether other agents work in the background.
fn is_being_edited(event: &Value) -> bool {
    let tasks = event["background_tasks"].as_array();
    tasks.into_iter().flatten().any(|task| {
        let kind = task["type"].as_str();
        kind.is_some_and(|kind| EDITING_TASKS.contains(&kind))
    })
}

/// Returns the source files that were written `since` then in the projects of the `edited` files and
/// of `dirs`, by whatever means.
pub(crate) fn written_files(
    edited: &BTreeSet<PathBuf>,
    roots: &[PathBuf],
    dirs: &[PathBuf],
    since: Option<u64>,
) -> Vec<PathBuf> {
    let Some(since) = since else {
        return Vec::new();
    };
    let since = UNIX_EPOCH + Duration::from_millis(since);
    let mut projects: BTreeSet<(PathBuf, &PathBuf)> = BTreeSet::new();
    for root in roots {
        let edited = edited.iter().filter(|file| file.starts_with(root));
        projects.extend(edited.map(|file| (project_dir(file, root), root)));
        // A directory full of projects is not searched, because that takes long and says little.
        let is_project = has_any_manifest(root) || enclosing_checkout(root).is_some();
        if is_project && dirs.iter().any(|dir| is_in(dir, root)) {
            projects.insert((root.clone(), root));
        }
    }
    let files: BTreeSet<PathBuf> = projects
        .iter()
        .flat_map(|(project, root)| source_files_written_since(project, root, since))
        .collect();
    let new = files.difference(edited).count();
    if new > MAX_WRITTEN_FILES {
        return Vec::new();
    }
    files.into_iter().collect()
}

fn is_in(dir: &Path, root: &Path) -> bool {
    fs::canonicalize(dir).is_ok_and(|dir| dir.starts_with(root))
}

/// What a check of the changed files and those that depend on them has shown.
#[derive(Default)]
struct Found {
    errors: Vec<DiagnosticItem>,
    /// There are more errors than these.
    is_cut: bool,
    /// Why not everything was checked.
    gap: Option<String>,
    /// All files that were to be checked.
    files: BTreeSet<PathBuf>,
}

async fn check_changes(pending: &BTreeSet<PathBuf>, roots: &[PathBuf], until: Instant) -> Found {
    let backend = ToolBackend::cli();
    let mut found = Found::default();
    let mut left: Vec<PathBuf> = pending.iter().cloned().collect();
    for root in roots {
        let (files, others): (Vec<_>, Vec<_>) =
            left.into_iter().partition(|file| file.starts_with(root));
        left = others;
        if files.is_empty() {
            continue;
        }
        let limit = until.saturating_duration_since(Instant::now());
        let root = root.clone();
        let target = CheckTarget::of_changes(root, files);
        let Ok(target) = timeout(limit, target).await else {
            found.gap = Some("no answer in time".to_string());
            continue;
        };
        let Some(mut target) = target else {
            continue;
        };
        target.time_limit = until.saturating_duration_since(Instant::now());
        target.max_diagnostics = MAX_COMPARED;
        // The first request may start a server, which is not subject to the limit of the target.
        let check = timeout(
            target.time_limit + ANSWER_TIME / 2,
            execute_check_on(&backend, &target),
        );
        let summary = match check.await {
            Ok(Ok(summary)) => summary,
            Ok(Err(err)) => failed_check(None, &err),
            Err(_) => {
                let mut summary = DiagnosticsSummary::default();
                summary.set_verdict(Verdict::partial("no answer in time"));
                summary
            }
        };
        let files = target.units.into_iter().flat_map(|unit| unit.files);
        found.files.extend(files);
        if summary.status != CheckStatus::Complete {
            found.gap = short_reason(&summary);
        }
        found.is_cut |= summary.truncated_count > 0;
        found.errors.extend(summary.diagnostics);
    }
    // Compilers also report what is wrong in packages that have nothing to do with the change.
    let files = &found.files;
    found
        .errors
        .retain(|item| item.is_failure() && is_one_of(&item.uri, files));
    found
}

pub(crate) fn is_one_of(uri: &str, files: &BTreeSet<PathBuf>) -> bool {
    uri_to_path(uri).is_ok_and(|path| {
        // The server decides what it reports on, and could name a file on another computer.
        !leads_off_disk(&path, Path::new(""))
            && fs::canonicalize(&path).is_ok_and(|path| files.contains(&path))
    })
}

/// Tells Claude why it cannot finish yet. There are `old` errors more that it has not caused.
fn format_errors(errors: &[DiagnosticItem], old: usize, cwd: Option<&Path>) -> String {
    let mut text = format!(
        "[callwake] Not finished yet: {} in files that you changed or that depend on them.\n",
        count_errors(errors.len())
    );
    let mut errors: Vec<&DiagnosticItem> = errors.iter().collect();
    errors.sort_by(|a, b| (&a.uri, a.range.start).cmp(&(&b.uri, b.range.start)));
    let more = errors.len().saturating_sub(MAX_LISTED);
    let mut last = None;
    for item in errors.into_iter().take(MAX_LISTED) {
        if last != Some(&item.uri) {
            last = Some(&item.uri);
            let path = uri_to_path(&item.uri).unwrap_or_else(|_| PathBuf::from(&item.uri));
            text.push_str(&format!("{}\n", format_path_display(&path, cwd)));
        }
        let start = item.range.start;
        let message = single_line(&item.message);
        let (line, column) = (start.line + 1, start.character + 1);
        text.push_str(&format!("  L{line}:{column} {message}\n"));
    }
    if more > 0 {
        text.push_str(&format!("...and {more} more\n"));
    }
    if old > 0 {
        text.push_str(&format!("{old} more, not listed, were there before.\n"));
    }
    let mut text = shorten(&text);
    text.push_str(
        "Fix them before you finish. If one was there before your change and is not part of the \
         task, leave it, say so to the user and finish.",
    );
    text
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lsp::diagnostics::DiagnosticSeverity;
    use crate::lsp::encoding::{Position, Range};

    fn error(file: &str, message: &str) -> DiagnosticItem {
        let position = |character| Position { line: 3, character };
        DiagnosticItem {
            uri: format!("file:///repo/{file}"),
            range: Range {
                start: position(1),
                end: position(2),
            },
            severity: DiagnosticSeverity::Error,
            code: Some("2554".to_string()),
            source: None,
            message: message.to_string(),
        }
    }

    fn files(names: &[&str]) -> BTreeSet<PathBuf> {
        names.iter().map(PathBuf::from).collect()
    }

    /// Lets `state` decide on `errors` after a check that covered all files.
    fn decide(state: &mut State, errors: &[DiagnosticItem]) -> Decision {
        state.decide(errors.to_vec(), |_| true, false, None, 5)
    }

    #[test]
    fn errors_hold_back_until_they_are_fixed() {
        let mut state = State::default();
        assert!(!state.needs_check(files(&[])));
        assert_eq!(state.decide_unchanged(), Decision::Finish);

        let errors = [error("a.ts", "wrong"), error("b.ts", "wrong")];
        assert!(state.needs_check(files(&["a.ts"])));
        let held = decide(&mut state, &errors);
        assert_eq!(held, Decision::HoldBack(errors.to_vec()));
        assert_eq!(state.reported_at, Some(5));

        // The file whose dependents are broken still counts after an edit of another one.
        assert!(state.needs_check(files(&["b.ts"])));
        assert_eq!(state.pending, files(&["a.ts", "b.ts"]));
        assert_eq!(decide(&mut state, &[]), Decision::Finish);
        assert_eq!(
            state,
            State {
                last_changed: Some(PathBuf::from("b.ts")),
                attempts: 1,
                ..State::default()
            }
        );
    }

    #[test]
    fn errors_that_claude_leaves_do_not_hold_it_back_again() {
        let mut state = State::default();
        let old = error("a.ts", "old");
        state.needs_check(files(&["a.ts"]));
        decide(&mut state, std::slice::from_ref(&old));
        assert!(!state.needs_check(files(&[])));
        let Decision::Tell(message) = state.decide_unchanged() else {
            panic!("the user has to know about it");
        };
        assert!(message.contains("1 error in files"), "{message}");

        // The next message of the user.
        state.begin_turn(9);
        assert!(!state.needs_check(files(&[])));
        assert_eq!(state.decide_unchanged(), Decision::Finish);
        assert!(state.needs_check(files(&["a.ts"])));
        assert_eq!(
            decide(&mut state, std::slice::from_ref(&old)),
            Decision::Finish
        );
        let new = error("a.ts", "new");
        assert_eq!(
            decide(&mut state, &[old.clone(), new.clone()]),
            Decision::HoldBack(vec![new])
        );

        // Fixed, and back again later.
        assert_eq!(decide(&mut state, &[]), Decision::Finish);
        assert_eq!(
            decide(&mut state, std::slice::from_ref(&old)),
            Decision::HoldBack(vec![old])
        );
    }

    #[test]
    fn accepted_errors_are_kept_while_nobody_looks_at_them() {
        let old = error("a.ts", "old");
        let mut state = State::default();
        state.accepted.insert(Problem::of(&old));
        state.decide(Vec::new(), |uri| !uri.ends_with("a.ts"), false, None, 0);
        assert_eq!(state.accepted.len(), 1);
        // Not in the list, which has a limited length.
        state.decide(Vec::new(), |_| true, true, None, 0);
        assert_eq!(state.accepted.len(), 1);
        state.decide(Vec::new(), |_| true, false, None, 0);
        assert!(state.accepted.is_empty());
    }

    #[test]
    fn claude_is_not_held_back_forever() {
        let mut state = State::default();
        for attempt in 0..MAX_ATTEMPTS {
            assert!(state.needs_check(files(&["a.ts"])));
            let errors = [error("a.ts", &format!("error {attempt}"))];
            assert_eq!(
                decide(&mut state, &errors),
                Decision::HoldBack(errors.to_vec())
            );
        }
        let last = [error("a.ts", "one more")];
        assert!(matches!(decide(&mut state, &last), Decision::Tell(_)));
        assert!(state.pending.is_empty());
    }

    #[test]
    fn user_is_told_once_why_something_was_not_checked() {
        let mut state = State::default();
        let mut decide = |gap: &str| state.decide(vec![], |_| true, false, Some(gap.into()), 0);
        let Decision::Tell(message) = decide("gopls is not installed") else {
            panic!("the user has to know about it");
        };
        assert!(message.ends_with("checked: gopls is not installed"));
        assert_eq!(decide("gopls is not installed"), Decision::Finish);
        assert!(matches!(decide("no answer in time"), Decision::Tell(_)));
    }

    #[test]
    fn edits_and_state_are_kept_between_the_events() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("sessions");
        assert!(Session::in_dir(&dir, "").is_none());
        // Not a path, whatever it looks like.
        let session = Session::in_dir(&dir, "../../abc").unwrap();
        assert_eq!(session.state.parent(), Some(dir.as_path()));
        assert_eq!(session.load(), State::default());
        assert!(session.take_edits().is_empty());

        let file = tmp.path().join("a b.ts");
        fs::write(&file, "").unwrap();
        session.record_edit(&file).unwrap();
        session.record_edit(&file).unwrap();
        assert!(session.record_edit(&tmp.path().join("gone.ts")).is_err());
        let expected = BTreeSet::from([fs::canonicalize(&file).unwrap()]);
        assert_eq!(session.take_edits(), expected);
        assert!(session.take_edits().is_empty());

        let mut state = State::default();
        state.begin_turn(7);
        state.accepted.insert(Problem::of(&error("a.ts", "old")));
        session.save(&state).unwrap();
        assert_eq!(session.load(), state);
        let other = Session::in_dir(&dir, "other").unwrap();
        assert_eq!(other.load(), State::default());

        forget_old_sessions(&dir);
        assert_eq!(session.load(), state);
        let old = SystemTime::now() - KEEP_SESSIONS - Duration::from_secs(60);
        let file = fs::File::options()
            .write(true)
            .open(&session.state)
            .unwrap();
        file.set_modified(old).unwrap();
        drop(file);
        forget_old_sessions(&dir);
        assert!(!session.state.exists());
    }

    #[test]
    fn agents_in_the_background_are_waited_for() {
        let event = |kind: &str| json!({ "background_tasks": [{ "id": "1", "type": kind }] });
        assert!(is_being_edited(&event("subagent")));
        assert!(!is_being_edited(&event("shell")));
        assert!(!is_being_edited(&json!({ "background_tasks": [] })));
        assert!(!is_being_edited(&json!({})));
    }

    #[test]
    fn errors_are_listed_by_file() {
        let errors = [
            error("b.ts", "second"),
            error("a.ts", "one\n  thing"),
            error("b.ts", "third"),
        ];
        let text = format_errors(&errors, 0, Some(Path::new("/repo")));
        let expected = "[callwake] Not finished yet: 3 errors in files that you changed or that \
                        depend on them.\n";
        assert!(text.starts_with(expected), "{text}");
        assert_eq!(text.matches("b.ts\n").count(), 1, "{text}");
        assert!(text.contains("a.ts\n  L4:2 one thing\n"), "{text}");
        assert!(
            text.contains("b.ts\n  L4:2 second\n  L4:2 third\nFix"),
            "{text}"
        );
        let text = format_errors(&errors, 2, None);
        assert!(
            text.contains("\n2 more, not listed, were there before.\nFix"),
            "{text}"
        );
    }
}
