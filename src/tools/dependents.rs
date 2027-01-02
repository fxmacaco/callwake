//! Finds the files that depend on others, by looking at what they import.
//!
//! No language server answers that for a whole project, and compilers only by compiling it. This
//! reads the imports as text, without knowing aliases or search paths. When in doubt, a file counts
//! as a dependent: to check it as well only takes time, while leaving it out would hide an error.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::ops::Range;
use std::path::{Component, Path, PathBuf};

use serde_json::Value;
use toml_edit::{DocumentMut, Item, TableLike};

use crate::daemon::files::read_text_within;
use crate::daemon::root::{cargo_workspace_root, enclosing_checkout, has_any_manifest, Language};
use crate::lsp::fuzzy::defined_names;
use crate::lsp::masking::mask_non_code;
use crate::lsp::zig::imports as zig_imports;
use crate::tools::changes::{changes_since, ChangedFile, FileState};
use crate::tools::links::{dart_imports, name_group, scan_names, used_components};
use crate::tools::sources::read_source_files;

/// Longest text in quotes that can be the name of a module.
const MAX_SPECIFIER_BYTES: usize = 300;

/// Files that depend on others.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Dependents {
    /// Those that import a changed file come first, then those that import these, and so on.
    pub files: Vec<PathBuf>,
    /// The project is too large to look at all of its files.
    pub truncated: bool,
}

/// What was changed since the last commit, for each project in which files find each other by the
/// names in them. A file may still use a name that is gone, and that nothing leads from any more.
#[derive(Debug, Default)]
pub struct History {
    projects: BTreeMap<PathBuf, Vec<ChangedFile>>,
    /// Without git, any file may use a name that is gone.
    expects_the_worst: bool,
}

impl History {
    /// Asks git about the projects of the `changed` files.
    pub async fn of(workspace_root: &Path, changed: &[PathBuf]) -> Self {
        let named = changed.iter().filter(|file| finds_by_name(file));
        let projects: BTreeSet<PathBuf> = named
            .map(|file| project_dir(file, workspace_root))
            .collect();
        let mut history = Self {
            expects_the_worst: true,
            ..Self::default()
        };
        for project in projects {
            if let Ok(changes) = changes_since("HEAD", &project, workspace_root).await {
                let mut files = changes.files;
                files.retain(|file| finds_by_name(&file.path));
                history.projects.insert(project, files);
            }
        }
        history
    }

    /// Without git, only counts what still uses a file.
    pub fn without_guesses(mut self) -> Self {
        self.expects_the_worst = false;
        self
    }
}

/// Tells whether files in the language of `file` use others without naming them.
fn finds_by_name(file: &Path) -> bool {
    Language::from_path(file).is_ok_and(|language| {
        let has_packages = matches!(
            language,
            Language::Java | Language::Kotlin | Language::CSharp
        );
        has_packages || name_group(language).is_some()
    })
}

/// Returns the files that directly or indirectly depend on any of the `changed` ones, which may be
/// gone by now. All of them are in `workspace_root`, and in the same project as the changed file.
pub fn find_dependents(
    workspace_root: &Path,
    changed: &[PathBuf],
    history: &History,
) -> Dependents {
    find(workspace_root, changed, history, |_| ())
}

/// Like [`find_dependents`], but for what happens when the programs run. Who includes a header of C
/// or C++ runs what the file behind it does, although the compiler never sees the two together.
pub(crate) fn find_users_at_run(
    workspace_root: &Path,
    changed: &[PathBuf],
    history: &History,
) -> Dependents {
    find(
        workspace_root,
        changed,
        history,
        Graph::link_implementations,
    )
}

fn find(
    workspace_root: &Path,
    changed: &[PathBuf],
    history: &History,
    complete: impl Fn(&mut Graph),
) -> Dependents {
    let mut projects: BTreeMap<PathBuf, Vec<PathBuf>> = BTreeMap::new();
    for file in changed {
        let project = project_dir(file, workspace_root);
        projects.entry(project).or_default().push(file.clone());
    }
    let mut found = Dependents::default();
    for (project, changed) in projects {
        let known = history.projects.get(&project).map(Vec::as_slice);
        let past = known.or((!history.expects_the_worst).then_some(&[]));
        let past = Some(Past(past));
        let (mut graph, _) = Graph::read(&project, workspace_root, &changed, past, |_, _| ());
        complete(&mut graph);
        let part = graph.dependents_of(&changed);
        found.files.extend(part.files);
        found.truncated |= part.truncated;
    }
    found
}

/// Returns the files that import `file` themselves, as far as that can be told.
pub(crate) fn importers_of(workspace_root: &Path, file: &Path) -> Vec<PathBuf> {
    let project = project_dir(file, workspace_root);
    let file_only = [file.to_path_buf()];
    let (graph, _) = Graph::read(&project, workspace_root, &file_only, None, |_, _| ());
    let users = graph.ids.get(file).map(|id| &graph.used_by[*id]);
    // The nodes behind the files are no files.
    let users: BTreeSet<&PathBuf> = users
        .into_iter()
        .flatten()
        .filter_map(|user| graph.files.get(*user))
        .collect();
    users.into_iter().cloned().collect()
}

/// How the files of a project use each other.
#[derive(Debug, Default)]
pub(crate) struct Overview {
    pub files: Vec<PathBuf>,
    /// For each file, how many others import it.
    pub users: Vec<usize>,
    /// For each file, how many others it imports.
    pub uses: Vec<usize>,
    pub truncated: bool,
}

/// Counts the imports between all source files in `dir`, and returns what `look` makes of the text of
/// each. Here, a file only counts if another one names it, not if it might depend on it.
pub(crate) fn overview<T: Send>(
    dir: &Path,
    workspace_root: &Path,
    look: impl Fn(&Path, &str) -> T + Sync,
) -> (Overview, Vec<T>) {
    let (graph, looks) = Graph::read(dir, workspace_root, &[], None, |path, text| {
        let is_rust = matches!(Language::from_path(path), Ok(Language::Rust));
        let paths = if is_rust {
            rust_paths(text)
        } else {
            Vec::new()
        };
        (paths, look(path, text))
    });
    let (paths, looks): (Vec<_>, Vec<_>) = looks.into_iter().unzip();
    let mut users = graph.direct_users();
    graph.add_rust_users(&paths, &mut users);
    let mut uses = vec![0; users.len()];
    for user in users.iter().flatten() {
        uses[*user] += 1;
    }
    let overview = Overview {
        users: users.iter().map(BTreeSet::len).collect(),
        uses,
        files: graph.files,
        truncated: graph.truncated,
    };
    (overview, looks)
}

/// Returns the relative imports that lead nowhere since the script `from` was moved to `to`: those
/// of `importers` that still have the old path, and those in the script itself. No server reports
/// them for plain JavaScript.
pub(crate) fn broken_script_imports(
    root: &Path,
    from: &Path,
    to: &Path,
    importers: &[PathBuf],
) -> Vec<(PathBuf, String)> {
    let is_script = |path: &Path| Language::from_path(path).is_ok_and(Language::is_script);
    if !is_script(from) {
        return Vec::new();
    }
    let relative = |path: &Path| {
        let path = path.strip_prefix(root).unwrap_or(path);
        path.to_string_lossy().replace('\\', "/")
    };
    let without_index = |name: &str| name.strip_suffix("/index").unwrap_or(name).to_string();
    let target = |dir: &Path, import: &str| {
        let import = import.split(['?', '#']).next().unwrap_or_default();
        let path = normalize(&format!("{}/{import}", relative(dir)));
        without_index(&module_name(&path))
    };
    let old = without_index(&module_name(&relative(from)));
    let new = without_index(&module_name(&relative(to)));
    let mut broken = Vec::new();
    for file in importers.iter().chain([&to.to_path_buf()]) {
        let is_moved = file == to;
        let (Ok(text), Some(dir)) = (read_text_within(root, file), file.parent()) else {
            continue;
        };
        for import in script_imports(&text) {
            if !import.starts_with('.') {
                continue;
            }
            let leads_to = target(dir, &import);
            let is_broken = if is_moved {
                // It was found from the old place, and is not from the new one.
                let before = target(from.parent().unwrap_or(root), &import);
                before != old && exists_as_module(root, &before) && {
                    leads_to != before && !exists_as_module(root, &leads_to)
                }
            } else {
                leads_to == old && old != new
            };
            if is_broken {
                broken.push((file.clone(), import));
            }
        }
    }
    broken
}

/// Tells whether there is a script or another file for a module in `root`.
fn exists_as_module(root: &Path, name: &str) -> bool {
    let path = root.join(name);
    let has_script = |stem: &Path| {
        let extensions = ["ts", "tsx", "mts", "cts", "js", "jsx", "mjs", "cjs", "d.ts"];
        extensions.iter().any(|extension| {
            let mut path = stem.as_os_str().to_os_string();
            path.push(".");
            path.push(extension);
            Path::new(&path).is_file()
        })
    };
    path.is_file() || has_script(&path) || has_script(&path.join("index"))
}

/// Returns the directory to search for dependents of `file`: the checkout that it belongs to, or
/// else the outermost directory with a manifest. A workspace may consist of unrelated projects.
pub fn project_dir(file: &Path, workspace_root: &Path) -> PathBuf {
    let dir = file.parent().unwrap_or(file);
    let is_inside = |dir: &&Path| dir.starts_with(workspace_root);
    if let Some(checkout) = enclosing_checkout(dir).filter(is_inside) {
        return checkout.to_path_buf();
    }
    let within = dir.ancestors().take_while(is_inside);
    let outermost = within.filter(|dir| has_any_manifest(dir)).last();
    outermost.unwrap_or(workspace_root).to_path_buf()
}

/// What was changed in a project since the last commit, or `None` if nobody knows.
pub(super) struct Past<'a>(pub(super) Option<&'a [ChangedFile]>);

/// What one file says about others.
#[derive(Debug, Default)]
pub(super) struct Scan {
    /// Names as they are written in the file, in the notation of its language.
    pub(super) imports: Vec<String>,
    /// Java: the package of the file.
    package: String,
    /// Java: names that may be classes, which do not have to be imported in the same package. Vue
    /// and Svelte: components. Languages without imports: all names.
    pub(super) mentions: HashSet<String>,
    /// What others can mention, besides a class of Java with the name of the file.
    pub(super) defines: Vec<String>,
    /// C#: the imports count for all files of the project.
    is_global: bool,
    /// TypeScript: everything in the file can be used anywhere without an import.
    is_ambient: bool,
}

impl Scan {
    fn of(language: Language, text: &str) -> Self {
        let mut scan = Self::default();
        match language {
            Language::TypeScript | Language::JavaScript => {
                scan.imports = script_imports(text);
                scan.is_ambient = language == Language::TypeScript && !is_module(text);
            }
            Language::Python => scan.imports = python_imports(text),
            Language::Go => scan.imports = go_imports(text),
            // The compiler checks whole packages, and their manifests tell what they depend on.
            Language::Rust => {}
            Language::CSharp => scan.read_csharp(text),
            Language::Java | Language::Kotlin => {
                for line in text.lines().map(str::trim) {
                    let name = |keyword: &str| {
                        let rest = line.strip_prefix(keyword)?.strip_prefix(' ')?;
                        Some(rest.split(';').next()?.trim().to_string())
                    };
                    if let Some(package) = name("package") {
                        scan.package = package;
                    } else if let Some(import) = name("import") {
                        let class = import.strip_prefix("static ").unwrap_or(&import);
                        scan.imports.push(class.trim().to_string());
                    }
                }
                let words = text.split(|c: char| !c.is_alphanumeric() && c != '_' && c != '$');
                // Functions of Kotlin do not need a class.
                let is_kotlin = language == Language::Kotlin;
                let names = words.filter(|word| is_kotlin || word.starts_with(char::is_uppercase));
                scan.mentions = names.map(str::to_string).collect();
                let lines: Vec<&str> = text.lines().collect();
                let mut names = defined_names(text, language);
                let line = |line: u32| lines.get(line as usize).copied().unwrap_or_default();
                names.retain(|(_, at)| !line(*at).starts_with([' ', '\t']));
                scan.defines = names.into_iter().map(|(name, _)| name).collect();
            }
            Language::C | Language::Cpp => scan.imports = c_includes(text),
            Language::Vue | Language::Svelte => {
                scan.imports = script_imports(text);
                scan.mentions = used_components(text);
            }
            Language::Dart => scan.imports = dart_imports(text),
            Language::Zig => scan.imports = zig_imports(text),
            Language::Php
            | Language::Lua
            | Language::Luau
            | Language::Elixir
            | Language::Swift
            | Language::Scala
            | Language::Ruby
            | Language::PowerShell
            | Language::Bash
            | Language::Custom(_) => scan_names(&mut scan, text, language),
        }
        scan
    }

    /// Java and Kotlin: tells whether the file can use what others in `package` define.
    fn imports_from(&self, package: &str) -> bool {
        let below = |import: &String| {
            let rest = import.strip_prefix(package);
            rest.is_some_and(|rest| rest.starts_with('.'))
        };
        self.package == package || self.imports.iter().any(below)
    }

    /// C#: tells whether the file can use what others in the namespace `package` define. The imports
    /// `of_project` count for all files.
    fn sees_namespace(&self, package: &str, of_project: &[String]) -> bool {
        // A namespace sees those around it. Names can also be written out in full, which would
        // mention the last part of theirs.
        let rest = self.package.strip_prefix(package);
        let is_around = rest.is_some_and(|rest| rest.is_empty() || rest.starts_with('.'));
        let last = package.rsplit('.').next().unwrap_or(package);
        let mut imports = self.imports.iter().chain(of_project);
        package.is_empty()
            || is_around
            || self.mentions.contains(last)
            || imports.any(|import| import.starts_with(package))
    }

    /// Reads which names of C# can be used in a file, and which ones it has for others: types, and
    /// methods that extend one.
    fn read_csharp(&mut self, text: &str) {
        const TYPES: &[&str] = &["class", "struct", "interface", "record", "enum", "delegate"];
        let code = mask_non_code(text, Language::CSharp);
        let is_word = |c: char| c.is_alphanumeric() || c == '_';
        for line in code.lines().map(str::trim) {
            if let Some(name) = line.strip_prefix("namespace ") {
                self.package = name.trim_end_matches(['{', ';', ' ']).to_string();
                continue;
            }
            let rest = line.strip_prefix("global ");
            if let Some(used) = rest.unwrap_or(line).strip_prefix("using ") {
                let used = used.strip_prefix("static ").unwrap_or(used);
                let used = used.rsplit('=').next().unwrap_or(used);
                self.is_global |= rest.is_some();
                self.imports.push(used.trim_matches([';', ' ']).to_string());
                continue;
            }
            let mut words = line.split(|c| !is_word(c)).filter(|word| !word.is_empty());
            if words.any(|word| TYPES.contains(&word)) {
                let mut names = words.filter(|word| !TYPES.contains(word));
                self.defines.extend(names.next().map(str::to_string));
            }
            if line.contains("(this ") {
                let head = line.split(['(', '<']).next().unwrap_or_default();
                self.defines
                    .extend(head.split(' ').next_back().map(str::to_string));
            }
        }
        let words = code.split(|c| !is_word(c));
        self.mentions = words
            .filter(|word| !word.is_empty())
            .map(str::to_string)
            .collect();
    }
}

/// Returns the paths in Rust code that begin with `crate`, `super` or `self` or are used, in all of
/// their parts, and `self::name` for each `mod name;`.
pub(crate) fn rust_paths(text: &str) -> Vec<Vec<String>> {
    /// Reads a path or a group of them, and returns what comes after it.
    fn read<'a>(mut text: &'a str, around: &[String], found: &mut Vec<Vec<String>>) -> &'a str {
        const MAX_PARTS: usize = 12;
        let mut path = around.to_vec();
        loop {
            text = text.trim_start();
            if let Some(mut rest) = text.strip_prefix('{') {
                loop {
                    rest = rest.trim_start_matches(|c: char| c.is_whitespace() || c == ',');
                    if rest.is_empty() || path.len() > MAX_PARTS {
                        return "";
                    }
                    if let Some(rest) = rest.strip_prefix('}') {
                        return rest;
                    }
                    let after = read(rest, &path, found);
                    // Neither a path nor the end, as in a macro.
                    if after.len() == rest.len() {
                        return after;
                    }
                    rest = after;
                }
            }
            let length = text.find(|c: char| !c.is_alphanumeric() && c != '_');
            let (name, rest) = text.split_at(length.unwrap_or(text.len()));
            if name.is_empty() {
                let rest = text.strip_prefix('*');
                found.push(path);
                return rest.unwrap_or(text);
            }
            path.push(name.to_string());
            let Some(next) = rest.strip_prefix("::") else {
                found.push(path);
                let renamed = rest.trim_start().strip_prefix("as ");
                let name = |c: char| !c.is_alphanumeric() && c != '_';
                return renamed.map_or(rest, |rest| rest.trim_start_matches(|c| !name(c)));
            };
            text = next;
        }
    }
    let mut found = Vec::new();
    let mut rest = text;
    while let Some(line_end) = rest.find('\n').or((!rest.is_empty()).then_some(rest.len())) {
        let line = &rest[..line_end];
        let after = &rest[(line_end + 1).min(rest.len())..];
        let code = line.trim_start();
        if code.starts_with("//") {
            rest = after;
            continue;
        }
        let public = code.strip_prefix("pub").map_or(code, |code| {
            let code = code.trim_start();
            let scoped = code.strip_prefix('(').and_then(|code| code.split_once(')'));
            scoped.map_or(code, |(_, code)| code).trim_start()
        });
        if let Some(name) = public.strip_prefix("mod ") {
            if let Some(name) = name.trim().strip_suffix(';') {
                found.push(vec!["self".to_string(), name.to_string()]);
            }
        }
        if let Some(path) = public.strip_prefix("use ") {
            let start = text.len() - rest.len() + (line.len() - path.len());
            rest = read(&text[start..], &[], &mut found);
            continue;
        }
        for start in ["crate::", "super::", "self::"] {
            for (at, _) in line.match_indices(start) {
                let is_part = |c: char| c.is_alphanumeric() || c == '_' || c == ':';
                if !line[..at].ends_with(is_part) {
                    read(&line[at..], &[], &mut found);
                }
            }
        }
        rest = after;
    }
    found
}

/// Returns the names of modules in `import`, `export ... from`, `require` and the like.
fn script_imports(text: &str) -> Vec<String> {
    let found = script_import_places(text).into_iter();
    found.map(|place| text[place].to_string()).collect()
}

/// Returns where the names of modules are in `text`.
pub(super) fn script_import_places(text: &str) -> Vec<Range<usize>> {
    /// Functions whose first argument is a module.
    const CALLS: &[&str] = &[
        "import",
        "require",
        "resolve",
        "mock",
        "unmock",
        "doMock",
        "importActual",
        "importMock",
        "requireActual",
        "requireMock",
    ];
    let ends_with_word = |text: &str, word: &str| {
        text.strip_suffix(word).is_some_and(|rest| {
            !rest.ends_with(|c: char| c.is_alphanumeric() || matches!(c, '_' | '$'))
        })
    };
    let mut found = Vec::new();
    let mut from = 0;
    while let Some(at) = text[from..].find(['"', '\'']).map(|at| from + at) {
        let start = at + 1;
        let quote = char::from(text.as_bytes()[at]);
        let Some(length) = text[start..].find([quote, '\n']) else {
            break;
        };
        let end = start + length;
        if !text[end..].starts_with(quote) {
            // An apostrophe in a comment, for example.
            from = start;
            continue;
        }
        from = end + 1;
        let before = text[..at].trim_end();
        let is_module = ["from", "import"]
            .iter()
            .any(|word| ends_with_word(before, word))
            || before.strip_suffix('(').is_some_and(|before| {
                let before = before.trim_end();
                CALLS.iter().any(|call| ends_with_word(before, call))
            })
            || before.ends_with("<reference path=");
        if is_module && length > 0 && length <= MAX_SPECIFIER_BYTES {
            found.push(start..end);
        }
    }
    found
}

/// Returns true unless a script defines nothing but global names.
fn is_module(text: &str) -> bool {
    text.lines().map(str::trim_start).any(|line| {
        let starts_with = |word: &str| {
            line.strip_prefix(word)
                .is_some_and(|rest| !rest.starts_with(|c: char| c.is_alphanumeric() || c == '_'))
        };
        starts_with("import")
            || starts_with("export")
            || line.contains("require(")
            || line.contains("module.exports")
    })
}

/// Returns modules in dotted notation, including the names imported from them, because these may be
/// modules as well.
fn python_imports(text: &str) -> Vec<String> {
    let mut found = Vec::new();
    let mut lines = text.lines();
    while let Some(line) = lines.next() {
        let code = |line: &str| {
            line.split('#')
                .next()
                .unwrap_or_default()
                .trim()
                .to_string()
        };
        let mut line = code(line);
        if let Some(names) = line.strip_prefix("import ") {
            let modules = names.split(',').filter_map(|name| {
                let module = name.split_whitespace().next()?;
                Some(module.to_string())
            });
            found.extend(modules);
        } else if line.starts_with("from ") {
            // The names may continue on the next lines.
            while (line.contains('(') && !line.contains(')')) || line.ends_with('\\') {
                let Some(next) = lines.next() else {
                    break;
                };
                if line.ends_with('\\') {
                    line.pop();
                }
                line = format!("{line} {}", code(next));
            }
            let Some((module, names)) = line["from ".len()..].split_once(" import") else {
                continue;
            };
            let module = module.trim();
            found.push(module.to_string());
            for name in names.split(['(', ')', ',']) {
                let Some(name) = name.split_whitespace().next().filter(|name| *name != "*") else {
                    continue;
                };
                let dot = if module.ends_with('.') { "" } else { "." };
                found.push(format!("{module}{dot}{name}"));
            }
        }
    }
    found
}

pub(crate) fn go_imports(text: &str) -> Vec<String> {
    let quoted = |line: &str| Some(line.split('"').nth(1)?.to_string());
    let mut found = Vec::new();
    let mut in_block = false;
    for line in text.lines().map(str::trim) {
        if in_block {
            in_block = !line.starts_with(')');
            found.extend(quoted(line));
        } else if let Some(rest) = line.strip_prefix("import") {
            in_block = rest.trim_start().starts_with('(') && !rest.contains(')');
            found.extend(quoted(rest));
        }
    }
    found
}

pub(crate) fn c_includes(text: &str) -> Vec<String> {
    let include = |line: &str| {
        let directive = line.trim_start().strip_prefix('#')?.trim_start();
        let rest = directive.strip_prefix("include")?.trim_start();
        let end = if rest.starts_with('<') { '>' } else { '"' };
        let name = rest.strip_prefix(['<', '"'])?.split(end).next()?;
        Some(name.replace('\\', "/"))
    };
    text.lines().filter_map(include).collect()
}

/// Names of files by which they are imported, without the extension: `src/price` for
/// `src/price.ts`, and `src` for `src/index.ts`.
#[derive(Default)]
pub(super) struct Names {
    /// By the whole path within the project.
    by_path: HashMap<String, Vec<usize>>,
    /// By the last part of it.
    by_end: HashMap<String, Vec<(String, usize)>>,
}

impl Names {
    pub(super) fn add(&mut self, path: &str, node: usize) {
        self.by_path.entry(path.to_string()).or_default().push(node);
        let end = path.rsplit('/').next().unwrap_or(path);
        let entries = self.by_end.entry(end.to_string()).or_default();
        entries.push((path.to_string(), node));
    }

    pub(super) fn at(&self, path: &str) -> &[usize] {
        self.by_path.get(path).map_or(&[], Vec::as_slice)
    }

    /// Returns the files whose path ends with as much of `path` as that of any other, and at least
    /// with `min_parts` of it.
    pub(super) fn ending_with(&self, path: &str, min_parts: usize) -> Vec<usize> {
        let end = path.rsplit('/').next().unwrap_or(path);
        let common = |candidate: &str| {
            let pairs = candidate.rsplit('/').zip(path.rsplit('/'));
            pairs.take_while(|(a, b)| a == b).count()
        };
        let candidates = self.by_end.get(end).map_or(&[][..], Vec::as_slice);
        let best = candidates.iter().map(|(path, _)| common(path)).max();
        let best = best.unwrap_or_default().max(min_parts);
        candidates
            .iter()
            .filter(|(path, _)| common(path) == best)
            .map(|(_, node)| *node)
            .collect()
    }
}

/// Which files use which others. Besides files, there are nodes for things that consist of several,
/// such as packages.
pub(super) struct Graph {
    pub(super) root: PathBuf,
    /// The nodes from here on are no files.
    pub(super) files: Vec<PathBuf>,
    pub(super) ids: HashMap<PathBuf, usize>,
    /// The nodes that use a node.
    used_by: Vec<Vec<usize>>,
    truncated: bool,
}

impl Graph {
    /// Reads all source files in `root`, and returns what `look` makes of the text of each. The
    /// `changed` ones that are missing count as well, since others may still import them. With a
    /// `past`, so do names that these files do not define any more.
    fn read<T: Send>(
        root: &Path,
        workspace_root: &Path,
        changed: &[PathBuf],
        past: Option<Past>,
        look: impl Fn(&Path, &str) -> T + Sync,
    ) -> (Self, Vec<T>) {
        let (found, read) = read_source_files(root, workspace_root, |path, text| {
            let language = Language::from_path(path);
            let scan = language.map_or_else(|_| Scan::default(), |lang| Scan::of(lang, &text));
            (scan, look(path, &text))
        });
        let mut files = found.files;
        let (mut scans, looks): (Vec<Scan>, Vec<T>) = read.into_iter().unzip();
        let known: HashSet<&PathBuf> = files.iter().collect();
        let missing: Vec<_> = changed
            .iter()
            .filter(|file| !known.contains(file) && Language::from_path(file).is_ok())
            .cloned()
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        scans.extend(missing.iter().map(|_| Scan::default()));
        files.extend(missing);

        let mut graph = Self {
            root: root.to_path_buf(),
            ids: files.iter().cloned().zip(0..).collect(),
            used_by: vec![Vec::new(); files.len()],
            files,
            truncated: found.truncated,
        };
        graph.link_scripts(&scans);
        graph.link_python(&scans);
        graph.link_go(&scans);
        graph.link_rust();
        graph.link_java(&scans);
        graph.link_csharp(&scans);
        graph.link_c(&scans);
        graph.link_dart(&scans);
        graph.link_zig(&scans);
        graph.link_by_names(&scans);
        if let Some(past) = past {
            graph.link_past(&scans, changed, &past);
            graph.link_past_names(&scans, changed, &past);
        }
        (graph, looks)
    }

    /// Returns for each file those that name it, or the package that it is in for Go.
    fn direct_users(&self) -> Vec<BTreeSet<usize>> {
        let is_file = |node: &usize| *node < self.files.len();
        let mut found = Vec::new();
        for (id, file) in self.files.iter().enumerate() {
            let mut users: BTreeSet<usize> = BTreeSet::new();
            for user in &self.used_by[id] {
                if is_file(user) {
                    users.insert(*user);
                } else if matches!(Language::from_path(file), Ok(Language::Go)) {
                    let package = self.used_by[*user].iter().copied().filter(is_file);
                    users
                        .extend(package.filter(|user| self.files[*user].parent() != file.parent()));
                }
            }
            found.push(users);
        }
        found
    }

    /// Adds the files of Rust that name others by one of their `paths`.
    fn add_rust_users(&self, paths: &[Vec<Vec<String>>], users: &mut [BTreeSet<usize>]) {
        let mut manifests = HashMap::new();
        // Modules by the directory of their crate and their path in it.
        let mut modules: HashMap<(PathBuf, String), usize> = HashMap::new();
        let mut crates: HashMap<String, PathBuf> = HashMap::new();
        let mut places: Vec<(usize, PathBuf, Vec<String>)> = Vec::new();
        for (id, file) in self.files_in(&[Language::Rust]) {
            let found = self.closest(&file, &mut manifests, |dir| {
                let manifest = read_text_within(&self.root, &dir.join("Cargo.toml")).ok()?;
                let manifest = manifest.parse::<DocumentMut>().ok()?;
                let name = manifest.get("package")?.get("name")?.as_str()?;
                Some((name.replace('-', "_"), dir.join("src")))
            });
            let (name, source) = found.unwrap_or_else(|| (String::new(), self.root.clone()));
            let Ok(within) = file.strip_prefix(&source) else {
                // A test or an example, which is a crate of its own.
                places.push((id, source, Vec::new()));
                crates.entry(name).or_insert_with(|| self.root.clone());
                continue;
            };
            crates.insert(name, source.clone());
            let within = within.to_string_lossy().replace('\\', "/");
            let mut parts: Vec<String> = within
                .trim_end_matches(".rs")
                .split('/')
                .map(str::to_string)
                .collect();
            let is_root = parts.len() == 1 && (parts[0] == "lib" || parts[0] == "main");
            if is_root || parts.last().is_some_and(|part| part == "mod") {
                parts.pop();
            }
            let module = (source.clone(), parts.join("/"));
            // What others use is in the library.
            if !modules.contains_key(&module) || within != "main.rs" {
                modules.insert(module, id);
            }
            places.push((id, source, parts));
        }
        for (id, source, module) in &places {
            for path in paths.get(*id).into_iter().flatten() {
                let Some((first, mut rest)) = path.split_first() else {
                    continue;
                };
                let mut source = source;
                let mut parts = match first.as_str() {
                    "crate" => Vec::new(),
                    "self" => module.clone(),
                    "super" => {
                        let mut parts = module.clone();
                        parts.pop();
                        while let Some((next, after)) = rest.split_first() {
                            if next != "super" {
                                break;
                            }
                            parts.pop();
                            rest = after;
                        }
                        parts
                    }
                    name => match crates.get(name) {
                        Some(found) => {
                            source = found;
                            Vec::new()
                        }
                        None => continue,
                    },
                };
                parts.extend(rest.iter().cloned());
                // The end is something within the module.
                let used = (0..=parts.len()).rev().find_map(|end| {
                    let module = (source.clone(), parts[..end].join("/"));
                    modules.get(&module)
                });
                if let Some(used) = used.filter(|used| *used != id) {
                    users[*used].insert(*id);
                }
            }
        }
    }

    fn dependents_of(&self, changed: &[PathBuf]) -> Dependents {
        let changed: Vec<usize> = changed
            .iter()
            .filter_map(|file| self.ids.get(file).copied())
            .collect();
        let mut distance: Vec<Option<usize>> = vec![None; self.used_by.len()];
        let mut queue: VecDeque<usize> = VecDeque::new();
        for node in &changed {
            distance[*node] = Some(0);
            queue.push_back(*node);
        }
        while let Some(node) = queue.pop_front() {
            let next = distance[node].unwrap_or_default() + 1;
            for user in &self.used_by[node] {
                if distance[*user].is_none() {
                    distance[*user] = Some(next);
                    queue.push_back(*user);
                }
            }
        }
        let mut found: Vec<(usize, &PathBuf)> = self
            .files
            .iter()
            .zip(&distance)
            .filter_map(|(file, distance)| Some(((*distance)?, file)))
            .filter(|(distance, _)| *distance > 0)
            .collect();
        found.sort();
        Dependents {
            files: found.into_iter().map(|(_, file)| file.clone()).collect(),
            truncated: self.truncated,
        }
    }

    pub(super) fn link(&mut self, user: usize, used: usize) {
        if user != used {
            self.used_by[used].push(user);
        }
    }

    /// Links each header of C and C++ to the file of the same name that includes it.
    fn link_implementations(&mut self) {
        let mut links = Vec::new();
        for (header, path) in self.files_in(&[Language::C, Language::Cpp]) {
            let users = self.used_by[header].iter().copied();
            let is_behind = |user: &usize| {
                let user = self.files.get(*user);
                user.is_some_and(|user| user.file_stem() == path.file_stem())
            };
            links.extend(users.filter(is_behind).map(|user| (header, user)));
        }
        for (header, implementation) in links {
            self.link(header, implementation);
        }
    }

    fn add_node(&mut self) -> usize {
        self.used_by.push(Vec::new());
        self.used_by.len() - 1
    }

    /// Returns the files of any of the `languages`.
    pub(super) fn files_in(&self, languages: &[Language]) -> Vec<(usize, PathBuf)> {
        let is_one =
            |file: &PathBuf| Language::from_path(file).is_ok_and(|l| languages.contains(&l));
        let files = self.files.iter().enumerate();
        files
            .filter(|(_, file)| is_one(file))
            .map(|(id, file)| (id, file.clone()))
            .collect()
    }

    /// Returns the path within the project, with forward slashes.
    pub(super) fn relative(&self, path: &Path) -> String {
        let path = path.strip_prefix(&self.root).unwrap_or(path);
        path.to_string_lossy().replace('\\', "/")
    }

    /// Looks for the closest directory around `file` for which `read` returns something. `known`
    /// contains the answers for directories.
    pub(super) fn closest<T: Clone>(
        &self,
        file: &Path,
        known: &mut HashMap<PathBuf, Option<T>>,
        read: impl Fn(&Path) -> Option<T>,
    ) -> Option<T> {
        let dirs = file.ancestors().skip(1);
        for dir in dirs.take_while(|dir| dir.starts_with(&self.root)) {
            let answer = known.entry(dir.to_path_buf()).or_insert_with(|| read(dir));
            if answer.is_some() {
                return answer.clone();
            }
        }
        None
    }

    fn link_scripts(&mut self, scans: &[Scan]) {
        let files = self.files_in(&[
            Language::TypeScript,
            Language::JavaScript,
            Language::Vue,
            Language::Svelte,
        ]);
        let mut names = Names::default();
        // By the name that markup uses them with.
        let mut components: HashMap<String, Vec<usize>> = HashMap::new();
        let mut manifests = HashMap::new();
        let mut packages: HashMap<String, usize> = HashMap::new();
        let ambient = self.add_node();
        for (id, file) in &files {
            let name = module_name(&self.relative(file));
            names.add(&name, *id);
            if let Some(dir) = name.strip_suffix("/index") {
                names.add(dir, *id);
            }
            let is_component = [".vue", ".svelte"].iter().any(|end| name.ends_with(end));
            if let Some(stem) = file.file_stem().filter(|_| is_component) {
                let stem = stem.to_string_lossy().into_owned();
                components.entry(stem).or_default().push(*id);
            }
            // Anything in a package can be part of what it exports.
            let package = self.closest(file, &mut manifests, |dir| {
                let manifest = read_text_within(&self.root, &dir.join("package.json")).ok()?;
                let manifest: Value = serde_json::from_str(&manifest).ok()?;
                Some(manifest["name"].as_str().unwrap_or_default().to_string())
            });
            if let Some(package) = package.filter(|name| !name.is_empty()) {
                let node = match packages.get(&package) {
                    Some(node) => *node,
                    None => self.add_node(),
                };
                packages.insert(package, node);
                self.link(node, *id);
            }
            if scans[*id].is_ambient {
                self.link(ambient, *id);
            }
            self.link(*id, ambient);
        }
        for (id, file) in &files {
            let dir = self.relative(file.parent().unwrap_or(file));
            // These may be available everywhere without an import.
            for used in scans[*id]
                .mentions
                .iter()
                .filter_map(|name| components.get(name))
            {
                for used in used {
                    self.link(*id, *used);
                }
            }
            for import in &scans[*id].imports {
                let import = import.split(['?', '#']).next().unwrap_or_default();
                let used = if import == "./$types" {
                    // SvelteKit makes these from what loads the data of a page.
                    let loads_data = |(_, other): &&(usize, PathBuf)| {
                        let name = other.file_name().unwrap_or_default().to_string_lossy();
                        let is_around = other.parent().is_some_and(|dir| file.starts_with(dir));
                        is_around
                            && (name.starts_with("+layout.")
                                || (name.starts_with("+page.") && other.parent() == file.parent()))
                            && !name.ends_with(".svelte")
                    };
                    files.iter().filter(loads_data).map(|(id, _)| *id).collect()
                } else if import.starts_with('.') {
                    let path = normalize(&format!("{dir}/{import}"));
                    // `./price.service` has no extension.
                    let mut used = names.at(&path).to_vec();
                    used.extend(names.at(&module_name(&path)));
                    used
                } else if let Some(package) = package_in(import, &packages) {
                    vec![package]
                } else {
                    // An alias such as `@/lib/price`, or a package from elsewhere.
                    names.ending_with(&module_name(import), 1)
                };
                for used in used {
                    self.link(*id, used);
                }
            }
        }
    }

    fn link_python(&mut self, scans: &[Scan]) {
        let files = self.files_in(&[Language::Python]);
        let mut names = Names::default();
        for (id, file) in &files {
            let path = self.relative(file);
            let name = path
                .rsplit_once('.')
                .map_or(path.as_str(), |(name, _)| name);
            names.add(name.strip_suffix("/__init__").unwrap_or(name), *id);
        }
        for (id, file) in &files {
            let dir = self.relative(file.parent().unwrap_or(file));
            let mut used = Vec::new();
            for import in &scans[*id].imports {
                let module = import.trim_start_matches('.');
                let level = import.len() - module.len();
                let module = module.replace('.', "/");
                if level > 0 {
                    let up = "../".repeat(level - 1);
                    used.extend(names.at(&normalize(&format!("{dir}/{up}{module}"))));
                    continue;
                }
                // Importing `a.b.c` also runs `a` and `a.b`.
                let ends = module.match_indices('/').map(|(at, _)| at);
                for end in ends.chain([module.len()]) {
                    let part = &module[..end];
                    let beside = names.at(&normalize(&format!("{dir}/{part}")));
                    if beside.is_empty() {
                        used.extend(names.ending_with(part, part.split('/').count()));
                    } else {
                        used.extend(beside);
                    }
                }
            }
            // Loaded by pytest without an import.
            for dir in file.ancestors().skip(1) {
                if !dir.starts_with(&self.root) {
                    break;
                }
                used.extend(names.at(&self.relative(&dir.join("conftest"))));
            }
            for used in used {
                self.link(*id, used);
            }
        }
    }

    fn link_go(&mut self, scans: &[Scan]) {
        let files = self.files_in(&[Language::Go]);
        let mut packages: HashMap<PathBuf, usize> = HashMap::new();
        let mut modules = HashMap::new();
        let mut module_dirs: HashMap<String, PathBuf> = HashMap::new();
        for (id, file) in &files {
            let dir = file.parent().unwrap_or(file);
            let package = match packages.get(dir) {
                Some(package) => *package,
                None => self.add_node(),
            };
            packages.insert(dir.to_path_buf(), package);
            self.link(*id, package);
            // Nothing can use what is only compiled for tests.
            if !file.to_string_lossy().ends_with("_test.go") {
                self.link(package, *id);
            }
            let module = self.closest(file, &mut modules, |dir| {
                let manifest = read_text_within(&self.root, &dir.join("go.mod")).ok()?;
                let mut lines = manifest.lines();
                let name = lines.find_map(|line| line.trim().strip_prefix("module "))?;
                Some((name.trim().trim_matches('"').to_string(), dir.to_path_buf()))
            });
            module_dirs.extend(module);
        }
        for (id, _) in &files {
            for import in &scans[*id].imports {
                let ends = import.match_indices('/').map(|(at, _)| at);
                let dir = ends.chain([import.len()]).rev().find_map(|end| {
                    let dir = module_dirs.get(&import[..end])?;
                    let rest = import[end..].split('/').filter(|part| !part.is_empty());
                    Some(rest.fold(dir.clone(), |dir, part| dir.join(part)))
                });
                if let Some(package) = dir.and_then(|dir| packages.get(&dir)) {
                    self.link(*id, *package);
                }
            }
        }
    }

    fn link_rust(&mut self) {
        let files = self.files_in(&[Language::Rust]);
        let mut manifests = HashMap::new();
        let mut packages: HashMap<PathBuf, usize> = HashMap::new();
        for (id, file) in &files {
            let dir = self.closest(file, &mut manifests, |dir| {
                let manifest = read_text_within(&self.root, &dir.join("Cargo.toml")).ok()?;
                let manifest = manifest.parse::<DocumentMut>().ok()?;
                manifest.contains_key("package").then(|| dir.to_path_buf())
            });
            let Some(dir) = dir else {
                continue;
            };
            let package = match packages.get(&dir) {
                Some(package) => *package,
                None => self.add_node(),
            };
            packages.insert(dir, package);
            self.link(*id, package);
            self.link(package, *id);
        }
        for (dir, package) in &packages {
            for used in local_crates(dir, &self.root) {
                if let Some(used) = packages.get(&used) {
                    self.link(*package, *used);
                }
            }
        }
    }

    fn link_java(&mut self, scans: &[Scan]) {
        let files = self.files_in(&[Language::Java, Language::Kotlin]);
        let mut packages: HashMap<&str, HashMap<String, Vec<usize>>> = HashMap::new();
        for (id, file) in &files {
            let class = file.file_stem().unwrap_or_default().to_string_lossy();
            let classes = packages.entry(&scans[*id].package).or_default();
            classes.entry(class.into_owned()).or_default().push(*id);
            for name in &scans[*id].defines {
                let files = classes.entry(name.clone()).or_default();
                if !files.contains(id) {
                    files.push(*id);
                }
            }
        }
        for (id, _) in &files {
            let scan = &scans[*id];
            let mut used: Vec<usize> = Vec::new();
            let mentioned = |package: &str| {
                let classes = packages.get(package).into_iter().flatten();
                classes
                    .filter(|(class, _)| scan.mentions.contains(*class))
                    .flat_map(|(_, files)| files.iter().copied())
                    .collect::<Vec<_>>()
            };
            used.extend(mentioned(&scan.package));
            for import in &scan.imports {
                let name = import.strip_suffix(".*").unwrap_or(import);
                if name != import {
                    used.extend(mentioned(name));
                }
                // The end may be a member or a class within another one.
                let mut rest = name;
                while let Some((package, class)) = rest.rsplit_once('.') {
                    let classes = packages.get(package);
                    if let Some(files) = classes.and_then(|classes| classes.get(class)) {
                        used.extend(files);
                        break;
                    }
                    rest = package;
                }
            }
            for used in used {
                self.link(*id, used);
            }
        }
    }

    fn link_csharp(&mut self, scans: &[Scan]) {
        let files = self.files_in(&[Language::CSharp]);
        let mut names: HashMap<&str, Vec<usize>> = HashMap::new();
        for (id, _) in &files {
            for name in &scans[*id].defines {
                names.entry(name).or_default().push(*id);
            }
        }
        let of_project = global_imports(scans);
        for (id, _) in &files {
            let scan = &scans[*id];
            let mentioned = scan
                .mentions
                .iter()
                .filter_map(|word| names.get(word.as_str()));
            let used: BTreeSet<usize> = mentioned.flatten().copied().collect();
            for used in used {
                if used != *id && scan.sees_namespace(&scans[used].package, &of_project) {
                    self.link(*id, used);
                }
            }
        }
    }

    /// Links the files that may use names which the `changed` ones do not define any more.
    fn link_past(&mut self, scans: &[Scan], changed: &[PathBuf], past: &Past) {
        let mut files = self.files_in(&[Language::Java, Language::Kotlin]);
        let of_jvm = files.len();
        files.extend(self.files_in(&[Language::CSharp]));
        let of_project = global_imports(scans);
        let changed: HashSet<usize> = changed
            .iter()
            .filter_map(|file| self.ids.get(file).copied())
            .collect();
        let changed: Vec<(usize, &(usize, PathBuf))> = files
            .iter()
            .enumerate()
            .filter(|(_, (id, _))| changed.contains(id))
            .collect();
        let sees = |at: usize, package: &str, is_jvm: bool| {
            let scan = &scans[files[at].0];
            match (at < of_jvm, is_jvm) {
                (true, true) => scan.imports_from(package),
                (false, false) => scan.sees_namespace(package, &of_project),
                _ => false,
            }
        };
        let states: Option<HashMap<&PathBuf, FileState>> = past
            .0
            .map(|past| past.iter().map(|file| (&file.path, file.state)).collect());
        let mut links = Vec::new();

        // What was committed only uses names that were committed as well, and these are known. Of
        // names that came and went since then, there is no trace.
        for (at, (user, path)) in files.iter().enumerate() {
            if states.as_ref().is_some_and(|all| !all.contains_key(path)) {
                continue;
            }
            for (at_used, (used, used_path)) in &changed {
                let is_user = if used_path.is_file() {
                    sees(at, &scans[*used].package, *at_used < of_jvm)
                } else {
                    // Files of a package are usually in the same directory.
                    path.parent() == used_path.parent()
                };
                if is_user {
                    links.push((*user, *used));
                }
            }
        }

        for old in past.0.unwrap_or_default() {
            let Ok(language) = Language::from_path(&old.path) else {
                continue;
            };
            if name_group(language).is_some() {
                continue;
            }
            let gone = Scan::of(language, &old.removed);
            if gone.defines.is_empty() {
                continue;
            }
            let id = self.ids.get(&old.path).copied();
            let is_jvm = language != Language::CSharp;
            // It may have been moved, which looks like a deleted and a new file.
            let took_over = |(at, (id, path)): &(usize, &(usize, PathBuf))| {
                let is_new =
                    states.as_ref().and_then(|all| all.get(path)) == Some(&FileState::Added);
                let is_same = path.file_name() == old.path.file_name()
                    || scans[*id]
                        .defines
                        .iter()
                        .any(|name| gone.defines.contains(name));
                is_new && is_same && (*at < of_jvm) == is_jvm
            };
            let mut targets: Vec<usize> = id.into_iter().collect();
            if old.state == FileState::Deleted {
                let moved = changed.iter().filter(|new| took_over(new));
                targets.extend(moved.map(|(_, (id, _))| *id));
            }
            let package = match id {
                Some(id) if gone.package.is_empty() => &scans[id].package,
                _ => &gone.package,
            };
            for (at, (user, _)) in files.iter().enumerate() {
                let mentions = &scans[*user].mentions;
                if gone.defines.iter().any(|name| mentions.contains(name))
                    && sees(at, package, is_jvm)
                {
                    links.extend(targets.iter().map(|used| (*user, *used)));
                }
            }
        }
        for (user, used) in links {
            self.link(user, used);
        }
    }

    fn link_c(&mut self, scans: &[Scan]) {
        let files = self.files_in(&[Language::C, Language::Cpp]);
        let mut names = Names::default();
        for (id, file) in &files {
            names.add(&self.relative(file), *id);
        }
        for (id, file) in &files {
            let dir = self.relative(file.parent().unwrap_or(file));
            for include in &scans[*id].imports {
                let beside = names.at(&normalize(&format!("{dir}/{include}")));
                let used = if beside.is_empty() {
                    let path = normalize(include);
                    names.ending_with(&path, path.split('/').count())
                } else {
                    beside.to_vec()
                };
                for used in used {
                    self.link(*id, used);
                }
            }
        }
    }
}

/// C#: returns the imports that count for all files.
fn global_imports(scans: &[Scan]) -> Vec<String> {
    let global = scans.iter().filter(|scan| scan.is_global);
    global.flat_map(|scan| scan.imports.clone()).collect()
}

/// Returns `path` without the extension of a script, which imports may or may not contain.
pub(super) fn module_name(path: &str) -> String {
    const EXTENSIONS: &[&str] = &[
        ".d.ts", ".d.mts", ".d.cts", ".ts", ".tsx", ".mts", ".cts", ".js", ".jsx", ".mjs", ".cjs",
    ];
    let mut names = EXTENSIONS.iter().filter_map(|end| path.strip_suffix(end));
    names.next().unwrap_or(path).to_string()
}

/// Returns the package of the project that `import` leads to.
fn package_in(import: &str, packages: &HashMap<String, usize>) -> Option<usize> {
    let ends = import.match_indices('/').map(|(at, _)| at);
    let mut names = ends.chain([import.len()]).rev().map(|end| &import[..end]);
    names.find_map(|name| packages.get(name).copied())
}

/// Resolves `.` and `..` in a path with forward slashes.
pub(super) fn normalize(path: &str) -> String {
    let mut parts: Vec<&str> = Vec::new();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            part => parts.push(part),
        }
    }
    parts.join("/")
}

/// Returns the directories of the crates that the manifest in `dir` names by their path.
fn local_crates(dir: &Path, root: &Path) -> Vec<PathBuf> {
    let read = |dir: &Path| {
        let manifest = read_text_within(root, &dir.join("Cargo.toml")).ok()?;
        manifest.parse::<DocumentMut>().ok()
    };
    let Some(manifest) = read(dir) else {
        return Vec::new();
    };
    let workspace_dir = cargo_workspace_root(dir);
    let workspace = read(&workspace_dir);
    let shared = workspace.as_ref().and_then(|manifest| {
        manifest
            .get("workspace")?
            .get("dependencies")?
            .as_table_like()
    });

    let mut tables: Vec<&dyn TableLike> = vec![manifest.as_table()];
    let targets = manifest.get("target").and_then(Item::as_table_like);
    let targets = targets.into_iter().flat_map(TableLike::iter);
    tables.extend(targets.filter_map(|(_, target)| target.as_table_like()));
    let path_in = |entry: &Item, dir: &Path| {
        let path = entry.get("path")?.as_str()?;
        Some(resolve(&dir.join(path)))
    };
    let kinds = ["dependencies", "dev-dependencies", "build-dependencies"];
    tables
        .iter()
        .flat_map(|table| {
            kinds
                .iter()
                .filter_map(|kind| table.get(kind)?.as_table_like())
        })
        .flat_map(TableLike::iter)
        .filter_map(|(name, entry)| {
            path_in(entry, dir).or_else(|| path_in(shared?.get(name)?, &workspace_dir))
        })
        .collect()
}

/// Resolves `.` and `..` without looking at the disk.
fn resolve(path: &Path) -> PathBuf {
    let mut resolved = PathBuf::new();
    for part in path.components() {
        match part {
            Component::CurDir => {}
            Component::ParentDir => {
                resolved.pop();
            }
            part => resolved.push(part),
        }
    }
    resolved
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn rust_files_are_counted_by_the_paths_in_them() {
        let paths = rust_paths(
            "use crate::{a::{self, B}, c as d};\nmod e;\n// crate::no\nfn f() { super::g::h() }\n",
        );
        let paths: Vec<String> = paths.iter().map(|path| path.join("::")).collect();
        let expected = "crate::a::self crate::a::B crate::c self::e super::g::h";
        assert_eq!(paths.join(" "), expected);

        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        for (path, text) in [
            ("Cargo.toml", "[package]\nname = \"my-shop\"\n"),
            ("src/lib.rs", "pub mod cart;\npub mod price;\n"),
            ("src/main.rs", "use my_shop::cart::Cart;\n"),
            ("src/price.rs", "pub fn price() {}\n"),
            (
                "src/cart/mod.rs",
                "mod item;\nuse crate::price::{\n    price,\n};\npub struct Cart;\n",
            ),
            (
                "src/cart/item.rs",
                "use super::Cart;\nfn f() { super::super::price::price() }\n",
            ),
            ("tests/all.rs", "use my_shop::price::price;\n"),
        ] {
            let path = root.join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, text).unwrap();
        }
        let (found, lines) = overview(&root, &root, |_, text| text.lines().count());
        let users = found.files.iter().zip(&found.users).zip(&lines);
        let users: Vec<String> = users
            .map(|((file, users), lines)| {
                let name = file.strip_prefix(&root).unwrap().to_string_lossy();
                format!("{} {users}/{lines}", name.replace('\\', "/"))
            })
            .collect();
        assert_eq!(
            users,
            [
                "src/cart/item.rs 1/2",
                "src/cart/mod.rs 3/5",
                "src/lib.rs 0/2",
                "src/main.rs 0/1",
                "src/price.rs 4/1",
                "tests/all.rs 0/1"
            ]
        );
    }

    /// Creates the files, and returns what depends on `changed`, separated by spaces.
    fn dependents(files: &[(&str, &str)], changed: &str) -> String {
        // As if everything was committed.
        dependents_since(Some(&[]), files, changed)
    }

    /// Does the same after changes since the last commit: files, their state and what was removed.
    fn dependents_since(
        past: Option<&[(&str, FileState, &str)]>,
        files: &[(&str, &str)],
        changed: &str,
    ) -> String {
        let tmp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        for (name, text) in files {
            let path = root.join(name);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, text).unwrap();
        }
        let full = |name: &str| {
            name.split('/')
                .fold(root.clone(), |dir, part| dir.join(part))
        };
        let changed = full(changed);
        let past = past.map(|past| {
            let file = |(name, state, removed): &(&str, FileState, &str)| ChangedFile {
                path: full(name),
                state: *state,
                hunks: Vec::new(),
                removed: removed.to_string(),
            };
            let files = past.iter().map(file).collect();
            (project_dir(&changed, &root), files)
        });
        let history = History {
            projects: past.into_iter().collect(),
            expects_the_worst: true,
        };
        let found = find_dependents(&root, &[changed], &history);
        assert!(!found.truncated);
        let names = found.files.iter().map(|file| {
            let name = file.strip_prefix(&root).unwrap().to_string_lossy();
            name.replace('\\', "/")
        });
        names.collect::<Vec<_>>().join(" ")
    }

    #[test]
    fn scripts_are_followed_through_every_kind_of_import() {
        let files = [
            ("package.json", "{}"),
            ("src/price.ts", "export const price = 1;"),
            ("src/lib/index.ts", "export * from '../price.js';"),
            ("src/a.ts", "import { price } from \"./lib\"; // don't"),
            ("src/b.tsx", "export const p = await import('./price');"),
            ("src/c.cjs", "const { price } = require(\"./price\")"),
            ("src/d.ts", "import {\n  price,\n} from '@/price';"),
            ("src/e.test.ts", "vi.mock('./price');\nimport './setup';"),
            ("src/f.ts", "import type { P } from './price.types';"),
            ("src/g.ts", "export const text = 'price';"),
            ("other/price.ts", "export {};"),
        ];
        assert_eq!(
            dependents(&files, "src/price.ts"),
            "src/b.tsx src/c.cjs src/d.ts src/e.test.ts src/lib/index.ts src/a.ts"
        );
        assert_eq!(dependents(&files, "src/a.ts"), "");
        // Deleted, but still imported.
        assert_eq!(dependents(&files, "src/setup.ts"), "src/e.test.ts");
        assert_eq!(dependents(&files, "src/price.types.ts"), "src/f.ts");
    }

    #[test]
    fn packages_and_global_scripts_reach_everything_that_may_use_them() {
        let files = [
            ("package.json", "{ \"workspaces\": [\"packages/*\"] }"),
            ("packages/core/package.json", "{ \"name\": \"@acme/core\" }"),
            ("packages/core/src/tax.ts", "export const tax = 1;"),
            ("packages/app/package.json", "{ \"name\": \"app\" }"),
            ("packages/app/a.ts", "import { tax } from '@acme/core';"),
            ("packages/app/b.ts", "import '@acme/core/tax';"),
            ("packages/app/c.ts", "import '@acme/corelib';"),
        ];
        assert_eq!(
            dependents(&files, "packages/core/src/tax.ts"),
            "packages/app/a.ts packages/app/b.ts"
        );

        let files = [
            ("globals.d.ts", "declare const VERSION: string;\n"),
            ("a.ts", "export const v = VERSION;"),
        ];
        assert_eq!(dependents(&files, "globals.d.ts"), "a.ts");
        assert_eq!(dependents(&files, "a.ts"), "");
    }

    #[test]
    fn python_modules_are_found_by_their_path() {
        let files = [
            ("app/__init__.py", ""),
            ("app/core/__init__.py", "from .price import total"),
            ("app/core/price.py", "import os, app.log as log\n"),
            ("app/log.py", ""),
            (
                "app/a.py",
                "from app.core import (\n    price,  # used\n    x,\n)\n",
            ),
            ("app/b.py", "from .core import total"),
            ("app/c.py", "from . import log"),
            ("price.py", ""),
            ("main.py", "import price\n"),
            ("tests/conftest.py", ""),
            ("tests/test_a.py", "from app.a import run"),
        ];
        assert_eq!(
            dependents(&files, "app/core/price.py"),
            "app/a.py app/core/__init__.py app/b.py tests/test_a.py"
        );
        assert_eq!(dependents(&files, "price.py"), "main.py");
        assert_eq!(dependents(&files, "tests/conftest.py"), "tests/test_a.py");
        assert_eq!(
            dependents(&files, "app/log.py"),
            "app/c.py app/core/price.py app/a.py app/core/__init__.py app/b.py tests/test_a.py"
        );
    }

    #[test]
    fn go_packages_consist_of_all_files_in_a_directory() {
        let files = [
            ("go.mod", "module example.com/shop\n\ngo 1.25\n"),
            ("price/price.go", "package price\n"),
            ("price/tax.go", "package price\n"),
            ("price/price_test.go", "package price\n"),
            (
                "main.go",
                "package main\nimport (\n\t\"fmt\"\n\tp \"example.com/shop/price\"\n)\n",
            ),
            (
                "tool/tool.go",
                "package tool\nimport \"example.org/price\"\n",
            ),
        ];
        assert_eq!(
            dependents(&files, "price/price.go"),
            "main.go price/price_test.go price/tax.go"
        );
        assert_eq!(dependents(&files, "price/price_test.go"), "");
    }

    #[test]
    fn crates_depend_on_each_other_by_their_manifests() {
        let package = |name: &str, rest: &str| format!("[package]\nname = \"{name}\"\n{rest}");
        let base = package("base", "");
        let app = package("app", "[dependencies]\nbase = { path = \"../base\" }\n");
        let tool = package("tool", "[dev-dependencies]\napp.workspace = true\n");
        let other = package("other", "");
        let files = [
            (
                "Cargo.toml",
                "[workspace]\nmembers = [\"*\"]\n[workspace.dependencies]\napp = { path = \"app\" }\n",
            ),
            ("base/Cargo.toml", base.as_str()),
            ("base/src/lib.rs", ""),
            ("app/Cargo.toml", app.as_str()),
            ("app/src/lib.rs", ""),
            ("tool/Cargo.toml", tool.as_str()),
            ("tool/tests/all.rs", ""),
            ("other/Cargo.toml", other.as_str()),
            ("other/src/lib.rs", ""),
        ];
        assert_eq!(
            dependents(&files, "base/src/lib.rs"),
            "app/src/lib.rs tool/tests/all.rs"
        );
        assert_eq!(dependents(&files, "app/src/lib.rs"), "tool/tests/all.rs");
    }

    #[test]
    fn files_of_added_languages_are_found_by_the_words_in_others() {
        let table = "[languages.twig]\nextensions = ['twig']\ncommand = 'twigd'";
        crate::daemon::languages::add_text_for_tests(table);
        let files = [
            ("shop.twig", "import shop/core/money\n"),
            ("shop/core/money.twig", "fn tax() {}\nfn rate() {}\n"),
            ("shop/core/cart.twig", "import shop/core/money\n"),
            ("shop/core/other.twig", "a / b\n"),
            // By a name from that file, and by that of the file.
            ("calls.twig", "x = 2/tax()\n"),
            ("module.twig", "Money = 1\nmoney.total\n"),
        ];
        assert_eq!(
            dependents(&files, "shop/core/money.twig"),
            "calls.twig module.twig shop/core/cart.twig shop.twig"
        );
        // Their paths begin with its name, but they are about other files.
        assert_eq!(dependents(&files, "shop.twig"), "");
    }

    #[test]
    fn java_classes_and_headers_are_found_by_their_names() {
        let files = [
            ("src/a/Price.java", "package a;\npublic class Price {}"),
            ("src/a/Cart.java", "package a;\nclass Cart { Price p; }"),
            ("src/a/Other.java", "package a;\nclass Other {}"),
            (
                "src/b/One.java",
                "package b;\nimport a.Price;\nclass One {}",
            ),
            (
                "src/b/Two.java",
                "package b;\nimport a.*;\nclass Two { Price p; }",
            ),
            (
                "src/b/Three.java",
                "package b;\nimport static a.Price.of;\n",
            ),
            ("src/b/Four.java", "package b;\nclass Four { Price p; }"),
        ];
        assert_eq!(
            dependents(&files, "src/a/Price.java"),
            "src/a/Cart.java src/b/One.java src/b/Three.java src/b/Two.java"
        );

        let files = [
            ("include/shop/price.h", "#pragma once"),
            ("src/tax.h", "#include <shop/price.h>"),
            ("src/main.c", "#include <stdio.h>\n#  include \"tax.h\""),
            ("src/price.h", ""),
        ];
        assert_eq!(
            dependents(&files, "include/shop/price.h"),
            "src/tax.h src/main.c"
        );
    }

    #[test]
    fn kotlin_and_java_use_each_other() {
        let price = "package a\nclass Price\nfun total(prices: List<Price>) = 1\n";
        let files = [
            ("src/a/Price.kt", price),
            ("src/a/Cart.kt", "package a\nclass Cart(val price: Price)"),
            ("src/a/Sum.kt", "package a\nval sum = total(listOf())"),
            (
                "src/b/One.kt",
                "package b\nimport a.total\nval one = total(listOf())",
            ),
            (
                "src/b/Two.java",
                "package b;\nimport a.Price;\nclass Two {}",
            ),
            (
                "src/b/Three.kt",
                "package b\nfun total() = 3\nval three = total()",
            ),
        ];
        assert_eq!(
            dependents(&files, "src/a/Price.kt"),
            "src/a/Cart.kt src/a/Sum.kt src/b/One.kt src/b/Two.java"
        );
    }

    #[test]
    fn csharp_files_use_what_others_define() {
        let price = "namespace Shop.Prices;\npublic record Price(int Cents);\n\
                     public static class Extra { public static int Twice(this int a) => a * 2; }";
        let files = [
            ("src/Shop.csproj", ""),
            ("src/Prices.cs", price),
            (
                "src/One.cs",
                "using Shop.Prices;\nnamespace Shop;\nclass One { Price p; }",
            ),
            (
                "src/Two.cs",
                "namespace Shop.Prices.More { class Two { Price? p; } }",
            ),
            (
                "src/Three.cs",
                "namespace Shop;\nclass Three { Prices.Price p; }",
            ),
            (
                "src/Four.cs",
                "using Shop.Prices;\nclass Four { int a = 1.Twice(); }",
            ),
            ("src/Five.cs", "namespace Other;\nclass Five { int Price; }"),
            (
                "src/Six.cs",
                "using Shop.Prices;\nclass Six { string s = \"Price\"; }",
            ),
            (
                "src/obj/Gen.cs",
                "using Shop.Prices;\nclass Gen { Price p; }",
            ),
        ];
        assert_eq!(
            dependents(&files, "src/Prices.cs"),
            "src/Four.cs src/One.cs src/Three.cs src/Two.cs"
        );
        let global = ("src/Usings.cs", "global using Shop.Prices;");
        let files: Vec<_> = files.into_iter().chain([global]).collect();
        assert!(dependents(&files, "src/Prices.cs").contains("src/Five.cs"));
    }

    #[test]
    fn modules_of_swift_have_to_be_imported() {
        let manifest = ("Package.swift", "let package = Package(name: \"Shop\")\n");
        let cart = ("Sources/Shop/Cart.swift", "struct Cart {}\nfunc sum() {}\n");
        let files = [
            manifest,
            cart,
            ("Sources/Shop/Order.swift", "let order = Cart()\n"),
            (
                "Sources/App/main.swift",
                "import Shop\nvar sum = 0\nlet cart = Cart()\n",
            ),
            ("Sources/App/Other.swift", "let twice = sum * 2\n"),
            (
                "Sources/Tools/Cart.swift",
                "struct Tool { var cart: Cart }\n",
            ),
            (
                "Tests/ShopTests/CartTests.swift",
                "import Shop\nlet sum = Cart()\nsum.run()\n",
            ),
        ];
        let found =
            "Sources/App/main.swift Sources/Shop/Order.swift Tests/ShopTests/CartTests.swift \
                     Sources/App/Other.swift";
        assert_eq!(dependents(&files, cart.0), found);
        assert_eq!(dependents(&files, files[3].0), files[4].0);
        // Who passes on what, and which directory is which module, is not known for certain.
        for unusual in [
            (
                "Package.swift",
                "let package = Package(targets: [.target(name: \"A\", path: \"b\")])\n",
            ),
            ("Sources/Shop/All.swift", "@_exported import Tools\n"),
        ] {
            let mut files = files.to_vec();
            files.retain(|file| file.0 != unusual.0);
            files.push(unusual);
            let found = dependents(&files, cart.0);
            assert!(found.contains("Sources/Tools/Cart.swift"), "{found}");
        }
    }

    #[test]
    fn names_that_are_gone_are_followed() {
        use FileState::{Added, Deleted, Modified};
        let old = "package a\nfun total() = 1\n";
        let new = ("src/a/Price.kt", "package a\nfun sum() = 1\n");
        let users = [
            ("src/a/Cart.kt", "package a\nval cart = total()"),
            ("src/a/Other.kt", "package a\nval other = 1"),
            (
                "src/b/One.kt",
                "package b\nimport a.total\nval one = total()",
            ),
            ("src/b/Two.kt", "package b\nval two = total()"),
        ];
        let with = |file: (&'static str, &'static str)| [&[file][..], &users].concat();
        let found = "src/a/Cart.kt src/b/One.kt";
        let all = with(new);
        assert_eq!(dependents(&all, new.0), "");
        let renamed = [(new.0, Modified, "fun total() = 1\n")];
        assert_eq!(dependents_since(Some(&renamed), &all, new.0), found);
        let deleted = [(new.0, Deleted, old)];
        assert_eq!(dependents_since(Some(&deleted), &users, new.0), found);
        let moved = ("src/a/tax/Price.kt", new.1);
        let past = [(new.0, Deleted, old), (moved.0, Added, "")];
        assert_eq!(dependents_since(Some(&past), &with(moved), moved.0), found);
        // Nobody knows which names there were in the meantime.
        let past = [(new.0, Added, ""), (users[1].0, Modified, "")];
        assert_eq!(dependents_since(Some(&past), &all, new.0), users[1].0);
        let in_reach = "src/a/Cart.kt src/a/Other.kt src/b/One.kt";
        assert_eq!(dependents_since(None, &all, new.0), in_reach);

        let files = [
            ("src/Cost.cs", "namespace Shop;\nrecord Cost(int Cents);"),
            ("src/One.cs", "using Shop;\nclass One { Price p; }"),
            ("src/Two.cs", "namespace Other;\nclass Two { Price p; }"),
        ];
        let past = [("src/Cost.cs", Modified, "record Price(int Cents);\n")];
        assert_eq!(
            dependents_since(Some(&past), &files, "src/Cost.cs"),
            "src/One.cs"
        );

        let files = [
            (
                "src/a/Cart.java",
                "package a;\nclass Cart { Price p; Rate r; }",
            ),
            ("src/a/Rates.java", "package a;\nclass Rate {}"),
            ("src/b/One.java", "package b;\nclass One { Price p; }"),
        ];
        let past = [(
            "src/a/Price.java",
            Deleted,
            "package a;\npublic class Price {}\n",
        )];
        assert_eq!(dependents_since(Some(&past), &files, past[0].0), files[0].0);
        assert_eq!(dependents(&files, files[1].0), files[0].0);

        let files = [
            ("lib/shop.ex", "defmodule Shop do\n  Shop.Cart.new()\nend\n"),
            (
                "lib/shop/cart.ex",
                "defmodule Shop.Cart do\n  alias Shop.{Price, Rate}\n  Price.x()\nend\n",
            ),
            ("lib/shop/cost.ex", "defmodule Shop.Cost do\nend\n"),
            ("lib/shop/rate.ex", "defmodule Shop.Rate do\nend\n"),
            (
                "test/rate_test.exs",
                "defmodule Shop.RateTest do\n  Shop.Rate.y()\nend\n",
            ),
        ];
        let past = [(files[2].0, Modified, "defmodule Shop.Price do\n")];
        let users = "lib/shop/cart.ex lib/shop.ex";
        assert_eq!(dependents_since(Some(&past), &files, files[2].0), users);
        assert_eq!(dependents(&files, files[2].0), "");
        let users = "lib/shop/cart.ex test/rate_test.exs lib/shop.ex";
        assert_eq!(dependents(&files, files[3].0), users);
    }

    #[test]
    fn unrelated_projects_in_one_directory_are_left_alone() {
        let files = [
            ("one/package.json", "{}"),
            ("one/a.ts", "export {};"),
            ("one/b.ts", "import './a';"),
            ("two/package.json", "{}"),
            ("two/c.ts", "import '../one/a';"),
        ];
        assert_eq!(dependents(&files, "one/a.ts"), "one/b.ts");
    }
}
