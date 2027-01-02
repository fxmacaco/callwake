//! Where `gopls` reports that a package cannot be imported.
//!
//! Like the `go` command, it only does so in the first file of a package that imports it, and an
//! import cycle is only reported in one of the packages on the way. All other files look clean,
//! although they cannot be compiled either.

use std::collections::{HashMap, HashSet, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use serde_json::json;

use crate::daemon::files::{read_source_text, read_text_within};
use crate::error::{CallwakeError, DaemonError, Result};
use crate::lsp::client::LspClient;
use crate::lsp::diagnostics::{
    DiagnosticItem, DiagnosticSeverity, DiagnosticsSummary, QueryTarget,
};
use crate::lsp::uri::{normalize_uri, path_to_uri, uri_to_path};
use crate::lsp::verdict::Verdict;
use crate::tools::dependents::go_imports;

/// Most packages that are looked at to find an import cycle.
const MAX_PACKAGES: usize = 3000;

/// Most files in which the report on a cycle is looked for.
const MAX_ASKED: usize = 60;

/// Most diagnostics of a file that are looked at.
const MAX_ITEMS: usize = 200;

/// How `gopls` says that it does not know a package, whether there is a reason for that or not.
const UNKNOWN_PACKAGE: &str = "missing metadata for import of ";

/// Time for `gopls` to get to know such a package after all.
const LOAD_DELAY: Duration = Duration::from_millis(400);

/// How long a server is kept that does not get to know them.
const RESTART_DELAY: Duration = Duration::from_secs(10);

/// Ends of the names of files that are only compiled for some systems.
const SYSTEMS: [&str; 27] = [
    "386",
    "aix",
    "amd64",
    "android",
    "arm",
    "arm64",
    "darwin",
    "dragonfly",
    "freebsd",
    "illumos",
    "ios",
    "js",
    "linux",
    "loong64",
    "mips",
    "mips64",
    "mips64le",
    "netbsd",
    "openbsd",
    "plan9",
    "ppc64le",
    "riscv64",
    "s390x",
    "solaris",
    "wasip1",
    "wasm",
    "windows",
];

/// Which packages import which others, as far as that was needed so far.
#[derive(Debug, Clone, Default)]
pub struct Packages(Arc<Mutex<Graph>>);

#[derive(Debug, Default)]
struct Graph {
    /// How often files had changed when the packages were looked at.
    edits: u64,
    used_by: HashMap<PathBuf, Vec<PathBuf>>,
    /// What files import that were as old and as long as this.
    files: HashMap<PathBuf, (Option<SystemTime>, u64, Vec<String>)>,
}

impl Graph {
    /// Forgets the packages if files have changed since they were looked at.
    fn update(&mut self, edits: u64) {
        if self.edits != edits {
            self.edits = edits;
            self.used_by.clear();
        }
    }

    /// Returns the directories of the packages in `modules` that the one in `dir` imports.
    fn used_by(&mut self, dir: &Path, modules: &Modules) -> Vec<PathBuf> {
        if let Some(used) = self.used_by.get(dir) {
            return used.clone();
        }
        let mut used = HashSet::new();
        for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
            let file = entry.path();
            if !is_source(&file) || is_test(&file) {
                continue;
            }
            let Ok(metadata) = entry.metadata() else {
                continue;
            };
            let (changed, size) = (metadata.modified().ok(), metadata.len());
            let known = self.files.get(&file);
            if !known.is_some_and(|known| (known.0, known.1) == (changed, size)) {
                let imports = read_source_text(&file).map(|text| go_imports(&text));
                let imports = imports.unwrap_or_default();
                self.files.insert(file.clone(), (changed, size, imports));
            }
            let imports = self.files.get(&file).into_iter().flat_map(|known| &known.2);
            used.extend(imports.filter_map(|import| modules.dir_of(import)));
        }
        let used: Vec<_> = used.into_iter().collect();
        self.used_by.insert(dir.to_path_buf(), used.clone());
        used
    }

    /// Returns the packages on the shortest way from one of `first` to the one in `start`.
    fn way_to(
        &mut self,
        start: &Path,
        first: Vec<PathBuf>,
        modules: &Modules,
    ) -> Option<Vec<PathBuf>> {
        let mut came_from: HashMap<PathBuf, Option<PathBuf>> = HashMap::new();
        let mut waiting: VecDeque<_> = first.into_iter().map(|dir| (dir, None)).collect();
        while let Some((dir, from)) = waiting.pop_front() {
            if came_from.contains_key(&dir) {
                continue;
            }
            came_from.insert(dir.clone(), from);
            if dir == start {
                break;
            }
            if came_from.len() > MAX_PACKAGES {
                return None;
            }
            let used = self.used_by(&dir, modules).into_iter();
            waiting.extend(used.map(|used| (used, Some(dir.clone()))));
        }
        let mut way = vec![start.to_path_buf()];
        let mut from = came_from.get(start)?.as_ref();
        while let Some(dir) = from {
            way.push(dir.clone());
            from = came_from.get(dir)?.as_ref();
        }
        way.reverse();
        Some(way)
    }
}

/// A module whose packages are in the project.
#[derive(Debug, PartialEq, Eq)]
struct Module {
    name: String,
    dir: PathBuf,
}

/// The modules that a file can use the packages of: its own, and those that `go.work` or `replace`
/// take from another directory.
#[derive(Debug, Default)]
struct Modules(Vec<Module>);

impl Modules {
    /// Returns those around `file` that are not outside of `root`.
    fn of(file: &Path, root: &Path) -> Self {
        let mut found = Self::default();
        let mut has_own = false;
        for dir in file.ancestors().skip(1) {
            if !dir.starts_with(root) {
                break;
            }
            has_own = has_own || found.add(dir, root);
            if let Ok(text) = read_text_within(root, &dir.join("go.work")) {
                for used in directives(&text, "use") {
                    found.add(&joined(dir, used.trim_matches('"')), root);
                }
                found.add_replaced(&text, dir);
                break;
            }
        }
        // `example.com/shop/core` may be a module of its own.
        found
            .0
            .sort_by_key(|module| std::cmp::Reverse(module.name.len()));
        found
    }

    /// Adds the module in `dir`. Returns false if there is none.
    fn add(&mut self, dir: &Path, root: &Path) -> bool {
        let Ok(text) = read_text_within(root, &dir.join("go.mod")) else {
            return false;
        };
        let name = directives(&text, "module").into_iter().next();
        let Some(name) = name else {
            return false;
        };
        self.0.push(Module {
            name: name.trim_matches('"').to_string(),
            dir: dir.to_path_buf(),
        });
        self.add_replaced(&text, dir);
        true
    }

    fn add_replaced(&mut self, text: &str, dir: &Path) {
        for replaced in directives(text, "replace") {
            let Some((name, path)) = replaced.split_once("=>") else {
                continue;
            };
            let (name, path) = (
                name.split_whitespace().next(),
                path.trim().trim_matches('"'),
            );
            if let Some(name) = name.filter(|_| path.starts_with('.')) {
                self.0.push(Module {
                    name: name.trim_matches('"').to_string(),
                    dir: joined(dir, path),
                });
            }
        }
    }

    /// Returns the directory with the package `import`, if it belongs to one of the modules.
    fn dir_of(&self, import: &str) -> Option<PathBuf> {
        self.0.iter().find_map(|module| {
            let rest = import.strip_prefix(&module.name)?;
            let is_inside = rest.is_empty() || rest.starts_with('/');
            is_inside.then(|| joined(&module.dir, rest))
        })
    }
}

/// Returns what the lines of a manifest that begin with `keyword` say, on their own or in a block.
fn directives<'a>(text: &'a str, keyword: &str) -> Vec<&'a str> {
    let mut found = Vec::new();
    let mut in_block = false;
    for line in text.lines() {
        let line = line.split("//").next().unwrap_or(line).trim();
        if in_block {
            in_block = line != ")";
            found.extend(Some(line).filter(|line| in_block && !line.is_empty()));
            continue;
        }
        let rest = line.strip_prefix(keyword);
        let Some(rest) = rest.filter(|rest| rest.starts_with([' ', '\t', '('])) else {
            continue;
        };
        let rest = rest.trim_start();
        in_block = rest.starts_with('(');
        if !in_block {
            found.push(rest);
        }
    }
    found
}

/// Returns `dir` with the parts of `path`, which has slashes.
fn joined(dir: &Path, path: &str) -> PathBuf {
    let mut joined = dir.to_path_buf();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                joined.pop();
            }
            part => joined.push(part),
        }
    }
    joined
}

fn is_source(file: &Path) -> bool {
    file.extension().is_some_and(|name| name == "go")
}

fn is_test(file: &Path) -> bool {
    file.to_string_lossy().ends_with("_test.go")
}

/// Returns the Go files in `dir` in the order in which `go` looks at them.
fn files_in(dir: &Path) -> Vec<PathBuf> {
    let entries = fs::read_dir(dir).into_iter().flatten().flatten();
    let paths = entries.map(|entry| entry.path());
    let mut files: Vec<_> = paths.filter(|path| is_source(path)).collect();
    files.sort();
    files
}

/// Returns true if the file may be left out on this system.
fn has_conditions(file: &Path, text: &str) -> bool {
    let stem = file.file_stem().and_then(|stem| stem.to_str());
    let stem = stem.unwrap_or_default().trim_end_matches("_test");
    let mut lines = text
        .lines()
        .take_while(|line| !line.starts_with("package "));
    stem.rsplit_once('_')
        .is_some_and(|(_, end)| SYSTEMS.contains(&end))
        || lines.any(|line| line.starts_with("//go:build") || line.starts_with("// +build"))
}

/// What has to be known about a file to tell where errors about its imports are reported.
#[derive(Debug, Default)]
struct Importer {
    imports: Vec<String>,
    /// The other files of the package that may have the report about one of them.
    reporters: Vec<PathBuf>,
    /// A test in a package of its own may import what imports the package next to it.
    is_outside: bool,
}

impl Importer {
    fn new(file: &Path) -> Result<Self> {
        let text = read_source_text(file)?;
        let imports = go_imports(&text);
        let name = text.lines().find_map(|line| line.strip_prefix("package "));
        let name = name.and_then(|name| {
            name.split(|c: char| !c.is_alphanumeric() && c != '_')
                .next()
        });
        Ok(Self {
            reporters: reporters_for(file, &imports),
            is_outside: is_test(file) && name.is_some_and(|name| name.ends_with("_test")),
            imports,
        })
    }
}

fn reporters_for(file: &Path, imports: &[String]) -> Vec<PathBuf> {
    let files = file.parent().map(files_in).unwrap_or_default();
    let (tests, sources): (Vec<_>, Vec<_>) = files.into_iter().partition(|path| is_test(path));
    let tests = tests.into_iter().filter(|_| is_test(file));
    let mut missing: HashSet<&str> = imports.iter().map(String::as_str).collect();
    let mut found = Vec::new();
    for other in sources.into_iter().chain(tests) {
        if missing.is_empty() {
            break;
        }
        let Ok(text) = read_source_text(&other) else {
            continue;
        };
        let mut used = go_imports(&text);
        used.retain(|used| missing.contains(used.as_str()));
        if !has_conditions(&other, &text) {
            for used in &used {
                missing.remove(used.as_str());
            }
        }
        if !used.is_empty() && other != file {
            found.push(other);
        }
    }
    found
}

async fn in_background<T: Send + 'static>(
    work: impl FnOnce() -> Result<T> + Send + 'static,
) -> Result<T> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(DaemonError::BackgroundTask)?
}

/// Returns true for a report about a package that cannot be imported, or not be loaded at all.
fn is_about_packages(item: &DiagnosticItem) -> bool {
    item.severity == DiagnosticSeverity::Error
        && (item.code.as_deref() == Some("BrokenImport")
            || item.source.as_deref() == Some("go list"))
}

/// Returns the package that `gopls` does not know according to a report, without telling why.
fn unknown_package(item: &DiagnosticItem) -> Option<&str> {
    let (_, rest) = item.message.split_once(UNKNOWN_PACKAGE)?;
    rest.split('"').nth(1).filter(|_| is_about_packages(item))
}

/// Returns true if the `go` command passes over the file at `path` when it looks for packages.
fn is_ignored_by_go(path: &Path, root: &Path) -> bool {
    let starts_so = |path: &Path| {
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        name.starts_with(['_', '.'])
    };
    let dirs = path.ancestors().skip(1);
    // The directory of a module can have any name.
    let is_inside = |dir: &&Path| *dir != root && !dir.join("go.mod").is_file();
    let mut dirs = dirs.take_while(is_inside);
    starts_so(path) || dirs.any(|dir| starts_so(dir) || dir.ends_with("testdata"))
}

/// Whether `gopls` is right about not knowing a package.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Unknown {
    NotAnymore,
    WithReason,
    WithoutReason,
}

/// What the server answers about a file that is in no package, and what it reports in it.
const NO_METADATA: &str = "no package metadata";
const NO_PACKAGES: &str = "No packages found";

/// What is said about such a file.
const NO_PACKAGE: &str =
    "no package includes this file, probably because of its build constraints, so it was not checked";
const IGNORED_BY_GO: &str =
    "the go command ignores 'testdata' and everything with a name that starts with '_' or '.'";

impl LspClient {
    /// Adds the error that keeps the file at `uri` from being compiled to `summary`, if it is
    /// reported in another one only. Returns false if the server knows more by now, so that it is to
    /// be asked again.
    pub(crate) async fn check_go_packages(
        &self,
        uri: &str,
        summary: &mut DiagnosticsSummary,
    ) -> Result<bool> {
        let (root, file) = (self.plain_root()?, uri_to_path(uri)?);
        if is_ignored_by_go(&file, &root) {
            // The server only tells when it is asked.
            if let Some(items) = self.pull_go_report(uri).await? {
                summary.total_count = items.len();
                summary.diagnostics = items;
            }
            summary.excluded = Some(IGNORED_BY_GO.to_string());
            return Ok(true);
        }
        if !summary.has_errors() {
            if self.pull_go_report(uri).await?.is_none() {
                let is_stray = |item: &DiagnosticItem| item.message.starts_with(NO_PACKAGES);
                let found = summary.diagnostics.len();
                summary.diagnostics.retain(|item| !is_stray(item));
                summary.total_count -= found - summary.diagnostics.len();
                summary.set_verdict(Verdict::partial(NO_PACKAGE));
                summary.excluded = Some(NO_PACKAGE.to_string());
                return Ok(true);
            }
            if let Some(error) = self.broken_go_package(uri).await? {
                summary.diagnostics.insert(0, error);
                summary.total_count += 1;
            }
        }
        let mut errors = summary.diagnostics.iter();
        let unknown = errors.find_map(|item| Some((item.uri.clone(), unknown_package(item)?)));
        let Some((uri, import)) = unknown else {
            return Ok(true);
        };
        let import = import.to_string();
        match self.why_unknown(&uri, &import).await? {
            Unknown::NotAnymore => return Ok(false),
            Unknown::WithReason => {}
            Unknown::WithoutReason => {
                if self.initialized_at().elapsed() > RESTART_DELAY {
                    return Err(self.give_up("gopls does not get to know a package again"));
                }
                summary.set_verdict(Verdict::partial(format!(
                    "gopls does not know the package {import} yet"
                )));
            }
        }
        Ok(true)
    }

    /// Finds out whether there still is a reason why `gopls` does not know the package `import`. It
    /// does not look at it again after a cycle with it was removed.
    async fn why_unknown(&self, uri: &str, import: &str) -> Result<Unknown> {
        let has_changed = self.edits_sent_and_built().0 > 1;
        let (root, file) = (self.plain_root()?, uri_to_path(uri)?);
        let package = import.to_string();
        let files = in_background(move || {
            let dir = Modules::of(&file, &root).dir_of(&package);
            Ok(dir.map(|dir| files_in(&dir)).unwrap_or_default())
        });
        let files = files.await?;
        if !has_changed || files.is_empty() {
            return Ok(Unknown::WithReason);
        }
        tokio::time::sleep(LOAD_DELAY).await;
        let own = self.go_report(uri).await?;
        if !own.iter().any(|item| unknown_package(item).is_some()) {
            return Ok(Unknown::NotAnymore);
        }
        let others: HashSet<_> = {
            let store = self.lock_diagnostics()?;
            let errors = store.errors_outside(QueryTarget::File(uri)).into_iter();
            let errors = errors.filter(|item| is_about_packages(item));
            errors
                .filter_map(|item| uri_to_path(&item.uri).ok())
                .collect()
        };
        // What was reported so far may be outdated as well.
        for file in files.iter().chain(&others).take(MAX_ASKED) {
            let error = self.package_error(file).await?;
            if error.is_some_and(|error| unknown_package(&error).is_none()) {
                return Ok(Unknown::WithReason);
            }
        }
        Ok(Unknown::WithoutReason)
    }

    async fn broken_go_package(&self, uri: &str) -> Result<Option<DiagnosticItem>> {
        let (root, file) = (self.plain_root()?, uri_to_path(uri)?);
        let path = file.clone();
        let importer = in_background(move || Importer::new(&path)).await?;
        for reporter in &importer.reporters {
            if let Some(error) = self.package_error(reporter).await? {
                return Ok(Some(error));
            }
        }
        if importer.is_outside {
            return Ok(None);
        }

        let packages = self.go_packages().clone();
        let (edits, _) = self.edits_sent_and_built();
        let way = in_background(move || {
            let Some(start) = file.parent() else {
                return Ok(None);
            };
            let modules = Modules::of(&file, &root);
            let imports = importer.imports.iter();
            let first = imports
                .filter_map(|import| modules.dir_of(import))
                .collect();
            let Ok(mut graph) = packages.0.lock() else {
                return Ok(None);
            };
            graph.update(edits);
            Ok(graph.way_to(start, first, &modules))
        });
        // A file that closes the cycle may be left out on this system.
        let files = way.await?.into_iter().flatten();
        let files = files.flat_map(|dir| files_in(&dir));
        for file in files.filter(|file| !is_test(file)).take(MAX_ASKED) {
            let error = self.package_error(&file).await?;
            if error
                .as_ref()
                .is_some_and(|error| unknown_package(error).is_none())
            {
                return Ok(error);
            }
        }
        Ok(None)
    }

    /// Returns what is reported in `file` about packages that cannot be imported or loaded.
    async fn package_error(&self, file: &Path) -> Result<Option<DiagnosticItem>> {
        let found = self.go_report(&path_to_uri(file)?).await?;
        Ok(found.into_iter().find(is_about_packages))
    }

    /// Returns what `gopls` reports on the file at `uri` right now. That is not recorded, because
    /// nothing would replace it once it is outdated.
    async fn go_report(&self, uri: &str) -> Result<Vec<DiagnosticItem>> {
        Ok(self.pull_go_report(uri).await?.unwrap_or_default())
    }

    /// Like [`Self::go_report`], but `None` if the file is in no package.
    async fn pull_go_report(&self, uri: &str) -> Result<Option<Vec<DiagnosticItem>>> {
        let uri = normalize_uri(uri).unwrap_or_else(|_| uri.to_string());
        let params = json!({ "textDocument": { "uri": uri } });
        match self.request("textDocument/diagnostic", params).await {
            Ok(report) => {
                let items = report["items"].as_array().into_iter().flatten();
                let items =
                    items.filter_map(|item| DiagnosticItem::from_lsp_value(uri.clone(), item));
                Ok(Some(items.collect()))
            }
            Err(CallwakeError::LspRpc { message, .. }) if message.contains(NO_METADATA) => Ok(None),
            // An older version, which only tells on its own.
            Err(CallwakeError::LspRpc { .. }) => {
                let store = self.lock_diagnostics()?;
                let summary = store.query(QueryTarget::File(&uri), MAX_ITEMS);
                Ok(Some(summary.diagnostics))
            }
            Err(err) => Err(err),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lsp::encoding::{Position, Range};

    fn write(root: &Path, files: &[(&str, &str)]) {
        for (name, text) in files {
            let path = root.join(name);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, text).unwrap();
        }
    }

    #[test]
    fn files_that_go_passes_over_are_known() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("_shop");
        write(&root, &[("_examples/go.mod", "module examples\n")]);
        let ignored = |name: &str| is_ignored_by_go(&root.join(name), &root);
        for name in ["_old.go", "a/_b/c.go", ".cache/a.go", "a/testdata/b.go"] {
            assert!(ignored(name), "{name}");
        }
        for name in [
            "a.go",
            "a/b_windows.go",
            "testdata.go",
            "a/mytestdata/b.go",
            "_examples/a/b.go",
        ] {
            assert!(!ignored(name), "{name}");
        }
    }

    #[test]
    fn reports_are_looked_for_where_go_makes_them() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write(
            root,
            &[
                ("a/b_windows.go", "package a\nimport \"m/x\"\n"),
                ("a/c.go", "//go:build ignore\n\npackage a\nimport \"m/x\"\n"),
                ("a/d.go", "package a\nimport \"m/y\"\n"),
                ("a/e.go", "package a\nimport \"m/x\"\n"),
                ("a/f.go", "package a\nimport \"m/x\"\n"),
                ("a/g.go", "package a\nimport \"m/x\"\n"),
                ("a/a_test.go", "package a\nimport \"m/z\"\n"),
                ("a/h_test.go", "package a_test\nimport \"m/z\"\n"),
            ],
        );
        let reporters = |name: &str| {
            let importer = Importer::new(&root.join(name)).unwrap();
            let names = importer.reporters.iter().map(|path| {
                let name = path.file_name().unwrap();
                name.to_string_lossy().into_owned()
            });
            (names.collect::<Vec<_>>(), importer.is_outside)
        };
        // Files that may be left out do not have to have the report.
        let all = ["b_windows.go", "c.go", "e.go"].map(String::from).to_vec();
        assert_eq!(reporters("a/g.go"), (all, false));
        assert_eq!(reporters("a/d.go"), (vec![], false));
        // Nothing is reported in a test for a file that is none.
        assert_eq!(
            reporters("a/h_test.go"),
            (vec!["a_test.go".to_string()], true)
        );
        assert_eq!(reporters("a/a_test.go"), (vec![], false));
    }

    #[test]
    fn cycles_are_found_over_the_files_as_they_are() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let import = |name: &str| format!("package p\n\nimport (\n\t\"m.org/p/{name}\"\n)\n");
        write(
            root,
            &[
                ("go.mod", "module m.org/p\n\ngo 1.24\n"),
                ("a/a.go", &import("b")),
                ("b/b.go", &import("c/d")),
                ("c/d/d.go", "package d\nimport \"fmt\"\n"),
                // Only a test closes it, which is no cycle for the package.
                ("c/d/d_test.go", &import("a")),
            ],
        );
        let modules = Modules::of(&root.join("a/a.go"), root);
        assert_eq!(modules.dir_of("m.org/pother"), None);
        assert_eq!(
            modules.dir_of("m.org/p/c/d"),
            Some(root.join("c").join("d"))
        );

        let mut graph = Graph::default();
        let start = root.join("a");
        let first = || vec![root.join("b")];
        graph.update(1);
        assert_eq!(graph.way_to(&start, first(), &modules), None);
        write(root, &[("c/d/d.go", &import("a"))]);
        // It was told of no change yet.
        graph.update(1);
        assert_eq!(graph.way_to(&start, first(), &modules), None);
        graph.update(2);
        let way = vec![root.join("b"), root.join("c").join("d"), start.clone()];
        assert_eq!(graph.way_to(&start, first(), &modules), Some(way));
    }

    #[test]
    fn modules_of_a_workspace_are_known_to_each_other() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write(
            root,
            &[
                ("go.work", "go 1.24\n\nuse (\n\t./app // the program\n\t./core\n)\n"),
                ("app/go.mod", "module m.org/app\n\nreplace m.org/old v1.0.0 => ../old\n"),
                ("core/go.mod", "module m.org/app/core\n"),
                ("alone/go.mod", "module m.org/alone\nreplace (\n\tm.org/old => ../old\n\tm.org/far => m.org/fork v2.0.0\n)\n"),
            ],
        );
        let modules = Modules::of(&root.join("app").join("main.go"), root);
        let found = [
            "m.org/app",
            "m.org/app/core/tax",
            "m.org/old/x",
            "m.org/alone",
        ];
        assert_eq!(
            found.map(|import| modules.dir_of(import)),
            [
                Some(root.join("app")),
                Some(root.join("core").join("tax")),
                Some(root.join("old").join("x")),
                None
            ]
        );
        let modules = Modules::of(&root.join("alone").join("a.go"), &root.join("alone"));
        assert_eq!(modules.dir_of("m.org/far"), None);
        assert_eq!(modules.dir_of("m.org/old"), Some(root.join("old")));
    }

    #[test]
    fn packages_without_a_reason_are_told_apart() {
        let item = |message: &str| DiagnosticItem {
            uri: "file:///a.go".to_string(),
            range: Range {
                start: Position {
                    line: 0,
                    character: 0,
                },
                end: Position {
                    line: 0,
                    character: 0,
                },
            },
            severity: DiagnosticSeverity::Error,
            code: Some("BrokenImport".to_string()),
            source: Some("compiler".to_string()),
            message: message.to_string(),
        };
        let unknown = item("could not import m/a (missing metadata for import of \"m/a\")");
        assert_eq!(unknown_package(&unknown), Some("m/a"));
        let missing = item("could not import m/a (no required module provides package \"m/a\")");
        assert_eq!(unknown_package(&missing), None);
        assert!(is_about_packages(&missing));
    }
}
