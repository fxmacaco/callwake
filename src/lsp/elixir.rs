//! What is special about Expert, the official language server for Elixir.
//!
//! It runs `mix compile` after a document was saved, and then compiles those that were changed on
//! their own. It reports what it finds, but not that it is done. Hence it is given a document with
//! an error of its own after each save: the report on it comes after all others.
//!
//! Scripts do not belong to what `mix` compiles. The server only looks at them after a change, and
//! not when they are opened, see [`is_script`].

use std::collections::hash_map::DefaultHasher;
use std::collections::HashMap;
use std::fs;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};

use crate::daemon::sync::Cause;
use crate::error::Result;
use crate::lsp::client::LspClient;
use crate::lsp::diagnostics::QueryTarget;
use crate::lsp::encoding::Position;
use crate::lsp::launch::Launch;
use crate::lsp::readiness::ReadinessSignal;
use crate::lsp::uri::{path_to_uri, uri_to_path};
use crate::lsp::verdict::Verdict;

/// Name of the document that only the server knows. It is never written to disk. The server compiles
/// documents in the order of their addresses, and no other address below the same directory comes
/// after this one.
const FENCE_FILE: &str = "~callwake_fence.ex";

/// Number of documents up to which the server keeps to that order. It has them in a map, which is
/// only sorted while it has 32 entries or fewer.
const MAX_SORTED: u64 = 30;

/// What its only line starts with, followed by a number.
const FENCE_NAME: &str = "callwake_fence_";

/// Time after which the document is sent again. The server does not compile anything while it
/// starts.
const FENCE_INTERVAL: Duration = Duration::from_secs(3);

/// Number of versions of a file that are remembered. All that count were written in one second.
const MAX_VERSIONS: usize = 8;

pub fn configure(launch: &mut Launch) {
    launch.set_settings(json!({ "compileOnType": true }));
}

/// Counts the versions of documents that the server was told about, and those that it has compiled.
#[derive(Debug, Default)]
pub struct CompiledDocuments {
    pub sent: AtomicU64,
    pub compiled: AtomicU64,
    /// Set once nothing came in time because of an error in `mix.exs`.
    pub has_broken_build: AtomicBool,
    pub sources: SeenSources,
}

/// The sources that the server was told about.
///
/// `mix` takes a file for unchanged if it has the same size as before and was written in the same
/// second. Then it goes on with the module as it was.
#[derive(Debug)]
pub struct SeenSources {
    /// The latest versions of each file.
    known: Mutex<HashMap<PathBuf, Vec<Seen>>>,
    /// When the server was started, in seconds. It has compiled what was there before.
    started: u64,
    /// Set if `mix` overlooks a change.
    is_overlooked: AtomicBool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Seen {
    seconds: u64,
    size: u64,
    digest: u64,
}

impl Default for SeenSources {
    fn default() -> Self {
        Self {
            known: Mutex::default(),
            started: seconds(SystemTime::now()).unwrap_or_default(),
            is_overlooked: AtomicBool::new(false),
        }
    }
}

fn seconds(time: SystemTime) -> Option<u64> {
    Some(time.duration_since(UNIX_EPOCH).ok()?.as_secs())
}

impl SeenSources {
    /// Notes what `path` contains now. With `is_changed`, it was something else before.
    pub fn note(&self, path: &Path, is_changed: bool) {
        let Some(now) = Seen::of(path) else {
            return;
        };
        let Ok(mut known) = self.known.lock() else {
            return;
        };
        let versions = known.entry(path.to_path_buf()).or_default();
        // Something has given it an old date, which may be the one that it had.
        let is_old = is_changed && now.seconds < self.started && !versions.contains(&now);
        // It may have been seen between two steps of an edit, so the latest one is not all.
        if is_old || versions.iter().any(|seen| now.is_overlooked_after(*seen)) {
            self.is_overlooked.store(true, Ordering::SeqCst);
        }
        versions.retain(|seen| *seen != now);
        if versions.len() == MAX_VERSIONS {
            versions.remove(0);
        }
        versions.push(now);
    }
}

impl Seen {
    fn of(path: &Path) -> Option<Self> {
        if path.extension()? != "ex" {
            return None;
        }
        let written = fs::metadata(path).ok()?.modified().ok()?;
        let content = fs::read(path).ok()?;
        let mut hasher = DefaultHasher::new();
        content.hash(&mut hasher);
        Some(Self {
            seconds: seconds(written)?,
            size: content.len() as u64,
            digest: hasher.finish(),
        })
    }

    fn is_overlooked_after(self, before: Self) -> bool {
        (self.seconds, self.size) == (before.seconds, before.size) && self.digest != before.digest
    }
}

/// Deletes what the server has compiled of the project itself, so that it does so again. This is in
/// a directory of its own, and not what `mix` has on the command line.
fn forget_build(root: &Path) -> std::io::Result<()> {
    let below = |dir: &Path| -> Vec<PathBuf> {
        let entries = fs::read_dir(dir).into_iter().flatten().flatten();
        entries.map(|entry| entry.path()).collect()
    };
    let mut dirs = vec![root.join(".expert/build")];
    // The versions of Erlang and Elixir, and the environment.
    for _ in 0..3 {
        dirs = dirs.iter().flat_map(|dir| below(dir)).collect();
    }
    for app in dirs.iter().flat_map(|dir| below(&dir.join("lib"))) {
        let name = app.file_name().unwrap_or_default();
        if root.join("deps").join(name).exists() {
            continue;
        }
        for module in below(&app.join("ebin")) {
            if module.extension().is_some_and(|name| name == "beam") {
                fs::remove_file(module)?;
            }
        }
        match fs::remove_file(app.join(".mix/compile.elixir")) {
            Err(err) if err.kind() != std::io::ErrorKind::NotFound => return Err(err),
            _ => {}
        }
    }
    Ok(())
}

/// What the server writes to its log about the index that answers searches.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IndexNews {
    /// The project was compiled, and the index is brought up to date.
    Outdated,
    /// That was done, as of the last time it was started.
    Refreshed,
}

/// Reads what a message in the log tells about the index.
pub fn index_news(message: &str) -> Option<IndexNews> {
    if message.starts_with("Compiled ") && message.contains(" in ") {
        Some(IndexNews::Outdated)
    } else if message.starts_with("Index refresh ") {
        Some(IndexNews::Refreshed)
    } else {
        None
    }
}

/// Returns the highest number in a report on the document with the error of its own. `None` if the
/// report is about another document.
pub fn reported_fence(uri: &str, params: &Value) -> Option<u64> {
    if uri.rsplit('/').next() != Some(FENCE_FILE) {
        return None;
    }
    let reports = params["diagnostics"].as_array().into_iter().flatten();
    let messages = reports.filter_map(|item| item["message"].as_str());
    Some(messages.filter_map(fence_number).max().unwrap_or(0))
}

/// Returns true for a file that `mix compile` leaves out, like a test.
pub fn is_script(uri: &str) -> bool {
    uri.ends_with(".exs")
}

/// Returns true if an error in this file keeps `mix` from compiling others.
fn holds_up_others(uri: &str) -> bool {
    !is_script(uri) || uri.ends_with("/mix.exs") || uri.contains("/config/")
}

impl LspClient {
    /// Waits until the project was compiled with the current content of `uri`, which was saved.
    pub(crate) async fn settle_expert(&self, uri: &str, deadline: Instant) -> Result<Verdict> {
        let counts = self.compiled_documents();
        // Not before the last compilation is over, which says at its end what it has seen.
        if counts.sources.is_overlooked.load(Ordering::SeqCst) && self.pass_fence(deadline).await? {
            forget_build(self.root())?;
            let document = json!({ "textDocument": { "uri": uri } });
            self.notify("textDocument/didSave", document).await?;
            counts.sources.is_overlooked.store(false, Ordering::SeqCst);
        }
        let sent = counts.sent.load(Ordering::SeqCst);
        let is_sorted = sent - counts.compiled.load(Ordering::SeqCst) <= MAX_SORTED;
        let mut is_compiled = self.pass_fence(deadline).await?;
        if !is_sorted {
            // Some may be compiled after the first one. The second one comes after all of those.
            is_compiled = is_compiled && self.pass_fence(deadline).await?;
        }
        if is_compiled {
            counts.compiled.fetch_max(sent, Ordering::SeqCst);
        } else {
            return Ok(Verdict::partial(self.broken_build()?.unwrap_or_else(
                || "the language server is still compiling the project".to_string(),
            )));
        }
        // `mix` stops at the first files with errors, without a look at those that are left.
        Ok(match self.obstacle_elsewhere(uri, holds_up_others)? {
            Some(obstacle) => Verdict::partial(obstacle),
            None => Verdict::complete(),
        })
    }

    /// Notes the content of a source that the server is told about, and whether it has changed.
    pub(crate) fn note_mix_source(&self, uri: &str, is_changed: bool) {
        if self.progress().signal() == ReadinessSignal::BuildOnSave {
            if let Ok(path) = uri_to_path(uri) {
                self.compiled_documents().sources.note(&path, is_changed);
            }
        }
    }

    /// Returns once everything that the server was told before is compiled, and false if that takes
    /// until `deadline`.
    pub(crate) async fn pass_fence(&self, deadline: Instant) -> Result<bool> {
        let uri = path_to_uri(&self.root().join(FENCE_FILE))?;
        // The server starts again once that file changes.
        let has_broken_build = &self.compiled_documents().has_broken_build;
        if has_broken_build.load(Ordering::SeqCst) {
            return Ok(false);
        }
        loop {
            let number = {
                let mut number = self.fence().lock().await;
                let text = |number: u64| format!("{FENCE_NAME}{number}\n");
                if *number == 0 {
                    self.did_open(&uri, "elixir", 1, &text(0)).await?;
                }
                *number += 1;
                let version = i32::try_from(*number).unwrap_or(i32::MAX - 1) + 1;
                let end = Position {
                    line: 1,
                    character: 0,
                };
                self.did_change(&uri, version, end, &text(*number), Cause::Edit)
                    .await?;
                *number
            };
            let limit = deadline.min(Instant::now() + FENCE_INTERVAL);
            if self.await_mark(number, limit).await? {
                return Ok(true);
            }
            if self.broken_build()?.is_some() {
                has_broken_build.store(true, Ordering::SeqCst);
                return Ok(false);
            }
            if Instant::now() >= deadline {
                return Ok(false);
            }
        }
    }

    /// Returns what keeps the whole project from being compiled, if that is an error in `mix.exs`.
    pub(crate) fn broken_build(&self) -> Result<Option<String>> {
        let store = self.lock_diagnostics()?;
        let errors = store.errors_outside(QueryTarget::File(""));
        let first = errors.iter().find(|error| error.uri.ends_with("/mix.exs"));
        Ok(first.map(|error| {
            let line = error.range.start.line + 1;
            format!("nothing is compiled before mix.exs:{line} is corrected")
        }))
    }
}

/// Reads the number in the complaint about the name that does not exist.
fn fence_number(message: &str) -> Option<u64> {
    let rest = &message[message.find(FENCE_NAME)? + FENCE_NAME.len()..];
    let end = rest.find(|c: char| !c.is_ascii_digit());
    rest[..end.unwrap_or(rest.len())].parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn own_errors_are_recognized() {
        for (message, number) in [
            ("undefined variable \"callwake_fence_17\"", Some(17)),
            ("undefined variable callwake_fence_3", Some(3)),
            ("undefined variable \"fence_3\"", None),
            ("callwake_fence_", None),
        ] {
            assert_eq!(fence_number(message), number, "{message}");
        }
        let report = json!({ "diagnostics": [
            { "message": "undefined variable \"callwake_fence_4\"" },
            { "message": "cannot compile file" }
        ] });
        let uri = "file:///c%3A/shop/~callwake_fence.ex";
        assert_eq!(reported_fence(uri, &report), Some(4));
        assert_eq!(reported_fence(uri, &json!({ "diagnostics": [] })), Some(0));
        assert_eq!(reported_fence("file:///c%3A/shop/a.ex", &report), None);
    }

    #[test]
    fn changes_that_mix_overlooks_are_noticed() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let write = |name: &str, text: &str, seconds: u64| {
            let path = root.join(name);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, text).unwrap();
            let file = fs::File::options().write(true).open(&path).unwrap();
            let written = UNIX_EPOCH + Duration::from_millis(seconds * 1000 + 300);
            file.set_modified(written).unwrap();
            path
        };
        for (first, second, expected) in [
            (("total", 9), ("gross", 9), true),
            (("total", 9), ("total", 9), false),
            (("total", 9), ("gross", 10), false),
            (("total", 9), ("sum", 9), false),
        ] {
            let sources = SeenSources::default();
            for (text, seconds) in [first, second] {
                sources.note(&write("lib/price.ex", text, seconds), false);
                // `mix` does not compile it.
                sources.note(&write("test/a.exs", text, seconds), false);
            }
            let is_overlooked = sources.is_overlooked.load(Ordering::SeqCst);
            assert_eq!(is_overlooked, expected, "{first:?} {second:?}");
        }
        // Written first, and given its date after that.
        let sources = SeenSources::default();
        for (text, seconds) in [("total", 9), ("gross", 20), ("gross", 9)] {
            sources.note(&write("lib/price.ex", text, seconds), false);
        }
        assert!(sources.is_overlooked.load(Ordering::SeqCst));
        let now = seconds(SystemTime::now()).unwrap();
        for (written, is_changed, expected) in
            [(9, true, true), (9, false, false), (now + 9, true, false)]
        {
            let sources = SeenSources::default();
            sources.note(&write("lib/price.ex", "total", written), is_changed);
            let is_overlooked = sources.is_overlooked.load(Ordering::SeqCst);
            assert_eq!(is_overlooked, expected, "{written} {is_changed}");
        }

        let lib = ".expert/build/erl-28/elixir-1.20/test/lib";
        fs::create_dir_all(root.join("deps/jason")).unwrap();
        for app in ["shop", "jason"] {
            for file in [".mix/compile.elixir", "ebin/Price.beam", "ebin/shop.app"] {
                write(&format!("{lib}/{app}/{file}"), "", 9);
            }
        }
        write("_build/test/lib/shop/.mix/compile.elixir", "", 9);
        forget_build(root).unwrap();
        for (file, is_left) in [
            (format!("{lib}/shop/.mix/compile.elixir"), false),
            (format!("{lib}/shop/ebin/Price.beam"), false),
            (format!("{lib}/shop/ebin/shop.app"), true),
            (format!("{lib}/jason/.mix/compile.elixir"), true),
            (format!("{lib}/jason/ebin/Price.beam"), true),
            ("_build/test/lib/shop/.mix/compile.elixir".into(), true),
        ] {
            assert_eq!(root.join(&file).exists(), is_left, "{file}");
        }
        forget_build(&root.join("missing")).unwrap();
    }

    #[test]
    fn log_tells_about_the_index() {
        for (message, expected) in [
            ("Compiled shop in 156 ms", Some(IndexNews::Outdated)),
            ("Index refresh finished", Some(IndexNews::Refreshed)),
            ("Index refresh failed: killed", Some(IndexNews::Refreshed)),
            ("Index warmup finished", None),
            ("Indexed 1 source files in 4ms", None),
        ] {
            assert_eq!(index_news(message), expected, "{message}");
        }
    }

    #[test]
    fn errors_in_tests_do_not_hold_up_the_project() {
        for (file, expected) in [
            ("lib/shop.ex", true),
            ("mix.exs", true),
            ("config/runtime.exs", true),
            ("test/shop_test.exs", false),
            (".formatter.exs", false),
        ] {
            let uri = format!("file:///c%3A/dir/{file}");
            assert_eq!(holds_up_others(&uri), expected, "{file}");
        }
    }
}
