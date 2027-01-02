//! Finds files that nothing in a project imports, and libraries that nothing in it names.
//!
//! Both are guesses from the text of all files. Whatever could be a reason to keep something counts,
//! such as its name in a script or configuration, so that there may be more than is found. A tool or
//! framework can still need what is found, because of where it is or because it is installed.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use serde::Serialize;
use serde_json::Value;
use toml_edit::{DocumentMut, Item, TableLike};

use crate::daemon::files::read_text_within;
use crate::daemon::root::Language;
use crate::tools::dependents::overview;
use crate::tools::format_path_display;
use crate::tools::path_filter::is_production_path;
use crate::tools::rename::is_word_char;
use crate::tools::sources::{read_other_files, read_source_files};

/// Files and libraries that are searched for in all texts.
const MAX_CANDIDATES: usize = 400;

/// A file that nothing imports.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct UnusedFile {
    pub path: String,
    pub lines: usize,
}

/// A library that nothing names.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct UnusedLibrary {
    pub name: String,
    /// The file that requires it.
    pub manifest: String,
    /// 1-based.
    pub line: usize,
}

#[derive(Debug, Default)]
pub(crate) struct Leftovers {
    pub files: Vec<UnusedFile>,
    pub libraries: Vec<UnusedLibrary>,
}

/// Finds what is not needed in the directory `scope` of the project in the directory `project`.
pub(crate) fn find_leftovers(scope: &Path, project: &Path, root: &Path) -> Leftovers {
    let look = |path: &Path, text: &str| {
        let is_candidate = path.starts_with(scope) && is_for_import(path, text, project);
        is_candidate.then(|| text.lines().count())
    };
    let (found, lines) = overview(project, root, look);
    if found.truncated {
        // Whatever uses something may be in the rest.
        return Leftovers::default();
    }
    let files = found.files.iter().zip(&found.users).zip(lines);
    let files = files.filter(|((_, users), _)| **users == 0);
    let mut files: Vec<(FileName, usize)> = files
        .filter_map(|((path, _), lines)| Some((FileName::of(path)?, lines?)))
        .collect();
    files.truncate(MAX_CANDIDATES);

    let mut libraries = required_libraries(scope, project, root, &found.files);
    libraries.truncate(MAX_CANDIDATES);

    let search = |path: &Path, text: String| {
        let text = Text::new(path, &text);
        let named = (0..files.len()).filter(|index| {
            let file = &files[*index].0;
            file.path != path && text.names_file(file)
        });
        let used = (0..libraries.len()).filter(|index| text.uses(&libraries[*index]));
        (named.collect::<Vec<_>>(), used.collect::<Vec<_>>())
    };
    let mut named = BTreeSet::new();
    let mut used = BTreeSet::new();
    let (_, sources) = read_source_files(project, root, search);
    let (_, others) = read_other_files(project, root, search);
    for (files, libraries) in sources.into_iter().chain(others) {
        named.extend(files);
        used.extend(libraries);
    }

    let cwd = std::env::current_dir().ok();
    let display = |path: &Path| format_path_display(path, cwd.as_deref());
    let mut leftovers = Leftovers::default();
    for (index, (file, lines)) in files.iter().enumerate() {
        if !named.contains(&index) {
            leftovers.files.push(UnusedFile {
                path: display(&file.path),
                lines: *lines,
            });
        }
    }
    for (index, library) in libraries.into_iter().enumerate() {
        if !used.contains(&index) {
            leftovers.libraries.push(UnusedLibrary {
                name: library.name,
                manifest: display(&library.manifest),
                line: library.line,
            });
        }
    }
    leftovers
}

/// Tells whether a file only makes sense if another one imports it. Programs, tests, configuration
/// and what frameworks find by its place are not.
fn is_for_import(path: &Path, text: &str, project: &Path) -> bool {
    const DIRS: &[&str] = &[
        "pages",
        "routes",
        "api",
        "functions",
        "migrations",
        "commands",
        "plugins",
        "scripts",
        "bin",
        "tools",
        "stories",
        "locales",
        "vendor",
        "public",
        "static",
        "typings",
        "types",
        "examples",
        "management",
        "middleware",
        "layouts",
        "handlers",
    ];
    const STEMS: &[&str] = &[
        // Programs and the start of packages.
        "index",
        "main",
        "app",
        "server",
        "cli",
        "lib",
        "mod",
        "build",
        "setup",
        "run",
        "start",
        // Django, Celery, WSGI and others.
        "__init__",
        "__main__",
        "manage",
        "models",
        "admin",
        "apps",
        "urls",
        "tasks",
        "settings",
        "wsgi",
        "asgi",
        "signals",
        "conftest",
        "noxfile",
        "fabfile",
        // Next.js and SvelteKit.
        "page",
        "layout",
        "route",
        "loading",
        "error",
        "global-error",
        "not-found",
        "template",
        "default",
        "middleware",
        "instrumentation",
        "sitemap",
        "robots",
        "manifest",
        "proxy",
        "+page",
        "+layout",
        "+server",
        "+error",
        "hooks",
        // Browsers and test runners.
        "sw",
        "service-worker",
        "setuptests",
        "global",
        "globals",
    ];
    let Ok(language) = Language::from_path(path) else {
        return false;
    };
    let relative = path.strip_prefix(project).unwrap_or(path);
    let relative = relative.to_string_lossy().replace('\\', "/").to_lowercase();
    let (dirs, name) = relative.rsplit_once('/').unwrap_or(("", &relative));
    let (stem, extension) = name.rsplit_once('.').unwrap_or((name, ""));
    let is_found_by_place = dirs
        .split('/')
        .any(|dir| DIRS.contains(&dir) || dir.starts_with('.'))
        || STEMS.contains(&stem.split('.').next().unwrap_or(stem))
        || name.starts_with('.')
        || !is_production_path(&relative);
    // `vite.config.ts`, `shop.d.ts` and `button.stories.tsx`.
    let is_special = !is_found_by_place && stem.contains('.');
    if is_found_by_place || is_special || text.starts_with("#!") {
        return false;
    }
    match language {
        Language::TypeScript | Language::JavaScript => {
            let exports = |line: &str| {
                line.starts_with("export ")
                    || line.contains("module.exports")
                    || line.starts_with("exports.")
            };
            text.lines().any(exports)
        }
        Language::Python => {
            let is_in_package = path.with_file_name("__init__.py").is_file();
            let defines = |line: &str| line.starts_with("def ") || line.starts_with("class ");
            !text.contains("__main__") && is_in_package && text.lines().any(defines)
        }
        Language::C | Language::Cpp => ["h", "hh", "hpp", "hxx"].contains(&extension),
        Language::Rust => dirs.split('/').any(|dir| dir == "src"),
        Language::Svelte => true,
        Language::Vue => !finds_components(path, project),
        // Others can only import what is outside of `src`.
        Language::Dart => format!("/{dirs}/").contains("/lib/src/") && !text.contains(" main("),
        // Each file has to be imported, apart from the one that a program or library starts with.
        Language::Zig => stem != "root" && !text.contains("pub fn main("),
        // Classes are found by their names, and a package of Go consists of all files.
        _ => false,
    }
}

/// Returns true if a tool imports the components of a project of Vue wherever they are used, under
/// names that depend on its configuration.
fn finds_components(path: &Path, project: &Path) -> bool {
    let dirs = path.ancestors().skip(1);
    let mut dirs = dirs.take_while(|dir| dir.starts_with(project));
    dirs.any(|dir| {
        let manifest = read_text_within(project, &dir.join("package.json"));
        manifest.is_ok_and(|text| {
            let tools = ["\"nuxt\"", "\"unplugin-vue-components\""];
            tools.iter().any(|tool| text.contains(tool))
        })
    })
}

/// Returns the other way to write the name of a component, such as `price-tag` for `PriceTag`.
fn with_hyphens(name: &str) -> String {
    let mut text = String::new();
    for c in name.chars() {
        if c.is_uppercase() && !text.is_empty() {
            text.push('-');
        }
        text.extend(c.to_lowercase());
    }
    text
}

/// How others would name a file.
struct FileName {
    path: PathBuf,
    language: Language,
    stem: String,
}

impl FileName {
    fn of(path: &Path) -> Option<Self> {
        Some(Self {
            path: path.to_path_buf(),
            language: Language::from_path(path).ok()?,
            stem: path.file_stem()?.to_str()?.to_string(),
        })
    }
}

/// How the package manager of a library names it in code.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Ecosystem {
    Npm,
    Cargo,
    Python,
    Go,
}

/// A library that a manifest requires.
#[derive(Debug)]
struct Library {
    name: String,
    /// Names that code or configuration may use for it, or commands that it comes with.
    aliases: Vec<String>,
    ecosystem: Ecosystem,
    manifest: PathBuf,
    line: usize,
}

/// The text of a file, without what a manifest requires.
struct Text<'a> {
    path: &'a Path,
    language: Option<Language>,
    extension: String,
    text: String,
}

impl<'a> Text<'a> {
    fn new(path: &'a Path, text: &str) -> Self {
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        let text = match &*name {
            "package.json" => without_npm_requirements(text),
            "Cargo.toml" | "pyproject.toml" => without_toml_requirements(text),
            name if is_requirements_file(name) => String::new(),
            _ => text.to_string(),
        };
        let extension = path.extension().unwrap_or_default().to_string_lossy();
        Self {
            path,
            language: Language::from_path(path).ok(),
            extension: extension.to_lowercase(),
            text,
        }
    }

    fn is_script(&self) -> bool {
        matches!(
            self.language,
            Some(Language::TypeScript | Language::JavaScript)
        )
    }

    /// Tells whether the text has the name of a file as it occurs in paths, modules and commands.
    fn names_file(&self, file: &FileName) -> bool {
        let is_declaration = |at: usize| {
            let before = self.text[..at].trim_end();
            before.ends_with("mod") && self.language == Some(Language::Rust)
        };
        if matches!(file.language, Language::Vue | Language::Svelte) {
            let is_tag = |name: &str| {
                let mut found = occurrences(&self.text, name);
                found.any(|at| self.text[..at].ends_with(['<', '"', '\'']))
            };
            if is_tag(&file.stem) || is_tag(&with_hyphens(&file.stem)) {
                return true;
            }
        }
        occurrences(&self.text, &file.stem).any(|at| {
            let end = at + file.stem.len();
            let starts = self.text[..at].ends_with(['/', '\\', '.', '"', '\'', '`', '<']);
            let rest = &self.text[end..];
            let ends = rest.is_empty()
                || rest.starts_with(['.', '"', '\'', '`', ':', ')', ' ', '\n', '\r']);
            // Which file a relative import means is known without a guess.
            let line = line_at(&self.text, at);
            let is_import = ["import", "export", "require", "from"]
                .iter()
                .any(|word| line.contains(word));
            let is_resolved = self.is_script()
                && matches!(file.language, Language::TypeScript | Language::JavaScript)
                && is_import
                && string_around(&self.text, at).is_some_and(|string| string.starts_with('.'));
            (starts && ends && !is_resolved) || is_declaration(at)
        })
    }

    fn uses(&self, library: &Library) -> bool {
        if ["md", "mdx", "rst", "txt"].contains(&self.extension.as_str()) {
            // Documentation needs no library.
            return false;
        }
        let mut names = library.aliases.iter();
        match library.ecosystem {
            Ecosystem::Npm if self.is_script() || self.is_markup() => names.any(|name| {
                occurrences(&self.text, name).any(|at| {
                    let rest = &self.text[at + name.len()..];
                    let is_whole = rest.starts_with(['"', '\'', '`', '/', '?', '@']);
                    is_whole && self.text[..at].ends_with(['"', '\'', '`', '/', ':'])
                })
            }),
            Ecosystem::Npm => names.any(|name| occurrences(&self.text, name).next().is_some()),
            Ecosystem::Cargo => {
                let is_own = library
                    .manifest
                    .parent()
                    .is_some_and(|dir| self.path.starts_with(dir));
                let is_manifest = self.path == library.manifest;
                is_own
                    && names.any(|name| {
                        occurrences(&self.text, name).any(|at| {
                            let line = line_at(&self.text, at);
                            let is_path = self.text[at + name.len()..].starts_with("::")
                                || line.contains("use ")
                                || line.contains("extern crate");
                            is_manifest || (self.language == Some(Language::Rust) && is_path)
                        })
                    })
            }
            Ecosystem::Python => {
                let text = self.text.to_lowercase();
                names.any(|name| {
                    occurrences(&text, name).any(|at| {
                        let line = line_at(&text, at).trim_start();
                        let is_import = line.starts_with("import ") || line.starts_with("from ");
                        self.language != Some(Language::Python)
                            || is_import
                            || text[..at].ends_with(['"', '\''])
                    })
                })
            }
            Ecosystem::Go => {
                self.language == Some(Language::Go)
                    && names.any(|name| {
                        occurrences(&self.text, name).any(|at| self.text[..at].ends_with('"'))
                    })
            }
        }
    }

    fn is_markup(&self) -> bool {
        ["vue", "svelte", "astro", "html", "htm"].contains(&self.extension.as_str())
    }
}

/// Returns where `name` occurs as a whole, so that `react` is not found in `react-dom`.
fn occurrences<'a>(text: &'a str, name: &'a str) -> impl Iterator<Item = usize> + 'a {
    let is_part = |c: char| is_word_char(c) || c == '-';
    text.match_indices(name)
        .map(|(at, _)| at)
        .filter(move |at| {
            !text[..*at].ends_with(is_part) && !text[at + name.len()..].starts_with(is_part)
        })
}

fn line_at(text: &str, at: usize) -> &str {
    let start = text[..at].rfind('\n').map_or(0, |at| at + 1);
    let end = text[at..].find('\n').map_or(text.len(), |end| at + end);
    &text[start..end]
}

/// Returns the text from the quote before `at` on.
fn string_around(text: &str, at: usize) -> Option<&str> {
    let start = text[..at].rfind(['"', '\'', '`'])?;
    Some(&text[start + 1..])
}

fn is_requirements_file(name: &str) -> bool {
    name.starts_with("requirements") && name.ends_with(".txt")
}

const NPM_SECTIONS: &[&str] = &[
    "dependencies",
    "devDependencies",
    "peerDependencies",
    "peerDependenciesMeta",
    "optionalDependencies",
];

fn without_npm_requirements(text: &str) -> String {
    let Ok(Value::Object(mut manifest)) = serde_json::from_str(text) else {
        return text.to_string();
    };
    for section in NPM_SECTIONS
        .iter()
        .chain(&["name", "keywords", "description"])
    {
        manifest.remove(*section);
    }
    Value::Object(manifest).to_string()
}

/// Keeps features, which may turn on a library, scripts, and the settings of tools.
fn without_toml_requirements(text: &str) -> String {
    let Ok(mut document) = text.parse::<DocumentMut>() else {
        return text.to_string();
    };
    let remove = |table: Option<&mut Item>, names: &[&str]| {
        if let Some(table) = table.and_then(Item::as_table_like_mut) {
            names.iter().for_each(|name| {
                table.remove(name);
            });
        }
    };
    let sections = [
        "package",
        "dependencies",
        "dev-dependencies",
        "build-dependencies",
        "target",
        "workspace",
        "patch",
        "dependency-groups",
    ];
    remove(Some(document.as_item_mut()), &sections);
    let described = ["name", "description", "keywords", "dependencies"];
    let described = [&described[..], &["optional-dependencies"]].concat();
    remove(document.get_mut("project"), &described);
    if let Some(tools) = document.get_mut("tool") {
        let of_poetry = [&described[..], &["dev-dependencies", "group", "extras"]].concat();
        remove(tools.get_mut("poetry"), &of_poetry);
        remove(Some(tools), &["uv", "pdm", "hatch"]);
    }
    document.to_string()
}

/// Returns the libraries that the manifests in `scope` require.
fn required_libraries(
    scope: &Path,
    project: &Path,
    root: &Path,
    sources: &[PathBuf],
) -> Vec<Library> {
    let read = |path: &Path, text: String| {
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        let is_manifest = matches!(&*name, "package.json" | "Cargo.toml" | "pyproject.toml")
            || is_requirements_file(&name);
        (is_manifest && path.starts_with(scope)).then_some(text)
    };
    let (paths, texts) = read_other_files(project, root, read);
    let mut manifests: BTreeMap<PathBuf, String> = paths
        .into_iter()
        .zip(texts)
        .filter_map(|(path, text)| Some((path, text?)))
        .collect();
    let of_go = sources
        .iter()
        .filter(|file| matches!(Language::from_path(file), Ok(Language::Go)));
    let dirs: BTreeSet<&Path> = of_go
        .flat_map(|file| file.ancestors().skip(1))
        .filter(|dir| dir.starts_with(scope))
        .collect();
    for dir in dirs {
        let manifest = dir.join("go.mod");
        if let Ok(text) = read_text_within(root, &manifest) {
            manifests.insert(manifest, text);
        }
    }

    let mut libraries = Vec::new();
    for (path, text) in &manifests {
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        let (ecosystem, found) = match &*name {
            "package.json" => (Ecosystem::Npm, npm_libraries(path, text, project)),
            "Cargo.toml" => (Ecosystem::Cargo, cargo_libraries(text)),
            "go.mod" => (Ecosystem::Go, go_libraries(text)),
            "pyproject.toml" => (Ecosystem::Python, pyproject_libraries(text)),
            _ => {
                let names = text.lines().filter_map(python_requirement);
                (Ecosystem::Python, names.map(python_library).collect())
            }
        };
        for (name, aliases) in found {
            let line = occurrences(text, &name).next().unwrap_or(0);
            libraries.push(Library {
                line: text[..line].matches('\n').count() + 1,
                name,
                aliases,
                ecosystem,
                manifest: path.clone(),
            });
        }
    }
    libraries.retain(|library| !library.aliases.is_empty());
    libraries
}

/// Libraries by name, with the names that code has for them. None if there is no telling.
type Named = Vec<(String, Vec<String>)>;

fn npm_libraries(path: &Path, text: &str, project: &Path) -> Named {
    /// Needed by the compiler or by hooks of Git, without anything that names them.
    const IMPLIED: &[&str] = &["typescript", "tslib", "husky", "@babel/runtime", "core-js"];
    let Ok(manifest) = serde_json::from_str::<Value>(text) else {
        return Vec::new();
    };
    let names = |section: &str| -> Vec<String> {
        let section = manifest[section].as_object();
        section
            .into_iter()
            .flatten()
            .map(|(name, _)| name.clone())
            .collect()
    };
    let dirs = path.ancestors().skip(1);
    let dirs = dirs.take_while(|dir| dir.starts_with(project));
    let installed: Vec<PathBuf> = dirs.map(|dir| dir.join("node_modules")).collect();
    let is_installed = installed.iter().any(|dir| dir.is_dir());
    let manifest_of = |name: &str| -> Option<Value> {
        let file = |dir: &PathBuf| dir.join(name).join("package.json");
        let text = installed
            .iter()
            .find_map(|dir| read_text_within(project, &file(dir)).ok())?;
        serde_json::from_str(&text).ok()
    };
    let mut required = names("dependencies");
    if is_installed {
        // Tools are run by names that only they tell.
        required.extend(names("devDependencies"));
    }
    let manifests: BTreeMap<&str, Value> = required
        .iter()
        .filter_map(|name| Some((name.as_str(), manifest_of(name)?)))
        .collect();
    let peers: BTreeSet<&str> = manifests
        .values()
        .filter_map(|manifest| manifest["peerDependencies"].as_object())
        .flat_map(|peers| peers.keys().map(String::as_str))
        .collect();
    let mut libraries = Vec::new();
    for name in &required {
        let mut aliases = vec![name.clone()];
        if let Some(typed) = name.strip_prefix("@types/") {
            let typed = match typed.split_once("__") {
                Some((scope, name)) => format!("@{scope}/{name}"),
                None => typed.to_string(),
            };
            if typed == "node" || required.contains(&typed) {
                continue;
            }
            aliases.push(typed);
        }
        if IMPLIED.contains(&name.as_str()) || peers.contains(name.as_str()) {
            continue;
        }
        for kind in [
            "eslint-plugin",
            "eslint-config",
            "babel-plugin",
            "babel-preset",
        ] {
            // `eslint-plugin-react` goes by `react`, and `@a/eslint-plugin` by `@a`.
            if let Some(short) = name
                .strip_prefix(kind)
                .and_then(|rest| rest.strip_prefix('-'))
            {
                aliases.push(short.to_string());
            }
            if let Some((scope, _)) = name.split_once(&format!("/{kind}")) {
                aliases.push(scope.to_string());
            }
        }
        match manifests
            .get(name.as_str())
            .map(|manifest| &manifest["bin"])
        {
            Some(Value::Object(commands)) => aliases.extend(commands.keys().cloned()),
            Some(Value::String(_)) => aliases.extend(name.rsplit('/').next().map(String::from)),
            _ => {}
        }
        libraries.push((name.clone(), aliases));
    }
    libraries
}

fn cargo_libraries(text: &str) -> Named {
    let Ok(document) = text.parse::<DocumentMut>() else {
        return Vec::new();
    };
    let sections = ["dependencies", "dev-dependencies", "build-dependencies"];
    let of = |table: &dyn TableLike| -> Vec<String> {
        let found = sections
            .iter()
            .filter_map(|name| table.get(name)?.as_table_like());
        found
            .flat_map(|table| table.iter().map(|(name, _)| name.to_string()))
            .collect()
    };
    let mut names = of(document.as_table());
    let targets = document.get("target").and_then(Item::as_table_like);
    for (_, target) in targets.into_iter().flat_map(|targets| targets.iter()) {
        names.extend(target.as_table_like().map(of).unwrap_or_default());
    }
    names.sort();
    names.dedup();
    let with_aliases = names.into_iter().map(|name| {
        // The library of a package can have another name, such as `md5` of `md-5`.
        let trimmed = name.trim_start_matches("rust-").trim_end_matches("-rs");
        let mut aliases = vec![name.clone(), name.replace('-', "_"), name.replace('-', "")];
        aliases.push(trimmed.replace('-', "_"));
        (name, aliases)
    });
    with_aliases.collect()
}

fn go_libraries(text: &str) -> Named {
    let mut names = Vec::new();
    let mut is_open = false;
    for line in text.lines() {
        let line = line.trim();
        let required = if is_open {
            Some(line)
        } else {
            line.strip_prefix("require ")
        };
        is_open = (is_open || line.starts_with("require (")) && line != ")";
        let Some(required) = required.filter(|line| !line.contains("// indirect")) else {
            continue;
        };
        let name = required.split_whitespace().next();
        names.extend(name.filter(|name| name.contains('.')).map(String::from));
    }
    names
        .into_iter()
        .map(|name| (name.clone(), vec![name]))
        .collect()
}

fn pyproject_libraries(text: &str) -> Named {
    let Ok(document) = text.parse::<DocumentMut>() else {
        return Vec::new();
    };
    let project = document
        .get("project")
        .and_then(|project| project.get("dependencies"));
    let listed = project.and_then(Item::as_array).into_iter().flatten();
    let listed = listed.filter_map(|value| python_requirement(value.as_str()?));
    let poetry = document
        .get("tool")
        .and_then(|tool| tool.get("poetry")?.get("dependencies"));
    let poetry = poetry.and_then(Item::as_table_like);
    let poetry = poetry
        .into_iter()
        .flat_map(|table| table.iter().map(|(name, _)| name.to_string()));
    let names = listed.chain(poetry).filter(|name| name != "python");
    names.map(python_library).collect()
}

/// Returns the name in a line such as `requests[socks]>=2 ; python_version > "3"`.
fn python_requirement(line: &str) -> Option<String> {
    let is_name = |c: char| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.');
    let line = line.trim();
    let name = line.split(|c| !is_name(c)).next()?;
    let rest = line[name.len()..].trim_start();
    // An address or a path, or an option such as `-r other.txt`.
    let is_address = rest.starts_with([':', '/', '\\']);
    (name.starts_with(|c: char| c.is_ascii_alphanumeric()) && !is_address).then(|| name.to_string())
}

/// Returns the modules of a library. None for those that are run and not imported.
fn python_library(name: String) -> (String, Vec<String>) {
    const TOOLS: &str = "black ruff mypy isort flake8 pylint pyright basedpyright coverage tox nox \
        gunicorn uvicorn hypercorn waitress daphne build twine wheel setuptools pip pip-tools uv \
        poetry pre-commit pyinstaller ipython jupyter jupyterlab notebook ipykernel debugpy bandit \
        mysqlclient psycopg2 psycopg2-binary psycopg asyncpg aiosqlite aiomysql pymysql cffi greenlet \
        lxml html5lib openpyxl xlrd xlsxwriter tzdata python-multipart email-validator pytz watchdog";
    const MODULES: &[(&str, &str)] = &[
        ("attrs", "attr attrs"),
        ("beautifulsoup4", "bs4"),
        ("discord.py", "discord"),
        ("django-cors-headers", "corsheaders"),
        ("django-environ", "environ"),
        ("djangorestframework", "rest_framework"),
        ("faiss-cpu", "faiss"),
        ("grpcio", "grpc"),
        ("opencv-contrib-python", "cv2"),
        ("opencv-python", "cv2"),
        ("opencv-python-headless", "cv2"),
        ("pillow", "pil"),
        ("protobuf", "google"),
        ("pycryptodome", "crypto"),
        ("pygobject", "gi"),
        ("pyjwt", "jwt"),
        ("pymupdf", "fitz pymupdf"),
        ("pyopenssl", "openssl"),
        ("pyserial", "serial"),
        ("python-telegram-bot", "telegram"),
        (
            "pywin32",
            "win32api win32con win32gui win32com pythoncom win32file win32process win32event",
        ),
        ("pyyaml", "yaml"),
        ("pyzmq", "zmq"),
        ("scikit-image", "skimage"),
        ("scikit-learn", "sklearn"),
        ("setuptools", "pkg_resources"),
        ("websocket-client", "websocket"),
    ];
    let normal = name.to_lowercase().replace('_', "-");
    let is_plugin = ["pytest", "types-", "flake8-", "pylint-", "mkdocs", "sphinx"]
        .iter()
        .any(|start| normal.starts_with(start));
    if is_plugin || TOOLS.split_whitespace().any(|tool| tool == normal) {
        return (name, Vec::new());
    }
    if normal.starts_with("google-") {
        return (name, vec!["google".to_string()]);
    }
    let known = MODULES.iter().filter(|(library, _)| *library == normal);
    let mut aliases: Vec<String> = known
        .flat_map(|(_, modules)| modules.split_whitespace().map(String::from))
        .collect();
    let trimmed = normal
        .trim_start_matches("python-")
        .trim_end_matches("-python");
    let trimmed = trimmed.trim_end_matches("-py").trim_end_matches(".py");
    for form in [
        &normal,
        trimmed,
        trimmed.trim_start_matches("py"),
        trimmed.trim_start_matches("django-"),
    ] {
        aliases.push(form.replace(['-', '.'], "_"));
        aliases.push(form.replace('-', "."));
    }
    aliases.retain(|alias| !alias.is_empty());
    (name, aliases)
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    /// Returns the names of what is left over among `files`.
    fn leftovers(files: &[(&str, &str)]) -> (Vec<String>, Vec<String>) {
        let tmp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        for (name, text) in files {
            let path = root.join(name);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, text).unwrap();
        }
        let found = find_leftovers(&root, &root, &root);
        let root = format_path_display(&root, None);
        let files = found.files.iter().map(|file| {
            file.path
                .trim_start_matches(&root)
                .trim_start_matches('/')
                .to_string()
        });
        let libraries = found
            .libraries
            .iter()
            .map(|library| format!("{}:{}", library.name, library.line));
        (files.collect(), libraries.collect())
    }

    #[test]
    fn scripts_that_nothing_imports_are_found() {
        let (files, _) = leftovers(&[
            (
                "package.json",
                r#"{ "scripts": { "seed": "node src/seed.js" } }"#,
            ),
            ("index.html", "<script src=\"js/global.js\"></script>"),
            ("vite.config.ts", "export default {};\n"),
            (
                "src/main.ts",
                "import { a } from './used';\nimport('@/lazy');\na('charts');\n",
            ),
            ("src/used.ts", "export const a = 1;\n"),
            ("src/lazy.ts", "export const a = 1;\n"),
            ("src/seed.js", "module.exports = {};\n"),
            (
                "src/left.ts",
                "import './used';\nexport const b = 1;\nexport const c = 1;\n",
            ),
            ("src/old/used.ts", "export const a = 1;\n"),
            ("src/run-once.ts", "console.log(1);\n"),
            ("src/used.test.ts", "export {};\n"),
            ("src/pages/about.tsx", "export default 1;\n"),
            ("js/global.js", "exports.a = 1;\n"),
        ]);
        assert_eq!(files, ["src/left.ts", "src/old/used.ts"]);
    }

    #[test]
    fn components_that_nothing_imports_are_found() {
        let component = "<script setup>\nconst a = 1;\n</script>\n";
        let files =
            |manifest| {
                [
                ("package.json", manifest),
                ("src/main.js", "import App from './App.vue';\nimport './plugins';\n"),
                (
                    "src/plugins.js",
                    "app.component('global-tag', defineAsyncComponent(a));\nexport default 1;\n",
                ),
                (
                    "src/App.vue",
                    "<script setup>\nimport Used from './parts/Used.vue';\n</script>\n\
                     <template><Used/><global-tag></global-tag></template>\n",
                ),
                ("src/parts/Used.vue", component),
                ("src/parts/GlobalTag.vue", component),
                ("src/parts/Left.vue", component),
                ("src/pages/About.vue", component),
            ]
            };
        let plain = "{ \"dependencies\": { \"vue\": \"3\" } }";
        let (found, _) = leftovers(&files(plain));
        assert_eq!(found, ["src/parts/Left.vue"]);
        let (found, _) = leftovers(&files("{ \"devDependencies\": { \"nuxt\": \"4\" } }"));
        assert!(found.is_empty(), "{found:?}");

        let (found, _) = leftovers(&[
            ("package.json", "{}"),
            (
                "src/App.svelte",
                "<script>\n  import Used from './Used.svelte';\n</script>\n<Used />\n",
            ),
            ("src/Used.svelte", "<p>1</p>\n"),
            ("src/Left.svelte", "<p>1</p>\n"),
            ("src/routes/+page.svelte", "<p>1</p>\n"),
        ]);
        assert_eq!(found, ["src/Left.svelte"]);
    }

    #[test]
    fn files_of_compiled_programs_that_nothing_imports_are_found() {
        let (files, _) = leftovers(&[
            ("pubspec.yaml", "name: shop\n"),
            (
                "lib/shop.dart",
                "export 'src/used.dart';\nexport 'package:shop/src/named.dart';\n",
            ),
            ("lib/other.dart", "int b() => 1;\n"),
            ("lib/src/used.dart", "part 'used.g.dart';\nint a() => 1;\n"),
            ("lib/src/used.g.dart", "part of 'used.dart';\n"),
            ("lib/src/named.dart", "int c() => 1;\n"),
            ("lib/src/left.dart", "int d() => 1;\n"),
            ("test/a_test.dart", "void main() {}\n"),
        ]);
        assert_eq!(files, ["lib/src/left.dart"]);
        let (files, _) = leftovers(&[
            ("build.zig", "const a = b.path(\"src/start.zig\");\n"),
            ("src/main.zig", "const used = @import(\"used.zig\");\n"),
            ("src/root.zig", "pub const a = 1;\n"),
            ("src/start.zig", "pub const a = 1;\n"),
            ("src/used.zig", "pub const a = 1;\n"),
            ("src/left.zig", "pub const a = 1;\n"),
        ]);
        assert_eq!(files, ["src/left.zig"]);
    }

    #[test]
    fn modules_that_nothing_imports_are_found() {
        let (files, _) = leftovers(&[
            (
                "pyproject.toml",
                "[project.scripts]\nshop = 'shop.console:main'\n",
            ),
            ("shop/__init__.py", ""),
            ("shop/console.py", "from . import price\ndef main(): pass\n"),
            ("shop/price.py", "def price(): pass\n"),
            ("shop/left.py", "def left(): pass\n"),
            ("shop/named.py", "def left(): pass\n"),
            (
                "shop/loader.py",
                "import importlib\nfrom shop import loader\n\
                                def a(): importlib.import_module('shop.named')\n",
            ),
            (
                "shop/tool.py",
                "def a(): pass\nif __name__ == '__main__': a()\n",
            ),
            ("seed.py", "def a(): pass\n"),
        ]);
        assert_eq!(files, ["shop/left.py", "shop/loader.py"]);
        let (files, _) = leftovers(&[
            ("Cargo.toml", "[package]\nname = \"a\"\n"),
            (
                "src/lib.rs",
                "pub mod used;\n#[path = \"odd.rs\"]\nmod other;\n",
            ),
            ("src/used.rs", ""),
            ("src/odd.rs", ""),
            ("src/left.rs", "pub fn a() {}\n"),
            ("inc/used.h", ""),
            ("inc/left.h", "int a();\n"),
            ("a.cpp", "#include \"inc/used.h\"\n"),
        ]);
        assert_eq!(files, ["inc/left.h", "src/left.rs"]);
    }

    #[test]
    fn libraries_that_nothing_names_are_found() {
        let (_, libraries) = leftovers(&[
            (
                "package.json",
                "{\n\"scripts\": { \"dev\": \"serve .\" },\n\"dependencies\": {\n\"react\": \"1\",\n\
                 \"react-dom\": \"1\",\n\"open\": \"1\",\n\"serve\": \"1\",\n\"@a/b\": \"1\",\n\
                 \"@types/react\": \"1\",\n\"typescript\": \"1\"\n},\n\
                 \"devDependencies\": { \"tool\": \"1\" }\n}\n",
            ),
            ("a.ts", "import 'react';\nimport x from '@a/b/c';\nfile.open();\n"),
        ]);
        assert_eq!(libraries, ["react-dom:5", "open:6"]);

        let (_, libraries) = leftovers(&[
            (
                "Cargo.toml",
                "[package]\nname = \"a\"\n[features]\nfast = [\"dep:simd\"]\n[dependencies]\n\
                 time = \"1\"\nmd-5 = \"1\"\nserde_json = \"1\"\nsimd = { version = \"1\", optional = true }\n\
                 [target.'cfg(unix)'.dependencies]\nlibc = \"1\"\n",
            ),
            ("src/lib.rs", "use md5::Digest;\nfn a(time: u8) { serde_json::to_string(&time); }\n"),
        ]);
        assert_eq!(libraries, ["libc:11", "time:6"]);

        let (_, libraries) = leftovers(&[
            (
                "requirements.txt",
                "# web\nrequests>=2\nPyYAML\nrich[all]\n-r other.txt\npytest\nleft_pad==1\n",
            ),
            ("a.py", "import yaml\nfrom rich.table import Table\n"),
            ("README.md", "It uses requests.\n"),
        ]);
        assert_eq!(libraries, ["requests:2", "left_pad:7"]);

        let (_, libraries) = leftovers(&[
            (
                "go.mod",
                "module x\nrequire (\n\ta.com/b v1\n\tc.com/d v1\n\te.com/f v1 // indirect\n)\n",
            ),
            ("a.go", "package x\nimport \"a.com/b/sub\"\n"),
        ]);
        assert_eq!(libraries, ["c.com/d:4"]);
    }
}
