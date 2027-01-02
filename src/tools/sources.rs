//! Finds the source files of a directory and what has to be asked to check all of them.

use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::SystemTime;

use serde::Deserialize;

use crate::daemon::files::{read_source_text, MAX_FILE_BYTES};
use crate::daemon::registry::{load_user_config, tool_command, SearchPath};
use crate::daemon::root::{
    canonicalize_best_effort, cargo_workspace_root, confine_path_to_workspace, is_file_on_disk,
    is_linked_worktree, is_source_in_output, is_tool_dir, resolve_workspace, Language,
};
use crate::error::CallwakeError;

/// Directory entries looked at. Larger directories are only checked in part.
const MAX_ENTRIES: usize = 50_000;

/// The same for a directory that may contain all projects of a user.
const MAX_ENTRIES_OF_SETUP: usize = 1_000_000;

/// Files read at the same time. Opening them takes much longer than reading them, in particular
/// on Windows.
const READING_THREADS: usize = 4;

/// Source files found in a directory.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct SourceFiles {
    /// Files that can be checked, sorted by path.
    pub files: Vec<PathBuf>,
    pub skipped: SkippedFiles,
    /// Some entries were not looked at: there were too many, or a directory cannot be read.
    pub truncated: bool,
}

/// Number of source files that cannot be checked, by reason.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SkippedFiles {
    /// They are not UTF-8 text.
    pub not_text: usize,
    /// They are larger than [`MAX_FILE_BYTES`].
    pub too_large: usize,
    /// They are links to files outside of the workspace.
    pub outside: usize,
}

impl SkippedFiles {
    pub fn total(&self) -> usize {
        self.not_text + self.too_large + self.outside
    }

    /// Returns what was skipped and why, or `None` if nothing was.
    pub fn describe(&self) -> Option<String> {
        let noun = |count| if count == 1 { "file" } else { "files" };
        let mut parts = Vec::new();
        if self.not_text > 0 {
            let count = self.not_text;
            parts.push(format!("{count} non-UTF-8/binary {}", noun(count)));
        }
        if self.too_large > 0 {
            let (count, limit) = (self.too_large, MAX_FILE_BYTES / (1024 * 1024));
            parts.push(format!("{count} {} larger than {limit} MiB", noun(count)));
        }
        if self.outside > 0 {
            let count = self.outside;
            parts.push(format!(
                "{count} linked {} outside the workspace",
                noun(count)
            ));
        }
        (!parts.is_empty()).then(|| format!("skipped {}", parts.join(", ")))
    }
}

/// One request that covers some of the files.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckUnit {
    /// The files that the answer has to cover. Never empty.
    pub files: Vec<PathBuf>,
    /// The answer is about all files of the project instead of only one.
    pub whole_project: bool,
}

impl CheckUnit {
    /// Returns the file that leads to the project.
    pub fn file(&self) -> &Path {
        self.files.first().map_or(Path::new(""), PathBuf::as_path)
    }
}

/// Collects all source files below `dir`, leaving out dependencies, build output and worktrees. Links have to
/// stay in `workspace_root`.
pub fn collect_source_files(dir: &Path, workspace_root: &Path) -> SourceFiles {
    read_source_files(dir, workspace_root, |_, _| ()).0
}

/// Collects source files like [`collect_source_files`], and returns what `read` makes of the text of
/// each.
pub fn read_source_files<T: Send>(
    dir: &Path,
    workspace_root: &Path,
    read: impl Fn(&Path, String) -> T + Sync,
) -> (SourceFiles, Vec<T>) {
    let mut found = SourceFiles::default();
    let mut candidates = Vec::new();
    walk(dir, workspace_root, MAX_ENTRIES, &mut found, |_, path| {
        candidates.push(path);
    });
    candidates.sort();
    let results = keep_text_files(candidates, &mut found, &read);
    (found, results)
}

/// Reads the files below `dir` that are no source code but may name files or symbols of it, such as
/// manifests, build scripts, templates and documentation. Returns them with what `read` makes of
/// the text of each.
pub(crate) fn read_other_files<T: Send>(
    dir: &Path,
    workspace_root: &Path,
    read: impl Fn(&Path, String) -> T + Sync,
) -> (Vec<PathBuf>, Vec<T>) {
    let mut found = SourceFiles::default();
    let mut candidates = Vec::new();
    let is_wanted = |path: &Path, in_output: bool| !in_output && is_other_file(path);
    walk_files(
        dir,
        workspace_root,
        MAX_ENTRIES,
        &mut found,
        &is_wanted,
        |_, path| candidates.push(path),
    );
    candidates.sort();
    let results = keep_text_files(candidates, &mut found, &read);
    (found.files, results)
}

fn is_other_file(path: &Path) -> bool {
    const EXTENSIONS: &[&str] = &[
        "astro",
        "bat",
        "bats",
        "bazel",
        "cfg",
        "clj",
        "cmake",
        "eex",
        "erb",
        "gemspec",
        "gradle",
        "graphql",
        "groovy",
        "haml",
        "heex",
        "htm",
        "html",
        "in",
        "ini",
        "ipynb",
        "json",
        "json5",
        "jsonc",
        "kts",
        "md",
        "mdx",
        "mill",
        "neon",
        "proto",
        "properties",
        "pyi",
        "pyx",
        "rbi",
        "rst",
        "sbt",
        "sc",
        "storyboard",
        "toml",
        "twig",
        "txt",
        "xib",
        "xml",
        "yaml",
        "yml",
        "zon",
        "zsh",
    ];
    let name = path.file_name().and_then(|name| name.to_str());
    let name = name.unwrap_or_default().to_ascii_lowercase();
    // Generated ones name everything, and compilation databases every file.
    let is_generated = name.contains("lock") || name == "compile_commands.json";
    match name.rsplit_once('.') {
        Some((_, extension)) => !is_generated && EXTENSIONS.contains(&extension),
        None => matches!(
            &*name,
            "makefile" | "dockerfile" | "justfile" | "procfile" | "rakefile" | "gemfile"
        ),
    }
}

/// Returns the source files below `dir` that were written at `time` or later, without reading any.
pub fn source_files_written_since(
    dir: &Path,
    workspace_root: &Path,
    time: SystemTime,
) -> Vec<PathBuf> {
    let mut files = Vec::new();
    walk(
        dir,
        workspace_root,
        MAX_ENTRIES,
        &mut SourceFiles::default(),
        |entry, path| {
            let written = entry.metadata().and_then(|metadata| metadata.modified());
            if written.is_ok_and(|written| written >= time) {
                files.push(path);
            }
        },
    );
    files.sort();
    files
}

/// Returns the source file below `dir` that was written last, for each language that has a server of
/// its own. The latest comes first. None is read.
pub(crate) fn latest_source_files(dir: &Path) -> Vec<PathBuf> {
    let mut found: Vec<(Language, SystemTime, PathBuf)> = Vec::new();
    let mut entries = SourceFiles::default();
    walk(dir, dir, MAX_ENTRIES, &mut entries, |entry, path| {
        let written = entry.metadata().and_then(|metadata| metadata.modified());
        let (Ok(language), Ok(written)) = (Language::from_path(&path), written) else {
            return;
        };
        let language = language.session_language();
        match found.iter_mut().find(|(known, ..)| *known == language) {
            Some(latest) if latest.1 >= written => {}
            Some(latest) => *latest = (language, written, path),
            None => found.push((language, written, path)),
        }
    });
    found.sort_by_key(|(_, written, _)| std::cmp::Reverse(*written));
    found.into_iter().map(|(.., path)| path).collect()
}

/// Returns the languages of the source files below `dir`, with their number and one of the files.
pub fn languages_in(dir: &Path) -> Vec<(Language, usize, PathBuf)> {
    let mut found: Vec<(Language, usize, PathBuf)> = Vec::new();
    let mut entries = SourceFiles::default();
    walk(dir, dir, MAX_ENTRIES_OF_SETUP, &mut entries, |_, path| {
        let language = match Language::from_path(&path) {
            // The server of TypeScript needs something else for them.
            Ok(Language::Vue) => Language::Vue,
            Ok(language) => language.session_language(),
            Err(_) => return,
        };
        match found.iter_mut().find(|(known, ..)| *known == language) {
            Some((_, count, _)) => *count += 1,
            None => found.push((language, 1, path)),
        }
    });
    found.sort_by_key(|(_, count, _)| std::cmp::Reverse(*count));
    found
}

/// Returns true if there is a source file below `dir` for which `is_wanted` returns true.
pub fn has_source_file(dir: &Path, is_wanted: impl Fn(&Path) -> bool) -> bool {
    find_source_file(dir, is_wanted).is_some()
}

/// Returns any source file below `dir` for which `is_wanted` returns true. None is read.
pub(crate) fn find_source_file(dir: &Path, is_wanted: impl Fn(&Path) -> bool) -> Option<PathBuf> {
    let mut found = None;
    walk(
        dir,
        dir,
        MAX_ENTRIES,
        &mut SourceFiles::default(),
        |_, path| {
            if found.is_none() && is_wanted(&path) {
                found = Some(path);
            }
        },
    );
    found
}

/// Calls `visit` for all source files below `dir`, and notes in `found` what is left out.
fn walk(
    dir: &Path,
    workspace_root: &Path,
    max_entries: usize,
    found: &mut SourceFiles,
    visit: impl FnMut(&fs::DirEntry, PathBuf),
) {
    walk_files(
        dir,
        workspace_root,
        max_entries,
        found,
        &is_source_file,
        visit,
    );
}

/// Like [`walk`], but for all files for which `is_wanted` returns true. It is also told whether they
/// are in a directory for build output.
fn walk_files(
    dir: &Path,
    workspace_root: &Path,
    max_entries: usize,
    found: &mut SourceFiles,
    is_wanted: &impl Fn(&Path, bool) -> bool,
    mut visit: impl FnMut(&fs::DirEntry, PathBuf),
) {
    let mut entries_left = max_entries;
    let mut dirs = vec![(dir.to_path_buf(), false)];
    let mut is_first = true;
    while let Some((dir, in_output)) = dirs.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            found.truncated = true;
            continue;
        };
        // One more than may be looked at, to notice that there are too many.
        let entries: Vec<_> = entries.flatten().take(entries_left + 1).collect();
        // Whoever asks about such a directory by name gets an answer.
        if !is_first && is_marked_as_foreign(&dir, &entries) {
            continue;
        }
        is_first = false;
        for entry in entries {
            if entries_left == 0 {
                found.truncated = true;
                break;
            }
            entries_left -= 1;
            let path = entry.path();
            let is_dir = match entry.file_type() {
                Ok(kind) if kind.is_symlink() => {
                    // Linked directories may lead out of the workspace or back into it.
                    if is_linked_dir(kind, &path) {
                        continue;
                    }
                    let target = confine_path_to_workspace(&path, workspace_root);
                    if matches!(target, Err(CallwakeError::SecurityPolicy(_))) {
                        found.skipped.outside += usize::from(is_wanted(&path, in_output));
                        continue;
                    }
                    false
                }
                Ok(kind) => kind.is_dir(),
                Err(_) => {
                    found.truncated = true;
                    continue;
                }
            };
            if is_dir {
                // Another version of the same files, with servers of its own.
                if is_linked_worktree(&path) {
                    continue;
                }
                match dir_kind(&path) {
                    DirKind::Ignored => {}
                    DirKind::Output => dirs.push((path, true)),
                    DirKind::Source => dirs.push((path, in_output)),
                }
            } else if is_wanted(&path, in_output) {
                visit(&entry, path);
            }
        }
    }
}

/// Returns true if the link at `path` leads to a directory.
#[cfg_attr(
    windows,
    allow(
        unused_variables,
        reason = "the link itself tells, without following it"
    )
)]
fn is_linked_dir(kind: fs::FileType, path: &Path) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::FileTypeExt;
        kind.is_symlink_dir()
    }
    #[cfg(not(windows))]
    {
        let _ = kind;
        path.is_dir()
    }
}

/// Returns true if one of the `entries` of `dir` tells that everything in there was downloaded or
/// generated, whatever the name of the directory is.
fn is_marked_as_foreign(dir: &Path, entries: &[fs::DirEntry]) -> bool {
    let is_vendor = dir.file_name().is_some_and(|name| name == "vendor");
    entries.iter().any(|entry| {
        let name = entry.file_name();
        // Python environments, caches such as the target directory of Cargo, and copies of Go
        // modules.
        name == "pyvenv.cfg" || name == "CACHEDIR.TAG" || (is_vendor && name == "modules.txt")
    })
}

/// Tells whether `path` is part of the project in `root`, and not of a dependency or a build.
pub(crate) fn is_own_source(path: &Path, root: &Path) -> bool {
    let dirs = path.ancestors().skip(1);
    let mut dirs = dirs.take_while(|dir| dir.starts_with(root) && *dir != root);
    dirs.all(|dir| {
        let entries = fs::read_dir(dir).into_iter().flatten().flatten();
        let entries: Vec<_> = entries.collect();
        !matches!(dir_kind(dir), DirKind::Ignored) && !is_marked_as_foreign(dir, &entries)
    })
}

enum DirKind {
    Source,
    /// Normally contains generated files, but may also contain modules.
    Output,
    Ignored,
}

fn dir_kind(path: &Path) -> DirKind {
    const IGNORED: &[&str] = &[
        ".git",
        "target",
        "node_modules",
        ".venv",
        "venv",
        ".conda",
        ".tox",
        ".nox",
        "site-packages",
        "__pycache__",
        ".next",
        ".cache",
        ".gradle",
    ];
    match path.file_name().and_then(|name| name.to_str()) {
        Some(name) if IGNORED.contains(&name) => DirKind::Ignored,
        Some("dist" | "build") => DirKind::Output,
        // Builds of C# write there. Elsewhere, it is an ordinary name.
        Some("obj") if has_csharp_project(path) => DirKind::Ignored,
        // It only has types and bundles that SvelteKit makes.
        Some(".svelte-kit" | ".nuxt" | ".output") => DirKind::Ignored,
        _ if is_tool_dir(path) => DirKind::Ignored,
        _ => DirKind::Source,
    }
}

fn has_csharp_project(obj: &Path) -> bool {
    let siblings = obj.parent().and_then(|dir| fs::read_dir(dir).ok());
    let mut siblings = siblings.into_iter().flatten().flatten();
    siblings.any(|entry| Path::new(&entry.file_name()).extension() == Some("csproj".as_ref()))
}

fn is_source_file(path: &Path, in_output: bool) -> bool {
    if in_output {
        is_source_in_output(path)
    } else {
        Language::from_path(path).is_ok()
    }
}

/// What reading a source file has shown.
enum Content<T> {
    Text(T),
    NotText,
    TooLarge,
    /// Deleted in the meantime.
    Gone,
}

fn content_of<T>(file: &Path, read: &impl Fn(&Path, String) -> T) -> Content<T> {
    // Read to the end, because a wrong byte near it counts as well.
    match read_source_text(file) {
        Ok(text) => Content::Text(read(file, text)),
        Err(CallwakeError::NotText(_)) => Content::NotText,
        Err(CallwakeError::FileTooLarge { .. }) => Content::TooLarge,
        Err(CallwakeError::FileNotFound(_)) => Content::Gone,
        // Checking a file that cannot be read fails, which then is part of the result.
        Err(_) => Content::Text(read(file, String::new())),
    }
}

/// Adds the `candidates` with text to `found`, and returns what `read` makes of each.
fn keep_text_files<T: Send>(
    candidates: Vec<PathBuf>,
    found: &mut SourceFiles,
    read: &(impl Fn(&Path, String) -> T + Sync),
) -> Vec<T> {
    let mut contents: Vec<Option<Content<T>>> = candidates.iter().map(|_| None).collect();
    if candidates.len() >= 2 * READING_THREADS {
        let share = candidates.len().div_ceil(READING_THREADS);
        std::thread::scope(|scope| {
            for (files, contents) in candidates.chunks(share).zip(contents.chunks_mut(share)) {
                let work = move || {
                    for (file, content) in files.iter().zip(contents) {
                        *content = Some(content_of(file, read));
                    }
                };
                // Without the thread, its share is read below.
                let _ = std::thread::Builder::new().spawn_scoped(scope, work);
            }
        });
    }
    let mut results = Vec::new();
    for (file, content) in candidates.into_iter().zip(contents) {
        match content.unwrap_or_else(|| content_of(&file, read)) {
            Content::Text(result) => {
                found.files.push(file);
                results.push(result);
            }
            Content::NotText => found.skipped.not_text += 1,
            Content::TooLarge => found.skipped.too_large += 1,
            Content::Gone => {}
        }
    }
    results
}

/// Splits `files` into requests that together cover all of them.
///
/// Language servers only report on the files they are asked about, while one run of a compiler covers
/// a whole workspace.
pub fn plan_check(files: &[PathBuf]) -> Vec<CheckUnit> {
    let mut units = Vec::new();
    let mut packages: BTreeMap<PathBuf, Vec<&PathBuf>> = BTreeMap::new();
    let mut projects: BTreeMap<(&str, PathBuf), Vec<PathBuf>> = BTreeMap::new();
    for file in files {
        let project = match Language::from_path(file) {
            Ok(Language::Rust | Language::Zig | Language::PowerShell | Language::Bash) => {
                resolve_workspace(file).ok()
            }
            _ => None,
        };
        match project.map(|key| (key.language, key.manifest_root)) {
            Some((Language::Rust, package)) => packages.entry(package).or_default().push(file),
            Some((language, root)) => {
                let project = projects.entry((language.config_key(), root));
                project.or_default().push(file.clone());
            }
            None => units.push(CheckUnit {
                files: vec![file.clone()],
                whole_project: false,
            }),
        }
    }
    units.extend(projects.into_values().map(|files| CheckUnit {
        files,
        whole_project: true,
    }));

    while let Some((package, mut covered)) = packages.pop_first() {
        for member in workspace_members(&package) {
            covered.extend(packages.remove(&member).unwrap_or_default());
        }
        units.push(CheckUnit {
            files: covered.into_iter().cloned().collect(),
            whole_project: true,
        });
    }
    units
}

/// Returns the directories of all packages that Cargo compiles together with the one in
/// `package`. Empty if Cargo cannot tell, for example because a manifest is invalid.
fn workspace_members(package: &Path) -> HashSet<PathBuf> {
    #[derive(Deserialize)]
    struct Metadata {
        packages: Vec<Package>,
    }
    #[derive(Deserialize)]
    struct Package {
        manifest_path: PathBuf,
    }

    // There is nothing to ask about a package that is not part of a workspace.
    if cargo_workspace_root(package) == package && !is_file_on_disk(&package.join("Cargo.toml")) {
        return HashSet::new();
    }
    // Whatever is wrong with the configuration is reported as soon as a server is started.
    let global = load_user_config().unwrap_or_default();
    let search = SearchPath::from_env(None);
    let Some(mut cargo) = tool_command("cargo", Language::Rust, package, &global, &search) else {
        return HashSet::new();
    };
    cargo
        .args([
            "metadata",
            "--no-deps",
            "--offline",
            "--format-version",
            "1",
        ])
        .current_dir(package)
        .stdin(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        /// `CREATE_NO_WINDOW`: clients without a console would show one.
        const NO_WINDOW: u32 = 0x0800_0000;
        cargo.creation_flags(NO_WINDOW);
    }
    let metadata = cargo
        .output()
        .ok()
        .and_then(|output| serde_json::from_slice::<Metadata>(&output.stdout).ok());
    metadata
        .into_iter()
        .flat_map(|metadata| metadata.packages)
        .filter_map(|member| member.manifest_path.parent().map(canonicalize_best_effort))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::root::tests::link_dir;

    fn write(root: &Path, name: &str, content: &[u8]) -> PathBuf {
        let path = root.join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, content).unwrap();
        path
    }

    #[test]
    fn all_source_files_are_found_and_others_counted() {
        const LATIN1: &[u8] = b"# caf\xe9\n";
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        assert_eq!(collect_source_files(root, root), SourceFiles::default());

        for ignored in [
            "photo.png",
            "node_modules/dep/index.js",
            "target/debug/build/x/out/gen.rs",
            "dist/bundle.js",
            "build/types.d.ts",
            "env/pyvenv.cfg",
            "env/Lib/six.py",
            "tools/out/CACHEDIR.TAG",
            "tools/out/gen.rs",
            "vendor/modules.txt",
            "vendor/example.com/dep/dep.go",
            ".tox/py314/lib/six.py",
        ] {
            write(root, ignored, b"x");
        }
        assert_eq!(collect_source_files(root, root), SourceFiles::default());

        let environment = root.join("env");
        let found = collect_source_files(&environment, root);
        assert_eq!(found.files, [environment.join("Lib/six.py")]);

        let expected = [
            write(root, "a/b/c/d/e/f/deep.py", b"x = 1\n"),
            write(root, "a/vendor/own.go", b"package own\n"),
            write(root, "build/gen.rs", b"fn main() {}\n"),
            write(root, "src/index.ts", b"export {};\n"),
            write(root, "src/types.d.ts", b"export {};\n"),
        ];
        write(root, "legacy.py", LATIN1);
        write(root, "binary.py", b"\0\x01");
        let found = collect_source_files(root, root);
        assert_eq!(found.files, expected);
        assert_eq!((found.skipped.not_text, found.truncated), (2, false));

        let big = fs::File::create(root.join("src/big.ts")).unwrap();
        big.set_len(MAX_FILE_BYTES + 1).unwrap();
        let found = collect_source_files(root, root);
        assert_eq!(found.files, expected);
        let skipped = SkippedFiles {
            not_text: 2,
            too_large: 1,
            outside: 0,
        };
        assert_eq!(found.skipped, skipped);
        assert_eq!(skipped.total(), 3);
        assert_eq!(
            skipped.describe().unwrap(),
            "skipped 2 non-UTF-8/binary files, 1 file larger than 16 MiB"
        );
        assert_eq!(SkippedFiles::default().describe(), None);
    }

    #[test]
    fn links_out_of_the_workspace_are_not_followed() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("root");
        let own = write(&root, "own.py", b"");
        let secret = write(tmp.path(), "outside/secret.py", b"");
        // A linked directory is left out wherever it leads.
        assert!(link_dir(secret.parent().unwrap(), &root.join("dir.py")));
        #[cfg(unix)]
        let linked = std::os::unix::fs::symlink(&secret, root.join("link.py"));
        #[cfg(windows)]
        let linked = std::os::windows::fs::symlink_file(&secret, root.join("link.py"));

        let found = collect_source_files(&root, &root);
        assert_eq!(found.files, [own]);
        let outside = usize::from(linked.is_ok());
        assert_eq!(found.skipped.outside, outside);
        let text = found.skipped.describe();
        assert_eq!(text.is_some(), linked.is_ok());
        assert!(text.is_none_or(|text| text == "skipped 1 linked file outside the workspace"));
    }

    #[test]
    fn files_that_are_not_text_are_counted_across_threads() {
        let tmp = tempfile::tempdir().unwrap();
        // Only wrong after the part that is searched for a NUL.
        let late = [b"# ".repeat(8192).as_slice(), b"\xe9\n"].concat();
        for i in 0..50 {
            let content = if i % 5 == 0 {
                late.as_slice()
            } else {
                b"x = 1\n"
            };
            write(tmp.path(), &format!("m{i:03}.py"), content);
        }
        let found = collect_source_files(tmp.path(), tmp.path());
        assert_eq!((found.files.len(), found.skipped.not_text), (40, 10));
    }

    #[test]
    fn what_tools_have_written_is_no_source() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        for name in [
            "composer.json",
            "mix.exs",
            "vendor/a/b.php",
            "deps/plug/lib/plug.ex",
            "_build/dev/a.ex",
            ".dart_tool/a.dart",
            ".zig-cache/o/a.zig",
            ".metals/a.scala",
            "lib/src/vendor/c.php",
            "lib/deps/d.ex",
        ] {
            write(root, name, b"x = 1\n");
        }
        let found = collect_source_files(root, root).files;
        let names = found.iter().map(|file| {
            let name = file.strip_prefix(root).unwrap_or(file);
            name.to_string_lossy().replace('\\', "/")
        });
        let mut names: Vec<String> = names.collect();
        names.sort();
        assert_eq!(names, ["lib/deps/d.ex", "lib/src/vendor/c.php", "mix.exs"]);
    }

    #[test]
    fn scripts_of_a_project_are_checked_together_for_each_language() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        fs::create_dir(root.join(".git")).unwrap();
        fs::write(root.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
        let files = ["a.sh", "b/c.sh", "a.ps1", "b/c.psm1", "d.py", "e.lua"]
            .map(|name| write(root, name, b"x = 1\n"));
        let names = |unit: &CheckUnit| {
            let names = unit.files.iter().map(|file| {
                let name = file.strip_prefix(root).unwrap_or(file);
                name.to_string_lossy().replace('\\', "/")
            });
            (names.collect::<Vec<_>>().join(" "), unit.whole_project)
        };
        let mut units: Vec<_> = plan_check(&files).iter().map(names).collect();
        units.sort();
        let expected = [
            ("a.ps1 b/c.psm1", true),
            ("a.sh b/c.sh", true),
            ("d.py", false),
            ("e.lua", false),
        ];
        let expected = expected.map(|(files, whole)| (files.to_string(), whole));
        assert_eq!(units, expected);
    }

    #[test]
    fn one_request_covers_a_cargo_workspace_and_one_every_other_file() {
        let tmp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        let package = |name: &str| format!("[package]\nname = \"{name}\"\nedition = \"2021\"\n");
        write(
            &root,
            "Cargo.toml",
            b"[workspace]\nresolver = \"2\"\nmembers = [\"a\", \"b\"]\nexclude = [\"fuzz\"]\n",
        );
        for name in ["a", "b", "fuzz"] {
            write(
                &root,
                &format!("{name}/Cargo.toml"),
                package(name).as_bytes(),
            );
            write(&root, &format!("{name}/src/lib.rs"), b"");
        }
        write(&root, "a/src/x.rs", b"");
        write(&root, "tools/one.py", b"");
        write(&root, "tools/two.py", b"");

        let units = plan_check(&collect_source_files(&root, &root).files);
        let units: Vec<_> = units
            .iter()
            .map(|unit| {
                let file = unit.file().strip_prefix(&root).unwrap().to_str().unwrap();
                (
                    file.replace('\\', "/"),
                    unit.files.len(),
                    unit.whole_project,
                )
            })
            .collect();
        let expected = [
            ("tools/one.py", 1, false),
            ("tools/two.py", 1, false),
            ("a/src/lib.rs", 3, true),
            ("fuzz/src/lib.rs", 1, true),
        ];
        assert_eq!(
            units,
            expected.map(|(file, n, all)| (file.to_string(), n, all))
        );
    }
}
