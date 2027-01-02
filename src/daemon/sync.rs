use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::daemon::files::read_source_text;
use crate::daemon::listing::{Entry, Gone, Listing};
use crate::daemon::root::{
    has_name, is_in_tool_dir, is_linked_worktree, is_source_in_output, leads_off_disk,
    off_disk_error, Language,
};
use crate::error::{CallwakeError, Result};
use crate::lsp::encoding::Position;
use crate::lsp::profile::Refresh;
use crate::lsp::ruby::SORBET_CONFIG;
use crate::lsp::uri::path_to_uri;
use crate::lsp::{dart, php};

/// Default maximum number of documents kept open in one language server.
pub const DEFAULT_MAX_OPEN_DOCUMENTS: usize = 128;

/// Maximum number of distinct changed paths remembered between two requests.
pub const MAX_PENDING_WATCHED_PATHS: usize = 8192;

/// Longest wait for the operating system to report what was changed so far.
#[cfg(unix)]
const MARK_LIMIT: Duration = Duration::from_secs(1);

/// Number of [`Marks`] to wait for, one after the other. Shortly after it starts to watch, macOS may
/// report a new file some milliseconds before others that were changed earlier. Whatever is created
/// after that report comes after them.
#[cfg(unix)]
const MARKS_PER_WAIT: usize = if cfg!(target_os = "macos") { 2 } else { 1 };

/// Wait for the same without [`Marks`]. Linux reports at once.
#[cfg(unix)]
const UNMARKED_DELAY: Duration =
    Duration::from_millis(if cfg!(target_os = "macos") { 150 } else { 0 });

/// Identifies the content of a file.
///
/// The time of modification does not: some file systems only know full seconds, and tools restore
/// it. Together with an edit that keeps the size, a change would go unnoticed for good.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ContentId {
    hash: u64,
    size: usize,
}

impl ContentId {
    pub fn of(text: &str) -> Self {
        let mut hasher = DefaultHasher::new();
        text.hash(&mut hasher);
        Self {
            hash: hasher.finish(),
            size: text.len(),
        }
    }

    /// Returns `None` if there is no source text at `path`.
    pub fn of_file(path: &Path) -> Option<Self> {
        match read_source_text(path) {
            Ok(text) => Some(Self::of(&text)),
            // Different from anything that was read, and still different after most edits.
            Err(CallwakeError::FileTooLarge { .. }) => {
                let metadata = fs::metadata(path).ok()?;
                let mut hasher = DefaultHasher::new();
                metadata.modified().ok().hash(&mut hasher);
                Some(Self {
                    hash: hasher.finish(),
                    size: usize::try_from(metadata.len()).unwrap_or(usize::MAX),
                })
            }
            Err(_) => None,
        }
    }
}

/// LSP `FileChangeType` numeric codes for `workspace/didChangeWatchedFiles`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[repr(u8)]
pub enum FileChangeType {
    Created = 1,
    Changed = 2,
    Deleted = 3,
}

/// Normalized watched-file event forwarded to an active language server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WatchedFileEvent {
    pub path: PathBuf,
    pub uri: String,
    pub change_type: FileChangeType,
}

/// Snapshot of a tracked document's content and LSP document version.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileSnapshot {
    pub content: ContentId,
    /// Where that content ends.
    pub end: Position,
    pub version: i32,
    /// Diagnostics store revision observed just before this version was sent.
    pub push_baseline: u64,
    /// When this version was sent to the language server.
    pub sent_at: Instant,
}

/// Why a server gets a new version of a document.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cause {
    Edit,
    /// The content is the same. The new version makes the server look at other files again.
    OtherFiles,
    EditAndOtherFiles,
}

/// Action required to bring a language server's view of a file up to date with disk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SyncAction {
    Open {
        uri: String,
        language_id: String,
        version: i32,
        text: String,
    },
    Change {
        uri: String,
        version: i32,
        /// Where the content ends that `text` replaces.
        replaced_end: Position,
        text: String,
        cause: Cause,
    },
    Unchanged {
        uri: String,
        version: i32,
    },
}

/// A computed `SyncAction` plus what to record once it has been sent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingSync {
    pub action: SyncAction,
    path: PathBuf,
    content: ContentId,
    end: Position,
    /// When the file was read.
    read_at: Instant,
}

impl PendingSync {
    /// Returns the file content if it was sent, or `None` when the document was unchanged.
    pub fn into_text(self) -> Option<String> {
        match self.action {
            SyncAction::Open { text, .. } | SyncAction::Change { text, .. } => Some(text),
            SyncAction::Unchanged { .. } => None,
        }
    }
}

#[derive(Debug)]
struct TrackedDocument {
    snapshot: FileSnapshot,
    /// Value of the change counter when this version was sent.
    seen_changes: u64,
    /// Value of the use counter when the document was last requested.
    last_used: u64,
    /// When the file was last read and had this content. `None` if the system has reported a change
    /// since then.
    read_at: Option<Instant>,
}

impl TrackedDocument {
    /// Returns true if the file has to be read again to know what it contained at `since`. Without
    /// that time, it always has to.
    fn may_differ(&self, since: Option<Instant>) -> bool {
        match (self.read_at, since) {
            (Some(read_at), Some(since)) => read_at < since,
            _ => true,
        }
    }
}

/// Tracks the content of open documents so the daemon emits `textDocument/didOpen` or
/// `textDocument/didChange` only when needed.
///
/// `diff_file` never changes the tracked state. Callers send the returned action and
/// then `commit` it, so content the server never received is not recorded as synced.
///
/// At most `max_open` documents should stay open. Before opening another one, callers
/// close and `forget` the documents returned by `excess_documents`.
#[derive(Debug)]
pub struct DocumentSyncState {
    documents: HashMap<PathBuf, TrackedDocument>,
    max_open: usize,
    /// What the server needs to report on an open document again after others have changed.
    refresh: Refresh,
    uses: u64,
    /// Number of times the server was told about changes of other files.
    changes: u64,
    /// What that number was when it last got a document or another version of one.
    changes_sent: u64,
    /// How many of these may affect diagnostics.
    edits: u64,
    /// Changed files that are not open and that the server has not read again yet.
    unread: BTreeSet<PathBuf>,
    /// The document that was opened before all others.
    first: Option<PathBuf>,
}

impl Default for DocumentSyncState {
    fn default() -> Self {
        Self::with_max_open(DEFAULT_MAX_OPEN_DOCUMENTS, Refresh::default())
    }
}

impl DocumentSyncState {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_max_open(max_open: usize, refresh: Refresh) -> Self {
        Self {
            documents: HashMap::new(),
            max_open: max_open.max(1),
            refresh,
            uses: 0,
            changes: 0,
            changes_sent: 0,
            edits: 0,
            unread: BTreeSet::new(),
            first: None,
        }
    }

    /// Computes whether `path` needs `didOpen`, `didChange`, or is already synced.
    ///
    /// The file is read once: new content travels in the returned action.
    pub fn diff_file(&self, path: &Path, language: Language) -> Result<PendingSync> {
        if leads_off_disk(path, path) {
            return Err(off_disk_error(path));
        }
        let path = fs::canonicalize(path)?;
        let read_at = Instant::now();
        let text = read_source_text(&path)?;
        let content = ContentId::of(&text);
        let end = Position::end_of(&text);
        let uri = path_to_uri(&path)?;

        // Most servers only report on a new version of a document for certain. Without one, there is
        // no telling their old report from one that takes other files into account.
        let outdated = match self.refresh {
            Refresh::Nothing => false,
            Refresh::NewVersionOfAny => self.changes_sent < self.changes && self.is_outdated(&path),
            Refresh::NewVersion | Refresh::Reopen => self.is_outdated(&path),
        };
        let action = match self.documents.get(&path).map(|doc| doc.snapshot) {
            Some(prev) if prev.content == content && !outdated => SyncAction::Unchanged {
                uri,
                version: prev.version,
            },
            Some(prev) => SyncAction::Change {
                uri,
                version: prev.version.saturating_add(1),
                replaced_end: prev.end,
                text,
                cause: match (prev.content == content, self.is_outdated(&path)) {
                    (true, _) => Cause::OtherFiles,
                    (false, true) => Cause::EditAndOtherFiles,
                    (false, false) => Cause::Edit,
                },
            },
            None => SyncAction::Open {
                uri,
                language_id: language.lsp_language_id(&path).to_string(),
                version: 1,
                text,
            },
        };

        Ok(PendingSync {
            action,
            path,
            content,
            end,
            read_at,
        })
    }

    /// Returns true if the document at `path` is open, and others have changed since it was sent.
    fn is_outdated(&self, path: &Path) -> bool {
        let document = self.documents.get(path);
        document.is_some_and(|doc| doc.seen_changes != self.changes)
    }

    /// Returns true if the document at `path` has to be closed first, so that the server looks at it
    /// again.
    pub fn has_to_reopen(&self, path: &Path) -> bool {
        self.refresh == Refresh::Reopen && self.is_outdated(path)
    }

    /// Records `pending` after its action was delivered and returns the current snapshot.
    /// `push_baseline` is the diagnostics store revision read before sending.
    pub fn commit(&mut self, pending: &PendingSync, push_baseline: u64) -> FileSnapshot {
        self.uses += 1;
        self.first.get_or_insert_with(|| pending.path.clone());
        let version = match pending.action {
            SyncAction::Open { version, .. } | SyncAction::Change { version, .. } => version,
            SyncAction::Unchanged { version, .. } => {
                if let Some(existing) = self.documents.get_mut(&pending.path) {
                    existing.last_used = self.uses;
                    existing.read_at = Some(pending.read_at);
                    return existing.snapshot;
                }
                version
            }
        };
        self.changes_sent = self.changes;
        let snapshot = FileSnapshot {
            content: pending.content,
            end: pending.end,
            version,
            push_baseline,
            sent_at: Instant::now(),
        };
        let document = TrackedDocument {
            snapshot,
            seen_changes: self.changes,
            last_used: self.uses,
            read_at: Some(pending.read_at),
        };
        self.documents.insert(pending.path.clone(), document);
        snapshot
    }

    /// Records that the server was told about a change of a file other than the requested one.
    pub fn note_change(&mut self) {
        self.changes += 1;
    }

    /// Like [`Self::note_change`] for a change that may affect the diagnostics of any file.
    pub fn note_edit(&mut self) {
        self.note_change();
        self.edits += 1;
    }

    /// Number of calls of [`Self::note_edit`].
    pub fn edits(&self) -> u64 {
        self.edits
    }

    /// Returns true if the server has never got another document than the one at `path` before it.
    pub fn is_first(&self, path: &Path) -> bool {
        self.first.as_deref().is_none_or(|first| first == path)
    }

    /// Remembers that the server has to read the file at `path` again.
    pub fn note_unread(&mut self, path: PathBuf) {
        self.unread.insert(path);
    }

    /// Returns true if the server may work with old content of files that are not open.
    pub fn has_unread(&self) -> bool {
        !self.unread.is_empty()
    }

    /// Returns the files for the server to read again. Open documents are left out, because their
    /// content is sent.
    pub fn unread_files(&mut self) -> Vec<PathBuf> {
        let documents = &self.documents;
        self.unread.retain(|path| !documents.contains_key(path));
        self.unread.iter().cloned().collect()
    }

    /// Records that the server has read the file at `path`.
    pub fn note_read(&mut self, path: &Path) {
        self.unread.remove(path);
    }

    /// Returns the open documents other than `requested` with the content the server has. Those whose
    /// files were read after `since` are left out.
    pub fn other_documents(
        &self,
        requested: &Path,
        since: Option<Instant>,
    ) -> Vec<(PathBuf, ContentId)> {
        self.documents
            .iter()
            .filter(|(path, doc)| *path != requested && doc.may_differ(since))
            .map(|(path, doc)| (path.clone(), doc.snapshot.content))
            .collect()
    }

    /// Records that the files of `documents` still had that content at `read_at`.
    pub fn note_same(&mut self, documents: &[(PathBuf, ContentId)], read_at: Instant) {
        for (path, content) in documents {
            if let Some(doc) = self.documents.get_mut(path) {
                if doc.snapshot.content == *content {
                    doc.read_at = Some(read_at);
                }
            }
        }
    }

    /// Records that the system has reported a change of the file at `path`.
    pub fn note_event(&mut self, path: &Path) {
        if let Some(doc) = self.documents.get_mut(path) {
            doc.read_at = None;
        }
    }

    /// Returns true if the server has the content of the file at `path` as an open document.
    pub fn is_synced(&self, path: &Path) -> bool {
        self.documents
            .get(path)
            .is_some_and(|doc| ContentId::of_file(path) == Some(doc.snapshot.content))
    }

    /// Returns true if nothing was sent for the document at `path` since `snapshot`, and its file
    /// still has that content.
    pub fn is_current(&self, path: &Path, snapshot: &FileSnapshot) -> bool {
        // Another request may have synced a later edit, which this one knows nothing about.
        let is_latest = self
            .documents
            .get(path)
            .is_some_and(|doc| doc.snapshot == *snapshot);
        is_latest && self.is_synced(path)
    }

    /// Returns the least recently used documents to close so that `pending` can be sent
    /// without exceeding the limit. Empty unless `pending` opens a document.
    pub fn excess_documents(&self, pending: &PendingSync) -> Vec<PathBuf> {
        if !matches!(pending.action, SyncAction::Open { .. }) {
            return Vec::new();
        }
        let excess = (self.documents.len() + 1).saturating_sub(self.max_open);
        if excess == 0 {
            return Vec::new();
        }
        let mut by_use: Vec<_> = self
            .documents
            .iter()
            .map(|(path, doc)| (doc.last_used, path))
            .collect();
        by_use.sort_unstable();
        by_use
            .into_iter()
            .take(excess)
            .map(|(_, path)| path.clone())
            .collect()
    }

    /// Returns tracked documents that no longer exist on disk. This includes those that a link has
    /// replaced since, which may lead out of the workspace. Files that were read after `since` were
    /// still there.
    pub fn deleted_files(&self, since: Option<Instant>) -> Vec<PathBuf> {
        let is_deleted = |path: &Path| {
            leads_off_disk(path, path)
                || match fs::canonicalize(path) {
                    Ok(current) => current != path,
                    Err(err) => err.kind() == std::io::ErrorKind::NotFound,
                }
        };
        self.documents
            .iter()
            .filter(|(path, doc)| doc.may_differ(since) && is_deleted(path))
            .map(|(path, _)| path.clone())
            .collect()
    }

    /// Stops tracking `path`, so a later sync opens it again.
    pub fn forget(&mut self, path: &Path) {
        self.documents.remove(path);
    }

    #[cfg(test)]
    fn tracked_count(&self) -> usize {
        self.documents.len()
    }
}

/// Returns the files that no longer have the given content. Reads all of them.
pub fn changed_files(files: Vec<(PathBuf, ContentId)>) -> Vec<PathBuf> {
    files
        .into_iter()
        .filter(|(path, content)| ContentId::of_file(path) != Some(*content))
        .map(|(path, _)| path)
        .collect()
}

/// Bounded set of changed paths, keeping one net change per path.
#[derive(Debug)]
struct PendingChanges {
    by_path: BTreeMap<PathBuf, NetChange>,
    capacity: usize,
    /// Why not all changes are known, if that is so.
    overflowed: Option<&'static str>,
}

#[derive(Debug, Clone, Copy)]
struct NetChange {
    /// The first event was a creation, so the path is new since the last drain.
    is_new: bool,
    /// The latest event was a deletion, or there was nothing at the path when it was looked at.
    is_gone: bool,
    /// The latest event was a deletion.
    is_end_reported: bool,
}

impl NetChange {
    fn change_type(self) -> FileChangeType {
        match (self.is_new, self.is_gone) {
            // Reported even for a new path: some platforms announce replacing an existing
            // file as a creation, and deleting an unknown file is harmless.
            (_, true) => FileChangeType::Deleted,
            (true, false) => FileChangeType::Created,
            (false, false) => FileChangeType::Changed,
        }
    }
}

impl PendingChanges {
    fn new(capacity: usize) -> Self {
        Self {
            by_path: BTreeMap::new(),
            capacity,
            overflowed: None,
        }
    }

    fn record(&mut self, path: PathBuf, change_type: FileChangeType) {
        if self.overflowed.is_some() {
            return;
        }
        let is_gone = change_type == FileChangeType::Deleted;
        if let Some(change) = self.by_path.get_mut(&path) {
            change.is_gone = is_gone;
            change.is_end_reported = is_gone;
        } else if self.by_path.len() < self.capacity {
            let change = NetChange {
                is_new: change_type == FileChangeType::Created,
                is_gone,
                is_end_reported: is_gone,
            };
            self.by_path.insert(path, change);
        } else {
            self.overflow("too many files changed to report them one by one");
        }
    }

    /// Like [`Self::record`] for a path that there is nothing at anymore, although its end was not
    /// reported, or was before. Nobody may hear of it again, so the disk has the last word.
    fn record_missing(&mut self, path: PathBuf, change_type: FileChangeType) {
        self.record(path.clone(), change_type);
        if let Some(change) = self.by_path.get_mut(&path) {
            change.is_gone = true;
        }
    }

    fn is_gone(&self, path: &Path) -> bool {
        self.by_path.get(path).is_some_and(|change| change.is_gone)
    }

    fn is_end_reported(&self, path: &Path) -> bool {
        let change = self.by_path.get(path);
        change.is_some_and(|change| change.is_end_reported)
    }

    /// Records why some changes are not known.
    fn overflow(&mut self, reason: &'static str) {
        // An incomplete list is useless, so do not keep the memory either.
        self.overflowed.get_or_insert(reason);
        self.by_path = BTreeMap::new();
    }
}

/// Something that happened in a watched directory, as far as the operating system tells.
#[derive(Debug, PartialEq, Eq)]
pub enum DirectoryChange {
    /// Created, or moved here from elsewhere.
    Created(PathBuf),
    /// Like `Created` for what is known not to be a directory.
    FileCreated(PathBuf),
    Changed(PathBuf),
    /// Deleted or moved away. If it was a directory, nothing is said about what was in it.
    Gone(PathBuf),
    /// Like `Gone` for what is known not to be a directory.
    FileGone(PathBuf),
    /// Changes were not reported, or will not be from now on.
    Lost,
}

/// How long the answer to whether a directory is a linked worktree is reused.
const WORKTREE_CACHE_AGE: Duration = Duration::from_secs(1);

/// Number of files and directories above which the rest of a workspace is not listed. If anything
/// there is deleted, the language server has to load the workspace again.
const MAX_LISTED_PATHS: usize = 500_000;

/// Turns the changes in `root` into pending changes of files.
struct ChangeRecorder {
    root: PathBuf,
    pending: Arc<Mutex<PendingChanges>>,
    listing: Arc<Mutex<Listing>>,
    /// Set if new directories are not watched from the start, so that nobody hears of what is
    /// created in them before. Waits until those reported so far are watched.
    await_watches: Option<Box<dyn Fn() + Send>>,
    /// Tells `root` from another directory that took its place.
    root_id: Option<(u64, u64)>,
    /// The latest path that was gone, unless something was created since.
    last_gone: Option<PathBuf>,
    worktrees: HashMap<PathBuf, bool>,
    worktrees_read_at: Instant,
}

impl ChangeRecorder {
    fn on_change(&mut self, change: DirectoryChange) {
        match change {
            // Some platforms still report that it was created just before it was watched.
            DirectoryChange::Created(path) | DirectoryChange::Changed(path)
                if path == self.root =>
            {
                if self.root_id.is_none() || directory_id(&path) != self.root_id {
                    lock(&self.pending).overflow("the project directory was replaced");
                }
            }
            DirectoryChange::Created(path) => self.on_created(path, false),
            DirectoryChange::FileCreated(path) => self.on_created(path, true),
            DirectoryChange::Changed(path) => {
                if self.is_foreign(&path) || is_output(&self.root, &path) {
                    return;
                }
                let is_missing = is_missing(&path);
                let mut pending = lock(&self.pending);
                if !is_missing {
                    pending.record(path, FileChangeType::Changed);
                // macOS sums up what happened to a file, and says last that it was modified.
                } else if self.last_gone.as_ref() != Some(&path) && !pending.is_gone(&path) {
                    pending.record_missing(path, FileChangeType::Changed);
                }
            }
            DirectoryChange::Gone(path) => self.on_gone(path, false),
            DirectoryChange::FileGone(path) => {
                self.on_gone(path.clone(), true);
                // macOS may say so along with its creation, whichever was first.
                if fs::symlink_metadata(&path).is_ok() {
                    self.on_created(path, true);
                }
            }
            DirectoryChange::Lost => {
                lock(&self.pending).overflow("the operating system did not report all changes");
            }
        }
    }

    fn on_created(&mut self, path: PathBuf, is_file: bool) {
        self.last_gone = None;
        if self.is_foreign(&path) {
            return;
        }
        // Whether all that ever happened in a new directory is reported.
        let is_complete = self.await_watches.is_none();
        match fs::symlink_metadata(&path).map(|found| found.file_type()) {
            Ok(kind) if !kind.is_dir() => {
                let entry = entry_for(&self.root, &path, kind);
                lock(&self.listing).add(&path, entry);
            }
            Ok(_) => {
                if let Some(await_watches) = &self.await_watches {
                    await_watches();
                }
                // The files in a directory that was moved here are not reported on their own.
                let pending = &self.pending;
                let found = Found::New { is_complete };
                list_below(&self.root, &self.listing, &path, found, |file| {
                    let mut pending = lock(pending);
                    pending.record(file, FileChangeType::Created);
                    pending.overflowed.is_none()
                });
            }
            // Gone again, maybe with the directory it is in. The end of that will be reported, but
            // not that of the file.
            Err(_) => {
                if lock(&self.listing).is_in_ignored(&path) {
                    return;
                }
                let is_below_gone = self.is_below_gone(&path);
                let mut listing = lock(&self.listing);
                if is_below_gone {
                    // Adding it would bring back the directory as one that is not fully known.
                } else if is_output(&self.root, &path) {
                    listing.add_unseen_dir(&path, is_file || is_complete);
                } else {
                    listing.add_unseen(&path, is_file || is_complete);
                }
            }
        }
        if is_output(&self.root, &path) {
            return;
        }
        if is_missing(&path) {
            lock(&self.pending).record_missing(path, FileChangeType::Created);
        } else {
            lock(&self.pending).record(path, FileChangeType::Created);
        }
    }

    fn on_gone(&mut self, path: PathBuf, is_file: bool) {
        if self.is_foreign(&path) {
            return;
        }
        let gone = if is_file {
            lock(&self.listing).remove_file(&path)
        } else {
            lock(&self.listing).remove(&path)
        };
        let is_repeated = self.last_gone.as_ref() == Some(&path);
        let is_below_gone = gone == Gone::Unheard && self.is_below_gone(&path);
        self.last_gone = Some(path.clone());
        let mut pending = lock(&self.pending);
        match gone {
            Gone::Ignored => return,
            Gone::Known(files) => {
                for file in files {
                    pending.record(file, FileChangeType::Deleted);
                }
            }
            // Some platforms report the end of a directory twice.
            Gone::Unheard if is_repeated || is_below_gone || pending.is_end_reported(&path) => {}
            Gone::Unheard | Gone::Unknown => {
                pending.overflow("a directory is gone, and it is not known what was in it");
            }
        }
        if !is_output(&self.root, &path) {
            pending.record(path, FileChangeType::Deleted);
        }
    }

    /// Returns true if the directory that contained `path` is gone as well and nothing is known of
    /// it. Then the end of that one decides, which was reported before, as macOS sometimes does, or
    /// will be.
    fn is_below_gone(&self, path: &Path) -> bool {
        path.parent().is_some_and(|dir| {
            let is_known = lock(&self.listing).has_dir(dir);
            !is_known && is_missing(dir)
        })
    }

    /// Returns true for what belongs to dependencies, tools or another worktree.
    fn is_foreign(&mut self, path: &Path) -> bool {
        if is_in_ignored_dir(&self.root, path) {
            return true;
        }
        if self.worktrees_read_at.elapsed() > WORKTREE_CACHE_AGE {
            self.worktrees.clear();
            self.worktrees_read_at = Instant::now();
        }
        let (root, worktrees, listing) = (&self.root, &mut self.worktrees, &self.listing);
        path.ancestors().take_while(|dir| dir != root).any(|dir| {
            if let Some(known) = worktrees.get(dir) {
                return *known;
            }
            let is_worktree = is_linked_worktree(dir);
            if is_worktree {
                // Its files are of no concern even while it is being deleted, `.git` first.
                lock(listing).ignore(dir);
            }
            // Files are not asked about again, and there are many of them.
            if dir != path {
                worktrees.insert(dir.to_path_buf(), is_worktree);
            }
            is_worktree
        })
    }
}

/// Returns true if there is nothing at `path`, and false if that cannot be told.
fn is_missing(path: &Path) -> bool {
    use std::io::ErrorKind::{NotADirectory, NotFound};

    let found = fs::symlink_metadata(path);
    found.is_err_and(|err| matches!(err.kind(), NotFound | NotADirectory))
}

/// Identifies a directory independently of its name.
#[cfg(unix)]
fn directory_id(path: &Path) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;

    let found = fs::symlink_metadata(path).ok()?;
    Some((found.dev(), found.ino()))
}

/// Windows does not report changes of the watched directory itself, which cannot be replaced.
#[cfg(windows)]
fn directory_id(_: &Path) -> Option<(u64, u64)> {
    Some((0, 0))
}

/// Why a directory is listed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Found {
    /// The workspace is watched from now on.
    AtStart,
    /// It was created or moved here. `is_complete` if everything that happened in it is reported.
    New { is_complete: bool },
}

/// Lists `start` and everything below it, and calls `on_file` for the files that matter until it
/// returns false.
fn list_below(
    root: &Path,
    listing: &Mutex<Listing>,
    start: &Path,
    found: Found,
    mut on_file: impl FnMut(PathBuf) -> bool,
) {
    let mut dirs = vec![start.to_path_buf()];
    lock(listing).add_dir(start);
    while let Some(dir) = dirs.pop() {
        if found == Found::AtStart && lock(listing).len() > MAX_LISTED_PATHS {
            return;
        }
        let entries = fs::read_dir(&dir).and_then(|entries| {
            entries
                .map(|entry| entry.and_then(|entry| Ok((entry.path(), entry.file_type()?))))
                .collect::<std::io::Result<Vec<_>>>()
        });
        let Ok(entries) = entries else {
            match found {
                Found::AtStart => {}
                // If it is gone again already, all that is known of it was reported.
                Found::New { is_complete: true } => lock(listing).mark_listed(&dir),
                // It may have been listed before, but not since it is watched.
                Found::New { is_complete: false } => lock(listing).add_unseen_dir(&dir, false),
            }
            continue;
        };
        let has_git_file = entries.iter().any(|(path, _)| path.ends_with(".git"));
        if dir != root && has_git_file && is_linked_worktree(&dir) {
            lock(listing).ignore(&dir);
            continue;
        }
        let entries: Vec<_> = entries
            .into_iter()
            .filter(|(path, _)| !is_in_ignored_dir(root, path))
            .map(|(path, kind)| {
                let entry = (!kind.is_dir()).then(|| entry_for(root, &path, kind));
                (path, entry)
            })
            .collect();
        {
            let mut listing = lock(listing);
            for (path, entry) in &entries {
                match entry {
                    Some(entry) => listing.add(path, *entry),
                    None => listing.add_dir(path),
                }
            }
            listing.mark_listed(&dir);
        }
        for (path, entry) in entries {
            match entry {
                None => dirs.push(path),
                Some(Entry::Ignored) => {}
                Some(Entry::File | Entry::Link) => {
                    if !on_file(path) {
                        return;
                    }
                }
            }
        }
    }
}

/// Returns how to list `path`, which is not a directory.
fn entry_for(root: &Path, path: &Path, kind: fs::FileType) -> Entry {
    if is_output(root, path) {
        Entry::Ignored
    } else if kind.is_symlink() && !leads_off_disk(path, root) && path.is_dir() {
        Entry::Link
    } else {
        Entry::File
    }
}

/// Filesystem watcher that collects LSP-compatible `WatchedFileEvent` items until the next request
/// forwards them.
///
/// Repeated changes of a path are merged, and the number of remembered paths is bounded,
/// so a workspace that nobody queries cannot accumulate events without limit.
pub struct WorkspaceWatcher {
    #[cfg(windows)]
    _source: crate::ipc::windows::DirectoryWatcher,
    #[cfg(unix)]
    _source: Arc<Mutex<notify::RecommendedWatcher>>,
    #[cfg(unix)]
    marks: Option<Arc<Marks>>,
    pending: Arc<Mutex<PendingChanges>>,
}

/// A directory of its own that is watched together with the workspace. The operating system reports
/// changes in order, so once it has reported a file in there, everything that was changed before that
/// file was created is known, with the exception of [`MARKS_PER_WAIT`]. On macOS, this can take a
/// tenth of a second and more.
#[cfg(unix)]
struct Marks {
    dir: PathBuf,
    sent: std::sync::atomic::AtomicU64,
    reached: tokio::sync::watch::Sender<u64>,
}

#[cfg(unix)]
impl Marks {
    /// Returns `None` if there is no place for them. On macOS, this has to be on the same disk as
    /// `root`, because only the changes of one disk are in order.
    fn for_workspace(root: &Path) -> Option<Self> {
        use std::os::unix::fs::{DirBuilderExt, MetadataExt};
        static CREATED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

        let number = CREATED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let name = format!("callwake-marks-{}-{number}", std::process::id());
        let parent = fs::canonicalize(std::env::temp_dir()).ok()?;
        let disk_of = |path: &Path| fs::metadata(path).ok().map(|metadata| metadata.dev());
        let is_ordered = !cfg!(target_os = "macos") || disk_of(&parent) == disk_of(root);
        if parent.starts_with(root) || !is_ordered {
            return None;
        }
        let dir = parent.join(name);
        // One that an earlier process has left behind is as good, if it is ours.
        let _ = fs::remove_dir_all(&dir);
        fs::DirBuilder::new().mode(0o700).create(&dir).ok()?;
        Some(Self {
            dir,
            sent: std::sync::atomic::AtomicU64::new(0),
            reached: tokio::sync::watch::Sender::new(0),
        })
    }

    /// Creates a mark and waits until it is reported, or [`MARK_LIMIT`] has passed.
    async fn await_next(&self) {
        let number = 1 + self.sent.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let mark = self.dir.join(number.to_string());
        let mut reached = self.reached.subscribe();
        if fs::write(&mark, "").is_ok() {
            // A later one of somebody else will do as well.
            let is_reached = reached.wait_for(|latest| *latest >= number);
            let _ = tokio::time::timeout(MARK_LIMIT, is_reached).await;
            let _ = fs::remove_file(&mark);
        } else {
            // The system may have deleted the directory because it was not used for days.
            tokio::time::sleep(UNMARKED_DELAY).await;
        }
    }

    /// Returns the number of the mark that an event at `path` is about.
    fn number_of(&self, path: &Path) -> Option<u64> {
        let name = path.strip_prefix(&self.dir).ok()?;
        name.to_str()?.parse().ok()
    }
}

#[cfg(unix)]
impl Drop for Marks {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

impl WorkspaceWatcher {
    /// Starts watching `root` recursively for file create/modify/delete events.
    pub fn watch(root: &Path) -> Result<Self> {
        Self::with_capacity(root, MAX_PENDING_WATCHED_PATHS)
    }

    fn with_capacity(root: &Path, capacity: usize) -> Result<Self> {
        let pending = Arc::new(Mutex::new(PendingChanges::new(capacity)));
        let listing = Arc::new(Mutex::new(Listing::default()));
        let recorder = ChangeRecorder {
            root: root.to_path_buf(),
            pending: Arc::clone(&pending),
            listing: Arc::clone(&listing),
            await_watches: None,
            root_id: directory_id(root),
            last_gone: None,
            worktrees: HashMap::new(),
            worktrees_read_at: Instant::now(),
        };
        #[cfg(unix)]
        let marks = Marks::for_workspace(root).map(Arc::new);
        #[cfg(unix)]
        let source = watch_directory(root, recorder, marks.clone());
        #[cfg(windows)]
        let source = watch_directory(root, recorder);
        let source = source
            .map_err(|e| CallwakeError::Protocol(format!("failed to watch workspace root: {e}")))?;
        // Only now, so that nothing can change unnoticed after it was listed.
        list_below(root, &listing, root, Found::AtStart, |_| true);
        Ok(Self {
            _source: source,
            #[cfg(unix)]
            marks,
            pending,
        })
    }

    /// Waits until all changes before now are known, as far as the system reports them in time.
    #[cfg(unix)]
    pub async fn catch_up(&self) {
        let Some(marks) = &self.marks else {
            return tokio::time::sleep(UNMARKED_DELAY).await;
        };
        for _ in 0..MARKS_PER_WAIT {
            marks.await_next().await;
        }
    }

    /// Takes the net change of every path touched since the last call, ordered by path.
    pub fn drain_pending(&self) -> Vec<WatchedFileEvent> {
        let changes = std::mem::take(&mut lock(&self.pending).by_path);
        changes
            .into_iter()
            .filter_map(|(path, change)| {
                Some(WatchedFileEvent {
                    uri: path_to_uri(&path).ok()?,
                    path,
                    change_type: change.change_type(),
                })
            })
            .collect()
    }

    /// Returns true if `is_wanted` returns true for what happened to any path since the last call of
    /// [`Self::drain_pending`].
    pub fn has_pending(&self, is_wanted: impl Fn(&Path, FileChangeType) -> bool) -> bool {
        let pending = lock(&self.pending);
        let mut changes = pending.by_path.iter();
        changes.any(|(path, change)| is_wanted(path, change.change_type()))
    }

    /// Returns the source and configuration files that changed since the last call of
    /// [`Self::drain_pending`]. Other files, such as logs, do not affect any diagnostics.
    pub fn relevant_changes(&self, language: Language) -> Vec<PathBuf> {
        lock(&self.pending)
            .by_path
            .keys()
            .filter(|path| is_relevant(path, language))
            .cloned()
            .collect()
    }

    /// Returns a reason once it is not known what changed: more paths than can be remembered, or some
    /// that the operating system did not report. The language server can then no longer be told and
    /// has to load the workspace again.
    pub fn overflowed(&self) -> Option<&'static str> {
        lock(&self.pending).overflowed
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    // Every update leaves the contents consistent, so a panic elsewhere does not matter.
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(windows)]
fn watch_directory(
    root: &Path,
    mut recorder: ChangeRecorder,
) -> std::io::Result<crate::ipc::windows::DirectoryWatcher> {
    crate::ipc::windows::DirectoryWatcher::watch(root, move |change| recorder.on_change(change))
}

#[cfg(unix)]
fn watch_directory(
    root: &Path,
    mut recorder: ChangeRecorder,
    marks: Option<Arc<Marks>>,
) -> notify::Result<Arc<Mutex<notify::RecommendedWatcher>>> {
    use notify::Watcher;

    enum Message {
        Change(DirectoryChange),
        Mark(u64),
    }

    let (sender, changes) = std::sync::mpsc::sync_channel(MAX_PENDING_WATCHED_PATHS);
    let (pending, watched) = (Arc::clone(&recorder.pending), root.to_path_buf());
    let known_marks = marks.clone();
    let watcher = notify::recommended_watcher(move |event: notify::Result<notify::Event>| {
        let mark = known_marks.as_ref().zip(event.as_ref().ok());
        let mark = mark.and_then(|(marks, event)| {
            let mut paths = event.paths.iter();
            paths.find_map(|path| path.starts_with(&marks.dir).then(|| marks.number_of(path)))
        });
        let messages = match mark {
            // The directory itself, for example.
            Some(None) => Vec::new(),
            Some(Some(number)) => vec![Message::Mark(number)],
            None => {
                let changes = directory_changes(&watched, event).into_iter();
                changes.map(Message::Change).collect()
            }
        };
        for message in messages {
            // Never waits for the recorder, which may be waiting for the watcher.
            if sender.try_send(message).is_err() {
                lock(&pending).overflow("files changed faster than they could be looked at");
            }
        }
    })?;
    let watcher = Arc::new(Mutex::new(watcher));
    if notify::RecommendedWatcher::kind() == notify::WatcherKind::Inotify {
        let (watcher, pending) = (Arc::downgrade(&watcher), Arc::clone(&recorder.pending));
        recorder.await_watches = Some(Box::new(move || {
            // Changes nothing, but is answered after the watches for all events so far were added.
            let answer = watcher
                .upgrade()
                .map(|watcher| lock(&watcher).configure(notify::Config::default()));
            if matches!(answer, Some(Err(_))) {
                lock(&pending).overflow("the operating system did not report all changes");
            }
        }));
    }
    let reached = marks.clone();
    // Ends when the watcher is dropped.
    std::thread::Builder::new()
        .name("callwake-watcher".to_string())
        .spawn(move || {
            for message in changes {
                match message {
                    Message::Change(change) => recorder.on_change(change),
                    Message::Mark(number) => {
                        if let Some(marks) = &reached {
                            let later = |latest: &mut u64| {
                                let is_later = number > *latest;
                                *latest = number.max(*latest);
                                is_later
                            };
                            marks.reached.send_if_modified(later);
                        }
                    }
                }
            }
        })
        .map_err(notify::Error::io)?;
    if let Some(marks) = &marks {
        lock(&watcher).watch(&marks.dir, notify::RecursiveMode::NonRecursive)?;
    }
    lock(&watcher).watch(root, notify::RecursiveMode::Recursive)?;
    Ok(watcher)
}

#[cfg(unix)]
fn directory_changes(root: &Path, event: notify::Result<notify::Event>) -> Vec<DirectoryChange> {
    use notify::event::{CreateKind, EventKind, ModifyKind, RemoveKind, RenameMode};

    let event = match event {
        Ok(event) if !event.need_rescan() => event,
        // macOS names the directory in which it has lost track, often that of a compiler.
        Ok(event)
            if !event.paths.is_empty()
                && event.paths.iter().all(|path| is_in_ignored_dir(root, path)) =>
        {
            return Vec::new();
        }
        // Among other things, the limit for watched directories was reached.
        _ => return vec![DirectoryChange::Lost],
    };
    let to_change: fn(PathBuf) -> DirectoryChange = match event.kind {
        EventKind::Create(CreateKind::File) => DirectoryChange::FileCreated,
        EventKind::Create(_) => DirectoryChange::Created,
        EventKind::Modify(ModifyKind::Name(RenameMode::From)) => DirectoryChange::Gone,
        EventKind::Modify(ModifyKind::Name(RenameMode::To)) => DirectoryChange::Created,
        // Repeats the two before.
        EventKind::Modify(ModifyKind::Name(RenameMode::Both)) => return Vec::new(),
        // Not every platform tells the old name from the new one.
        EventKind::Modify(ModifyKind::Name(_)) => |path| {
            if fs::symlink_metadata(&path).is_ok() {
                DirectoryChange::Created(path)
            } else {
                DirectoryChange::Gone(path)
            }
        },
        EventKind::Modify(_) => DirectoryChange::Changed,
        EventKind::Remove(RemoveKind::File) => DirectoryChange::FileGone,
        EventKind::Remove(_) => DirectoryChange::Gone,
        _ => return Vec::new(),
    };
    let paths = event.paths.into_iter();
    paths
        .filter(|path| !is_in_ignored_dir(root, path))
        .map(to_change)
        .collect()
}

/// Returns true for the configuration files of TypeScript and JavaScript projects.
pub fn is_tsserver_config(path: &Path) -> bool {
    let name = path.file_name().and_then(|name| name.to_str());
    name.is_some_and(|name| {
        name.ends_with(".json") && (name.starts_with("tsconfig") || name.starts_with("jsconfig"))
    })
}

/// Returns true if a server for `language` may not read the changed file at `path` again, because
/// something has given it the time of another change, like a program that restores it from a copy.
/// These servers only look at a file if that time is another one than before.
pub fn is_overlooked(path: &Path, language: Language) -> bool {
    const USUAL_DELAY: Duration = Duration::from_secs(60);
    let goes_by_time = matches!(language, Language::Go | Language::Java | Language::Kotlin);
    let written = || fs::metadata(path).and_then(|found| found.modified()).ok();
    let age = || written()?.elapsed().ok();
    goes_by_time
        && Language::from_path(path).is_ok_and(|own| own == language)
        && age().is_some_and(|age| age > USUAL_DELAY)
}

/// Returns true if a server for `language` goes on with what it has read of the file at `path`, or
/// only notices later that it was changed like this. It is started again then.
pub fn outdates_server(path: &Path, change: FileChangeType, language: Language) -> bool {
    let name = path.file_name().and_then(|name| name.to_str());
    let name = name.unwrap_or_default();
    let is_any = |names: &[&str]| names.iter().any(|pattern| has_name(name, pattern));
    match language.session_language() {
        Language::TypeScript => is_tsserver_config(path),
        Language::Svelte => {
            is_tsserver_config(path) || name == "package.json" || name.starts_with("svelte.config.")
        }
        Language::Dart => is_any(&["pubspec.yaml", "pubspec_overrides.yaml", dart::OPTIONS_FILE]),
        Language::Php => is_any(&[php::CONFIG_FILE, "composer.json", "composer.lock"]),
        Language::Lua => is_any(&[".luarc.json", ".luarc.jsonc"]),
        Language::Luau => {
            // It keeps what it has once resolved a path to.
            let is_module = matches!(
                Language::from_path(path),
                Ok(Language::Luau | Language::Lua)
            );
            (is_module && change != FileChangeType::Changed)
                || is_any(&[
                    ".luaurc",
                    ".config.luau",
                    "*.project.json",
                    "sourcemap.json",
                ])
        }
        Language::Elixir => {
            let is_setting = path.parent().is_some_and(|dir| dir.ends_with("config"));
            is_any(&["mix.exs", "mix.lock"]) || (is_setting && name.ends_with(".exs"))
        }
        Language::Swift => is_any(&["Package.swift", "compile_commands.json", "buildServer.json"]),
        Language::Zig => is_any(&["build.zig", "build.zig.zon"]),
        Language::Scala => {
            // Metals writes `metals.sbt` itself.
            (name != "metals.sbt" && is_any(SCALA_BUILD_FILES)) || is_in_sbt_build(path)
        }
        Language::Ruby => {
            // Where Sorbet is set up, it takes the place of the other server.
            path.ends_with(SORBET_CONFIG)
                || is_any(&["Gemfile", "Gemfile.lock", ".rubocop.yml", "*.gemspec"])
        }
        // It is not told about what is gone, and goes on finding names there.
        Language::Bash => {
            change == FileChangeType::Deleted && is_usable_source(path, Language::Bash)
        }
        Language::Custom(custom) => custom.manifests.iter().any(|own| has_name(name, own)),
        _ => false,
    }
}

/// Files that say how a project in Scala is built.
const SCALA_BUILD_FILES: &[&str] = &[
    "*.sbt",
    "build.properties",
    "build.mill",
    "build.sc",
    "project.scala",
    "pom.xml",
    "*.gradle",
    "*.gradle.kts",
];

/// Returns true for a source file that is part of an sbt build, such as `project/Dependencies.scala`.
fn is_in_sbt_build(path: &Path) -> bool {
    let dir = path.parent().filter(|dir| dir.ends_with("project"));
    let is_source = path.extension().is_some_and(|name| name == "scala");
    let begins = |dir: &Path| dir.with_file_name("build.sbt").is_file();
    is_source && dir.is_some_and(|dir| dir.join("build.properties").is_file() || begins(dir))
}

/// Returns true for source files that one in `language` can use.
fn is_usable_source(path: &Path, language: Language) -> bool {
    let Ok(own) = Language::from_path(path) else {
        return false;
    };
    let others: &[Language] = match language.session_language() {
        Language::TypeScript | Language::Svelte => return own.is_script(),
        Language::Go | Language::Cpp | Language::Swift | Language::Zig => {
            &[Language::C, Language::Cpp]
        }
        Language::Scala => &[Language::Java, Language::Kotlin],
        Language::Lua | Language::Luau => &[Language::Lua, Language::Luau],
        _ => &[],
    };
    own.session_language() == language.session_language() || others.contains(&own)
}

/// Returns true if a change of the file may affect the diagnostics of a server for `language`.
pub fn is_relevant(path: &Path, language: Language) -> bool {
    let extension = path.extension().and_then(|extension| extension.to_str());
    if language == Language::Rust {
        // Every compiler run writes JSON files to the target directory, wherever that is.
        return matches!(extension, Some("rs" | "toml"));
    }
    if language == Language::Java {
        // Builds write other files with these extensions all the time.
        let name = path.file_name().and_then(|name| name.to_str());
        return matches!(extension, Some("java" | "gradle" | "kts" | "toml"))
            || matches!(
                name,
                Some("pom.xml" | "gradle.properties" | "gradle-wrapper.properties")
            );
    }
    if language == Language::Kotlin {
        return is_relevant(path, Language::Java) || extension == Some("kt");
    }
    if language == Language::CSharp {
        let name = path.file_name().and_then(|name| name.to_str());
        if matches!(name, Some("project.assets.json" | "global.json")) {
            return true;
        }
        // Builds write C# to this directory.
        let is_generated = path.components().any(|part| part.as_os_str() == "obj");
        let extensions = ["cs", "csproj", "sln", "slnx", "props", "targets"];
        return !is_generated && extension.is_some_and(|end| extensions.contains(&end));
    }
    let is_config = match language {
        Language::Dart | Language::Ruby => matches!(extension, Some("yaml" | "yml" | "lock")),
        Language::Php => matches!(extension, Some("json" | "toml" | "lock")),
        Language::Scala => matches!(extension, Some("sbt" | "sc" | "mill" | "properties")),
        Language::Elixir => matches!(extension, Some("lock" | "eex" | "heex" | "leex")),
        // The rest says nothing that their servers look at, or makes them start again.
        Language::Bash | Language::PowerShell | Language::Swift | Language::Zig => false,
        _ => matches!(extension, Some("json" | "toml" | "cfg" | "mod" | "work")),
    };
    is_config
        || is_usable_source(path, language)
        || outdates_server(path, FileChangeType::Changed, language)
}

/// Returns true for files in directories that belong to dependencies and tools.
///
/// Only looks at the part of `path` below `root`: the workspace itself may well be in a directory
/// called `build`.
fn is_in_ignored_dir(root: &Path, path: &Path) -> bool {
    const IGNORED_DIRS: &[&str] = &[
        ".git",
        "node_modules",
        "target",
        ".venv",
        "venv",
        "__pycache__",
        ".next",
        ".gradle",
    ];
    has_dir(root, path, IGNORED_DIRS) || is_in_tool_dir(root, path)
}

/// Returns true if the files in `dir` are left out of what is watched in `root`, or only some count.
pub fn is_left_out(root: &Path, dir: &Path) -> bool {
    is_in_ignored_dir(root, dir) || is_output(root, dir)
}

/// Returns true for files that tools generate, and for the directories they are in. These contain
/// modules in some projects.
fn is_output(root: &Path, path: &Path) -> bool {
    has_dir(root, path, &["dist", "build"]) && !is_source_in_output(path)
}

fn has_dir(root: &Path, path: &Path, names: &[&str]) -> bool {
    let relative = path.strip_prefix(root).unwrap_or(path);
    relative
        .components()
        .any(|c| c.as_os_str().to_str().is_some_and(|s| names.contains(&s)))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Collects changes until `done` accepts them, as a request would see them after a while.
    fn changes_until(
        watcher: &WorkspaceWatcher,
        done: impl Fn(&BTreeMap<PathBuf, FileChangeType>) -> bool,
    ) -> BTreeMap<PathBuf, FileChangeType> {
        let mut seen = BTreeMap::new();
        let deadline = Instant::now() + Duration::from_secs(10);
        while !done(&seen) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(25));
            let events = watcher.drain_pending();
            seen.extend(
                events
                    .into_iter()
                    .map(|event| (event.path, event.change_type)),
            );
        }
        seen
    }

    /// Collects all changes in `root` until now. Writes two files one after the other, because macOS
    /// may report the first one too early.
    fn changes_so_far(
        watcher: &WorkspaceWatcher,
        root: &Path,
    ) -> BTreeMap<PathBuf, FileChangeType> {
        let mut all = BTreeMap::new();
        for name in ["last.py", "very_last.py"] {
            let file = root.join(name);
            fs::write(&file, "").unwrap();
            all.extend(changes_until(watcher, |changes| {
                changes.contains_key(&file) || watcher.overflowed().is_some()
            }));
        }
        all
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn all_changes_so_far_are_known_after_catching_up() {
        let tmp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        for dir in ["src", "src/deep", "lib"] {
            fs::create_dir(root.join(dir)).unwrap();
        }
        let watcher = WorkspaceWatcher::watch(&root).unwrap();
        for round in 0..50 {
            let files = ["src/a.ts", "src/deep/b.ts", "lib/c.ts"].map(|file| root.join(file));
            for file in &files {
                fs::write(file, format!("{round}")).unwrap();
            }
            watcher.catch_up().await;
            let changes = watcher.drain_pending();
            let changed: BTreeSet<PathBuf> = changes.into_iter().map(|event| event.path).collect();
            // macOS may still report the directories.
            let missing: Vec<_> = files
                .iter()
                .filter(|file| !changed.contains(*file))
                .collect();
            assert!(missing.is_empty(), "round {round}: {missing:?}");
        }
        // Each wait removes its mark.
        let marks = watcher.marks.as_ref().unwrap();
        assert_eq!(fs::read_dir(&marks.dir).unwrap().count(), 0);
        let dir = marks.dir.clone();
        drop(watcher);
        let deadline = Instant::now() + Duration::from_secs(5);
        while dir.exists() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(!dir.exists());
    }

    #[test]
    fn changes_are_never_lost_without_notice() {
        const FILES: usize = 3000;
        let tmp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        let watcher = WorkspaceWatcher::watch(&root).unwrap();
        {
            // Keeps the watcher from getting on, like a busy machine.
            let _pending = lock(&watcher.pending);
            for i in 0..FILES {
                fs::write(root.join(format!("generated_module_{i}.ts")), "").unwrap();
            }
        }
        let seen = std::cell::Cell::new(0);
        let changes = changes_until(&watcher, |changes| {
            seen.set(changes.len());
            changes.len() == FILES || watcher.overflowed().is_some()
        });
        assert!(
            changes.len() == FILES || watcher.overflowed().is_some(),
            "{} of {FILES} changes are unknown",
            FILES - changes.len()
        );
    }

    /// A compiler writes that many files at once. The network has no such buffer.
    #[cfg(windows)]
    #[test]
    fn the_output_of_a_compiler_is_no_reason_to_start_again() {
        let tmp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        let output = root.join("target/classes/com/example/shop");
        fs::create_dir_all(&output).unwrap();
        fs::create_dir(root.join("src")).unwrap();
        let watcher = WorkspaceWatcher::watch(&root).unwrap();
        {
            // Keeps the watcher from getting on, like a busy machine.
            let _pending = lock(&watcher.pending);
            fs::write(root.join("src/first.ts"), "").unwrap();
            for i in 0..2000 {
                let name = format!("ShoppingCartRepository$Implementation{i}.class");
                fs::write(output.join(name), "").unwrap();
            }
            fs::write(root.join("src/last.ts"), "").unwrap();
        }
        let last = root.join("src/last.ts");
        let changes = changes_until(&watcher, |changes| {
            changes.contains_key(&last) || watcher.overflowed().is_some()
        });
        assert_eq!(watcher.overflowed(), None);
        assert!(changes.contains_key(&root.join("src/first.ts")));
    }

    #[test]
    fn renamed_files_are_gone_under_their_old_name() {
        let tmp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        let [old, new, away] = ["old.ts", "new.ts", "away.ts"].map(|name| root.join(name));
        fs::write(&old, "").unwrap();
        fs::write(&away, "").unwrap();
        let elsewhere = tempfile::tempdir_in(root.parent().unwrap()).unwrap();
        let watcher = WorkspaceWatcher::watch(&root).unwrap();
        fs::rename(&old, &new).unwrap();
        fs::rename(&away, elsewhere.path().join("away.ts")).unwrap();
        let changes = changes_until(&watcher, |changes| changes.len() == 3);
        let expected = [
            (away, FileChangeType::Deleted),
            (new, FileChangeType::Created),
            (old, FileChangeType::Deleted),
        ];
        assert_eq!(changes, expected.into());
    }

    #[test]
    fn files_in_moved_directories_are_changes() {
        let tmp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        let elsewhere = tempfile::tempdir_in(root.parent().unwrap()).unwrap();
        let source = elsewhere.path().join("lib");
        fs::create_dir_all(source.join("deep")).unwrap();
        fs::write(source.join("deep").join("a.ts"), "").unwrap();
        let watcher = WorkspaceWatcher::watch(&root).unwrap();
        fs::rename(&source, root.join("lib")).unwrap();
        let moved = root.join("lib").join("deep").join("a.ts");
        let changes = changes_until(&watcher, |changes| changes.contains_key(&moved));
        assert_eq!(changes.get(&moved), Some(&FileChangeType::Created));
        assert!(watcher.overflowed().is_none());

        fs::rename(root.join("lib"), &source).unwrap();
        let changes = changes_until(&watcher, |changes| changes.contains_key(&moved));
        assert_eq!(changes.get(&moved), Some(&FileChangeType::Deleted));
        assert!(watcher.overflowed().is_none());
    }

    /// Lets `act` move directories out of a watched one that contains `files`, and returns the
    /// `gone` ones that nobody would hear of.
    fn unnoticed_after(
        files: &[&str],
        gone: &[&str],
        act: impl FnOnce(&Path, &Path),
    ) -> Vec<PathBuf> {
        let tmp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        let elsewhere = tempfile::tempdir_in(root.parent().unwrap()).unwrap();
        for file in files {
            let path = root.join(file);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, "").unwrap();
        }
        let watcher = WorkspaceWatcher::watch(&root).unwrap();
        act(&root, elsewhere.path());
        let changes = changes_so_far(&watcher, &root);
        if watcher.overflowed().is_some() {
            return Vec::new();
        }
        let is_known = |path: &PathBuf| changes.get(path) == Some(&FileChangeType::Deleted);
        gone.iter()
            .map(|file| root.join(file))
            .filter(|path| !is_known(path))
            .collect()
    }

    #[test]
    fn files_in_directories_that_are_gone_are_deleted() {
        for dir in ["lib", "pkg.v1", "app.web", "blog.[id]", ".internal"] {
            let file = format!("{dir}/deep/a.py");
            let unnoticed = unnoticed_after(&[&file], &[&file], |root, elsewhere| {
                fs::rename(root.join(dir), elsewhere.join("moved")).unwrap();
            });
            assert!(unnoticed.is_empty(), "moved away: {unnoticed:?}");
            let unnoticed = unnoticed_after(&[&file], &[&file], |root, _| {
                fs::rename(root.join(dir), root.join("renamed")).unwrap();
            });
            assert!(unnoticed.is_empty(), "renamed: {unnoticed:?}");
        }
    }

    #[test]
    fn deleted_files_do_not_hide_others_that_moved() {
        let files = ["lib/a.py", "lib/b.py"];
        let unnoticed = unnoticed_after(&files, &files, |root, elsewhere| {
            fs::remove_file(root.join("lib/b.py")).unwrap();
            fs::rename(root.join("lib"), elsewhere.join("lib")).unwrap();
        });
        assert!(unnoticed.is_empty(), "{unnoticed:?}");
    }

    #[test]
    fn files_in_new_directories_that_are_gone_again_are_deleted() {
        let unnoticed = unnoticed_after(&[], &["lib/a.py"], |root, elsewhere| {
            fs::create_dir(root.join("lib")).unwrap();
            fs::write(root.join("lib/a.py"), "").unwrap();
            fs::rename(root.join("lib"), elsewhere.join("lib")).unwrap();
        });
        assert!(unnoticed.is_empty(), "{unnoticed:?}");
    }

    /// A recorder that has listed `root` and only hears of what it is told by the test.
    fn recorder(root: &Path) -> ChangeRecorder {
        let recorder = ChangeRecorder {
            root: root.to_path_buf(),
            pending: Arc::new(Mutex::new(PendingChanges::new(100))),
            listing: Arc::default(),
            await_watches: None,
            root_id: directory_id(root),
            last_gone: None,
            worktrees: HashMap::new(),
            worktrees_read_at: Instant::now(),
        };
        list_below(root, &recorder.listing, root, Found::AtStart, |_| true);
        recorder
    }

    /// macOS sums up all that happened to a file in one event. Taking it apart yields its creation,
    /// its end and its modification, always in this order.
    #[test]
    fn events_that_sum_up_several_changes_end_with_the_state_on_disk() {
        use DirectoryChange::{Changed, FileCreated, FileGone};
        for existing in [false, true] {
            for exists_after in [false, true] {
                for modified in [false, true] {
                    let tmp = tempfile::tempdir().unwrap();
                    let root = fs::canonicalize(tmp.path()).unwrap();
                    let file = root.join("a.py");
                    if existing {
                        fs::write(&file, "").unwrap();
                    }
                    let mut recorder = recorder(&root);
                    if exists_after {
                        fs::write(&file, "x = 1\n").unwrap();
                    } else {
                        let _ = fs::remove_file(&file);
                    }
                    recorder.on_change(FileCreated(file.clone()));
                    recorder.on_change(FileGone(file.clone()));
                    if modified {
                        recorder.on_change(Changed(file.clone()));
                    }
                    let case = format!("{existing}, {exists_after}, {modified}");
                    let pending = lock(&recorder.pending);
                    assert!(pending.overflowed.is_none(), "{case}");
                    assert_eq!(pending.is_gone(&file), !exists_after, "{case}");
                    drop(pending);
                    // Told apart from then on, too.
                    if exists_after {
                        fs::remove_file(&file).unwrap();
                        recorder.on_change(FileGone(file.clone()));
                    }
                    let pending = lock(&recorder.pending);
                    assert!(
                        pending.overflowed.is_none() && pending.is_gone(&file),
                        "{case}"
                    );
                }
            }
        }
    }

    /// The server may be told of the end of a file between the parts of such an event.
    #[test]
    fn files_that_are_gone_do_not_change() {
        use DirectoryChange::{Changed, FileGone};
        let tmp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        let file = root.join("a.py");
        fs::write(&file, "").unwrap();
        let mut recorder = recorder(&root);
        fs::remove_file(&file).unwrap();
        recorder.on_change(FileGone(file.clone()));
        lock(&recorder.pending).by_path.clear();
        recorder.on_change(Changed(file));
        assert!(lock(&recorder.pending).by_path.is_empty());
    }

    /// The watcher may be so late that the directory of a file it is told of is gone already.
    #[test]
    fn files_that_are_gone_before_the_watcher_looks_are_deleted() {
        use DirectoryChange::{Created, Gone};
        for (existing, drains) in [(true, false), (true, true), (false, false), (false, true)] {
            for is_new_dir in [false, true] {
                if existing && is_new_dir {
                    continue;
                }
                let tmp = tempfile::tempdir().unwrap();
                let root = fs::canonicalize(tmp.path()).unwrap();
                let (lib, file) = (root.join("lib"), root.join("lib/a.py"));
                if !is_new_dir {
                    fs::create_dir(&lib).unwrap();
                }
                if existing {
                    fs::write(&file, "").unwrap();
                }
                let mut recorder = recorder(&root);
                // It was written and moved away with its directory since.
                let _ = fs::remove_dir_all(&lib);
                if is_new_dir {
                    recorder.on_change(Created(lib.clone()));
                }
                recorder.on_change(Created(file.clone()));
                if drains {
                    // The server was told of the file.
                    lock(&recorder.pending).by_path.clear();
                }
                recorder.on_change(Gone(lib));
                let pending = lock(&recorder.pending);
                let case = format!("existing {existing}, drains {drains}, new {is_new_dir}");
                assert!(pending.overflowed.is_none(), "{case}");
                assert!(pending.is_gone(&file), "{case}: {:?}", pending.by_path);
            }
        }
    }

    /// macOS may report the end of a directory before what had happened in it until then, and the
    /// server may be told at any time in between.
    #[test]
    fn files_that_are_gone_stay_deleted_in_whatever_order_that_is_reported() {
        use DirectoryChange::{Changed, Created, FileCreated, Gone};
        type Report = fn(&Path) -> DirectoryChange;
        let reports: [Report; 5] = [
            |lib| Created(lib.to_path_buf()),
            |lib| Created(lib.join("deep")),
            |lib| FileCreated(lib.join("deep/a.py")),
            |lib| Changed(lib.join("deep/a.py")),
            |lib| Gone(lib.to_path_buf()),
        ];
        let mut orders = vec![Vec::new()];
        for _ in &reports {
            let longer = |order: Vec<usize>| {
                let left: Vec<_> = (0..reports.len())
                    .filter(|next| !order.contains(next))
                    .collect();
                left.into_iter()
                    .map(move |next| [order.as_slice(), &[next]].concat())
            };
            orders = orders.into_iter().flat_map(longer).collect();
        }
        assert_eq!(orders.len(), 120);
        let mut wrong = Vec::new();
        for existing in [true, false] {
            for (order, told_after) in orders
                .iter()
                .flat_map(|order| (0..reports.len()).map(move |told_after| (order, told_after)))
            {
                let tmp = tempfile::tempdir().unwrap();
                let root = fs::canonicalize(tmp.path()).unwrap();
                let (lib, file) = (root.join("lib"), root.join("lib/deep/a.py"));
                if existing {
                    fs::create_dir_all(lib.join("deep")).unwrap();
                    fs::write(&file, "").unwrap();
                }
                let mut recorder = recorder(&root);
                let _ = fs::remove_dir_all(&lib);
                let mut told = None;
                for (number, report) in order.iter().enumerate() {
                    recorder.on_change(reports[*report](&lib));
                    if number == told_after || number + 1 == order.len() {
                        let mut pending = lock(&recorder.pending);
                        let changes = std::mem::take(&mut pending.by_path);
                        told = changes
                            .get(&file)
                            .map(|change| change.change_type())
                            .or(told);
                    }
                }
                let is_unknown = lock(&recorder.pending).overflowed.is_some();
                if !is_unknown && told != Some(FileChangeType::Deleted) {
                    wrong.push((existing, order, told_after, told));
                }
            }
        }
        let first = wrong.first();
        assert!(wrong.is_empty(), "{} wrong, first {first:?}", wrong.len());
    }

    /// macOS reports all that happened to a path at once, but not always the paths in order, and
    /// what is new sometimes twice. A server that had to start over each time would be slow.
    #[test]
    fn directories_that_are_gone_are_known_in_whatever_order_that_is_reported() {
        use DirectoryChange::{Changed, Created, FileCreated, FileGone, Gone};
        let orders = [
            [0, 1, 2],
            [0, 2, 1],
            [1, 0, 2],
            [1, 2, 0],
            [2, 0, 1],
            [2, 1, 0],
        ];
        for case in 0..96 {
            let [is_deleted, is_new, is_told, is_twice] = [1, 2, 4, 8].map(|bit| case & bit != 0);
            if is_twice && !is_new {
                continue;
            }
            let order = orders[case / 16];
            let tmp = tempfile::tempdir().unwrap();
            let root = fs::canonicalize(tmp.path()).unwrap();
            let [lib, deep, file] = ["lib", "lib/deep", "lib/deep/a.py"].map(|it| root.join(it));
            fs::create_dir_all(&deep).unwrap();
            fs::write(&file, "").unwrap();
            let mut recorder = recorder(&root);
            fs::remove_dir_all(&lib).unwrap();
            let mut told = BTreeMap::new();
            for path in order
                .into_iter()
                .chain(order.into_iter().filter(|_| is_twice))
            {
                let reports = match path {
                    0 => vec![(is_new, Created(lib.clone())), (true, Gone(lib.clone()))],
                    1 => vec![
                        (is_new, Created(deep.clone())),
                        (is_deleted, Gone(deep.clone())),
                    ],
                    _ => vec![
                        (is_new, FileCreated(file.clone())),
                        (is_deleted, FileGone(file.clone())),
                        (true, Changed(file.clone())),
                    ],
                };
                for (_, report) in reports.into_iter().filter(|(happened, _)| *happened) {
                    recorder.on_change(report);
                    if is_told {
                        let mut pending = lock(&recorder.pending);
                        told.extend(std::mem::take(&mut pending.by_path));
                    }
                }
            }
            let case = format!(
                "{order:?}, deleted {is_deleted}, new {is_new}, told {is_told}, twice {is_twice}"
            );
            let mut pending = lock(&recorder.pending);
            assert!(pending.overflowed.is_none(), "{case}");
            told.extend(std::mem::take(&mut pending.by_path));
            assert!(told[&file].is_gone, "{case}");
        }
    }

    #[test]
    fn looking_too_late_does_not_make_the_unknown_known() {
        use DirectoryChange::{Created, Gone};
        let tmp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        let lib = root.join("lib");
        for (path, entry) in [("lib/linked", Some(Entry::Link)), ("lib/unread", None)] {
            let mut recorder = recorder(&root);
            {
                let mut listing = lock(&recorder.listing);
                listing.add_dir(&lib);
                listing.mark_listed(&lib);
                match entry {
                    Some(entry) => listing.add(&root.join(path), entry),
                    None => listing.add_dir(&root.join(path)),
                }
            }
            recorder.on_change(Created(root.join(path)));
            recorder.on_change(Gone(lib.clone()));
            assert!(lock(&recorder.pending).overflowed.is_some(), "{path}");
        }
    }

    #[test]
    fn looking_too_late_does_not_make_ignored_files_matter() {
        use DirectoryChange::{Created, Gone};
        let tmp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        for dir in ["feature", "dist"] {
            fs::create_dir(root.join(dir)).unwrap();
        }
        let git_file = root.join("feature/.git");
        fs::write(git_file, "gitdir: /repo/.git/worktrees/feature").unwrap();
        let mut recorder = recorder(&root);
        for (dir, file) in [("feature", "feature/a.py"), ("dist", "dist/bundle.map")] {
            fs::remove_dir_all(root.join(dir)).unwrap();
            recorder.on_change(Created(root.join(file)));
            recorder.on_change(Gone(root.join(dir)));
            let pending = lock(&recorder.pending);
            assert!(pending.overflowed.is_none(), "{dir}");
            let file = pending.by_path.get(&root.join(file));
            assert!(file.is_none(), "{dir}: {file:?}");
        }
    }

    /// FSEvents may still report that the workspace itself was created just before.
    #[test]
    fn the_workspace_itself_is_no_change() {
        let tmp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        fs::write(root.join("a.py"), "").unwrap();
        let mut recorder = recorder(&root);
        recorder.on_change(DirectoryChange::Created(root.clone()));
        recorder.on_change(DirectoryChange::Changed(root.clone()));
        let pending = lock(&recorder.pending);
        assert!(pending.overflowed.is_none());
        assert!(pending.by_path.is_empty(), "{:?}", pending.by_path);
    }

    /// FSEvents reports a file that was renamed and then deleted as both at once, and does not say
    /// that it had not been there before.
    #[test]
    fn ends_that_are_reported_twice_are_no_overflow() {
        use DirectoryChange::{Created, FileGone, Gone};
        let tmp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        fs::create_dir_all(root.join("dist/assets")).unwrap();
        let mut recorder = recorder(&root);
        fs::remove_dir_all(root.join("dist")).unwrap();
        for path in ["moved", "dist/moved.map"].map(|path| root.join(path)) {
            recorder.on_change(FileGone(path.clone()));
            recorder.on_change(Gone(path.clone()));
            assert!(lock(&recorder.pending).overflowed.is_none(), "{path:?}");
        }
        recorder.on_change(Gone(root.join("dist/assets")));
        recorder.on_change(Gone(root.join("dist/assets")));
        assert!(lock(&recorder.pending).overflowed.is_none());
        // Something else was there in between.
        recorder.on_change(Created(root.join("dist/other")));
        recorder.on_change(Gone(root.join("dist/assets")));
        assert!(lock(&recorder.pending).overflowed.is_some());
    }

    /// Like inotify, which is told to watch a directory once that has been reported.
    fn recorder_that_watches_late(
        root: &Path,
        before_watched: impl Fn() + Send + 'static,
    ) -> ChangeRecorder {
        let mut recorder = recorder(root);
        recorder.await_watches = Some(Box::new(before_watched));
        recorder
    }

    #[test]
    fn files_created_before_their_directory_is_watched_are_found() {
        let tmp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        let (lib, file) = (root.join("lib"), root.join("lib/deep/a.py"));
        let unreported = file.clone();
        let mut recorder = recorder_that_watches_late(&root, move || {
            fs::create_dir(unreported.parent().unwrap()).unwrap();
            fs::write(&unreported, "").unwrap();
        });
        fs::create_dir(&lib).unwrap();
        recorder.on_change(DirectoryChange::Created(lib.clone()));
        let change = lock(&recorder.pending).by_path.get(&file).copied();
        assert!(change.is_some_and(|change| !change.is_gone), "{change:?}");
        recorder.on_change(DirectoryChange::Gone(lib));
        let pending = lock(&recorder.pending);
        assert!(pending.overflowed.is_none());
        assert!(pending.is_gone(&file));
    }

    #[test]
    fn directories_that_were_never_watched_are_unknown() {
        use DirectoryChange::{Created, FileCreated, FileGone, Gone};
        let tmp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        let [lib, old, moved] = ["lib", "old", "moved"].map(|name| root.join(name));

        // Gone before anybody looked.
        let mut recorder = recorder_that_watches_late(&root, || {});
        recorder.on_change(Created(lib.clone()));
        recorder.on_change(Gone(lib.clone()));
        assert!(lock(&recorder.pending).overflowed.is_some());

        // Gone before it was watched.
        fs::create_dir(&lib).unwrap();
        let watched = lib.clone();
        let mut recorder =
            recorder_that_watches_late(&root, move || fs::remove_dir(&watched).unwrap());
        recorder.on_change(Created(lib.clone()));
        recorder.on_change(Gone(lib));
        assert!(lock(&recorder.pending).overflowed.is_some());

        // Files have no contents that could be missed, however fast they come and go.
        let mut recorder = recorder_that_watches_late(&root, || {});
        recorder.on_change(FileCreated(old.clone()));
        recorder.on_change(Gone(old));
        recorder.on_change(Created(moved.clone()));
        recorder.on_change(FileGone(moved));
        assert!(lock(&recorder.pending).overflowed.is_none());
    }

    #[cfg(unix)]
    #[test]
    fn a_workspace_that_was_replaced_is_unknown() {
        let tmp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap().join("root");
        fs::create_dir(&root).unwrap();
        let mut recorder = recorder(&root);
        fs::rename(&root, root.with_extension("old")).unwrap();
        fs::create_dir(&root).unwrap();
        recorder.on_change(DirectoryChange::Created(root));
        assert!(lock(&recorder.pending).overflowed.is_some());
    }

    #[test]
    fn files_that_keep_an_old_date_are_told_from_usual_edits() {
        let tmp = tempfile::tempdir().unwrap();
        for (name, age, language, expected) in [
            ("price.go", 0, Language::Go, false),
            ("old.go", 3600, Language::Go, true),
            ("Old.java", 3600, Language::Java, true),
            ("notes.txt", 3600, Language::Go, false),
            ("old.ts", 3600, Language::TypeScript, false),
        ] {
            let path = tmp.path().join(name);
            let file = fs::File::create(&path).unwrap();
            let written = std::time::SystemTime::now() - Duration::from_secs(age);
            file.set_modified(written).unwrap();
            assert_eq!(is_overlooked(&path, language), expected, "{name}");
        }
        assert!(!is_overlooked(&tmp.path().join("gone.go"), Language::Go));
    }

    #[cfg(unix)]
    #[test]
    fn renames_are_reported_once() {
        use notify::event::{Event, EventKind, ModifyKind, RenameMode};
        let root = Path::new("/r");
        let [old, new] = ["/r/old", "/r/new"].map(PathBuf::from);
        // As inotify does it.
        let changes: Vec<_> = [
            (RenameMode::From, vec![old.clone()]),
            (RenameMode::To, vec![new.clone()]),
            (RenameMode::Both, vec![old.clone(), new.clone()]),
        ]
        .into_iter()
        .flat_map(|(mode, paths)| {
            let mut event = Event::new(EventKind::Modify(ModifyKind::Name(mode)));
            event.paths = paths;
            directory_changes(root, Ok(event))
        })
        .collect();
        let expected = [DirectoryChange::Gone(old), DirectoryChange::Created(new)];
        assert_eq!(changes, expected);
    }

    #[cfg(unix)]
    #[test]
    fn what_is_lost_in_the_output_of_a_compiler_does_not_matter() {
        use notify::event::{Event, EventKind, Flag};
        for (paths, is_lost) in [
            (&["/r/.bloop"][..], false),
            (&["/r/target/classes", "/r/node_modules/a"], false),
            (&["/r/target/classes", "/r/src"], true),
            (&["/r"], true),
            (&["/"], true),
            (&[], true),
        ] {
            let mut event = Event::new(EventKind::Other).set_flag(Flag::Rescan);
            event.paths = paths.iter().map(PathBuf::from).collect();
            let changes = directory_changes(Path::new("/r"), Ok(event));
            assert_eq!(changes == [DirectoryChange::Lost], is_lost, "{paths:?}");
            assert_eq!(changes.is_empty(), !is_lost, "{paths:?}");
        }
    }

    /// Or else tools that work with temporary files would make servers start over all the time.
    #[tokio::test]
    async fn deletions_that_are_known_are_no_overflow() {
        let tmp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        for dir in ["old/deep", "dist/assets", "trees/feature/src"] {
            let dir = root.join(dir);
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join("LICENSE"), "").unwrap();
            fs::write(dir.join("index.js"), "").unwrap();
        }
        let feature = root.join("trees/feature");
        fs::write(feature.join(".git"), "gitdir: /repo/.git/worktrees/feature").unwrap();
        let watcher = WorkspaceWatcher::watch(&root).unwrap();
        // Only Windows reports every step, however fast they are. Elsewhere, a directory that is
        // gone before it was watched or seen may have contained anything, which is an overflow.
        let rounds = if cfg!(windows) { 50 } else { 1 };
        for round in 0..rounds {
            let scratch: Vec<_> = (0..50 / rounds)
                .map(|i| root.join(format!("scratch{round}-{i}")))
                .collect();
            for dir in &scratch {
                fs::create_dir_all(dir.join("deep")).unwrap();
                fs::write(dir.join("deep/lock"), "").unwrap();
                fs::write(root.join("4913"), "").unwrap();
                fs::rename(root.join("4913"), dir.with_extension("moved")).unwrap();
            }
            let deadline = Instant::now() + Duration::from_secs(10);
            let is_seen = |path: PathBuf| lock(&watcher.pending).by_path.contains_key(&path);
            while !cfg!(windows)
                && !scratch.iter().all(|dir| {
                    is_seen(dir.join("deep/lock")) && is_seen(dir.with_extension("moved"))
                })
            {
                assert!(Instant::now() < deadline && watcher.overflowed().is_none());
                std::thread::sleep(Duration::from_millis(10));
            }
            // They may have been found in a new directory and still be reported on their own.
            #[cfg(unix)]
            watcher.catch_up().await;
            for dir in &scratch {
                fs::remove_dir_all(dir).unwrap();
                fs::remove_file(dir.with_extension("moved")).unwrap();
            }
        }
        // Git deletes this file first.
        fs::remove_file(feature.join(".git")).unwrap();
        std::thread::sleep(2 * WORKTREE_CACHE_AGE);
        for dir in ["old", "dist", "trees"] {
            fs::remove_dir_all(root.join(dir)).unwrap();
        }
        let changes = changes_so_far(&watcher, &root);
        assert!(watcher.overflowed().is_none());
        let deleted = |path: &str| changes.get(&root.join(path)) == Some(&FileChangeType::Deleted);
        assert!(deleted("old/deep/index.js"));
        // Of no concern, but harmless. macOS may report it after the end of `trees`, when nobody knows
        // anymore that it belonged to a worktree.
        assert!(cfg!(target_os = "macos") || !deleted("trees/feature/src/index.js"));
        assert!(!deleted("dist/assets/index.js"));
    }

    #[test]
    fn only_utf8_text_is_read_as_source() {
        let tmp = tempfile::tempdir().unwrap();
        let read = |name: &str, content: &[u8]| {
            let path = tmp.path().join(name);
            fs::write(&path, content).unwrap();
            read_source_text(&path)
        };
        assert_eq!(read("utf8.py", "# café\n".as_bytes()).unwrap(), "# café\n");
        assert_eq!(read("empty.py", b"").unwrap(), "");
        for (name, content) in [
            ("latin1.py", b"# caf\xe9\n".as_slice()),
            ("utf16.py", b"\xff\xfe#\0\n\0"),
            ("binary.ts", b"G\0\x11"),
        ] {
            let err = read(name, content).unwrap_err();
            assert!(matches!(err, CallwakeError::NotText(_)), "{name}: {err}");
            assert!(err.to_string().contains(name), "{err}");
        }
        let err = read_source_text(&tmp.path().join("gone.py")).unwrap_err();
        assert!(matches!(err, CallwakeError::FileNotFound(_)), "{err}");
    }

    #[test]
    fn only_files_that_are_not_open_have_to_be_read_again() {
        let tmp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        let (open, closed) = (root.join("open.ts"), root.join("closed.ts"));
        fs::write(&open, "").unwrap();
        let mut state = DocumentSyncState::new();
        let pending = state.diff_file(&open, Language::TypeScript).unwrap();
        state.commit(&pending, 0);

        state.note_unread(open);
        state.note_unread(closed.clone());
        state.note_unread(closed.clone());
        assert_eq!(state.unread_files(), std::slice::from_ref(&closed));
        assert!(state.has_unread());
        state.note_read(&closed);
        assert!(!state.has_unread());
    }

    #[test]
    fn diff_file_transitions_open_unchanged_change() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("sample.rs");
        fs::write(&file, "fn main() {}\n").unwrap();

        let mut sync = DocumentSyncState::with_max_open(9, Refresh::Nothing);
        let first = sync.diff_file(&file, Language::Rust).unwrap();
        assert!(matches!(first.action, SyncAction::Open { version: 1, .. }));
        let opened = sync.commit(&first, 7);
        // The content is handed on instead of being read again.
        assert_eq!(first.into_text().as_deref(), Some("fn main() {}\n"));

        let second = sync.diff_file(&file, Language::Rust).unwrap();
        assert!(matches!(
            second.action,
            SyncAction::Unchanged { version: 1, .. }
        ));
        // Committing a no-op keeps the baseline of the version the server has.
        assert_eq!(sync.commit(&second, 99), opened);
        assert_eq!(second.into_text(), None);

        fs::write(&file, "fn main() { println!(\"changed\"); }\n").unwrap();
        let third = sync.diff_file(&file, Language::Rust).unwrap();
        assert!(matches!(
            third.action,
            SyncAction::Change { version: 2, .. }
        ));
        assert_eq!(sync.commit(&third, 9).push_baseline, 9);
    }

    #[test]
    fn least_recently_used_documents_make_room_for_new_ones() {
        let tmp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        let file = |name: &str| {
            let path = root.join(name);
            fs::write(&path, "fn main() {}\n").unwrap();
            path
        };
        let (a, b, c) = (file("a.rs"), file("b.rs"), file("c.rs"));

        let mut sync = DocumentSyncState::with_max_open(2, Refresh::Nothing);
        for path in [&a, &b, &a] {
            let pending = sync.diff_file(path, Language::Rust).unwrap();
            assert!(sync.excess_documents(&pending).is_empty());
            sync.commit(&pending, 0);
        }

        // `a` was used after `b`, although it was opened first.
        let pending = sync.diff_file(&c, Language::Rust).unwrap();
        assert_eq!(sync.excess_documents(&pending), vec![b.clone()]);
        sync.forget(&b);
        sync.commit(&pending, 0);
        assert_eq!(sync.tracked_count(), 2);

        // An evicted document is opened from scratch.
        let reopened = sync.diff_file(&b, Language::Rust).unwrap();
        assert!(matches!(
            reopened.action,
            SyncAction::Open { version: 1, .. }
        ));
        assert_eq!(sync.excess_documents(&reopened), vec![a]);
    }

    #[test]
    fn pending_changes_keep_one_net_change_per_path() {
        use FileChangeType::{Changed, Created, Deleted};
        let net = |events: &[FileChangeType]| {
            let mut pending = PendingChanges::new(4);
            for event in events {
                pending.record(PathBuf::from("a.rs"), *event);
            }
            assert_eq!(pending.by_path.len(), 1);
            pending.by_path[Path::new("a.rs")].change_type()
        };
        assert_eq!(net(&[Changed, Changed, Changed]), Changed);
        assert_eq!(net(&[Created, Changed, Changed]), Created);
        assert_eq!(net(&[Created, Deleted, Created]), Created);
        assert_eq!(net(&[Changed, Deleted]), Deleted);
        assert_eq!(net(&[Created, Deleted]), Deleted);
        // Replacing a file by deleting and creating it again is a change of its content.
        assert_eq!(net(&[Deleted, Created]), Changed);
    }

    #[test]
    fn pending_changes_are_bounded_and_report_overflow() {
        let mut pending = PendingChanges::new(2);
        for _ in 0..100 {
            pending.record(PathBuf::from("a.rs"), FileChangeType::Changed);
            pending.record(PathBuf::from("b.rs"), FileChangeType::Changed);
        }
        assert_eq!(pending.by_path.len(), 2);
        assert!(pending.overflowed.is_none());

        for i in 0..100 {
            pending.record(PathBuf::from(format!("{i}.rs")), FileChangeType::Changed);
        }
        assert!(pending.overflowed.is_some());
        assert!(pending.by_path.is_empty());
    }

    #[test]
    fn watcher_collects_real_events_until_drained() {
        let tmp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        let watcher = WorkspaceWatcher::with_capacity(&root, 8).unwrap();
        let wait_for = |what: &str, done: &mut dyn FnMut() -> bool| {
            let deadline = Instant::now() + Duration::from_secs(10);
            while !done() {
                assert!(Instant::now() < deadline, "timed out waiting for {what}");
                std::thread::sleep(Duration::from_millis(20));
            }
        };

        let file = root.join("lib.rs");
        fs::write(&file, "pub fn a() {}\n").unwrap();
        wait_for("event", &mut || {
            watcher.drain_pending().iter().any(|ev| ev.path == file)
        });

        for i in 0..20 {
            fs::write(root.join(format!("{i}.rs")), "").unwrap();
        }
        wait_for("overflow", &mut || watcher.overflowed().is_some());
        assert!(watcher.drain_pending().is_empty());
    }

    #[test]
    fn uncommitted_sync_is_retried_instead_of_recorded() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("sample.rs");
        fs::write(&file, "fn main() {}\n").unwrap();

        let mut sync = DocumentSyncState::new();
        // A failed `didOpen` never commits, so the next attempt is still an open.
        sync.diff_file(&file, Language::Rust).unwrap();
        assert_eq!(sync.tracked_count(), 0);
        let open = sync.diff_file(&file, Language::Rust).unwrap();
        assert!(matches!(open.action, SyncAction::Open { version: 1, .. }));
        sync.commit(&open, 0);

        // A failed `didChange` is likewise resent with the same version and content.
        fs::write(&file, "fn main() { todo!() }\n").unwrap();
        let lost = sync.diff_file(&file, Language::Rust).unwrap();
        let retried = sync.diff_file(&file, Language::Rust).unwrap();
        assert!(matches!(lost.action, SyncAction::Change { version: 2, .. }));
        assert_eq!(
            (lost.action, lost.content, lost.end),
            (retried.action, retried.content, retried.end)
        );
    }

    #[test]
    fn only_directories_below_the_workspace_are_ignored() {
        let ignored = |root: &str, path: &str| {
            let (root, path) = (Path::new(root), Path::new(root).join(path));
            is_in_ignored_dir(root, &path) || is_output(root, &path)
        };
        for root in ["/home/me/app", "/home/me/build/app", "/target/dist/app"] {
            for path in [
                "src/lib.rs",
                "Cargo.toml",
                "build.rs",
                "build/gen.rs",
                "src/build/steps.ts",
                "packages/dist/view.tsx",
            ] {
                assert!(!ignored(root, path), "{root}/{path}");
            }
            for path in [
                "target/debug/x.rs",
                ".git/HEAD",
                "dist/x.js",
                "build/x.d.ts",
            ] {
                assert!(ignored(root, path), "{root}/{path}");
            }
        }
    }

    #[test]
    fn changes_of_other_files_outdate_reports_and_open_documents() {
        let tmp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        let (a, b) = (root.join("a.py"), root.join("b.py"));
        let mut sync = DocumentSyncState::new();
        for file in [&a, &b] {
            fs::write(file, "x = 1\n").unwrap();
            let open = sync.diff_file(file, Language::Python).unwrap();
            sync.commit(&open, 0);
        }
        let outdated = |sync: &DocumentSyncState, except: &Path| {
            changed_files(sync.other_documents(except, None))
        };
        assert!(outdated(&sync, &a).is_empty());
        assert!(sync.is_synced(&b));

        fs::write(&b, "x = 'changed'\n").unwrap();
        assert_eq!(outdated(&sync, &a), std::slice::from_ref(&b));
        assert!(outdated(&sync, &b).is_empty());
        assert!(!sync.is_synced(&b));

        // The file itself is the same, but the report on it may not be.
        let cause = |sync: &DocumentSyncState, file: &Path| {
            let found = sync.diff_file(file, Language::Python).unwrap();
            match found.action {
                SyncAction::Change {
                    version: 2, cause, ..
                } => Some(cause),
                _ => None,
            }
        };
        assert_eq!(cause(&sync, &b), Some(Cause::Edit));
        sync.note_change();
        let again = sync.diff_file(&a, Language::Python).unwrap();
        assert_eq!(cause(&sync, &a), Some(Cause::OtherFiles));
        assert_eq!(cause(&sync, &b), Some(Cause::EditAndOtherFiles));
        assert!(!sync.has_to_reopen(&a));
        sync.refresh = Refresh::Reopen;
        assert!(sync.has_to_reopen(&a));
        // Some servers look at the other files on their own.
        sync.refresh = Refresh::Nothing;
        let other = sync.diff_file(&a, Language::Python).unwrap();
        assert!(matches!(other.action, SyncAction::Unchanged { .. }));
        // Others look at all files as soon as they get any document.
        sync.refresh = Refresh::NewVersionOfAny;
        let first = sync.diff_file(&a, Language::Python).unwrap();
        assert!(matches!(first.action, SyncAction::Change { .. }));
        let changed = sync.diff_file(&b, Language::Python).unwrap();
        sync.commit(&changed, 0);
        let other = sync.diff_file(&a, Language::Python).unwrap();
        assert!(matches!(other.action, SyncAction::Unchanged { .. }));
        sync.refresh = Refresh::NewVersion;
        sync.commit(&again, 0);
        let settled = sync.diff_file(&a, Language::Python).unwrap();
        assert!(matches!(settled.action, SyncAction::Unchanged { .. }));
    }

    #[test]
    fn servers_start_again_if_they_would_not_notice_a_change() {
        use FileChangeType::{Changed, Created, Deleted};
        let cases = [
            ("tsconfig.build.json", Changed, Language::TypeScript, true),
            ("package.json", Changed, Language::TypeScript, false),
            ("svelte.config.js", Changed, Language::Svelte, true),
            ("pubspec.yaml", Changed, Language::Dart, true),
            ("analysis_options.yaml", Changed, Language::Dart, true),
            ("composer.json", Changed, Language::Php, true),
            (".luarc.json", Changed, Language::Lua, true),
            ("a.lua", Created, Language::Lua, false),
            ("a.luau", Changed, Language::Luau, false),
            ("a.luau", Created, Language::Luau, true),
            ("a.lua", Deleted, Language::Luau, true),
            ("default.project.json", Changed, Language::Luau, true),
            ("mix.exs", Changed, Language::Elixir, true),
            ("config/dev.exs", Changed, Language::Elixir, true),
            ("test/a_test.exs", Changed, Language::Elixir, false),
            ("build.zig", Changed, Language::Zig, true),
            ("build.sbt", Changed, Language::Scala, true),
            ("project/plugins.sbt", Changed, Language::Scala, true),
            ("project/metals.sbt", Changed, Language::Scala, false),
            ("project/Shop.scala", Changed, Language::Scala, false),
            ("pom.xml", Changed, Language::Scala, true),
            ("app/build.gradle.kts", Changed, Language::Scala, true),
            ("shop.gemspec", Changed, Language::Ruby, true),
            ("a.sh", Changed, Language::Bash, false),
            ("a.sh", Deleted, Language::Bash, true),
            ("a.ps1", Deleted, Language::PowerShell, false),
            ("Package.swift", Changed, Language::Swift, true),
        ];
        for (name, change, language, expected) in cases {
            let path = Path::new("/project").join(name);
            let found = outdates_server(&path, change, language);
            assert_eq!(found, expected, "{name} {change:?} {language:?}");
            // Nobody would look at a change that is not relevant.
            assert!(!found || is_relevant(&path, language), "{name}");
        }
    }

    #[test]
    fn only_files_that_a_server_looks_at_are_relevant() {
        let cases = [
            ("a.vue", Language::TypeScript, true),
            ("a.svelte", Language::TypeScript, true),
            ("a.ts", Language::Svelte, true),
            ("a.py", Language::TypeScript, false),
            ("a.dart", Language::Dart, true),
            ("pubspec.lock", Language::Dart, true),
            ("a.json", Language::Dart, false),
            ("a.php", Language::Php, true),
            ("phpantom.toml", Language::Php, true),
            ("a.lua", Language::Luau, true),
            ("a.luau", Language::Lua, true),
            ("a.html.heex", Language::Elixir, true),
            ("a.java", Language::Scala, true),
            ("a.scala", Language::Java, false),
            ("a.c", Language::Zig, true),
            ("a.zig", Language::C, false),
            ("a.sh", Language::Bash, true),
            ("a.json", Language::Bash, false),
            ("a.psm1", Language::PowerShell, true),
            ("Gemfile.lock", Language::Ruby, true),
            ("sorbet/config", Language::Ruby, true),
            ("lib/config", Language::Ruby, false),
        ];
        for (name, language, expected) in cases {
            let found = is_relevant(&Path::new("/project").join(name), language);
            assert_eq!(found, expected, "{name} {language:?}");
        }
    }

    #[test]
    fn files_are_read_once_for_requests_that_belong_together() {
        let tmp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        let (a, b) = (root.join("a.py"), root.join("b.py"));
        let started = Instant::now();
        let mut sync = DocumentSyncState::new();
        for file in [&a, &b] {
            fs::write(file, "x = 1\n").unwrap();
            let open = sync.diff_file(file, Language::Python).unwrap();
            sync.commit(&open, 0);
        }
        assert!(sync.other_documents(&a, Some(started)).is_empty());
        assert_eq!(sync.other_documents(&a, None).len(), 1);

        // The next command does not know what has happened since.
        std::thread::sleep(Duration::from_millis(2));
        let next = Instant::now();
        let others = sync.other_documents(&a, Some(next));
        assert_eq!(others.len(), 1);
        sync.note_same(&others, Instant::now());
        assert!(sync.other_documents(&a, Some(next)).is_empty());

        // What the system reports in the meantime counts at once.
        fs::remove_file(&b).unwrap();
        assert!(sync.deleted_files(Some(next)).is_empty());
        sync.note_event(&b);
        assert_eq!(sync.other_documents(&a, Some(next)).len(), 1);
        assert_eq!(sync.deleted_files(Some(next)), std::slice::from_ref(&b));

        // Another content than the one that was compared was sent in the meantime.
        let [(path, content)] = <[_; 1]>::try_from(others).unwrap();
        let other = ContentId::of("x = 2\n");
        assert_ne!(content, other);
        sync.note_same(&[(path, other)], Instant::now());
        assert_eq!(sync.other_documents(&a, Some(next)).len(), 1);
    }

    #[test]
    fn edits_that_keep_size_and_time_are_noticed() {
        let tmp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        let (a, b) = (root.join("a.ts"), root.join("b.ts"));
        let time = std::time::SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000);
        let write = |path: &Path, text: &str| {
            fs::write(path, text).unwrap();
            let file = fs::File::options().write(true).open(path).unwrap();
            file.set_modified(time).unwrap();
        };
        let mut sync = DocumentSyncState::new();
        let mut opened = Vec::new();
        for file in [&a, &b] {
            write(file, "let x = 1;\n");
            let open = sync.diff_file(file, Language::TypeScript).unwrap();
            opened.push(sync.commit(&open, 0));
        }
        let before = fs::metadata(&a).unwrap();
        write(&a, "let x = y;\n");
        let after = fs::metadata(&a).unwrap();
        assert_eq!(before.len(), after.len());
        assert_eq!(before.modified().unwrap(), after.modified().unwrap());

        assert!(!sync.is_current(&a, &opened[0]));
        assert!(sync.is_current(&b, &opened[1]));
        assert_eq!(
            changed_files(sync.other_documents(&b, None)),
            std::slice::from_ref(&a)
        );
        let change = sync.diff_file(&a, Language::TypeScript).unwrap();
        let end = Position {
            line: 1,
            character: 0,
        };
        assert!(matches!(
            change.action,
            SyncAction::Change { version: 2, replaced_end, .. } if replaced_end == end
        ));

        // Once another request has sent the edit, the file is in sync, but not for the first one.
        let sent = sync.commit(&change, 0);
        assert!(sync.is_synced(&a));
        assert!(sync.is_current(&a, &sent));
        assert!(!sync.is_current(&a, &opened[0]));

        // Writing the same content again is no change.
        fs::write(&a, "let x = y;\n").unwrap();
        let same = sync.diff_file(&a, Language::TypeScript).unwrap();
        assert!(matches!(same.action, SyncAction::Unchanged { .. }));
    }

    #[test]
    fn output_of_compiler_runs_is_no_relevant_change() {
        let relevant = |path: &str, language| is_relevant(Path::new(path), language);
        for path in ["out/debug/.fingerprint/a/lib-a.json", "app.log", "x.py"] {
            assert!(!relevant(path, Language::Rust), "{path}");
        }
        assert!(relevant("src/lib.rs", Language::Rust));
        assert!(relevant("Cargo.toml", Language::Rust));
        assert!(relevant("tsconfig.json", Language::TypeScript));
        assert!(is_tsserver_config(Path::new("web/tsconfig.base.json")));
        assert!(!is_tsserver_config(Path::new("web/package.json")));
        assert!(!relevant("app.log", Language::TypeScript));
        for path in [
            "build.gradle.kts",
            "a/B.java",
            "pom.xml",
            "gradle/libs.versions.toml",
        ] {
            assert!(relevant(path, Language::Java), "{path}");
        }
        // Gradle and the language server write these while they load the project.
        for path in [
            "bin/main/fabric.mod.json",
            ".gradle/9.8.2/gc.properties",
            "a/plugin.xml",
        ] {
            assert!(!relevant(path, Language::Java), "{path}");
        }
        assert!(!relevant("pom.xml", Language::Python));
    }

    #[test]
    fn deleted_files_are_reported_until_forgotten() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("sample.rs");
        fs::write(&file, "fn main() {}\n").unwrap();

        let mut sync = DocumentSyncState::new();
        let open = sync.diff_file(&file, Language::Rust).unwrap();
        sync.commit(&open, 0);
        assert!(sync.deleted_files(None).is_empty());

        fs::remove_file(&file).unwrap();
        let deleted = sync.deleted_files(None);
        assert_eq!(deleted.len(), 1);
        sync.forget(&deleted[0]);
        assert_eq!(sync.tracked_count(), 0);
    }

    #[test]
    fn documents_replaced_by_links_are_not_read_again() {
        let tmp = tempfile::tempdir().unwrap();
        let [src, outside] = ["src", "outside"].map(|name| tmp.path().join(name));
        for dir in [&src, &outside] {
            fs::create_dir(dir).unwrap();
            fs::write(dir.join("a.py"), "x = 1\n").unwrap();
        }
        let mut sync = DocumentSyncState::new();
        let open = sync.diff_file(&src.join("a.py"), Language::Python).unwrap();
        sync.commit(&open, 0);
        assert!(sync.deleted_files(None).is_empty());

        fs::remove_dir_all(&src).unwrap();
        assert!(crate::daemon::root::tests::link_dir(&outside, &src));
        assert_eq!(sync.deleted_files(None).len(), 1);
    }
}
