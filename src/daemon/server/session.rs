//! A single language server session and how it is started.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs;
use std::io::ErrorKind;
use std::ops::Deref;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::json;
use tokio::sync::Mutex as AsyncMutex;

use super::{lock, DaemonState};
use crate::daemon::dependencies::Dependencies;
use crate::daemon::files::read_source_text;
use crate::daemon::registry::{
    load_repo_config, load_user_config, resolve_server, toolchain_id, SearchPath,
};
use crate::daemon::root::{
    cargo_workspace_root, resolve_workspace_root, watched_dir, GitHeadWatcher, Language,
    WorkspaceKey,
};
use crate::daemon::sync::{
    changed_files, is_overlooked, is_relevant, outdates_server, DocumentSyncState, FileChangeType,
    PendingSync, SyncAction, WatchedFileEvent, WorkspaceWatcher,
};
use crate::environment::ClientEnv;
use crate::error::{CallwakeError, DaemonError, Result};
use crate::ipc::IpcRequest;
use crate::lsp::clangd::KnownOptions;
use crate::lsp::client::{ClientUse, LspClient};
use crate::lsp::csharp::{self, Effect};
use crate::lsp::java;
use crate::lsp::lua;
use crate::lsp::python::{self, Sources};
use crate::lsp::readiness::{QueryScope, ReadinessSignal};
use crate::lsp::uri::path_to_uri;

/// Changed files compared with what the server knows before giving up on it.
const MAX_COMPARED_FILES: usize = 64;

/// Time for `tsserver` to notice an edited JSON file, such as `package.json`, with its own file
/// watchers. Until then, it answers for the old one, and it gives no sign of having noticed. This
/// is twice the time for which it puts off the reload itself.
const CONFIG_RELOAD_DELAY: Duration = Duration::from_millis(500);

/// Time for a C# server to read the files again that it was told have changed. It collects them for
/// 200 ms first.
const DISK_READ_DELAY: Duration = Duration::from_secs(2);

/// How long it is remembered which tools a client uses. Until then, one that was installed or
/// removed in the meantime makes no difference.
const TOOLCHAIN_MAX_AGE: Duration = Duration::from_secs(60);

/// Number of remembered toolchains above which outdated ones are forgotten.
const MAX_REMEMBERED_TOOLCHAINS: usize = 256;

/// What a server depends on. Clients only share one if all of it is the same.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(super) struct SessionKey {
    workspace: WorkspaceKey,
    /// See [`toolchain_id`].
    toolchain: u64,
}

impl Deref for SessionKey {
    type Target = WorkspaceKey;

    fn deref(&self) -> &WorkspaceKey {
        &self.workspace
    }
}

/// What a request says about the process that sent it.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(super) struct ClientContext {
    path: Option<String>,
    env: Option<ClientEnv>,
}

impl ClientContext {
    pub(super) fn of(request: &IpcRequest) -> Self {
        Self {
            path: request.client_path.clone(),
            env: request.client_env.clone(),
        }
    }

    pub(super) fn search_path(&self) -> SearchPath {
        SearchPath::from_env(self.path.as_deref()).with_env(self.env.clone())
    }
}

/// Toolchains found lately and when.
pub(super) type ToolchainIds = HashMap<(WorkspaceKey, ClientContext), (u64, Instant)>;

/// A running language server together with everything needed to keep it in sync.
///
/// Sessions are shared by concurrent requests. Only document synchronization takes a lock,
/// and only the one of the session concerned.
pub(super) struct WorkspaceSession {
    pub(super) client: Arc<LspClient>,
    pub(super) preset_id: String,
    pub(super) executable: PathBuf,
    /// The directory of the project that the server has loaded.
    root: PathBuf,
    watcher: Option<WorkspaceWatcher>,
    /// Records the branch the server was started on.
    git_head: Option<GitHeadWatcher>,
    /// The packages that were installed when the server was started.
    dependencies: Option<Dependencies>,
    /// Held while sending document notifications, so concurrent requests cannot reorder
    /// them or observe a version before the server has received it.
    pub(super) documents: AsyncMutex<DocumentSyncState>,
    /// When a JSON file of a TypeScript project was last seen to have changed.
    config_changed_at: Mutex<Option<Instant>>,
    /// Set once the server was told about a change that [`Self::is_config_outdated`] is about.
    config_outdated: AtomicBool,
    /// Files that the server was told are gone, see [`Self::note_returned`].
    gone: Mutex<HashSet<PathBuf>>,
    /// What a server for C and C++ knows about how to compile the files.
    options: Mutex<KnownOptions>,
}

/// Use of a session by one request. The session is not evicted until all of them are dropped.
pub(super) struct SessionLease {
    session: Arc<WorkspaceSession>,
    in_use: ClientUse,
}

impl SessionLease {
    /// Must only be called for a session in the pool while holding the lock of the pool.
    pub(super) fn new(session: &Arc<WorkspaceSession>) -> Self {
        Self {
            session: Arc::clone(session),
            in_use: session.client.begin_use(),
        }
    }

    /// Returns another use of the same session, which stays in the pool because of this one.
    pub(super) fn share(&self) -> Self {
        Self::new(&self.session)
    }

    pub(super) fn since(&self) -> Instant {
        self.in_use.since()
    }
}

impl Deref for SessionLease {
    type Target = WorkspaceSession;

    fn deref(&self) -> &WorkspaceSession {
        &self.session
    }
}

impl WorkspaceSession {
    /// Returns true while any request is using this session.
    pub(super) fn is_in_use(&self) -> bool {
        self.client.is_in_use()
    }

    /// Returns why this session can no longer be used, if that is the case.
    pub(super) fn stale_reason(&self) -> Option<String> {
        // Never serve results cached by a process that no longer exists.
        if !self.client.is_alive() {
            return Some("language server exited".to_string());
        }
        let watcher = self.watcher.as_ref();
        if let Some(reason) = watcher.and_then(WorkspaceWatcher::overflowed) {
            return Some(reason.to_string());
        }
        if self.is_config_outdated() {
            return Some("the project configuration changed".to_string());
        }
        if self.has_other_packages() {
            return Some("packages were installed or removed".to_string());
        }
        // Compare against the branch at startup without updating it, so that every
        // concurrent request notices the switch.
        let switch = self.git_head.clone()?.check_changed()?;
        Some(format!(
            "branch switched from {} to {}",
            switch.previous, switch.current
        ))
    }

    /// Tells the server about the files that changed since the last call.
    pub(super) async fn send_watched_events(
        &self,
        documents: &mut DocumentSyncState,
    ) -> Result<()> {
        let mut events: Vec<WatchedFileEvent> = self
            .watcher
            .iter()
            .flat_map(WorkspaceWatcher::drain_pending)
            .collect();
        if events.is_empty() {
            return Ok(());
        }
        for event in &events {
            documents.note_event(&event.path);
        }
        let language = self.client.language();
        let has_config = events
            .iter()
            .any(|event| event.path.extension().is_some_and(|name| name == "json"));
        if has_config && matches!(language, Language::TypeScript | Language::JavaScript) {
            *lock(&self.config_changed_at) = Some(Instant::now());
        }
        let outdates = |event: &WatchedFileEvent| self.outdates(&event.path, event.change_type);
        if events.iter().any(outdates) {
            self.config_outdated.store(true, Ordering::SeqCst);
        }
        if language == Language::Php {
            // The next server reads them, after a look at what they would make it run.
            events.retain(|event| !outdates(event));
        }
        // The event of an edit that was already sent as a document may arrive late.
        let is_edit = events
            .iter()
            .any(|event| is_relevant(&event.path, language) && !documents.is_synced(&event.path));
        let reads_late = language == Language::CSharp;
        if reads_late {
            self.announce_projects(&mut events)?;
        }
        if reads_late || self.client.capabilities().tsserver_requests {
            for event in &events {
                // It reliably notices on its own when a file is gone.
                if event.change_type != FileChangeType::Deleted
                    && is_relevant(&event.path, language)
                    && Language::from_path(&event.path).is_ok()
                {
                    documents.note_unread(event.path.clone());
                }
            }
        }
        if self.client.profile().watches_files {
            let sources = events.iter().filter(|event| {
                is_relevant(&event.path, language) && Language::from_path(&event.path).is_ok()
            });
            for event in sources {
                documents.note_unread(event.path.clone());
            }
        }
        for event in &events {
            if event.change_type == FileChangeType::Changed && is_overlooked(&event.path, language)
            {
                documents.note_unread(event.path.clone());
            }
        }
        match language {
            Language::Python => self.note_libraries(&events, documents),
            Language::Go => self.note_returned(&events, Language::Go),
            Language::TypeScript | Language::JavaScript | Language::Svelte => {
                self.note_returned(&events, Language::Svelte);
            }
            _ => {}
        }
        let has_import = self.client.progress().signal() == ReadinessSignal::WorkspaceImport;
        let is_any = |matches: fn(&WatchedFileEvent, bool) -> bool| {
            let mut relevant = events
                .iter()
                .filter(|event| is_relevant(&event.path, language));
            has_import
                && relevant.any(|event| matches(event, Language::from_path(&event.path).is_ok()))
        };
        let is_build_changed = is_any(|_, is_source| !is_source);
        let is_source_deleted =
            is_any(|event, is_source| is_source && event.change_type == FileChangeType::Deleted);
        let java_builds = match language {
            Language::Java => {
                let changed = events.iter().map(|event| event.path.as_path());
                java::builds_to_load(changed, self.client.diagnostics_root())
            }
            _ => Vec::new(),
        };
        let changes: Vec<_> = events
            .into_iter()
            .map(|event| (event.uri, event.change_type))
            .collect();
        let revision = self.client.lock_diagnostics()?.revision();
        if changes
            .iter()
            .any(|(_, change)| *change == FileChangeType::Deleted)
        {
            // An open document is the truth about its file, so that a server may take no notice of
            // what happens to the file. `phpantom` would go on with the classes in it.
            self.close_deleted(documents, None).await?;
        }
        self.client.did_change_watched_files(&changes).await?;
        self.client.update_java_builds(&java_builds).await?;
        if is_build_changed {
            self.client.expect_project_reload();
        }
        if is_source_deleted {
            // `kotlin-lsp` repeats what it found in other files before, until any of them is
            // opened or edited.
            for (path, _) in documents.other_documents(Path::new(""), None) {
                self.close_document(documents, &path).await?;
            }
        }
        if is_edit {
            self.client.note_outdated(revision);
            documents.note_edit();
        } else {
            documents.note_change();
        }
        Ok(())
    }

    /// Notices the files in `language` among `events` that were gone and are back.
    ///
    /// `gopls` looks at a file again some time after it was told that it is gone. If the file is
    /// back by then, `gopls` takes it for one that was there all along, and keeps the errors about
    /// the missing package, whatever it is told. The extension of `tsserver` for Svelte goes on with
    /// what it made of the component before, so that all places in it are wrong. The server for Svelte
    /// keeps looking for a declaration next to the component that was never there.
    fn note_returned(&self, events: &[WatchedFileEvent], language: Language) {
        let mut gone = lock(&self.gone);
        for event in events {
            if !Language::from_path(&event.path).is_ok_and(|own| own == language) {
                continue;
            }
            if event.change_type == FileChangeType::Deleted {
                gone.insert(event.path.clone());
            } else if gone.contains(&event.path) {
                self.config_outdated.store(true, Ordering::SeqCst);
            }
        }
    }

    /// Remembers what a server for Python has to be told about changed `events`, because it takes
    /// the files for libraries.
    fn note_libraries(&self, events: &[WatchedFileEvent], documents: &mut DocumentSyncState) {
        let is_module = |event: &&WatchedFileEvent| Language::from_path(&event.path).is_ok();
        let mut modules = events.iter().filter(is_module).peekable();
        if modules.peek().is_none() {
            return;
        }
        let sources = Sources::of(&self.root);
        for event in modules.filter(|event| !sources.contain(&event.path)) {
            if event.change_type == FileChangeType::Changed {
                documents.note_unread(event.path.clone());
            } else {
                self.config_outdated.store(true, Ordering::SeqCst);
            }
        }
    }

    /// Returns true if a server for Python will never report on the document at `path` because of
    /// the order in which it has got to know the files. The session is replaced in that case, and
    /// this file is the first one in the next.
    pub(super) async fn is_silent_library(&self, path: &Path, uri: &str) -> Result<bool> {
        let has_report = || Ok::<_, CallwakeError>(self.client.lock_diagnostics()?.has_push(uri));
        if self.client.language() != Language::Python
            || has_report()?
            || self.documents.lock().await.is_first(path)
            || Sources::of(&self.root).contain(path)
        {
            return Ok(false);
        }
        // It answers this once it has analyzed the file.
        let params = json!({ "textDocument": { "uri": uri } });
        let answer = self.client.request("textDocument/diagnostic", params).await;
        let sent_by = Instant::now() + python::REPORT_DELAY;
        while answer.is_ok() && !has_report()? {
            if Instant::now() >= sent_by {
                self.config_outdated.store(true, Ordering::SeqCst);
                return Ok(true);
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        Ok(false)
    }

    /// Adds the projects to `events` that a C# server has to load again because of the others.
    fn announce_projects(&self, events: &mut Vec<WatchedFileEvent>) -> Result<()> {
        if self.client.progress().signal() != ReadinessSignal::ProjectsLoaded {
            return Ok(());
        }
        let mut projects = BTreeSet::new();
        for event in &*events {
            match csharp::effect_of(
                &event.path,
                event.change_type,
                self.client.diagnostics_root(),
            ) {
                Effect::None => {}
                Effect::Reload(project) => {
                    projects.insert(project);
                }
                Effect::Restart => self.config_outdated.store(true, Ordering::SeqCst),
            }
        }
        if projects.is_empty() {
            return Ok(());
        }
        events.retain(|event| !projects.contains(&event.path));
        for path in projects {
            events.push(WatchedFileEvent {
                uri: path_to_uri(&path)?,
                path,
                change_type: FileChangeType::Changed,
            });
        }
        self.client.expect_project_reload();
        Ok(())
    }

    /// Makes sure that the server knows the content of changed files that are not open, if it does
    /// not read them before it answers the next request.
    ///
    /// The file watchers of `tsserver` are no substitute. On macOS, they ignore a change that leaves the time
    /// of modification as it was, and everywhere they may be later than the next request.
    pub(super) async fn reload_unread_files(
        &self,
        documents: &mut DocumentSyncState,
    ) -> Result<()> {
        if self.client.profile().watches_files {
            let keeps_closed = self.client.language() != Language::Lua;
            self.show_unread_files(documents, keeps_closed).await?;
            if !keeps_closed {
                self.open_unread_files(documents, lua::WATCHER_DELAY)
                    .await?;
            }
            return Ok(());
        }
        match self.client.language() {
            Language::CSharp => return self.open_unread_files(documents, DISK_READ_DELAY).await,
            Language::Python => {
                let delay = python::LIBRARY_DELAY;
                return self.open_unread_files(documents, delay).await;
            }
            // They never read these from the disk, see [`is_overlooked`].
            Language::Go | Language::Java | Language::Kotlin => {
                return self.open_unread_files(documents, Duration::MAX).await;
            }
            _ => {}
        }
        // It answers nothing until it has loaded the project, which may take longer than a request
        // may. Until then, the files stay unread, so that no check is complete.
        for path in documents.unread_files() {
            if self.client.progress().is_loading(QueryScope::File) {
                break;
            }
            self.client.reload_file(&path_to_uri(&path)?).await?;
            documents.note_read(&path);
        }
        Ok(())
    }

    /// Opens changed files for a moment. What was in an open document counts at once for a server
    /// that otherwise finds out about changes on its own, some time after they were made. With
    /// `keeps_closed`, that includes files that it has not found before. Otherwise, only those that
    /// are gone are opened.
    async fn show_unread_files(
        &self,
        documents: &mut DocumentSyncState,
        keeps_closed: bool,
    ) -> Result<()> {
        let mut unread = documents.unread_files();
        unread.retain(|path| keeps_closed || !path.is_file());
        for path in unread {
            let uri = path_to_uri(&path)?;
            let language = Language::from_path(&path)?.lsp_language_id(&path);
            // Nothing is left of a file that is gone.
            let text = read_source_text(&path).unwrap_or_default();
            self.client.did_open(&uri, language, 1, &text).await?;
            self.client.did_close(&uri).await?;
            documents.note_read(&path);
        }
        Ok(())
    }

    /// Opens changed files, because the content of an open document counts at once, unless the
    /// server was told about the last change before `delay` and has read all of them.
    async fn open_unread_files(
        &self,
        documents: &mut DocumentSyncState,
        delay: Duration,
    ) -> Result<()> {
        let told_at = self.client.told_at();
        let mut has_read_all = told_at.is_none_or(|at| at.elapsed() >= delay);
        for path in documents.unread_files() {
            if !has_read_all {
                let pending = documents.diff_file(&path, Language::from_path(&path)?);
                if let Ok(pending) = &pending {
                    // The rest stays unread for now, so that no check is complete. Closing another
                    // one would make the server go back to what it has read from the disk.
                    if documents.excess_documents(pending).is_empty() {
                        self.open_document(documents, pending).await?;
                    } else if self.client.language() == Language::Lua {
                        self.client.await_lua_watcher().await;
                        has_read_all = true;
                    } else {
                        break;
                    }
                }
            }
            documents.note_read(&path);
        }
        Ok(())
    }

    /// Sends the document if it is not open yet.
    async fn open_document(
        &self,
        documents: &mut DocumentSyncState,
        pending: &PendingSync,
    ) -> Result<()> {
        if let SyncAction::Open {
            uri,
            language_id,
            version,
            text,
        } = &pending.action
        {
            let push_baseline = self.client.lock_diagnostics()?.revision();
            self.client
                .did_open(uri, language_id, *version, text)
                .await?;
            documents.commit(pending, push_baseline);
        }
        Ok(())
    }

    /// Returns true if the server may work with an old configuration for as long as it runs, see
    /// [`outdates_server`]. For C#, see [`Effect::Restart`]. A server for Python may not notice that
    /// a library is there or gone, see also [`Self::is_silent_library`], and others that a file is
    /// back, see [`Self::note_returned`]. For C and C++, see [`Self::has_other_options`].
    ///
    /// `tsserver` reads a file that `tsconfig.json` extends before it starts to watch it, and caches what
    /// it read even if projects are loaded again. If both files are written at the same time, it
    /// may keep an unfinished version, and says nothing about options that are missing or wrong.
    pub(super) fn is_config_outdated(&self) -> bool {
        let is_pending = |watcher: &WorkspaceWatcher| {
            let gone = lock(&self.gone);
            watcher.has_pending(|path, change| {
                let is_back = change != FileChangeType::Deleted && gone.contains(path);
                is_back || self.outdates(path, change)
            })
        };
        self.config_outdated.load(Ordering::SeqCst) || self.watcher.as_ref().is_some_and(is_pending)
    }

    /// Returns true if only a new server takes notice of the change, see [`outdates_server`].
    ///
    /// Some do not get over a build that was broken before: `gopls` repeats an old report once after
    /// that, and `kotlin-lsp` does not notice at all that its first one is corrected.
    fn outdates(&self, path: &Path, change: FileChangeType) -> bool {
        let language = self.client.language();
        let is_build = || is_relevant(path, language) && Language::from_path(path).is_err();
        let has_failed = || match language {
            Language::Go => self.client.progress().load_failure().is_some(),
            Language::Kotlin => self.client.progress().has_nothing_imported(),
            _ => false,
        };
        let has_old_solution = || {
            let root = self.client.diagnostics_root();
            language == Language::CSharp
                && self.client.progress().signal() != ReadinessSignal::ProjectsLoaded
                && csharp::outdates_solution(path, change, root)
        };
        outdates_server(path, change, language)
            || (is_build() && has_failed())
            || has_old_solution()
    }

    /// Returns why nothing will ever use the server for `root` again, even without a request.
    ///
    /// On Windows, Node.js reports the removal of a directory that it watches over and over again.
    /// A TypeScript server that is left alone after that keeps a processor busy, and its working
    /// directory cannot be removed.
    pub(super) fn obsolete_reason(&self, root: &Path) -> Option<&'static str> {
        let is_gone = match fs::read_dir(root) {
            Ok(mut entries) => entries.next().is_none(),
            Err(err) => err.kind() == ErrorKind::NotFound,
        };
        if is_gone {
            return Some("the project was removed");
        }
        self.has_other_packages()
            .then_some("packages were installed or removed")
    }

    /// Returns true if a server for C and C++ may use old options to compile the file at `path`. The
    /// session is replaced in that case.
    pub(super) fn has_other_options(&self, path: &Path) -> bool {
        if !matches!(self.client.language(), Language::C | Language::Cpp) {
            return false;
        }
        let changed = lock(&self.options).have_changed(path);
        if changed {
            self.config_outdated.store(true, Ordering::SeqCst);
        }
        changed
    }

    /// Returns true if packages were installed or removed since the server was started.
    pub(super) fn has_other_packages(&self) -> bool {
        let dependencies = self.dependencies.as_ref();
        dependencies.is_some_and(Dependencies::have_changed)
    }

    /// Waits until the server can be expected to know the current configuration of the project.
    pub(super) async fn wait_for_config_reload(&self) {
        if !self.client.capabilities().tsserver_requests {
            return;
        }
        let changed_at = *lock(&self.config_changed_at);
        if let Some(at) = changed_at {
            tokio::time::sleep_until((at + CONFIG_RELOAD_DELAY).into()).await;
        }
    }

    /// Waits until the watcher knows everything that was changed before now.
    #[cfg(unix)]
    pub(super) async fn await_changes(&self) {
        if let Some(watcher) = &self.watcher {
            watcher.catch_up().await;
        }
    }

    /// Returns true if changes of files that are not open are noticed.
    pub(super) fn watches_files(&self) -> bool {
        self.watcher.is_some()
    }

    /// Returns the files that changed without the server having been told yet, as far as they may
    /// affect diagnostics. `None` if there are too many to look at.
    pub(super) fn unsent_changes(&self, documents: &DocumentSyncState) -> Option<Vec<PathBuf>> {
        let Some(watcher) = &self.watcher else {
            return Some(Vec::new());
        };
        let mut changed = watcher.relevant_changes(self.client.language());
        if watcher.overflowed().is_some() || changed.len() > MAX_COMPARED_FILES {
            return None;
        }
        changed.retain(|path| !documents.is_synced(path));
        Some(changed)
    }

    /// Sends `didClose` for `path` and forgets the document. Also forgets its diagnostics, unless
    /// the server would not send them again once the document is open again.
    pub(super) async fn close_document(
        &self,
        documents: &mut DocumentSyncState,
        path: &Path,
    ) -> Result<()> {
        let uri = path_to_uri(path)?;
        self.client.did_close(&uri).await?;
        documents.forget(path);
        if !self.client.repeats_reports() && path.is_file() {
            return Ok(());
        }
        if let Ok(mut store) = self.client.lock_diagnostics() {
            store.clear_uri(&uri);
        }
        Ok(())
    }

    /// Closes tracked documents that were deleted from disk, except for those that were still there
    /// after `since`.
    pub(super) async fn close_deleted(
        &self,
        documents: &mut DocumentSyncState,
        since: Option<Instant>,
    ) -> Result<()> {
        for path in documents.deleted_files(since) {
            self.close_document(documents, &path).await?;
            documents.note_edit();
        }
        Ok(())
    }

    /// Sends the new content of open documents other than `requested` that changed on disk. Does not
    /// read those again that were read after `since`.
    pub(super) async fn update_other_documents(
        &self,
        documents: &mut DocumentSyncState,
        requested: &Path,
        since: Option<Instant>,
    ) -> Result<()> {
        let read_at = Instant::now();
        let mut others = documents.other_documents(requested, since);
        let compared = others.clone();
        let changed = run_blocking(move || Ok(changed_files(compared))).await?;
        others.retain(|(path, _)| !changed.contains(path));
        documents.note_same(&others, read_at);
        for path in changed {
            let language = Language::from_path(&path)?;
            let Ok(pending) = documents.diff_file(&path, language) else {
                // Deleted right now or no longer text. The server can read it from disk.
                self.close_document(documents, &path).await?;
                documents.note_edit();
                continue;
            };
            if let SyncAction::Change {
                uri,
                version,
                replaced_end,
                text,
                cause,
            } = &pending.action
            {
                let push_baseline = self.client.lock_diagnostics()?.revision();
                self.client
                    .did_change(uri, *version, *replaced_end, text, *cause)
                    .await?;
                documents.note_edit();
                documents.commit(&pending, push_baseline);
                self.client.did_save(uri, text).await?;
                if self.client.language() == Language::Svelte {
                    self.client.show_svelte_change(uri).await?;
                }
            }
        }
        Ok(())
    }
}

impl DaemonState {
    /// Returns the key of the session for the requests of `client` in `workspace`.
    pub(super) async fn session_key(
        &self,
        workspace: WorkspaceKey,
        client: &ClientContext,
    ) -> Result<SessionKey> {
        let remembered = (workspace, client.clone());
        let known = lock(&self.toolchains).get(&remembered).copied();
        if let Some((toolchain, found_at)) = known {
            if found_at.elapsed() < TOOLCHAIN_MAX_AGE {
                let workspace = remembered.0;
                return Ok(SessionKey {
                    workspace,
                    toolchain,
                });
            }
        }
        let (workspace, search) = (remembered.0.clone(), client.search_path());
        let toolchain = run_blocking(move || {
            // A broken configuration is reported when a server is started.
            let global = load_user_config().unwrap_or_default();
            let (language, root) = (workspace.language, &workspace.manifest_root);
            Ok(toolchain_id(language, root, &global, &search))
        })
        .await?;
        let key = SessionKey {
            workspace: remembered.0.clone(),
            toolchain,
        };
        let mut toolchains = lock(&self.toolchains);
        if toolchains.len() >= MAX_REMEMBERED_TOOLCHAINS {
            toolchains.retain(|_, (_, found_at)| found_at.elapsed() < TOOLCHAIN_MAX_AGE);
        }
        toolchains.insert(remembered, (toolchain, Instant::now()));
        Ok(key)
    }

    pub(super) async fn start_session(
        &self,
        key: &SessionKey,
        client: &ClientContext,
    ) -> Result<WorkspaceSession> {
        // Reading configuration and probing for servers block, the latter even runs
        // `rust-analyzer --version`, so keep them away from the threads serving requests.
        let (language, root) = (key.language, key.manifest_root.clone());
        let search = client.search_path();
        let (resolved, git_head, dependencies, roots) = run_blocking(move || {
            let global_cfg = load_user_config()?;
            let repo_cfg = load_repo_config(&root, &global_cfg)?;
            let resolved =
                resolve_server(language, &root, &global_cfg, repo_cfg.as_ref(), &search)?;
            let roots = project_roots(language, &root)?;
            let watched_root = match language {
                Language::Rust => roots.0,
                _ => watched_dir(&root, language),
            };
            // Before the server looks at them.
            let dependencies = Dependencies::of(&resolved, language);
            let git_head = GitHeadWatcher::for_workspace(&root);
            Ok((resolved, git_head, dependencies, (watched_root, roots.1)))
        })
        .await?;
        let (watched_root, diagnostics_root) = roots;
        self.logger.info(
            "daemon:session",
            &format!(
                "starting {} for {}: {} (found in {})",
                resolved.preset_id,
                key.manifest_root.display(),
                resolved.executable.display(),
                resolved.source.label()
            ),
        );

        // Watch from the start: files may change while the server is loading them. Setting
        // up the watcher walks the whole tree on some platforms.
        let watcher =
            tokio::task::spawn_blocking(move || WorkspaceWatcher::watch(&watched_root).ok());
        // The server itself has to be started from a long-lived runtime thread, because
        // Linux ties its life to the thread that spawned it.
        let client = LspClient::spawn_and_initialize(
            &resolved,
            &key.manifest_root,
            &diagnostics_root,
            key.language,
            self.config.hang_limit(),
            self.logger.clone(),
        )
        .await?;
        if lock(&self.pool).hung.remove(key) {
            client.allow_more_time();
        }

        let refresh = client.profile().refresh;
        Ok(WorkspaceSession {
            client: Arc::new(client),
            preset_id: resolved.preset_id,
            executable: resolved.executable,
            root: key.manifest_root.clone(),
            watcher: watcher.await.unwrap_or_default(),
            git_head,
            dependencies,
            config_changed_at: Mutex::new(None),
            config_outdated: AtomicBool::new(false),
            gone: Mutex::default(),
            options: Mutex::default(),
            documents: AsyncMutex::new(DocumentSyncState::with_max_open(
                self.config.max_open_documents,
                refresh,
            )),
        })
    }
}

/// Returns the directory of the project that a server for `language` loads when it is started in
/// `manifest_root`, and the directory whose files count as part of the workspace.
fn project_roots(language: Language, manifest_root: &Path) -> Result<(PathBuf, PathBuf)> {
    let project_root = match language {
        // The server loads all packages of the workspace, wherever it is started.
        Language::Rust => cargo_workspace_root(manifest_root),
        _ => manifest_root.to_path_buf(),
    };
    // The checkout around the project, or else the project itself. Looking for it from a package
    // would end there outside of git, and leave out the other packages.
    let diagnostics_root = resolve_workspace_root(&project_root)?;
    Ok((project_root, diagnostics_root))
}

/// Runs blocking file system or process work on the thread pool meant for it.
pub(super) async fn run_blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T> + Send + 'static,
) -> Result<T> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(DaemonError::BackgroundTask)?
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn cargo_workspaces_are_one_project_with_and_without_git() {
        let tmp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        let workspace = root.join("workspace");
        let package = workspace.join("a");
        fs::create_dir_all(&package).unwrap();
        fs::write(
            workspace.join("Cargo.toml"),
            "[workspace]\nmembers = [\"a\"]\n",
        )
        .unwrap();
        fs::write(package.join("Cargo.toml"), "[package]\nname = \"a\"\n").unwrap();

        let roots = |language| project_roots(language, &package).unwrap();
        assert_eq!(
            roots(Language::Rust),
            (workspace.clone(), workspace.clone())
        );
        assert_eq!(roots(Language::Python), (package.clone(), package.clone()));

        fs::create_dir(root.join(".git")).unwrap();
        assert_eq!(roots(Language::Rust), (workspace.clone(), root.clone()));
        assert_eq!(roots(Language::Python), (package.clone(), root.clone()));
    }
}
