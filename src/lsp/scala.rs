//! What is special about Metals, the language server for Scala.
//!
//! It imports the build of a project first, which takes a while, and then compiles the project with
//! its help. One of its commands returns once the open files and everything that depends on them
//! are compiled, but until the build is imported, it returns at once and has compiled nothing. The
//! same goes for files that do not belong to the build.

use std::collections::HashSet;
use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tokio::time::{sleep, timeout};

use crate::daemon::files::read_text_within;
use crate::daemon::root::{is_path_within_root, Language};
use crate::daemon::sync::{outdates_server, FileChangeType};
use crate::error::{CallwakeError, DaemonError, Result};
use crate::lsp::client::LspClient;
use crate::lsp::data::prepare_data_dir;
use crate::lsp::launch::Launch;
use crate::lsp::readiness::{ProgressTracker, QueryScope};
use crate::lsp::uri::{display_path, uri_to_path};
use crate::lsp::verdict::Verdict;
use crate::tools::sources::read_other_files;

/// Command that compiles the projects of the open files, and those that depend on them.
const COMPILE_COMMAND: &str = "compile-cascade";

/// Command that returns the names of all parts of the build.
const TARGETS_COMMAND: &str = "list-build-targets";

/// Command that returns, among others, a description of a part of the build.
const DESCRIBE_COMMAND: &str = "file-decode";

/// Command that imports the build, whether or not that seems necessary.
const IMPORT_COMMAND: &str = "build-import";

/// Directory in a project with the description of the build that was imported last.
const EXPORT_DIR: &str = ".bloop";

/// File in the directory of the server's data with the [`BuildState`] that was imported last.
const IMPORTED_FILE: &str = "imported-build";

/// Starts the log message that follows the import of a build, after a symbol.
const IMPORT_END: &str = "Indexing complete!";

/// Starts the message about a build that could not be imported. No later one withdraws it.
const IMPORT_FAILURE: &str = "Import project failed";

/// The same for one of which only some parts could be imported.
const PARTIAL_IMPORT_FAILURE: &str = "Import project partially failed";

/// Why there are no answers then.
pub(super) const NO_IMPORT: &str = "the build could not be imported, so the language server knows \
                                    nothing about the project (see .metals/metals.log)";

/// How long to wait before the same question is asked again, to see if the answer has changed.
pub(super) const REPEAT_DELAY: Duration = Duration::from_millis(300);

/// How often to do that at most.
pub(super) const MAX_REPEATED_ANSWERS: usize = 20;

/// How long to wait for the server to notice that files of its index were written.
const INDEX_DELAY: Duration = Duration::from_secs(1);

/// Starts the titles of work that [`LspClient::compile_scala`] waits for, or that only speeds up
/// later requests.
const OWN_WORK: [&str; 2] = ["Compiling", "Loading presentation compiler"];

/// Most files that may change for a new name. Metals writes to those that are not open itself if
/// there are more.
const MAX_RENAMED_FILES: u32 = 1_000_000;

pub fn configure(launch: &mut Launch) {
    launch.options = options();
    launch.set_settings(json!({ "metals": { "autoImportBuilds": "all" } }));
}

fn options() -> Value {
    json!({
        // Otherwise, it changes the files that are not open on its own when the next one is saved.
        "openFilesOnRenameProvider": true,
        "renameFileThreshold": MAX_RENAMED_FILES,
        "statusBarProvider": "log-message",
        "isHttpEnabled": false,
        "inputBoxProvider": false,
        "quickPickProvider": false,
        "executeClientCommandProvider": false,
        "didFocusProvider": false
    })
}

/// What the files that describe the build of a project say.
///
/// Metals imports a build again when it notices that one of them was changed. One that was changed
/// while no server was running goes unnoticed, so that a library that was added since is missing.
#[derive(Debug)]
pub(super) struct BuildState {
    digest: String,
    changed_at: Option<SystemTime>,
}

impl BuildState {
    /// Reads the build of the project in `root`. Returns `None` if Metals keeps no copy of it.
    fn of(root: &Path) -> Option<Self> {
        let exported = exported_at(root)?;
        let mut files = Vec::new();
        let keep = |path: &Path, text: String| {
            let is_build = outdates_server(path, FileChangeType::Changed, Language::Scala);
            is_build.then(|| (path.to_path_buf(), text))
        };
        files.extend(read_other_files(root, root, keep).1.into_iter().flatten());
        let sources = fs::read_dir(root.join("project")).into_iter().flatten();
        for entry in sources.flatten() {
            let text = read_text_within(root, &entry.path()).ok();
            let is_source = entry.path().extension().is_some_and(|name| name == "scala");
            files.extend(
                text.filter(|_| is_source)
                    .and_then(|text| keep(&entry.path(), text)),
            );
        }
        files.sort();
        let mut digest = Sha256::new();
        for (path, text) in &files {
            digest.update(display_path(path));
            digest.update([0]);
            digest.update(text);
            digest.update([0]);
        }
        let times = files
            .iter()
            .filter_map(|(path, _)| fs::metadata(path).ok()?.modified().ok());
        Some(Self {
            digest: digest
                .finalize()
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect(),
            changed_at: times.max().filter(|&time| time > exported),
        })
    }

    /// Returns true if this is not what was imported last, whose digest is stored in `file`.
    fn is_new(&self, file: &Path) -> bool {
        match fs::read_to_string(file) {
            Ok(imported) => imported != self.digest,
            // It was imported without this program, or just now for the first time.
            Err(_) => self.changed_at.is_some(),
        }
    }
}

/// Returns when Metals wrote down the build of the project in `root`.
fn exported_at(root: &Path) -> Option<SystemTime> {
    let entries = fs::read_dir(root.join(EXPORT_DIR)).ok()?.flatten();
    let files = entries.filter(|entry| entry.path().extension().is_some_and(|name| name == "json"));
    let times = files.filter_map(|entry| entry.metadata().ok()?.modified().ok());
    times.max()
}

/// Something in a message that matters for what is known about the project.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ImportNews {
    Done,
    Failed(&'static str),
}

/// Recognizes the messages about the import of the build.
pub(super) fn import_news(message: &str) -> Option<ImportNews> {
    if message.starts_with(IMPORT_FAILURE) {
        Some(ImportNews::Failed(NO_IMPORT))
    } else if message.starts_with(PARTIAL_IMPORT_FAILURE) {
        Some(ImportNews::Failed(
            "the build could not be imported without errors (see .metals/metals.log)",
        ))
    } else {
        let has_ended = message.trim_end().ends_with(IMPORT_END);
        has_ended.then_some(ImportNews::Done)
    }
}

/// Returns true if progress with this title is about a compilation. Metals starts some on its own, for
/// files that were opened or saved.
pub(super) fn is_compilation(title: &str) -> bool {
    title.starts_with(OWN_WORK[0])
}

/// Returns true if progress with this title has nothing to do with importing the build.
pub(super) fn is_own_work(title: &str) -> bool {
    OWN_WORK.iter().any(|start| title.starts_with(start))
}

/// A part of the build that is compiled at once, such as the tests.
#[derive(Debug, Default)]
struct Part {
    /// The directories and files that it compiles.
    sources: Vec<PathBuf>,
    /// Where the compiler writes its results, and an index of each file.
    classes: Option<PathBuf>,
}

impl Part {
    /// Reads the description of a part of the build.
    fn parse(description: &str) -> Self {
        const SUFFIXES: [&str; 3] = ["/* (generated)", "/* (empty)", "/*"];
        let section = |name: &'static str| {
            let lines = description.lines().skip_while(move |line| *line != name);
            let lines = lines.skip(1).map_while(|line| line.strip_prefix("  "));
            lines.filter(|line| *line != "NONE")
        };
        let sources = section("Sources").map(|line| {
            let directory = SUFFIXES.iter().find_map(|end| line.strip_suffix(end));
            PathBuf::from(directory.unwrap_or(line))
        });
        let classes = section("Classes Directory").chain(section("Scala Classes Directory"));
        Self {
            sources: sources.collect(),
            classes: classes.filter_map(|uri| uri_to_path(uri).ok()).next(),
        }
    }

    /// Returns the file with the index of a source file, which has this path within the project.
    fn index_of(&self, path: &Path) -> Option<PathBuf> {
        let index = self.classes.as_ref()?.join("META-INF").join("semanticdb");
        let mut name = index.join(path).into_os_string();
        name.push(".semanticdb");
        Some(PathBuf::from(name))
    }
}

/// How far the server is with the build as it is now, see [`LspClient::import_changed_build`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) enum BuildCheck {
    #[default]
    Open,
    /// It was asked to import the build when [`ProgressTracker::settle_count`] had this value.
    Importing(u64),
    Imported,
    Done,
}

/// What the build consists of. Each part is a place in the list.
#[derive(Debug)]
pub(super) struct Build {
    /// Value of [`crate::lsp::readiness::ProgressTracker::settle_count`] when it was asked for.
    import: u64,
    parts: Vec<Part>,
    /// The parts that were compiled since the last edit, see [`LspClient::edits_sent_and_built`].
    compiled: HashSet<usize>,
}

impl Build {
    fn parts_of<'a>(&'a self, file: &'a Path) -> impl Iterator<Item = usize> + 'a {
        let parts = self.parts.iter().enumerate();
        let has_file = |part: &Part| {
            let mut sources = part.sources.iter();
            sources.any(|path| is_path_within_root(file, path))
        };
        parts
            .filter(move |(_, part)| has_file(part))
            .map(|(part, _)| part)
    }

    /// Returns the parts that any of the files with these addresses belong to.
    fn parts_of_all(&self, uris: &[String]) -> HashSet<usize> {
        let files: Vec<PathBuf> = uris
            .iter()
            .filter_map(|uri| uri_to_path(uri).ok())
            .collect();
        files.iter().flat_map(|file| self.parts_of(file)).collect()
    }
}

/// A document that was changed since Metals has last compiled it.
#[derive(Debug)]
pub(super) struct EditedDocument {
    pub(super) version: i32,
    pub(super) text: String,
    pub(super) is_open: bool,
    /// The number of this change, see [`LspClient::edits_sent_and_built`].
    pub(super) edit: u64,
}

impl LspClient {
    /// Waits until the project was compiled with the current content of `uri`.
    pub(crate) async fn settle_metals(&self, uri: &str, deadline: Instant) -> Result<Verdict> {
        if !self.compile_scala(deadline).await? {
            return Ok(Verdict::partial(
                "the language server is still compiling the project",
            ));
        }
        let file = uri_to_path(uri)?;
        let build = self.build().lock().await;
        let is_compiled = build.as_ref().is_some_and(|build| {
            let mut parts = build.parts_of(&file);
            parts.any(|part| build.compiled.contains(&part))
        });
        drop(build);
        if !is_compiled {
            return Ok(Verdict::partial(
                "this file belongs to no part of the build, so it is not compiled",
            ));
        }
        // Errors in the syntax of one file keep the compiler from looking at the types in others.
        Ok(match self.obstacle_elsewhere(uri, |_| true)? {
            Some(obstacle) => Verdict::partial(obstacle),
            None => Verdict::complete(),
        })
    }

    /// Compiles the parts of the build that files are open of, and those that depend on them, unless
    /// that was done since the last edit. Returns false if it takes until `deadline`.
    pub(crate) async fn compile_scala(&self, deadline: Instant) -> Result<bool> {
        let left = || deadline.saturating_duration_since(Instant::now());
        // What another compilation reports may be about what the files contained before, and come after
        // the reports of the one that is asked for here. Each one starts by taking all errors back.
        let is_compiling = ProgressTracker::is_compiling;
        // Most of those that wait for a compilation then need none of their own.
        let Ok(mut known) = timeout(left(), self.build().lock()).await else {
            return Ok(false);
        };
        loop {
            if !self
                .wait_until_loaded(QueryScope::Project, deadline)
                .await?
            {
                return Ok(false);
            }
            if !self.wait_while(is_compiling, deadline).await? {
                return Ok(false);
            }
            if !self.import_changed_build(deadline).await? {
                return Ok(false);
            }
            let import = self.progress().settle_count();
            if known.as_ref().is_none_or(|build| build.import != import) {
                *known = self.ask_for_build(import, deadline).await?;
            }
            let Some(build) = known.as_mut() else {
                return Ok(false);
            };
            let open = self.open_documents();
            let (edits, built) = self.edits_sent_and_built();
            if edits != built {
                build.compiled.clear();
            }
            let wanted = build.parts_of_all(&open);
            if edits == built && wanted.is_subset(&build.compiled) {
                return Ok(true);
            }
            let params = json!({ "command": COMPILE_COMMAND, "arguments": [] });
            let asked = self.request_within("workspace/executeCommand", params, left());
            if answer_to(asked.await)?.is_none() || !self.wait_while(is_compiling, deadline).await?
            {
                return Ok(false);
            }
            if !self.repeat_scala_reports(edits, deadline).await? {
                return Ok(false);
            }
            let progress = self.progress();
            if progress.settle_count() == import && !progress.is_loading(QueryScope::Project) {
                // What was closed in the meantime may have been closed before.
                let still_open = build.parts_of_all(&self.open_documents());
                build.compiled.extend(wanted.intersection(&still_open));
                self.note_built(edits);
                return Ok(true);
            }
        }
    }

    /// Has the server report again on the documents of the first `edits` changes, all of which it has
    /// compiled. Returns false if that takes until `deadline`.
    ///
    /// When it is told of a change, or has parsed the new text, it repeats what it knows about the
    /// file. It also watches the files itself, though, and may have compiled them before. Then
    /// these old errors can come after the new report, and would stay. What a change with the same
    /// text makes it report is right, because nothing is being compiled any more.
    async fn repeat_scala_reports(&self, edits: u64, deadline: Instant) -> Result<bool> {
        let left = || deadline.saturating_duration_since(Instant::now());
        let is_done = |document: &EditedDocument| document.edit <= edits;
        let edited = self.edited_documents();
        let first = edited.lock().await.iter().find_map(|(uri, document)| {
            let is_open = is_done(document) && document.is_open;
            is_open.then(|| uri.clone())
        });
        if let Some(uri) = first {
            // It answers this once it has parsed all files. The answer changes nothing.
            let start = json!({ "line": 0, "character": 0 });
            let params = json!({
                "textDocument": { "uri": uri },
                "range": { "start": start, "end": start },
                "options": { "tabSize": 2, "insertSpaces": true }
            });
            let parsed = self.request_within("textDocument/rangeFormatting", params, left());
            match parsed.await {
                Ok(_) | Err(CallwakeError::LspRpc { .. }) => {}
                Err(CallwakeError::Timeout(_)) => return Ok(false),
                Err(err) => return Err(err),
            }
        }
        // No other change can come in between.
        let mut documents = edited.lock().await;
        let repeated = documents.extract_if(|_, document| is_done(document));
        let repeated: Vec<(String, EditedDocument)> = repeated.collect();
        if repeated.is_empty() {
            return Ok(true);
        }
        for (uri, document) in repeated {
            let change = json!({
                "textDocument": { "uri": uri, "version": document.version },
                "contentChanges": [{ "text": document.text }]
            });
            self.notify("textDocument/didChange", change).await?;
            if !document.is_open {
                let closed = json!({ "textDocument": { "uri": uri } });
                self.notify("textDocument/didClose", closed).await?;
            }
        }
        drop(documents);
        self.wait_for_barrier(left()).await
    }

    /// Has the server import the build if it goes on with an older one. Returns false if that takes
    /// until `deadline`.
    async fn import_changed_build(&self, deadline: Instant) -> Result<bool> {
        let mut checked = self.build_check().lock().await;
        if *checked == BuildCheck::Done {
            return Ok(true);
        }
        let root = self.root().to_path_buf();
        let read = tokio::task::spawn_blocking(move || {
            let file = prepare_data_dir("metals", &root)?.join(IMPORTED_FILE);
            Ok::<_, CallwakeError>((BuildState::of(&root), file))
        });
        let (Some(state), file) = read.await.map_err(DaemonError::BackgroundTask)?? else {
            *checked = BuildCheck::Done;
            return Ok(true);
        };
        if *checked == BuildCheck::Open && state.is_new(&file) {
            // It is known again once the import has succeeded.
            let _ = fs::remove_file(&file);
            *checked = BuildCheck::Importing(self.progress().settle_count());
            let params = json!({ "command": IMPORT_COMMAND, "arguments": [] });
            let left = deadline.saturating_duration_since(Instant::now());
            let asked = self.request_within("workspace/executeCommand", params, left);
            if answer_to(asked.await)?.is_some() {
                *checked = BuildCheck::Imported;
            }
        }
        if let BuildCheck::Importing(before) = *checked {
            let is_importing = |progress: &ProgressTracker| progress.settle_count() == before;
            if !self.wait_while(is_importing, deadline).await? {
                return Ok(false);
            }
        }
        if !self
            .wait_until_loaded(QueryScope::Project, deadline)
            .await?
        {
            return Ok(false);
        }
        *checked = BuildCheck::Done;
        if self.progress().import_problem().is_none() {
            fs::write(&file, &state.digest)?;
        }
        Ok(true)
    }

    /// Returns what the build consists of, or `None` if the server does not say so until `deadline`.
    async fn ask_for_build(&self, import: u64, deadline: Instant) -> Result<Option<Build>> {
        let ask = |command: &str, arguments: Value| {
            let params = json!({ "command": command, "arguments": arguments });
            let left = deadline.saturating_duration_since(Instant::now());
            self.request_within("workspace/executeCommand", params, left)
        };
        let Some(targets) = answer_to(ask(TARGETS_COMMAND, json!([])).await)? else {
            return Ok(None);
        };
        // Any file of the project will do.
        let open = self.open_documents();
        let folder = open.first().and_then(|uri| uri.rsplit_once('/'));
        let folder = folder.map_or("file:///", |(folder, _)| folder);
        let mut parts = Vec::new();
        for name in targets.as_array().into_iter().flatten() {
            let name = percent_encoded(name.as_str().unwrap_or_default());
            let target = format!("metalsDecode:{folder}/{name}.metals-buildtarget");
            let Some(described) = answer_to(ask(DESCRIBE_COMMAND, json!([target])).await)? else {
                return Ok(None);
            };
            let description = described["value"].as_str().unwrap_or_default();
            parts.push(Part::parse(description));
        }
        Ok(Some(Build {
            import,
            parts,
            compiled: HashSet::new(),
        }))
    }
}

impl LspClient {
    /// Has the server look up what it knows of the files that it was told about changes of.
    ///
    /// It leaves them out when it is asked what a move changes until the compiler writes their
    /// index again. If they got their old content back, the compiler never does.
    pub(super) async fn renew_index(&self) {
        let known = self.build().lock().await;
        let Some(build) = known.as_ref() else {
            return;
        };
        let mut is_renewed = false;
        for uri in self.take_changed_documents() {
            let Ok(file) = uri_to_path(&uri) else {
                continue;
            };
            if !is_path_within_root(&file, self.root()) {
                continue;
            }
            // Only one of the two paths may have the prefix of long paths.
            let above = self.root().components().count();
            let path: PathBuf = file.components().skip(above).collect();
            let parts = build.parts_of(&file).map(|part| &build.parts[part]);
            for index in parts.filter_map(|part| part.index_of(&path)) {
                // The server watches the directory.
                let opened = File::options().write(true).open(index);
                let renewed = opened.and_then(|index| index.set_modified(SystemTime::now()));
                is_renewed |= renewed.is_ok();
            }
        }
        drop(known);
        if is_renewed {
            sleep(INDEX_DELAY).await;
        }
    }
}

/// Returns the answer, or `None` if there is none in time. Fails if there will never be one.
fn answer_to(asked: Result<Value>) -> Result<Option<Value>> {
    match asked {
        Ok(answer) => Ok(Some(answer)),
        Err(CallwakeError::ServerExited(reason)) => Err(CallwakeError::ServerExited(reason)),
        Err(_) => Ok(None),
    }
}

/// Writes the name of a part of the build the way a URI needs it.
fn percent_encoded(name: &str) -> String {
    use std::fmt::Write as _;
    let mut encoded = String::new();
    for byte in name.bytes() {
        if byte.is_ascii_alphanumeric() || b"-_.".contains(&byte) {
            encoded.push(char::from(byte));
        } else {
            let _ = write!(encoded, "%{byte:02X}");
        }
    }
    encoded
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn changed_builds_are_imported_again() {
        let dir = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(dir.path()).unwrap();
        let write = |name: &str, text: &str, age: u64| {
            let path = root.join(name);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, text).unwrap();
            let file = File::options().write(true).open(&path).unwrap();
            let time = SystemTime::now() - Duration::from_secs(age);
            file.set_modified(time).unwrap();
        };
        let imported = root.join("imported");
        write("build.sbt", "a", 20);
        write("project/Dependencies.scala", "b", 20);
        assert!(BuildState::of(&root).is_none());

        // Nobody knows more than the time.
        write(".bloop/shop.json", "{}", 10);
        assert!(!BuildState::of(&root).unwrap().is_new(&imported));
        write("project/Dependencies.scala", "c", 0);
        let state = BuildState::of(&root).unwrap();
        assert!(state.is_new(&imported));

        fs::write(&imported, &state.digest).unwrap();
        assert!(!state.is_new(&imported));
        write("src/main/scala/A.scala", "d", 0);
        write("project/metals.sbt", "d", 0);
        assert!(!BuildState::of(&root).unwrap().is_new(&imported));
        write("app/build.sbt", "e", 30);
        assert!(BuildState::of(&root).unwrap().is_new(&imported));
    }

    #[test]
    fn metals_never_writes_to_files_itself() {
        // The names are those in its class `InitializationOptions`.
        assert_eq!(options()["openFilesOnRenameProvider"], true);
        assert!(options()["renameFileThreshold"].as_u64() > Some(100_000));
    }

    #[test]
    fn the_end_of_an_import_is_told_from_other_messages() {
        let news = [
            (" Indexing complete!", Some(ImportNews::Done)),
            ("\u{1f680} Indexing complete!", Some(ImportNews::Done)),
            ("Compiled root (3.09s)", None),
            (
                "Import project failed, no functionality will work. See the logs for more details",
                Some(ImportNews::Failed(NO_IMPORT)),
            ),
        ];
        for (message, expected) in news {
            assert_eq!(import_news(message), expected, "{message}");
        }
        let partial = "Import project partially failed, limited functionality may work";
        assert!(matches!(import_news(partial), Some(ImportNews::Failed(_))));
        assert_ne!(import_news(partial), Some(ImportNews::Failed(NO_IMPORT)));

        assert!(is_own_work("Compiling root") && is_compilation("Compiling root"));
        assert!(!is_compilation("Loading presentation compiler"));
        assert!(!is_own_work("Importing build"));
        assert!(!is_own_work("Indexing"));
    }

    #[test]
    fn files_outside_the_build_are_recognized() {
        let description = "Target\n  root\n\nBase Directory\n  file:///w/\n\nSources\n  \
                           /w/src/main/scala/*\n  /w/src/main/scala-3/* (empty)\n  \
                           /w/target/src_managed/* (generated)\n  /w/Single.scala\n\n\
                           Classes Directory\n  file:///C:/w/target/classes/\n\nClasspath\n";
        let root = Part::parse(&description.replace('\n', "\r\n"));
        assert_eq!(root.sources.len(), 4);
        let index = root.index_of(Path::new("src/Main.scala")).unwrap();
        let end = Path::new("w/target/classes/META-INF/semanticdb/src/Main.scala.semanticdb");
        assert!(index.ends_with(end), "{index:?}");
        let tools = Part {
            sources: vec![PathBuf::from("/w/tools/src")],
            classes: None,
        };
        let build = Build {
            import: 1,
            parts: vec![root, tools],
            compiled: HashSet::new(),
        };
        let parts = |file: &str| build.parts_of(Path::new(file)).collect::<Vec<_>>();
        assert_eq!(parts("/w/tools/src/Report.scala"), [1]);
        let includes = |file: &str| parts(file) == [0];
        assert!(includes("/w/src/main/scala/shop/Main.scala"));
        assert!(includes("/w/src/main/scala-3/New.scala"));
        assert!(includes("/w/target/src_managed/Info.scala"));
        assert!(includes("/w/Single.scala"));
        assert!(!includes("/w/examples/Demo.scala"));
        assert!(!includes("/w/target/classes/Main.scala"));

        for nothing in ["Build target x not found", "Sources\n  NONE\n"] {
            let part = Part::parse(nothing);
            assert!(part.sources.is_empty() && part.classes.is_none());
        }
        assert_eq!(percent_encoded("root-test (js)"), "root-test%20%28js%29");
    }
}
