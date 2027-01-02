use std::fs;
use std::path::{Component, Path, PathBuf, Prefix};

use serde::{Deserialize, Serialize};

use crate::daemon::files::{read_file, read_text_within};
use crate::daemon::languages::custom_languages;
pub use crate::daemon::languages::Language;
use crate::daemon::sync::is_left_out;
use crate::error::{CallwakeError, Result};
use crate::install::resolve_home_dir;
use crate::lsp::ruby::SORBET_CONFIG;

/// Returns true for source files that are not generated, even if they are in a directory named
/// `dist` or `build`. Bundlers and compilers write scripts and declarations there, but no other
/// sources.
pub fn is_source_in_output(path: &Path) -> bool {
    match Language::from_path(path) {
        // Packages of components contain them as they were written.
        Ok(Language::JavaScript | Language::Vue | Language::Svelte) | Err(_) => false,
        Ok(Language::TypeScript) => {
            let name = path.file_name().unwrap_or_default().to_string_lossy();
            ![".d.ts", ".d.mts", ".d.cts"]
                .iter()
                .any(|end| name.ends_with(end))
        }
        Ok(_) => true,
    }
}

/// Information about the enclosing Git repository or linked worktree.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct GitWorktreeInfo {
    /// Canonical path to the checkout root containing `.git`.
    pub worktree_root: PathBuf,
    /// Canonical path to the actual gitdir (same as `<root>/.git` for normal repos,
    /// or the target path from `.git` file `gitdir:` for linked worktrees).
    pub git_dir: PathBuf,
    /// True when `.git` is a regular file pointing to a linked worktree gitdir.
    pub is_linked_worktree: bool,
}

/// Unique daemon routing key combining nearest manifest root, canonical git worktree
/// identity, and the session language (see [`Language::session_language`]).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct WorkspaceKey {
    pub manifest_root: PathBuf,
    pub canonical_worktree_id: String,
    pub language: Language,
}

/// Resolves the nearest language manifest root and canonical git worktree identity
/// for `file_path`.
pub fn resolve_workspace(file_path: &Path) -> Result<WorkspaceKey> {
    let language = Language::from_path(file_path)?;
    let abs_file = canonicalize_best_effort(file_path);
    let start_dir = if abs_file.is_dir() {
        abs_file.as_path()
    } else {
        abs_file.parent().unwrap_or(abs_file.as_path())
    };

    let language = match language {
        Language::Lua if is_luau_project(start_dir) => Language::Luau,
        other => other,
    };
    let worktree = detect_git_worktree(start_dir);
    let manifest_root = find_nearest_manifest(start_dir, language)
        .or_else(|| worktree.as_ref().map(|w| w.worktree_root.clone()))
        .unwrap_or_else(|| start_dir.to_path_buf());
    let manifest_root = canonicalize_best_effort(&manifest_root);

    let canonical_worktree_id = match &worktree {
        Some(wt) => format!(
            "{}::{}",
            normalize_key_path(&wt.worktree_root),
            normalize_key_path(&wt.git_dir)
        ),
        None => normalize_key_path(&manifest_root),
    };

    Ok(WorkspaceKey {
        manifest_root,
        canonical_worktree_id,
        language: language.session_language(),
    })
}

/// Returns true if the files with the extension of Lua around `dir` are in the dialect of Roblox, as
/// many projects have them.
fn is_luau_project(dir: &Path) -> bool {
    let names = ["*.project.json", ".luaurc", "wally.toml", "sourcemap.json"];
    let checkout = enclosing_checkout(dir);
    dir.ancestors()
        .take_while(|dir| checkout.is_none_or(|root| dir.starts_with(root)))
        .take_while(|dir| !has_manifest(dir, ".luarc.json"))
        .any(|dir| names.iter().any(|name| has_manifest(dir, name)))
}

/// Directories that only tools write to.
const TOOL_DIRS: &[&str] = &[
    ".dart_tool",
    ".zig-cache",
    "zig-cache",
    "zig-out",
    ".build",
    ".metals",
    ".bloop",
    ".bsp",
    ".scala-build",
    ".bundle",
    ".ruby-lsp",
    ".expert",
    ".elixir_ls",
    "lua_modules",
    ".luarocks",
];

/// Directories with downloaded packages or output, and the file next to them that tells.
const MANAGED_DIRS: &[(&str, &str)] = &[
    ("vendor", "composer.json"),
    ("deps", "mix.exs"),
    ("_build", "mix.exs"),
    ("Packages", "wally.toml"),
    ("ServerPackages", "wally.toml"),
    ("DevPackages", "wally.toml"),
];

/// Returns true if only package managers, compilers or editors write to the directory `dir`.
pub fn is_tool_dir(dir: &Path) -> bool {
    let Some(name) = dir.file_name().and_then(|name| name.to_str()) else {
        return false;
    };
    let parent = dir.parent().unwrap_or(dir);
    TOOL_DIRS.contains(&name)
        || (name == "bundle" && parent.ends_with("vendor"))
        || MANAGED_DIRS
            .iter()
            .any(|(managed, file)| *managed == name && parent.join(file).is_file())
}

/// Returns true if `path` is in such a directory below `root`, or is one.
pub fn is_in_tool_dir(root: &Path, path: &Path) -> bool {
    path.ancestors()
        .take_while(|dir| *dir != root && dir.starts_with(root))
        .any(is_tool_dir)
}

/// Returns the directory a server for `language` would be started in for files in `dir`,
/// spelled like `dir` itself.
pub fn language_root(dir: &Path, language: Language) -> PathBuf {
    find_nearest_manifest(dir, language)
        .or_else(|| enclosing_checkout(dir).map(Path::to_path_buf))
        .unwrap_or_else(|| dir.to_path_buf())
}

/// Largest `.git` or `HEAD` file that is read. Both consist of a single line.
const MAX_GIT_FILE_BYTES: u64 = 64 * 1024;

fn read_git_file(path: &Path) -> Option<String> {
    String::from_utf8(read_file(path, MAX_GIT_FILE_BYTES).ok()?).ok()
}

/// Returns the closest ancestor of `dir`, or `dir` itself, that is the root of a git
/// checkout.
pub fn enclosing_checkout(dir: &Path) -> Option<&Path> {
    dir.ancestors().find(|ancestor| has_git_dir(ancestor))
}

/// Returns true for a directory in regular repositories, and for a file in linked worktrees and
/// submodules.
fn has_git_dir(dir: &Path) -> bool {
    metadata_on_disk(&dir.join(".git")).is_some()
}

/// Returns true if `dir` is the root of a linked worktree, as opposed to a submodule, which is part
/// of the checkout around it.
pub fn is_linked_worktree(dir: &Path) -> bool {
    let dot_git = dir.join(".git");
    let is_file = metadata_on_disk(&dot_git).is_some_and(|metadata| metadata.is_file());
    is_file
        && read_git_file(&dot_git).is_some_and(|contents| {
            let git_dir = parse_gitdir_pointer(&contents).map(Path::new);
            let parent = git_dir.and_then(Path::parent).and_then(Path::file_name);
            parent.is_some_and(|name| name == "worktrees")
        })
}

/// Returns true if `path`, which is in `root`, belongs to a linked worktree somewhere below `root`.
/// What happens there is of no concern to the checkout in `root`.
pub fn is_in_nested_worktree(path: &Path, root: &Path) -> bool {
    path.ancestors()
        .take_while(|dir| !is_path_within_root(root, dir))
        .any(is_linked_worktree)
}

/// Walks upward from `start_dir` to find the project that a server for `language` loads: the
/// directory of the nearest manifest, or the one of the whole build that this is a part of.
///
/// Primary manifests (e.g., `tsconfig.json`/`jsconfig.json`) take precedence over
/// fallback manifests (e.g., `package.json`). The search ends at the root of the enclosing
/// git repository, so an unrelated manifest above a checkout is never picked up.
pub fn find_nearest_manifest(start_dir: &Path, language: Language) -> Option<PathBuf> {
    let project = find_nearest_project(start_dir, language)?;
    // Servers of these languages know nothing of a project next to the one that they have loaded, or
    // take what was built from it last.
    Some(match language {
        Language::Java | Language::Kotlin => jvm_build_root(&project),
        Language::CSharp => csharp_projects_root(&project),
        Language::Dart => dart_packages_root(&project),
        Language::Elixir => mix_build_root(&project),
        Language::Scala => scala_build_root(&project),
        _ => project,
    })
}

fn find_nearest_project(start_dir: &Path, language: Language) -> Option<PathBuf> {
    if language == Language::Ruby {
        // Sorbet checks all packages below its configuration together.
        let mut dirs = std::iter::once(start_dir).chain(enclosing_dirs(start_dir));
        if let Some(dir) = dirs.find(|dir| has_manifest(dir, SORBET_CONFIG)) {
            return Some(dir.to_path_buf());
        }
    }
    let (primary, fallback) = language.manifests();
    let mut fallback_hit: Option<PathBuf> = None;

    for ancestor in start_dir.ancestors() {
        let has_file = |name: &&str| has_manifest(ancestor, name);
        if primary.iter().any(has_file) {
            return Some(ancestor.to_path_buf());
        }
        if fallback_hit.is_none() && fallback.iter().any(has_file) {
            fallback_hit = Some(ancestor.to_path_buf());
        }
        if has_git_dir(ancestor) {
            break;
        }
    }

    fallback_hit
}

/// Returns the directories above `dir` that are in the same checkout, from the inside out.
fn enclosing_dirs(dir: &Path) -> impl Iterator<Item = &Path> {
    let checkout = enclosing_checkout(dir);
    let above = dir.ancestors().skip(1);
    above.take_while(move |above| checkout.is_none_or(|root| above.starts_with(root)))
}

/// Returns the directory of the build that the Gradle or Maven project in `project` belongs to.
fn jvm_build_root(project: &Path) -> PathBuf {
    let has_any = |dir: &Path, names: &[&str]| names.iter().any(|name| has_manifest(dir, name));
    let is_gradle_root = |dir: &Path| has_any(dir, &["settings.gradle", "settings.gradle.kts"]);
    if is_gradle_root(project) {
        return project.to_path_buf();
    }
    if has_any(project, &["build.gradle", "build.gradle.kts"]) {
        // This is how Gradle finds it, too.
        let root = enclosing_dirs(project).find(|dir| is_gradle_root(dir));
        return root.unwrap_or(project).to_path_buf();
    }
    // A build of Maven names its parts, which may be builds with parts of their own.
    let mut root = project;
    for dir in enclosing_dirs(project) {
        let within = enclosing_checkout(dir).unwrap_or(dir);
        let build = read_text_within(within, &dir.join("pom.xml")).unwrap_or_default();
        let mut parts = build.split("<module>").skip(1);
        if parts.any(|part| {
            let name = part.split("</module>").next().unwrap_or_default().trim();
            let part = dir.join(name);
            part == root || part == root.join("pom.xml")
        }) {
            root = dir;
        }
    }
    root.to_path_buf()
}

/// Returns the innermost directory with all projects that the C# project in `project` refers to,
/// if there is no solution. The server loads every project in the directory it is started in.
fn csharp_projects_root(project: &Path) -> PathBuf {
    const MAX_PROJECTS: usize = 64;
    let is_solution = ["*.sln", "*.slnx"]
        .iter()
        .any(|name| has_manifest(project, name));
    if is_solution {
        return project.to_path_buf();
    }
    let checkout = enclosing_checkout(project);
    let mut projects = vec![project.to_path_buf()];
    let mut next = 0;
    while let Some(dir) = projects.get(next).cloned() {
        next += 1;
        let Some(manifest) = find_manifest(&dir, "*.csproj") else {
            continue;
        };
        let text = read_text_within(checkout.unwrap_or(&dir), &manifest).unwrap_or_default();
        for reference in text.split("<ProjectReference").skip(1) {
            let path = reference.split('"').nth(1).unwrap_or_default();
            let path = resolve_parent_dirs(&dir.join(path.replace('\\', "/")));
            let Some(referred) = path.as_deref().and_then(Path::parent) else {
                continue;
            };
            let is_inside = checkout.is_none_or(|root| referred.starts_with(root));
            let is_new = !projects.iter().any(|known| known == referred);
            let is_dir = || metadata_on_disk(referred).is_some_and(|metadata| metadata.is_dir());
            if is_inside && is_new && projects.len() < MAX_PROJECTS && is_dir() {
                projects.push(referred.to_path_buf());
            }
        }
    }
    common_dir(project, &projects)
}

/// Returns the directory of the workspace that the Dart package in `project` belongs to, or else the
/// innermost one with all packages that it takes from a directory nearby.
fn dart_packages_root(project: &Path) -> PathBuf {
    const MAX_PACKAGES: usize = 64;
    let checkout = enclosing_checkout(project);
    let manifest_in = |dir: &Path| {
        read_text_within(checkout.unwrap_or(dir), &dir.join("pubspec.yaml")).unwrap_or_default()
    };
    let has_key = |text: &str, key: &str| text.lines().any(|line| line.starts_with(key));
    let is_workspace =
        |dir: &Path| has_manifest(dir, "melos.yaml") || has_key(&manifest_in(dir), "workspace:");
    let mut dirs = std::iter::once(project).chain(enclosing_dirs(project));
    if let Some(root) = dirs.find(|dir| is_workspace(dir)) {
        return root.to_path_buf();
    }
    let mut packages = vec![project.to_path_buf()];
    let mut next = 0;
    while let Some(dir) = packages.get(next).cloned() {
        next += 1;
        for line in manifest_in(&dir).lines() {
            let Some(path) = line.trim_start().strip_prefix("path:") else {
                continue;
            };
            let path = path.split(" #").next().unwrap_or_default().trim();
            let path = dir.join(path.trim_matches(['"', '\'']).replace('\\', "/"));
            let Some(package) = resolve_parent_dirs(&path) else {
                continue;
            };
            let is_inside = checkout.is_none_or(|root| package.starts_with(root));
            let is_new = !packages.contains(&package);
            if is_inside
                && is_new
                && packages.len() < MAX_PACKAGES
                && has_manifest(&package, "pubspec.yaml")
            {
                packages.push(package);
            }
        }
    }
    common_dir(project, &packages)
}

/// Returns the directory of the umbrella project that the Elixir application in `project` is a part
/// of.
fn mix_build_root(project: &Path) -> PathBuf {
    let is_umbrella = |dir: &&Path| {
        let within = enclosing_checkout(dir).unwrap_or(dir);
        let manifest = read_text_within(within, &dir.join("mix.exs")).unwrap_or_default();
        manifest.contains("apps_path:") && project.starts_with(dir.join("apps"))
    };
    let root = enclosing_dirs(project).find(is_umbrella);
    root.unwrap_or(project).to_path_buf()
}

/// Returns the directory of the build that the Scala project in `project` belongs to.
fn scala_build_root(project: &Path) -> PathBuf {
    let is_build = |dir: &Path| dir.join("project/build.properties").is_file();
    let has_sbt = |dir: &Path| has_manifest(dir, "build.sbt");
    let mut dirs = std::iter::once(project).chain(enclosing_dirs(project));
    if let Some(root) = dirs.find(|dir| is_build(dir)) {
        return root.to_path_buf();
    }
    if has_sbt(project) {
        let root = enclosing_dirs(project).filter(|dir| has_sbt(dir)).last();
        return root.unwrap_or(project).to_path_buf();
    }
    jvm_build_root(project)
}

/// Returns the innermost directory with `project` and all `others`. This is only `project` if the
/// directory would be one that holds everything that the user has.
fn common_dir(project: &Path, others: &[PathBuf]) -> PathBuf {
    let mut above = project.ancestors();
    let common = above.find(|dir| others.iter().all(|other| other.starts_with(dir)));
    let home = resolve_home_dir(None).and_then(|home| Ok(fs::canonicalize(home)?));
    let is_wide = |dir: &Path| {
        dir.parent().is_none() || home.as_ref().is_ok_and(|home| home.starts_with(dir))
    };
    let common = common.filter(|dir| *dir == project || !is_wide(dir));
    common.unwrap_or(project).to_path_buf()
}

/// Takes `..` out of a path without following links. `None` if it leads above the root of the disk.
pub(crate) fn resolve_parent_dirs(path: &Path) -> Option<PathBuf> {
    let mut resolved = PathBuf::new();
    for component in path.components() {
        match component {
            Component::ParentDir => {
                if !resolved.pop() {
                    return None;
                }
            }
            Component::CurDir => {}
            other => resolved.push(other),
        }
    }
    Some(resolved)
}

/// Returns the directory with all files whose changes matter to a server for `language` that has
/// loaded `project`. These may be files of its checkout that are not in there.
pub fn watched_dir(project: &Path, language: Language) -> PathBuf {
    let dir = dir_of_used_files(project, language);
    // A project in a directory called `build` counts, but only if it is looked at on its own.
    if is_left_out(&dir, project) {
        return project.to_path_buf();
    }
    dir
}

fn dir_of_used_files(project: &Path, language: Language) -> PathBuf {
    // The servers for TypeScript watch what they have read, and `cargo` reads everything again.
    if matches!(
        language.session_language(),
        Language::TypeScript | Language::Rust
    ) {
        return project.to_path_buf();
    }
    let checkout = enclosing_checkout(project);
    let (primary, fallback) = language.manifests();
    let manifests: Vec<String> = primary
        .into_iter()
        .chain(fallback)
        .filter_map(|name| find_manifest(project, name))
        .filter_map(|path| read_text_within(checkout.unwrap_or(project), &path).ok())
        .collect();
    let go_work = (language == Language::Go)
        .then(|| enclosing_dirs(project).find(|dir| has_manifest(dir, "go.work")))
        .flatten();
    if let Some(checkout) = checkout {
        // The paths for includes may be in files that a build generates, and mostly absolute.
        let may_be_anywhere = matches!(language, Language::C | Language::Cpp);
        let refers_to_others = |text: &String| {
            // The latter is about another package of a workspace of `uv`.
            text.contains("..") || text.contains("workspace = true")
        };
        let needs_others = may_be_anywhere || go_work.is_some();
        let dir = if needs_others || manifests.iter().any(refers_to_others) {
            checkout
        } else {
            project
        };
        return dir.to_path_buf();
    }
    // Nothing says what belongs together, so take no more than what the project names.
    let is_end = |c: char| c.is_whitespace() || "\"'`,;()[]{}<>=".contains(c);
    let names = manifests.iter().flat_map(|text| text.split(is_end));
    let mut others: Vec<PathBuf> = names
        .filter_map(|name| Some(&name[name.find("..")?..]))
        .filter_map(|name| resolve_parent_dirs(&project.join(name.replace('\\', "/"))))
        .filter(|path| metadata_on_disk(path).is_some())
        .collect();
    others.extend(go_work.map(Path::to_path_buf));
    common_dir(project, &others)
}

/// Returns the root of the Cargo workspace around the package in `package_root`: the outermost
/// directory of the same checkout with a manifest that declares one.
///
/// Members that such a manifest excludes are not recognized. For them, the result is only a
/// directory that contains more than necessary.
pub fn cargo_workspace_root(package_root: &Path) -> PathBuf {
    let checkout = enclosing_checkout(package_root);
    let mut found = package_root;
    for ancestor in package_root.ancestors() {
        let root = checkout.unwrap_or(ancestor);
        let manifest = read_text_within(root, &ancestor.join("Cargo.toml")).unwrap_or_default();
        if manifest
            .lines()
            .any(|line| line.trim_start().starts_with("[workspace"))
        {
            found = ancestor;
        }
        if has_git_dir(ancestor) {
            break;
        }
    }
    found.to_path_buf()
}

/// Detects the enclosing Git repository or linked worktree by walking upward from `start_dir`.
pub fn detect_git_worktree(start_dir: &Path) -> Option<GitWorktreeInfo> {
    for ancestor in start_dir.ancestors() {
        let dot_git = ancestor.join(".git");
        let Some(metadata) = metadata_on_disk(&dot_git) else {
            continue;
        };
        if metadata.is_dir() {
            return Some(GitWorktreeInfo {
                worktree_root: canonicalize_best_effort(ancestor),
                git_dir: canonicalize_best_effort(&dot_git),
                is_linked_worktree: false,
            });
        }
        if metadata.is_file() {
            if let Some(contents) = read_git_file(&dot_git) {
                if let Some(raw_gitdir) = parse_gitdir_pointer(&contents) {
                    let resolved = if Path::new(raw_gitdir).is_absolute() {
                        PathBuf::from(raw_gitdir)
                    } else {
                        ancestor.join(raw_gitdir)
                    };
                    // Anybody can write such a file, and the target is about to be opened.
                    let resolved = if leads_off_disk(&resolved, ancestor) {
                        dot_git
                    } else {
                        resolved
                    };
                    return Some(GitWorktreeInfo {
                        worktree_root: canonicalize_best_effort(ancestor),
                        git_dir: canonicalize_best_effort(&resolved),
                        is_linked_worktree: true,
                    });
                }
            }
        }
    }
    None
}

/// Parses the `gitdir: <path>` directive inside a linked git worktree `.git` file.
pub fn parse_gitdir_pointer(contents: &str) -> Option<&str> {
    for line in contents.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("gitdir:") {
            let path = rest.trim();
            if !path.is_empty() {
                return Some(path);
            }
        }
    }
    None
}

/// Resolves the path to the active `.git/HEAD` file for either a normal repo or
/// a linked git worktree.
pub fn resolve_git_head_path(start_dir: &Path) -> Option<PathBuf> {
    let wt = detect_git_worktree(start_dir)?;
    let head = wt.git_dir.join("HEAD");
    is_file_on_disk(&head).then_some(head)
}

/// Event emitted when `.git/HEAD` transitions between refs or detached commits.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BranchSwitch {
    pub previous: String,
    pub current: String,
}

/// Polls/tracks `.git/HEAD` contents to detect branch switches and trigger
/// language server workspace invalidation or re-indexing.
#[derive(Debug, Clone)]
pub struct GitHeadWatcher {
    head_path: PathBuf,
    last_head: Option<String>,
}

impl GitHeadWatcher {
    /// Initializes a watcher for the workspace containing `start_dir`.
    pub fn for_workspace(start_dir: &Path) -> Option<Self> {
        let head_path = resolve_git_head_path(start_dir)?;
        let initial = read_git_file(&head_path).map(|s| s.trim().to_string());
        Some(Self {
            head_path,
            last_head: initial,
        })
    }

    /// Returns the watched `HEAD` file path.
    pub fn head_path(&self) -> &Path {
        &self.head_path
    }

    /// Reads `HEAD` and returns `Some(BranchSwitch)` if the ref or commit changed.
    pub fn check_changed(&mut self) -> Option<BranchSwitch> {
        let current = read_git_file(&self.head_path).map(|s| s.trim().to_string())?;
        let previous = self.last_head.replace(current.clone());
        match previous {
            Some(prev) if prev != current => Some(BranchSwitch {
                previous: prev,
                current,
            }),
            _ => None,
        }
    }
}

/// Best-effort path canonicalization that preserves the original path when the
/// target does not yet exist on disk.
pub fn canonicalize_best_effort(path: &Path) -> PathBuf {
    fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

/// Resolves the canonical workspace root enclosing `base_dir`.
///
/// Prefers the enclosing Git worktree root when inside a Git repository, then
/// falls back to the nearest language manifest directory, and finally to `base_dir`.
pub fn resolve_workspace_root(base_dir: &Path) -> Result<PathBuf> {
    let canonical = fs::canonicalize(base_dir)?;
    let dir = if canonical.is_dir() {
        canonical
    } else {
        canonical
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or(canonical)
    };

    if let Some(wt) = detect_git_worktree(&dir) {
        return Ok(wt.worktree_root);
    }

    if let Some(manifest_dir) = find_nearest_any_manifest(&dir) {
        return Ok(canonicalize_best_effort(&manifest_dir));
    }

    Ok(dir)
}

const PRIMARY_MANIFESTS: &[&str] = &[
    "Cargo.toml",
    "tsconfig.json",
    "jsconfig.json",
    "pyproject.toml",
    "pyrightconfig.json",
    "go.mod",
    "settings.gradle",
    "settings.gradle.kts",
    "build.gradle",
    "build.gradle.kts",
    "pom.xml",
    "*.sln",
    "*.slnx",
    "*.csproj",
    "compile_commands.json",
    "compile_flags.txt",
    "CMakeLists.txt",
    "pubspec.yaml",
    "composer.json",
    "mix.exs",
    "Package.swift",
    "build.zig",
    "build.sbt",
    "Gemfile",
    "*.gemspec",
    SORBET_CONFIG,
    ".luarc.json",
    ".luarc.jsonc",
    "*.project.json",
];

/// Returns true if `name` is the one that `pattern` stands for. One that starts with `*` stands for
/// every name that ends with the rest.
pub(crate) fn has_name(name: &str, pattern: &str) -> bool {
    match pattern.strip_prefix('*') {
        Some(end) => name.ends_with(end),
        None => name == pattern,
    }
}

/// Returns true if `dir` contains a file with the `name`, see [`Language::manifests`].
fn has_manifest(dir: &Path, name: &str) -> bool {
    find_manifest(dir, name).is_some()
}

/// Returns the file with the `name` in `dir`, see [`Language::manifests`].
pub(crate) fn find_manifest(dir: &Path, name: &str) -> Option<PathBuf> {
    if !name.starts_with('*') {
        return Some(dir.join(name)).filter(|file| is_file_on_disk(file));
    }
    let entries = fs::read_dir(dir).into_iter().flatten().flatten();
    let mut names = entries.map(|entry| entry.file_name());
    names.find_map(|found| {
        let is_wanted = found.to_str().is_some_and(|found| has_name(found, name));
        Some(dir.join(found)).filter(|file| is_wanted && is_file_on_disk(file))
    })
}

/// Returns true if `dir` contains the manifest of a project in any language.
pub fn has_any_manifest(dir: &Path) -> bool {
    let names = primary_manifests().into_iter().chain(["package.json"]);
    names.into_iter().any(|name| has_manifest(dir, name))
}

/// Returns the names of the manifests of all languages, including those that the user has added.
fn primary_manifests() -> Vec<&'static str> {
    let custom = custom_languages().into_iter();
    let custom = custom.flat_map(|language| language.manifests().0);
    PRIMARY_MANIFESTS.iter().copied().chain(custom).collect()
}

fn find_nearest_any_manifest(start_dir: &Path) -> Option<PathBuf> {
    let mut fallback_hit: Option<PathBuf> = None;
    let names = primary_manifests();

    for ancestor in start_dir.ancestors() {
        let has_file = |name: &str| has_manifest(ancestor, name);
        if names.iter().copied().any(has_file) {
            return Some(ancestor.to_path_buf());
        }
        if fallback_hit.is_none() && has_file("package.json") {
            fallback_hit = Some(ancestor.to_path_buf());
        }
    }

    fallback_hit
}

/// Canonicalizes `requested` (resolved relative to `workspace_root` when relative)
/// and rejects any path traversal, symlink escape, or out-of-workspace absolute path.
pub fn confine_path_to_workspace(requested: &Path, workspace_root: &Path) -> Result<PathBuf> {
    confine_path_in_workspace(requested, workspace_root, workspace_root)
}

/// Canonicalizes `requested` (resolved relative to `base_dir` when relative)
/// and enforces strict confinement within `workspace_root`.
///
/// Rejects:
/// - Relative traversal escapes (e.g., `../../etc/passwd`)
/// - Symlinks resolving outside `workspace_root`
/// - Absolute paths outside `workspace_root`
/// - Windows paths and links to network shares and devices, without opening them
pub fn confine_path_in_workspace(
    requested: &Path,
    base_dir: &Path,
    workspace_root: &Path,
) -> Result<PathBuf> {
    let canon_root = fs::canonicalize(workspace_root)?;
    let canon_base = fs::canonicalize(base_dir)?;
    let candidate = absolute_candidate(requested, base_dir, &canon_base).ok_or_else(|| {
        CallwakeError::SecurityPolicy(format!(
            "path '{}' is relative to a directory unrelated to workspace root '{}'",
            requested.display(),
            normalize_key_path(&canon_root),
        ))
    })?;

    if leads_off_disk(&candidate, &canon_root) {
        return Err(off_disk_error(requested));
    }

    match fs::canonicalize(&candidate) {
        Ok(canon_target) => {
            if is_path_within_root(&canon_target, &canon_root) {
                Ok(canon_target)
            } else {
                Err(CallwakeError::SecurityPolicy(format!(
                    "path '{}' resolves to '{}' which is outside workspace root '{}'",
                    requested.display(),
                    normalize_key_path(&canon_target),
                    normalize_key_path(&canon_root),
                )))
            }
        }
        // Never grants access. This only decides whether the caller is told that the file is
        // missing, or that the path leaves the workspace.
        Err(io_err) => match resolve_nonexistent_path(&candidate) {
            Some(resolved) if is_path_within_root(&resolved, &canon_root) => {
                Err(CallwakeError::file_access(requested, io_err))
            }
            _ => Err(CallwakeError::SecurityPolicy(format!(
                "path '{}' escapes workspace root '{}'",
                requested.display(),
                normalize_key_path(&canon_root),
            ))),
        },
    }
}

/// Makes `requested` absolute like a process in the directory `base_dir` would, or returns
/// `None` if that takes more than this directory.
///
/// Besides `src\a.py`, Windows has two kinds of relative paths, which `Path::join` does not
/// put below the base: `\a.py` starts at the root of its drive, and `C:a.py` in the current
/// directory of drive `C:`. The latter must not be left to the operating system, which would
/// use the directory of this process. The daemon runs in an unrelated one.
fn absolute_candidate(requested: &Path, base_dir: &Path, canon_base: &Path) -> Option<PathBuf> {
    let mut components = requested.components();
    let candidate = if requested.is_absolute() {
        requested.to_path_buf()
    } else if requested.has_root() {
        // The canonical path may be on another drive if this one is only a substitute.
        std::path::absolute(base_dir).ok()?.join(requested)
    } else if let Some(Component::Prefix(_)) = components.next() {
        // Every drive has a current directory, and only that of the base is known.
        if drive_letter(requested)? != drive_letter(&std::path::absolute(base_dir).ok()?)? {
            return None;
        }
        canon_base.join(components.as_path())
    } else {
        canon_base.join(requested)
    };
    // `C:C:a.py` is still relative.
    candidate.is_absolute().then_some(candidate)
}

fn drive_letter(path: &Path) -> Option<u8> {
    match path.components().next()? {
        Component::Prefix(prefix) => match prefix.kind() {
            Prefix::Disk(letter) | Prefix::VerbatimDisk(letter) => {
                Some(letter.to_ascii_uppercase())
            }
            _ => None,
        },
        _ => None,
    }
}

/// Links followed for one path before it is considered a cycle, like in the kernel.
pub(crate) const MAX_LINKS: usize = 40;

/// Returns where the absolute `path` would be if it existed, or `None` if that is impossible to
/// tell. This is the case for a cycle of links, for a path or link that depends on the current
/// directory of the process, and if there are more `..` than directories to leave.
///
/// `fs::canonicalize` fails if any part of a path is missing, but the parts that do exist may
/// still be links, like `/tmp` on macOS. They are resolved from the root down, so that `..`
/// leads to the parent of a link's target instead of canceling out the link, and a broken link
/// counts as the place it points to. Only what comes after the last existing entry is taken
/// literally.
fn resolve_nonexistent_path(path: &Path) -> Option<PathBuf> {
    resolve_nonexistent_path_with(path, |link| fs::read_link(link))
}

/// Tests pass their own `read_link`, because Windows does not create every link that may be
/// stored on a disk.
fn resolve_nonexistent_path_with(
    path: &Path,
    read_link: impl Fn(&Path) -> std::io::Result<PathBuf>,
) -> Option<PathBuf> {
    let mut remaining = literal_path(path)?;
    let mut resolved = PathBuf::new();
    let mut broken_links = 0;
    loop {
        let mut components = remaining.components();
        let Some(component) = components.next() else {
            return Some(resolved);
        };
        let mut rest = components.as_path().to_path_buf();
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if !resolved.pop() {
                    return None;
                }
            }
            Component::Prefix(_) => {
                // The target of a link may lack the root as well.
                if !remaining.has_root() {
                    return None;
                }
                resolved.push(component);
            }
            Component::RootDir | Component::Normal(_) => {
                resolved.push(component);
                // Pushing a name like `C:a` would replace the whole path. It is recognized as a
                // prefix above, so this is only a safeguard.
                if !resolved.is_absolute() {
                    return None;
                }
                if let Ok(existing) = fs::canonicalize(&resolved) {
                    resolved = existing;
                } else if let Ok(target) = read_link(&resolved) {
                    broken_links += 1;
                    if broken_links > MAX_LINKS {
                        return None;
                    }
                    resolved.pop();
                    rest = target.join(rest);
                }
            }
        }
        remaining = rest;
    }
}

/// Returns true if opening the absolute `path` or a link on the way contacts another machine or a
/// device. Files next to `root` are fine, wherever that is.
///
/// Windows signs in to every server that it opens a path on, so that it is too late to look at the
/// result of `fs::canonicalize`. Other systems have no such paths. Also returns true for paths that
/// different programs understand differently.
pub(crate) fn leads_off_disk(path: &Path, root: &Path) -> bool {
    #[cfg(windows)]
    {
        leads_off_disk_with(path, root, |link| fs::read_link(link))
    }
    #[cfg(not(windows))]
    {
        let _ = (path, root);
        false
    }
}

pub(crate) fn off_disk_error(path: &Path) -> CallwakeError {
    CallwakeError::SecurityPolicy(format!(
        "path '{}' leads to a network share or a device, or cannot be checked for that",
        path.display(),
    ))
}

/// Tests pass their own `read_link`, because creating links to files needs a privilege.
#[cfg(windows)]
fn leads_off_disk_with(
    path: &Path,
    root: &Path,
    read_link: impl Fn(&Path) -> std::io::Result<PathBuf>,
) -> bool {
    let on_disk = |path: &Path| literal_path(path).filter(|path| !is_off_disk(path, root));
    let Some(mut remaining) = on_disk(path) else {
        return true;
    };
    let mut resolved = PathBuf::new();
    let mut links = 0;
    loop {
        let mut components = remaining.components();
        let Some(component) = components.next() else {
            return false;
        };
        let mut rest = components.as_path().to_path_buf();
        match component {
            Component::CurDir => {}
            // Only in the relative target of a link.
            Component::ParentDir => {
                resolved.pop();
            }
            Component::Prefix(_) | Component::RootDir => resolved.push(component),
            Component::Normal(_) => {
                resolved.push(component);
                // Does not open what the link points to.
                if let Ok(mut target) = read_link(&resolved) {
                    links += 1;
                    if links > MAX_LINKS {
                        return true;
                    }
                    if let Some(Component::Prefix(_)) = target.components().next() {
                        // Windows takes it literally, whether or not it is shown with a prefix.
                        let is_literal = std::path::absolute(&target)
                            .is_ok_and(|same| same.as_os_str() == target.as_os_str());
                        match on_disk(&target).filter(|_| is_literal) {
                            Some(literal) => target = literal,
                            None => return true,
                        }
                    }
                    resolved.pop();
                    rest = target.join(rest);
                }
            }
        }
        remaining = rest;
    }
}

/// Returns the metadata of what `path` leads to, or `None` if that is missing or not on a disk.
/// The directory that `path` is in has to be known to be on one.
///
/// Use this and [`is_file_on_disk`] for everything in a workspace that is looked for by its name,
/// because it may be a link to anywhere.
pub fn metadata_on_disk(path: &Path) -> Option<fs::Metadata> {
    let metadata = fs::symlink_metadata(path).ok()?;
    if !metadata.is_symlink() {
        return Some(metadata);
    }
    if leads_off_disk(path, path.parent()?) {
        return None;
    }
    fs::metadata(path).ok()
}

/// See [`metadata_on_disk`].
pub fn is_file_on_disk(path: &Path) -> bool {
    metadata_on_disk(path).is_some_and(|metadata| metadata.is_file())
}

/// Returns the absolute `path` in a form that names the same file however it is opened, or `None`
/// if there is none. Components of the result can be looked at one by one.
///
/// Windows removes `..` and more, such as dots at the end of names, before it looks at the disk,
/// but only from paths without the prefix `\\?\`. A path with it that would change without it is
/// not accepted, because many programs remove the prefix.
#[cfg(windows)]
pub(crate) fn literal_path(path: &Path) -> Option<PathBuf> {
    use std::ffi::OsString;
    if !path.is_absolute() {
        return None;
    }
    let absolute = std::path::absolute(path).ok()?;
    let mut components = absolute.components();
    let Some(Component::Prefix(prefix)) = components.next() else {
        return None;
    };
    let kind = prefix.kind();
    if kind.is_verbatim() {
        // `Path` itself would already hide some of the differences.
        let text = path.to_string_lossy();
        let start = prefix.as_os_str().to_string_lossy();
        let mut plain = OsString::from("C:");
        plain.push(text.strip_prefix(&*start)?);
        let is_share = matches!(kind, Prefix::VerbatimUNC(..));
        let same = std::path::absolute(&plain).is_ok_and(|same| same.as_os_str() == plain);
        return (same || is_share && plain == "C:").then_some(absolute);
    }
    let mut verbatim = OsString::from(r"\\?\");
    match kind {
        Prefix::Disk(_) => verbatim.push(prefix.as_os_str()),
        Prefix::UNC(server, share) => {
            for part in [r"UNC\".as_ref(), server, r"\".as_ref(), share] {
                verbatim.push(part);
            }
        }
        // A device, which has no other form.
        _ => return Some(absolute),
    }
    verbatim.push(components.as_path());
    Some(verbatim.into())
}

/// Other systems open every path as it is.
#[cfg(not(windows))]
pub(crate) fn literal_path(path: &Path) -> Option<PathBuf> {
    path.is_absolute().then(|| path.to_path_buf())
}

/// Returns true if `path` names a network share or a device other than the one `root` is on.
#[cfg(windows)]
fn is_off_disk(path: &Path, root: &Path) -> bool {
    let share = |path: &Path| match path.components().next()? {
        Component::Prefix(prefix) => match prefix.kind() {
            Prefix::UNC(server, share) | Prefix::VerbatimUNC(server, share) => {
                Some([server, share].map(std::ffi::OsStr::to_ascii_lowercase))
            }
            _ => None,
        },
        _ => None,
    };
    let Some(Component::Prefix(prefix)) = path.components().next() else {
        return false;
    };
    match prefix.kind() {
        Prefix::Disk(_) | Prefix::VerbatimDisk(_) => false,
        Prefix::UNC(..) | Prefix::VerbatimUNC(..) => share(path) != share(root),
        // Directories can be the mount point of a disk without a letter.
        Prefix::Verbatim(name) => !name
            .to_string_lossy()
            .to_ascii_lowercase()
            .starts_with("volume{"),
        Prefix::DeviceNS(_) => true,
    }
}

/// Returns true when `target` is equal to or strictly inside `root` by path component,
/// normalizing Windows verbatim prefixes (`\\?\`) and Windows case-insensitivity.
pub fn is_path_within_root(target: &Path, root: &Path) -> bool {
    let mut target = target.components();
    root.components()
        .all(|part| target.next().is_some_and(|t| components_equal(part, t)))
}

fn components_equal(a: Component<'_>, b: Component<'_>) -> bool {
    #[cfg(windows)]
    {
        use std::ffi::OsStr;
        if let (Component::Prefix(a), Component::Prefix(b)) = (a, b) {
            let plain = |prefix| match prefix {
                Prefix::VerbatimDisk(letter) => Prefix::Disk(letter),
                Prefix::VerbatimUNC(server, share) => Prefix::UNC(server, share),
                other => other,
            };
            return match (plain(a.kind()), plain(b.kind())) {
                (Prefix::Disk(a), Prefix::Disk(b)) => a.eq_ignore_ascii_case(&b),
                (Prefix::UNC(a, x), Prefix::UNC(b, y)) => {
                    let same = |a: &OsStr, b: &OsStr| a.eq_ignore_ascii_case(b);
                    same(a, b) && same(x, y)
                }
                (a, b) => a == b,
            };
        }
        // Not by their text, because different names can look the same if they are not Unicode.
        a.as_os_str().eq_ignore_ascii_case(b.as_os_str())
    }
    #[cfg(not(windows))]
    {
        a == b
    }
}

fn normalize_key_path(path: &Path) -> String {
    let raw = path.to_string_lossy();
    let stripped = crate::lsp::uri::strip_windows_verbatim_prefix(&raw);
    stripped.replace('\\', "/")
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    #[cfg(windows)]
    use crate::lsp::uri::display_path;

    #[test]
    fn resolves_nested_monorepo_manifests_by_language() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();

        // Root has package.json and Cargo.toml
        fs::write(root.join("package.json"), "{}").unwrap();
        fs::write(root.join("Cargo.toml"), "[workspace]").unwrap();

        // Nested TS app with its own tsconfig.json
        let web_src = root.join("apps").join("web").join("src");
        fs::create_dir_all(&web_src).unwrap();
        fs::write(root.join("apps").join("web").join("tsconfig.json"), "{}").unwrap();
        let ts_file = web_src.join("index.ts");
        fs::write(&ts_file, "export const x = 1;").unwrap();

        // Nested Python service with pyproject.toml
        let py_src = root.join("services").join("ml").join("app");
        fs::create_dir_all(&py_src).unwrap();
        fs::write(
            root.join("services").join("ml").join("pyproject.toml"),
            "[project]\nname='ml'\n",
        )
        .unwrap();
        let py_file = py_src.join("main.py");
        fs::write(&py_file, "def run(): pass").unwrap();

        // Nested Go service with go.mod
        let go_src = root.join("services").join("gateway").join("cmd");
        fs::create_dir_all(&go_src).unwrap();
        fs::write(
            root.join("services").join("gateway").join("go.mod"),
            "module example.com/gw\n",
        )
        .unwrap();
        let go_file = go_src.join("main.go");
        fs::write(&go_file, "package main").unwrap();

        let ts_key = resolve_workspace(&ts_file).unwrap();
        assert_eq!(ts_key.language, Language::TypeScript);
        assert_eq!(
            ts_key.manifest_root,
            canonicalize_best_effort(&root.join("apps").join("web"))
        );

        let py_key = resolve_workspace(&py_file).unwrap();
        assert_eq!(py_key.language, Language::Python);
        assert_eq!(
            py_key.manifest_root,
            canonicalize_best_effort(&root.join("services").join("ml"))
        );

        let go_key = resolve_workspace(&go_file).unwrap();
        assert_eq!(go_key.language, Language::Go);
        assert_eq!(
            go_key.manifest_root,
            canonicalize_best_effort(&root.join("services").join("gateway"))
        );
    }

    #[test]
    fn typescript_and_javascript_files_share_one_session_key() {
        let tmp = tempfile::tempdir().unwrap();
        fs::write(tmp.path().join("tsconfig.json"), "{}").unwrap();
        let keys: Vec<WorkspaceKey> = ["a.ts", "b.tsx", "c.js", "d.jsx", "e.mjs"]
            .iter()
            .map(|name| {
                let file = tmp.path().join(name);
                fs::write(&file, "export {};").unwrap();
                resolve_workspace(&file).unwrap()
            })
            .collect();
        assert!(keys.iter().all(|key| *key == keys[0]), "{keys:?}");

        fs::write(tmp.path().join("f.py"), "").unwrap();
        let python = resolve_workspace(&tmp.path().join("f.py")).unwrap();
        assert_ne!(python.language, keys[0].language);
    }

    /// Creates files with a content in a repository, and returns its directory.
    fn checkout(files: &[(&str, &str)]) -> (tempfile::TempDir, PathBuf) {
        let tmp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap().join("shop");
        fs::create_dir_all(root.join(".git")).unwrap();
        for (name, text) in files {
            let file = root.join(name);
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(file, text).unwrap();
        }
        (tmp, root)
    }

    #[test]
    fn parts_of_a_gradle_or_maven_build_belong_together() {
        let modules = "<project><modules>\n<module>core</module>\n<module> web/app/ </module>\n\
                       </modules></project>";
        let (_tmp, root) = checkout(&[
            ("gradle/settings.gradle", "include 'core', 'deep:er'"),
            ("gradle/core/build.gradle", ""),
            ("gradle/core/src/A.java", ""),
            ("gradle/deep/er/build.gradle.kts", ""),
            // A build within the build.
            ("gradle/tools/settings.gradle.kts", ""),
            ("gradle/tools/plugin/build.gradle.kts", ""),
            ("alone/build.gradle", ""),
            ("maven/pom.xml", modules),
            ("maven/core/pom.xml", "<project/>"),
            (
                "maven/web/app/pom.xml",
                "<project><module>part</module></project>",
            ),
            ("maven/web/app/part/pom.xml", "<project/>"),
            ("maven/example/pom.xml", "<project/>"),
        ]);
        for language in [Language::Java, Language::Kotlin] {
            for (dir, project) in [
                ("gradle", "gradle"),
                ("gradle/core/src", "gradle"),
                ("gradle/deep/er", "gradle"),
                ("gradle/tools/plugin", "gradle/tools"),
                ("alone", "alone"),
                ("maven", "maven"),
                ("maven/core", "maven"),
                ("maven/web/app", "maven"),
                ("maven/web/app/part", "maven"),
                ("maven/example", "maven/example"),
            ] {
                let found = find_nearest_manifest(&root.join(dir), language);
                assert_eq!(found, Some(root.join(project)), "{language:?} in {dir}");
            }
        }
        // Nothing around the repository counts.
        fs::write(root.with_file_name("settings.gradle"), "").unwrap();
        let alone = find_nearest_manifest(&root.join("alone"), Language::Java);
        assert_eq!(alone, Some(root.join("alone")));
    }

    #[test]
    fn projects_of_csharp_that_need_each_other_belong_together() {
        let refers = |path: &str| format!("<Project>\n<ProjectReference Include=\"{path}\" />");
        let (_tmp, root) = checkout(&[
            ("src/App/App.csproj", &refers("..\\Core\\Core.csproj")),
            (
                "src/Core/Core.csproj",
                &refers("../../lib/Money/Money.csproj"),
            ),
            ("lib/Money/Money.csproj", "<Project />"),
            ("lib/Loop/Loop.csproj", &refers("../Loop/Loop.csproj")),
            (
                "lib/Out/Out.csproj",
                &refers("../../../../Other/Other.csproj"),
            ),
        ]);
        for (dir, project) in [
            ("src/App", ""),
            ("src/Core", ""),
            ("lib/Money", "lib/Money"),
            ("lib/Loop", "lib/Loop"),
            ("lib/Out", "lib/Out"),
        ] {
            let found = find_nearest_manifest(&root.join(dir), Language::CSharp);
            assert_eq!(found, Some(root.join(project)), "{dir}");
        }
        fs::write(root.join("src/Shop.sln"), "").unwrap();
        let found = find_nearest_manifest(&root.join("src/App"), Language::CSharp);
        assert_eq!(found, Some(root.join("src")));
    }

    /// Creates the `files`, and returns the directory that the server for `file` is started in, as it
    /// is spelled from the top.
    fn root_for(files: &[(&str, &str)], file: &str) -> (Language, String) {
        let tmp = tempfile::tempdir().unwrap();
        let top = fs::canonicalize(tmp.path()).unwrap();
        fs::create_dir(top.join(".git")).unwrap();
        fs::write(top.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
        for (name, text) in files {
            let path = top.join(name);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, text).unwrap();
        }
        let key = resolve_workspace(&top.join(file)).unwrap();
        let root = key.manifest_root.strip_prefix(&top).unwrap();
        (key.language, root.to_string_lossy().replace('\\', "/"))
    }

    #[test]
    fn projects_with_sorbet_begin_where_it_is_set_up() {
        let files = [("sorbet/config", "."), ("gems/a/Gemfile", "")];
        let root = |file| root_for(&files, file).1;
        assert_eq!(root("lib/shop/cart.rb"), "");
        assert_eq!(root("gems/a/lib/a.rb"), "");
        assert_eq!(root_for(&files[1..], "gems/a/lib/a.rb").1, "gems/a");

        // Without a repository, nothing else tells where the project begins.
        let tmp = tempfile::tempdir().unwrap();
        let top = fs::canonicalize(tmp.path()).unwrap();
        for dir in ["sorbet", "lib/shop"] {
            fs::create_dir_all(top.join(dir)).unwrap();
        }
        fs::write(top.join("sorbet/config"), ".").unwrap();
        let key = resolve_workspace(&top.join("lib/shop/cart.rb")).unwrap();
        assert_eq!(key.manifest_root, top);
        assert_eq!(resolve_workspace_root(&top.join("lib")).unwrap(), top);
    }

    #[test]
    fn packages_of_dart_that_need_each_other_belong_together() {
        let nested = [
            (
                "app/pubspec.yaml",
                "name: app\ndependencies:\n  core:\n    path: ../libs/core # own\n",
            ),
            (
                "libs/core/pubspec.yaml",
                "name: core\ndependencies:\n  base:\n    path: '../base'\n",
            ),
            ("libs/base/pubspec.yaml", "name: base\n"),
            ("other/pubspec.yaml", "name: other\n"),
            ("app/lib/a.dart", ""),
            ("libs/base/lib/b.dart", ""),
            ("other/lib/c.dart", ""),
        ];
        let root = |file| root_for(&nested, file).1;
        assert_eq!(root("app/lib/a.dart"), "");
        assert_eq!(root("libs/base/lib/b.dart"), "libs/base");
        assert_eq!(root("other/lib/c.dart"), "other");

        let workspace = [
            ("all/pubspec.yaml", "name: all\nworkspace:\n  - a\n"),
            ("all/a/pubspec.yaml", "name: a\nresolution: workspace\n"),
            ("all/a/lib/a.dart", ""),
        ];
        assert_eq!(root_for(&workspace, "all/a/lib/a.dart").1, "all");
        let melos = [
            ("melos.yaml", "name: all\n"),
            ("packages/a/pubspec.yaml", "name: a\n"),
            ("packages/a/lib/a.dart", ""),
        ];
        assert_eq!(root_for(&melos, "packages/a/lib/a.dart").1, "");
    }

    #[test]
    fn parts_of_builds_of_elixir_and_scala_belong_together() {
        let umbrella = [
            (
                "shop/mix.exs",
                "def project, do: [apps_path: \"apps\", version: \"1\"]\n",
            ),
            ("shop/apps/web/mix.exs", "def project, do: [app: :web]\n"),
            ("shop/apps/web/lib/web.ex", ""),
            ("shop/deps/plug/mix.exs", "def project, do: [app: :plug]\n"),
            ("shop/deps/plug/lib/plug.ex", ""),
        ];
        let root = |file| root_for(&umbrella, file);
        assert_eq!(
            root("shop/apps/web/lib/web.ex"),
            (Language::Elixir, "shop".to_string())
        );
        assert_eq!(root("shop/deps/plug/lib/plug.ex").1, "shop/deps/plug");

        let build = [
            ("a/build.sbt", ""),
            ("a/project/build.properties", "sbt.version=2.1.4\n"),
            ("a/core/build.sbt", ""),
            ("a/core/src/main/scala/A.scala", ""),
            ("b/build.sbt", ""),
            ("b/core/build.sbt", ""),
            ("b/core/src/main/scala/A.scala", ""),
            ("c/build.mill", ""),
            ("c/src/A.scala", ""),
        ];
        for top in ["a", "b"] {
            let found = root_for(&build, &format!("{top}/core/src/main/scala/A.scala"));
            assert_eq!(found, (Language::Scala, top.to_string()));
        }
        assert_eq!(root_for(&build, "c/src/A.scala").1, "c");
    }

    #[test]
    fn files_of_lua_are_luau_in_projects_for_roblox() {
        let files = [
            ("game/default.project.json", "{}"),
            ("game/src/shop.lua", ""),
            ("game/tools/.luarc.json", "{}"),
            ("game/tools/a.lua", ""),
            ("mod/a.lua", ""),
            ("mod/b.luau", ""),
        ];
        let language = |file| root_for(&files, file).0;
        assert_eq!(language("game/src/shop.lua"), Language::Luau);
        // Nearer to the file, something says what it is.
        assert_eq!(language("game/tools/a.lua"), Language::Lua);
        assert_eq!(language("mod/a.lua"), Language::Lua);
        assert_eq!(language("mod/b.luau"), Language::Luau);
    }

    #[test]
    fn directories_that_only_tools_write_to_are_recognized() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        for manifest in ["php/composer.json", "ex/mix.exs", "rblx/wally.toml"] {
            let path = root.join(manifest);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, "").unwrap();
        }
        for (dir, expected) in [
            ("a/.dart_tool", true),
            ("a/zig-out", true),
            ("php/vendor", true),
            ("ex/deps", true),
            ("ex/_build", true),
            ("rblx/Packages", true),
            ("a/vendor/bundle", true),
            // Without the manifest, they can be anything.
            ("a/vendor", false),
            ("a/deps", false),
            ("a/Packages", false),
            ("a/bundle", false),
            ("php/src", false),
        ] {
            assert_eq!(is_tool_dir(&root.join(dir)), expected, "{dir}");
        }
        assert!(is_in_tool_dir(root, &root.join("php/vendor/a/b.php")));
        assert!(!is_in_tool_dir(root, &root.join("php/src/a.php")));
        // The workspace itself may have such a name.
        let build = root.join("ex/_build");
        assert!(!is_in_tool_dir(&build, &build.join("lib/a.ex")));
    }

    #[test]
    fn manifests_can_have_any_start() {
        assert!(has_name("shop.gemspec", "*.gemspec") && has_name(".gemspec", "*.gemspec"));
        assert!(has_name("Gemfile", "Gemfile") && !has_name("Gemfile.lock", "Gemfile"));
        assert!(!has_name("gemspec", "*.gemspec") && !has_name("a.gemspec.bak", "*.gemspec"));
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        assert!(find_manifest(dir, "*.cabal").is_none());
        fs::create_dir(dir.join("dir.cabal")).unwrap();
        assert!(find_manifest(dir, "*.cabal").is_none());
        fs::write(dir.join("shop.cabal"), "").unwrap();
        assert_eq!(find_manifest(dir, "*.cabal"), Some(dir.join("shop.cabal")));
    }

    #[test]
    fn files_around_a_project_are_watched_if_it_uses_them() {
        let (_tmp, root) = checkout(&[
            ("alone/pyproject.toml", "[project]\nname = \"a\"\n"),
            (
                "paths/pyproject.toml",
                "[tool.pyright]\nextraPaths = [\"../lib\"]\n",
            ),
            (
                "member/pyproject.toml",
                "[tool.uv.sources]\nlib = { workspace = true }\n",
            ),
            ("go/go.work", "use ./a\n"),
            ("go/a/go.mod", "module a\n"),
            ("other/go.mod", "module b\nreplace a => ../go/a\n"),
            ("alone/go.mod", "module c\n"),
            ("alone/tsconfig.json", "{ \"include\": [\"../lib\"] }"),
            ("alone/compile_commands.json", "[]"),
            ("flags/compile_flags.txt", "-Iinclude\n-I../lib\n"),
            ("lib/rate.h", ""),
            (
                "build/app/pyproject.toml",
                "[tool.pyright]\nextraPaths = [\"../lib\"]\n",
            ),
        ]);
        for (dir, language, expected) in [
            ("alone", Language::Python, false),
            ("paths", Language::Python, true),
            ("member", Language::Python, true),
            ("go/a", Language::Go, true),
            ("other", Language::Go, true),
            ("alone", Language::Go, false),
            ("alone", Language::TypeScript, false),
            ("alone", Language::Cpp, true),
            ("build/app", Language::Python, false),
        ] {
            let project = root.join(dir);
            let watched = if expected { &root } else { &project };
            let found = watched_dir(&project, language);
            assert_eq!(found, *watched, "{language:?} in {dir}");
        }

        // Without a repository, only what the manifest names counts.
        fs::remove_dir(root.join(".git")).unwrap();
        for (dir, language, expected) in [
            ("alone", Language::Python, "alone"),
            ("paths", Language::Python, ""),
            ("go/a", Language::Go, "go"),
            ("other", Language::Go, ""),
            ("alone", Language::Cpp, "alone"),
            ("flags", Language::Cpp, ""),
        ] {
            let found = watched_dir(&root.join(dir), language);
            assert_eq!(found, root.join(expected), "{language:?} in {dir}");
        }
        let home = fs::canonicalize(resolve_home_dir(None).unwrap()).unwrap();
        let project = home.join("a").join("app");
        let common = common_dir(&project, &[home.join("b")]);
        assert_eq!(common, project);
    }

    #[test]
    fn projects_of_csharp_and_kotlin_are_found() {
        let tmp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        let app = root.join("app");
        fs::create_dir_all(app.join("src")).unwrap();
        fs::create_dir(root.join(".git")).unwrap();
        fs::write(app.join("App.csproj"), "").unwrap();
        let of = |language| find_nearest_manifest(&app.join("src"), language);
        assert!(has_any_manifest(&app) && !has_any_manifest(&root));
        assert_eq!(of(Language::CSharp), Some(app.clone()));
        // One project may need another of the same solution.
        fs::write(root.join("Shop.slnx"), "").unwrap();
        assert_eq!(of(Language::CSharp), Some(root.clone()));

        assert_eq!(of(Language::Kotlin), None);
        fs::write(app.join("build.gradle.kts"), "").unwrap();
        assert_eq!(of(Language::Kotlin), Some(app.clone()));
        let language = |name: &str| Language::from_path(Path::new(name)).ok();
        assert_eq!(language("a/B.cs"), Some(Language::CSharp));
        assert_eq!(language("a/B.kt"), Some(Language::Kotlin));
        assert_eq!(language("build.gradle.kts"), None);
    }

    #[test]
    fn manifest_search_never_leaves_the_git_repository() {
        let tmp = tempfile::tempdir().unwrap();
        let outer = tmp.path();
        fs::write(outer.join("Cargo.toml"), "[workspace]").unwrap();
        fs::write(outer.join("tsconfig.json"), "{}").unwrap();

        let repo = outer.join("repo");
        let src = repo.join("src");
        fs::create_dir_all(&src).unwrap();
        assert_eq!(
            find_nearest_manifest(&src, Language::Rust).as_deref(),
            Some(outer)
        );

        // `.git` is a directory in a regular repository and a file in a linked worktree.
        fs::create_dir(repo.join(".git")).unwrap();
        assert_eq!(find_nearest_manifest(&src, Language::Rust), None);
        let file = src.join("lib.rs");
        fs::write(&file, "").unwrap();
        assert_eq!(
            resolve_workspace(&file).unwrap().manifest_root,
            canonicalize_best_effort(&repo)
        );
        fs::remove_dir(repo.join(".git")).unwrap();
        fs::write(repo.join(".git"), "gitdir: elsewhere\n").unwrap();
        assert_eq!(find_nearest_manifest(&src, Language::Rust), None);

        // Manifests in the repository root still count, including fallback ones.
        fs::write(repo.join("package.json"), "{}").unwrap();
        assert_eq!(
            find_nearest_manifest(&src, Language::TypeScript),
            Some(repo)
        );
    }

    #[test]
    fn linked_git_worktrees_receive_distinct_keys_and_watch_head() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();

        let main_repo = root.join("main-repo");
        let main_git = main_repo.join(".git");
        let wt_gitdir = main_git.join("worktrees").join("feature-x");
        fs::create_dir_all(&wt_gitdir).unwrap();
        fs::write(main_git.join("HEAD"), "ref: refs/heads/main\n").unwrap();
        fs::write(wt_gitdir.join("HEAD"), "ref: refs/heads/feature-x\n").unwrap();

        let wt_dir = root.join("wt-feature-x");
        fs::create_dir_all(wt_dir.join("src")).unwrap();
        fs::write(
            wt_dir.join(".git"),
            format!("gitdir: {}\n", wt_gitdir.display()),
        )
        .unwrap();
        fs::write(wt_dir.join("Cargo.toml"), "[package]\nname='demo'\n").unwrap();
        let wt_file = wt_dir.join("src").join("lib.rs");
        fs::write(&wt_file, "pub fn a() {}").unwrap();

        fs::create_dir_all(main_repo.join("src")).unwrap();
        fs::write(main_repo.join("Cargo.toml"), "[package]\nname='demo'\n").unwrap();
        let main_file = main_repo.join("src").join("lib.rs");
        fs::write(&main_file, "pub fn a() {}").unwrap();

        let main_key = resolve_workspace(&main_file).unwrap();
        let wt_key = resolve_workspace(&wt_file).unwrap();
        assert_ne!(main_key.canonical_worktree_id, wt_key.canonical_worktree_id);

        let mut watcher = GitHeadWatcher::for_workspace(&wt_dir).unwrap();
        assert!(watcher.check_changed().is_none());

        fs::write(wt_gitdir.join("HEAD"), "ref: refs/heads/feature-y\n").unwrap();
        let sw = watcher.check_changed().unwrap();
        assert_eq!(sw.previous, "ref: refs/heads/feature-x");
        assert_eq!(sw.current, "ref: refs/heads/feature-y");
    }

    #[test]
    fn workspace_path_confinement_allows_in_workspace_and_rejects_escapes() {
        let tmp = tempfile::tempdir().unwrap();
        let workspace = tmp.path().join("project");
        let sibling = tmp.path().join("project-other");
        let src_dir = workspace.join("src");
        fs::create_dir_all(&src_dir).unwrap();
        fs::create_dir_all(&sibling).unwrap();

        let inside_file = src_dir.join("lib.rs");
        fs::write(&inside_file, "pub fn ok() {}").unwrap();
        let outside_file = sibling.join("secret.rs");
        fs::write(&outside_file, "pub fn secret() {}").unwrap();

        // 1. Valid relative and absolute in-workspace paths pass.
        let ok_rel = confine_path_to_workspace(Path::new("src/lib.rs"), &workspace).unwrap();
        assert_eq!(ok_rel, fs::canonicalize(&inside_file).unwrap());

        let ok_dotdot =
            confine_path_in_workspace(Path::new("../src/lib.rs"), &src_dir, &workspace).unwrap();
        assert_eq!(ok_dotdot, fs::canonicalize(&inside_file).unwrap());

        let ok_abs = confine_path_to_workspace(&inside_file, &workspace).unwrap();
        assert_eq!(ok_abs, fs::canonicalize(&inside_file).unwrap());

        // 2. Relative traversal escaping workspace root is rejected.
        let err_rel =
            confine_path_to_workspace(Path::new("../../etc/passwd"), &workspace).unwrap_err();
        assert!(matches!(err_rel, CallwakeError::SecurityPolicy(_)));

        let err_sibling_rel =
            confine_path_to_workspace(Path::new("../project-other/secret.rs"), &workspace)
                .unwrap_err();
        assert!(matches!(err_sibling_rel, CallwakeError::SecurityPolicy(_)));

        // 3. Absolute path outside workspace (including prefix-similar sibling) is rejected.
        let err_abs = confine_path_to_workspace(&outside_file, &workspace).unwrap_err();
        assert!(matches!(err_abs, CallwakeError::SecurityPolicy(_)));

        // 4. Symlink inside workspace pointing outside workspace is rejected (when OS permits symlink).
        let link_path = src_dir.join("escape_link.rs");
        #[cfg(unix)]
        let link_res = std::os::unix::fs::symlink(&outside_file, &link_path);
        #[cfg(windows)]
        let link_res = std::os::windows::fs::symlink_file(&outside_file, &link_path);

        if link_res.is_ok() {
            let err_link = confine_path_to_workspace(&link_path, &workspace).unwrap_err();
            assert!(
                matches!(err_link, CallwakeError::SecurityPolicy(_)),
                "expected symlink escape to fail with SecurityPolicy, got: {err_link:?}"
            );
        }
    }

    /// Creates a directory link, or returns false if this system does not permit it.
    pub(crate) fn link_dir(target: &Path, link: &Path) -> bool {
        #[cfg(unix)]
        return std::os::unix::fs::symlink(target, link).is_ok();
        // Junctions need no privileges, but only take absolute paths.
        #[cfg(windows)]
        return std::os::windows::fs::symlink_dir(target, link).is_ok()
            || std::process::Command::new("cmd.exe")
                .args(["/d", "/c", "mklink", "/J"])
                // Slashes introduce options.
                .args([link, target].map(|path| display_path(path).replace('/', r"\")))
                .output()
                .is_ok_and(|output| output.status.success());
    }

    #[track_caller]
    fn assert_missing(requested: &Path, root: &Path) {
        let err = confine_path_to_workspace(requested, root).unwrap_err();
        assert!(matches!(err, CallwakeError::FileNotFound(_)), "{err}");
    }

    #[track_caller]
    fn assert_escape(requested: &Path, root: &Path) {
        let err = confine_path_to_workspace(requested, root).unwrap_err();
        assert!(matches!(err, CallwakeError::SecurityPolicy(_)), "{err}");
    }

    /// Directory `real/ws` next to `real/outside`, and the link `alias` to `real`, like `/tmp`
    /// and `/private/tmp` on macOS. The returned paths are `real` and `alias`.
    fn aliased_workspace(tmp: &Path) -> Option<(PathBuf, PathBuf)> {
        let real = tmp.join("real");
        fs::create_dir_all(real.join("ws/shop")).unwrap();
        fs::create_dir_all(real.join("outside")).unwrap();
        let alias = tmp.join("alias");
        link_dir(&real, &alias).then_some((real, alias))
    }

    /// Asserts whether opening `path` in `C:\ws` would leave the disk, if `links` exist.
    #[cfg(windows)]
    #[track_caller]
    fn assert_off_disk(path: &str, links: &[(&str, &str)], expected: bool) {
        let read_link = |link: &Path| {
            let link = display_path(link);
            assert!(!link.starts_with(r"\\"), "{link} was looked at");
            links
                .iter()
                .find(|(name, _)| *name == link)
                .map(|(_, target)| PathBuf::from(target))
                .ok_or_else(|| std::io::ErrorKind::NotFound.into())
        };
        let off_disk = leads_off_disk_with(Path::new(path), Path::new(r"C:\ws"), read_link);
        assert_eq!(off_disk, expected, "{path}");
    }

    #[cfg(windows)]
    #[test]
    fn network_and_device_paths_are_recognized_without_opening_them() {
        for path in [
            r"\\server\share\a.ts",
            "//server/share/a.ts",
            r"\\?\UNC\server\share\a.ts",
            r"\\.\pipe\a.ts",
            r"\\.\C:\ws\a.ts",
            r"\\?\pipe\a.ts",
            r"\\?\GLOBALROOT\Device\Mup\server\share\a.ts",
        ] {
            assert_off_disk(path, &[], true);
        }
        let volume = r"\\?\Volume{0a1b2c3d-0000-0000-0000-100000000000}\a.ts";
        for path in [r"C:\ws\a.ts", r"\\?\C:\ws\a.ts", r"D:\x\..\a.ts", volume] {
            assert_off_disk(path, &[], false);
        }

        let links = [
            (r"C:\ws\share", r"\\server\share"),
            (r"C:\ws\one", "two"),
            (r"C:\ws\two", r"..\ws\share\sub"),
            (r"C:\ws\src", r"C:\ws\lib"),
            (r"C:\ws\cycle", "cycle"),
        ];
        for name in [
            "share",
            "share/a.ts",
            "one/a.ts",
            "src/../two",
            "cycle/a.ts",
        ] {
            assert_off_disk(&format!(r"C:\ws\{name}"), &links, true);
        }
        assert_off_disk(r"C:\ws\src\a.ts", &links, false);
        // The name of the link is removed again before anything is opened.
        assert_off_disk(r"C:\ws\share\..\a.ts", &links, false);
        // Which of them Windows opens like that depends on the program.
        for path in [
            r"\\?\C:\ws/a.ts",
            r"\\?\C:\ws\a.ts.",
            r"\\?\C:",
            r"\\?\C:\ws\.\a.ts",
        ] {
            assert_off_disk(path, &[], true);
        }
        // Windows takes these paths literally and goes through the link.
        assert_off_disk(r"\\?\C:\ws\share\..\a.ts", &links, true);
        assert_off_disk(r"\\?\C:\ws\src\..\share\.\a.ts", &links, true);
        // It removes dots and spaces from the ends of ordinary names only.
        assert_off_disk(r"C:\ws\share.\a.ts", &links, true);
        assert_off_disk(r"C:\ws\share. .", &links, true);
    }

    /// Links `link` to the directory `target` by the name of its device. Unlike a link to another
    /// machine, everybody may create one that works.
    #[cfg(windows)]
    pub(crate) fn link_device(target: &Path, link: &Path) {
        let device = format!(r"\\?\GLOBALROOT\GLOBAL??\{}", display_path(target));
        let made = std::process::Command::new("cmd.exe")
            .args(["/d", "/c", "mklink", "/J"])
            .args([display_path(link), device])
            .output()
            .unwrap();
        assert!(made.status.success(), "{made:?}");
    }

    #[cfg(windows)]
    #[test]
    fn links_off_the_disk_are_no_git_directories() {
        let tmp = tempfile::tempdir().unwrap();
        let top = fs::canonicalize(tmp.path()).unwrap();
        let [other, repo] = ["other", "repo"].map(|name| top.join(name));
        let package = repo.join("package");
        fs::create_dir_all(&package).unwrap();
        fs::create_dir_all(repo.join(".git")).unwrap();
        fs::create_dir_all(&other).unwrap();
        fs::write(other.join("HEAD"), "ref: refs/heads/theirs\n").unwrap();
        link_device(&other, &package.join(".git"));
        // It works, but nothing in the workspace may be a reason to open it.
        assert!(package.join(".git").join("HEAD").is_file());

        assert_eq!(enclosing_checkout(&package), Some(repo.as_path()));
        assert_eq!(resolve_workspace_root(&package).unwrap(), repo);
        assert_eq!(resolve_git_head_path(&package), None);
        // Neither does a `gitdir:` or a `HEAD` in a real git directory lead there.
        fs::remove_dir(package.join(".git")).unwrap();
        link_device(&other, &repo.join("modules"));
        fs::write(package.join(".git"), "gitdir: ../modules\n").unwrap();
        assert_eq!(resolve_git_head_path(&package), None);
        let verbatim = display_path(&repo);
        let pointer = format!("gitdir: \\\\?\\{verbatim}\\modules\\..\\modules\n");
        fs::write(package.join(".git"), pointer).unwrap();
        assert_eq!(resolve_git_head_path(&package), None);
        // Files that were fine when they were opened first may be replaced by links.
        let err = read_file(&repo.join("modules").join("HEAD"), 100).unwrap_err();
        assert!(
            err.to_string().contains("network share or a device"),
            "{err}"
        );
    }

    #[cfg(windows)]
    #[test]
    fn workspaces_on_a_share_only_reach_that_share() {
        let root = Path::new(r"\\server\share\ws");
        let is_off = |path: &str| is_off_disk(Path::new(path), root);
        assert!(!is_off(r"\\SERVER\Share\other"));
        assert!(!is_off(r"\\?\UNC\server\share\ws"));
        assert!(is_off(r"\\server\private\a.ts"));
        assert!(is_off(r"\\other\share\ws"));
        assert!(is_off(r"\\.\pipe\a.ts"));

        assert!(is_path_within_root(
            Path::new(r"\\?\UNC\Server\share\ws\a"),
            root
        ));
        assert!(!is_path_within_root(Path::new(r"\\server\share\ws2"), root));
    }

    #[cfg(windows)]
    #[test]
    fn names_that_only_look_the_same_are_told_apart() {
        use std::os::windows::ffi::OsStringExt;
        let [a, b] = [0xd800, 0xd801]
            .map(|unit| Path::new(r"C:\").join(std::ffi::OsString::from_wide(&[unit])));
        assert!(is_path_within_root(&a.join("x"), &a));
        assert!(!is_path_within_root(&b, &a));
    }

    #[test]
    fn missing_files_below_a_linked_root_are_not_escapes() {
        let tmp = tempfile::tempdir().unwrap();
        let Some((real, alias)) = aliased_workspace(tmp.path()) else {
            return;
        };
        let canonical = fs::canonicalize(real.join("ws")).unwrap();
        // The root may be given by either name, and so may the file.
        for root in [real.join("ws"), alias.join("ws"), canonical.clone()] {
            for base in [real.join("ws"), alias.join("ws"), canonical.clone()] {
                assert_missing(&base.join("shop/does-not-exist.py"), &root);
                assert_missing(&base.join("deep/newdir/does-not-exist.py"), &root);
                assert_missing(&base.join("../ws/missing.py"), &root);
                assert_missing(&base.join("missing/../shop/./missing.py"), &root);
                assert_escape(&base.join("shop/../../outside/does-not-exist.py"), &root);
                assert_escape(&base.join("missing/../../outside/does-not-exist.py"), &root);
                assert_escape(&base.join("../ws-other/does-not-exist.py"), &root);
                assert_escape(&base.join("shop/../../../../etc/nonexistent"), &root);
            }
            assert_missing(Path::new("shop/does-not-exist.py"), &root);
            assert_escape(Path::new("shop/../../outside/does-not-exist.py"), &root);
        }
        assert_eq!(
            resolve_nonexistent_path(&alias.join("ws/deep/newdir/does-not-exist.py")),
            Some(
                canonical
                    .join("deep")
                    .join("newdir")
                    .join("does-not-exist.py")
            )
        );
    }

    #[test]
    fn missing_files_behind_links_out_of_the_workspace_are_escapes() {
        let tmp = tempfile::tempdir().unwrap();
        let Some((real, alias)) = aliased_workspace(tmp.path()) else {
            return;
        };
        let ws = real.join("ws");
        fs::create_dir_all(real.join("outside/sub")).unwrap();
        assert!(link_dir(&real.join("outside/sub"), &ws.join("escape-link")));
        assert!(link_dir(&ws.join("shop"), &ws.join("inner-link")));

        for base in [ws.clone(), alias.join("ws")] {
            assert_escape(&base.join("escape-link/does-not-exist.py"), &ws);
            assert_escape(&base.join("escape-link/deep/does-not-exist.py"), &ws);
            assert_escape(&base.join("shop/../escape-link/does-not-exist.py"), &ws);
            assert_escape(&base.join("missing/../escape-link/missing.py"), &ws);
            assert_missing(&base.join("inner-link/does-not-exist.py"), &ws);
            assert_escape(&base.join("inner-link/../../outside/missing.py"), &ws);

            // `..` means what it means to the operating system when it opens a file.
            let behind_link = base.join("escape-link/../does-not-exist.py");
            if cfg!(windows) {
                assert_missing(&behind_link, &ws);
            } else {
                assert_escape(&behind_link, &ws);
            }
        }
    }

    #[test]
    fn broken_links_count_as_the_place_they_point_to() {
        let tmp = tempfile::tempdir().unwrap();
        let Some((real, alias)) = aliased_workspace(tmp.path()) else {
            return;
        };
        let ws = real.join("ws");
        // Junctions can only be created for a directory that exists.
        let broken_link = |target: PathBuf, name: &str| {
            fs::create_dir_all(&target).unwrap();
            assert!(link_dir(&target, &ws.join(name)));
            fs::remove_dir(&target).unwrap();
        };
        broken_link(alias.join("outside/gone"), "dangling-out");
        broken_link(alias.join("ws/gone"), "dangling-in");

        for base in [ws.clone(), alias.join("ws")] {
            assert_escape(&base.join("dangling-out"), &ws);
            assert_escape(&base.join("dangling-out/missing.py"), &ws);
            assert_missing(&base.join("dangling-in"), &ws);
            assert_missing(&base.join("dangling-in/missing.py"), &ws);
        }
    }

    #[cfg(unix)]
    #[test]
    fn relative_and_circular_links_are_resolved_safely() {
        use std::os::unix::fs::symlink;
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path().join("ws");
        fs::create_dir_all(ws.join("a/b")).unwrap();
        symlink("../../outside/gone", ws.join("a/out")).unwrap();
        symlink("../gone", ws.join("a/in")).unwrap();
        symlink("out", ws.join("a/indirect")).unwrap();
        symlink("circle-2", ws.join("circle-1")).unwrap();
        symlink("circle-1", ws.join("circle-2")).unwrap();
        // Its parent is `a`, not the workspace.
        symlink("a/b", ws.join("to-b")).unwrap();

        assert_escape(&ws.join("a/out/missing.py"), &ws);
        assert_escape(&ws.join("a/indirect/missing.py"), &ws);
        assert_missing(&ws.join("a/in/missing.py"), &ws);
        assert_eq!(resolve_nonexistent_path(&ws.join("circle-1/x.py")), None);
        assert_escape(&ws.join("circle-1/x.py"), &ws);
        assert_missing(&ws.join("to-b/../../missing.py"), &ws);
        assert_escape(&ws.join("to-b/../../../missing.py"), &ws);
    }

    #[test]
    fn paths_that_depend_on_the_current_directory_are_not_resolved() {
        // All of these name something that exists, seen from the directory of this process.
        for path in ["", "src", "src/missing.py", "../missing.py", ".."] {
            assert_eq!(resolve_nonexistent_path(Path::new(path)), None, "{path}");
        }
        // There is no parent to go to.
        let root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .ancestors()
            .last()
            .unwrap();
        assert!(resolve_nonexistent_path(&root.join("missing.py")).is_some());
        let above = resolve_nonexistent_path(&root.join("../missing.py"));
        // Windows stays where it is.
        let expected = cfg!(windows).then(|| canonicalize_best_effort(root).join("missing.py"));
        assert_eq!(above, expected);

        #[cfg(windows)]
        for path in [
            r"C:",
            r"C:src\missing.py",
            r"C:..\missing.py",
            r"\missing.py",
        ] {
            assert_eq!(resolve_nonexistent_path(Path::new(path)), None, "{path}");
        }
    }

    /// The base is always passed explicitly. The current directory of the test process stays
    /// the repository, and must not have any influence.
    #[cfg(windows)]
    #[test]
    fn drive_and_root_relative_paths_are_resolved_against_the_base() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path().join("ws");
        fs::create_dir_all(ws.join("shop")).unwrap();
        fs::create_dir_all(tmp.path().join("shop")).unwrap();
        fs::write(ws.join(r"shop\main.py"), "").unwrap();
        fs::write(tmp.path().join(r"shop\secret.py"), "").unwrap();

        let (drive, below_root) = ws.to_str().unwrap().split_at(2);
        assert!(drive.ends_with(':') && below_root.starts_with('\\'));
        let other_drive = if drive.eq_ignore_ascii_case("q:") {
            "R:"
        } else {
            "Q:"
        };
        let path = |text: String| PathBuf::from(text);

        for root in [ws.clone(), fs::canonicalize(&ws).unwrap()] {
            for drive in [drive.to_uppercase(), drive.to_lowercase()] {
                assert_missing(&path(format!(r"{drive}missing.py")), &root);
                assert_missing(&path(format!(r"{drive}shop\missing.py")), &root);
                assert_missing(&path(format!(r"{drive}shop\..\missing.py")), &root);
                assert_missing(&path(format!(r"{drive}..\ws\shop\missing.py")), &root);
                // Exists in the directory of this process.
                assert_missing(&path(format!(r"{drive}src\lib.rs")), &root);
                // The answer must not depend on whether the file exists.
                assert_escape(&path(format!(r"{drive}..\shop\missing.py")), &root);
                assert_escape(&path(format!(r"{drive}..\shop\secret.py")), &root);
                assert_escape(&path(format!(r"{drive}shop\..\..\shop\missing.py")), &root);
                assert_escape(&path(format!(r"{drive}{drive}shop\missing.py")), &root);
                assert_escape(&path(format!(r"shop\{drive}missing.py")), &root);
            }
            let main = path(format!(r"{drive}shop\main.py"));
            assert_eq!(
                confine_path_to_workspace(&main, &root).unwrap(),
                fs::canonicalize(ws.join(r"shop\main.py")).unwrap()
            );
            let from_shop = |name: &str| {
                let requested = path(format!("{drive}{name}"));
                confine_path_in_workspace(&requested, &root.join("shop"), &root)
            };
            assert!(from_shop("main.py").is_ok());
            assert!(matches!(
                from_shop(r"..\missing.py"),
                Err(CallwakeError::FileNotFound(_))
            ));
            assert!(matches!(
                from_shop(r"..\..\shop\missing.py"),
                Err(CallwakeError::SecurityPolicy(_))
            ));

            assert_escape(&path(format!(r"{other_drive}missing.py")), &root);
            assert_escape(&path(format!(r"{other_drive}shop\main.py")), &root);

            assert_missing(&path(format!(r"{below_root}\shop\missing.py")), &root);
            assert_missing(&path(format!("{below_root}/shop/missing.py")), &root);
            assert_escape(&path(format!(r"{below_root}\..\shop\missing.py")), &root);
            assert_escape(&path(format!(r"{below_root}\..\shop\secret.py")), &root);
            assert_escape(Path::new(r"\callwake-missing\missing.py"), &root);
        }
    }

    #[cfg(windows)]
    #[test]
    fn broken_links_to_drive_relative_paths_are_not_resolved() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path().join("ws");
        fs::create_dir_all(&ws).unwrap();
        // Neither the checkout nor the current directory has to be on this drive.
        let (drive, below_root) = ws.to_str().unwrap().split_at(2);
        assert!(drive.ends_with(':') && below_root.starts_with('\\'));
        let link = ws.join("link");

        // Links that contain such a path as it is. This needs no privilege, so it always runs.
        for target in [
            format!(r"{drive}src\missing.py"),
            format!("{drive}missing.py"),
            format!(r"{drive}..\missing.py"),
            r"Q:src\missing.py".to_string(),
            format!(r"..\outside\{drive}src\missing.py"),
            format!(r"..\outside\{drive}missing.py"),
        ] {
            let read_link = |path: &Path| {
                if path.ends_with("link") {
                    Ok(PathBuf::from(&target))
                } else {
                    fs::read_link(path)
                }
            };
            for path in [link.clone(), link.join("below.py")] {
                let resolved = resolve_nonexistent_path_with(&path, read_link);
                assert_eq!(resolved, None, "{target}");
            }
        }

        // Windows itself replaces a drive-relative target when it creates a link: by the
        // absolute path, seen from the current directory that this process has on the drive.
        let current = std::path::absolute(format!("{drive}.")).unwrap();
        let up = r"..\".repeat(current.components().count());
        let to_ws = format!("{drive}{up}{}", &below_root[1..]);
        for (name, target, is_inside) in [
            ("inner", format!(r"..\outside\{drive}src\missing.py"), false),
            ("last", format!(r"..\outside\{drive}missing.py"), false),
            ("current", format!(r"{drive}src\missing.py"), false),
            ("outside", format!(r"{to_ws}\..\outside\missing.py"), false),
            ("inside", format!(r"{to_ws}\missing.py"), true),
        ] {
            let link = ws.join(name);
            if let Err(err) = std::os::windows::fs::symlink_file(&target, &link) {
                // Needs a privilege that not every user has, but the runners of the CI do.
                assert!(std::env::var_os("GITHUB_ACTIONS").is_none(), "{err}");
                eprintln!("skipped the links created by Windows: {err}");
                return;
            }
            let stored = fs::read_link(&link).unwrap();
            if target.starts_with(drive) {
                assert_eq!(stored, std::path::absolute(&target).unwrap(), "{target}");
            } else {
                assert_eq!(stored, Path::new(&target));
                assert_eq!(resolve_nonexistent_path(&link), None, "{target}");
            }
            if is_inside {
                assert_eq!(stored, ws.join("missing.py"));
                assert_missing(&link, &ws);
            } else {
                assert_escape(&link, &ws);
            }
        }
    }

    #[cfg(windows)]
    #[test]
    fn windows_spellings_of_missing_files_are_recognized() {
        for (path, expected) in [
            (r"C:\ws\a\..\.\b.py", Some(r"\\?\C:\ws\b.py")),
            (r"C:/ws/b.py. .", Some(r"\\?\C:\ws\b.py")),
            (r"C:\ws\..\..\b.py", Some(r"\\?\C:\b.py")),
            (r"\\host\share\..\b.py", Some(r"\\?\UNC\host\share\b.py")),
            (r"\\?\C:\ws\b.py", Some(r"\\?\C:\ws\b.py")),
            (r"\\?\UNC\host\share", Some(r"\\?\UNC\host\share")),
            (r"\\?\C:\ws\a/../b.py", None),
            (r"\\?\C:\ws\b.py.", None),
            (r"\\?\UNC\host\share\a\..\b.py", None),
            (r"C:..\b.py", None),
            (r"b.py", None),
        ] {
            let literal = literal_path(Path::new(path));
            let text = literal.as_deref().map(|path| path.as_os_str());
            assert_eq!(text, expected.map(std::ffi::OsStr::new), "{path}");
        }

        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path().join("ws");
        fs::create_dir(&ws).unwrap();
        let verbatim = fs::canonicalize(&ws).unwrap();
        assert_missing(&verbatim.join("missing.py"), &ws);
        let upper = PathBuf::from(ws.to_string_lossy().to_uppercase());
        assert_missing(&upper.join("MISSING.PY"), &ws);
        assert_escape(&upper.join(r"..\MISSING.PY"), &ws);
        let slashes = format!("{}/../missing.py", verbatim.display());
        assert_escape(Path::new(&slashes), &ws);
    }
}
