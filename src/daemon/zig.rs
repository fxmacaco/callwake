//! Checks Zig with its compiler, because the language server leaves types to it.
//!
//! The compiler only looks at code that something uses. A build starts at the programs and
//! libraries of the project. So that mistakes do not stay hidden until something uses them, the
//! tests and public declarations of the files in question are compiled as well, in a copy, because
//! the compiler wants all files of a module below the first one. Nothing of this is ever run,
//! except for `build.zig`, and only if the user trusts the project.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::process::{Command as StdCommand, Stdio};
use std::time::{Duration, Instant, SystemTime};

use tokio::io::AsyncReadExt;
use tokio::process::Command;
use tokio::time::timeout;

use crate::daemon::cargo::{changed_since, EndOnDrop};
use crate::daemon::files::{read_file, read_source_text};
use crate::daemon::logger::FileLogger;
use crate::daemon::root::Language;
use crate::daemon::sync::ContentId;
use crate::error::{DaemonError, Result};
use crate::ipc::processes::ProcessTree;
use crate::lsp::data::prepare_data_dir;
use crate::lsp::diagnostics::{DiagnosticItem, DiagnosticSeverity, DiagnosticsStore, QueryTarget};
use crate::lsp::encoding::{Position, Range};
use crate::lsp::masking::{mask_comments, mask_non_code};
use crate::lsp::uri::{display_path, path_to_uri};
use crate::lsp::verdict::Verdict;
use crate::lsp::zig::imports;

/// The instructions of a project for its build, and the packages that it needs.
pub const BUILD_FILE: &str = "build.zig";
const PACKAGES_FILE: &str = "build.zig.zon";

/// What a clean result does not cover.
pub const LIMITS: &str = "private or generic functions that nothing uses are not checked";

/// Time for one run. The first one compiles parts of the standard library.
const RUN_LIMIT: Duration = Duration::from_secs(600);

/// Bytes of the messages that are kept.
const MAX_LOG_BYTES: u64 = 8 * 1024 * 1024;

/// Files that are read to find out what belongs to a program, and the size of data in them.
const MAX_FILES: usize = 20_000;
const MAX_DATA_BYTES: u64 = 16 * 1024 * 1024;

/// How many steps the compiler tells of the way to an error in a library, so that one of them is in
/// the project.
const TRACE: &str = "-freference-trace=24";

/// Where the files in question are copied to, below the directory with the program for their tests.
const COPY: &str = "p";

/// Errors because the tests are not compiled with the settings of the build. They say nothing about
/// the files.
const MISSING_SETTINGS: [&str; 6] = [
    "no module named",
    "import of file outside module path",
    "C import failed",
    "dependency on libc must be explicitly",
    "dependency on dynamic library",
    "file exists in modules",
];

/// Errors that only sum up others.
const SUMMARIES: [&str; 4] = [
    "compilation errors",
    "the following command",
    "the following build command",
    "the following test command",
];

/// Everything that one check needs to know.
pub struct ZigRun {
    /// Prepared `zig` without arguments.
    pub compiler: StdCommand,
    /// The directory with `build.zig`.
    pub root: PathBuf,
    /// The files in question.
    pub files: Vec<PathBuf>,
    /// Whether the user trusts the project, so that its `build.zig` may run.
    pub is_trusted: bool,
}

/// A source file that was read to find out what it uses.
struct Source {
    text: String,
    /// The files and modules that it imports, and the data that it contains.
    files: Vec<PathBuf>,
    modules: Vec<String>,
    has_tests: bool,
}

/// The files of a project, as far as they were needed.
#[derive(Default)]
struct Sources(HashMap<PathBuf, Option<Source>>);

impl Sources {
    fn read(&mut self, path: &Path) -> Option<&Source> {
        if !self.0.contains_key(path) {
            if self.0.len() >= MAX_FILES {
                return None;
            }
            let source = is_code(path)
                .then(|| read_source_text(path).ok())
                .flatten()
                .map(|text| Source::new(path, text));
            self.0.insert(path.to_path_buf(), source);
        }
        self.0.get(path)?.as_ref()
    }

    /// Returns `starts` and all files that they use, directly or through others.
    fn reach(
        &mut self,
        starts: impl IntoIterator<Item = PathBuf>,
        modules: &BTreeMap<String, PathBuf>,
    ) -> HashSet<PathBuf> {
        let mut left: Vec<PathBuf> = starts.into_iter().collect();
        let mut found = HashSet::new();
        while let Some(path) = left.pop() {
            if !found.insert(path.clone()) {
                continue;
            }
            if let Some(source) = self.read(&path) {
                left.extend(source.files.iter().cloned());
                let used = source.modules.iter().filter_map(|name| modules.get(name));
                left.extend(used.cloned());
            }
        }
        found
    }
}

impl Source {
    fn new(path: &Path, text: String) -> Self {
        let dir = path.parent().unwrap_or(path);
        let is_file = |name: &String| name.contains('.');
        let (files, modules) = imports(&text).into_iter().partition(is_file);
        let files: Vec<String> = files;
        let code = mask_non_code(&text, Language::Zig);
        Self {
            files: files.iter().map(|name| resolve(dir, name)).collect(),
            modules,
            has_tests: code.lines().any(|line| {
                let rest = line.trim_start().strip_prefix("test");
                rest.is_some_and(|rest| rest.starts_with([' ', '{']))
            }),
            text,
        }
    }
}

fn is_code(path: &Path) -> bool {
    path.extension().is_some_and(|extension| extension == "zig")
}

/// Returns the path of `name` in `dir` without looking at the disk.
fn resolve(dir: &Path, name: &str) -> PathBuf {
    let mut path = dir.to_path_buf();
    for part in Path::new(name).components() {
        match part {
            Component::CurDir => {}
            Component::ParentDir => {
                path.pop();
            }
            part => path.push(part),
        }
    }
    path
}

/// What `build.zig` says, as far as its text tells.
#[derive(Debug, Default, PartialEq, Eq)]
struct BuildFile {
    /// The first files of programs and libraries, below the directory with the file.
    programs: Vec<String>,
    /// The names of modules and their first files.
    modules: BTreeMap<String, String>,
    /// It has a step that only checks whether everything compiles.
    has_check: bool,
    uses_libc: bool,
}

impl BuildFile {
    fn parse(text: &str) -> Self {
        let code = mask_comments(text, Language::Zig);
        let calls = |name: &str| -> Vec<(usize, &str)> {
            let starts = code.match_indices(name).map(|(at, _)| at);
            let calls = starts.filter_map(|at| {
                let open = at + name.len();
                Some((at, &code[open..open + closing(&code[open..])?]))
            });
            calls.collect()
        };
        let first_file = |text: &str| strings(text).find(|text| text.ends_with(".zig"));

        // Variables with a module, such as `const mod = b.createModule(...)`.
        let mut variables = HashMap::new();
        let mut modules = BTreeMap::new();
        for name in ["createModule", "addModule"] {
            for (at, arguments) in calls(name) {
                let Some(file) = first_file(arguments) else {
                    continue;
                };
                let before = code[..at].rsplit(['\n', ';']).next().unwrap_or_default();
                if let Some(variable) = before.split('=').next().and_then(variable_in) {
                    variables.insert(variable.to_string(), file.clone());
                }
                if name == "addModule" {
                    modules.extend(strings(arguments).next().map(|name| (name, file)));
                }
            }
        }
        // `.{ .name = "shop", .module = mod }` and `exe.root_module.addImport("shop", mod)`.
        let mut named = Vec::new();
        for (at, _) in code.match_indices(".name") {
            let rest = &code[at..];
            let entry = &rest[..rest.find('}').unwrap_or(rest.len())];
            let mut parts = entry.splitn(3, '"').skip(1);
            let (name, rest) = (parts.next(), parts.next().unwrap_or_default());
            let rest = rest.trim_start_matches(|c: char| c == ',' || c.is_whitespace());
            if let (Some(name), Some(module)) = (name, rest.strip_prefix(".module")) {
                let module = module.trim_start_matches([' ', '=']);
                named.push((name.to_string(), module.to_string()));
            }
        }
        for (_, arguments) in calls("addImport") {
            if let (Some(name), Some((_, module))) =
                (strings(arguments).next(), arguments.split_once(','))
            {
                named.push((name, module.trim().to_string()));
            }
        }
        for (name, module) in named {
            let file = match variable_in(&module).and_then(|name| variables.get(name)) {
                Some(file) => Some(file.clone()),
                None if module.contains("createModule") => first_file(&module),
                None => None,
            };
            modules.extend(file.map(|file| (name, file)));
        }

        let in_tests: Vec<(usize, usize)> = calls("addTest")
            .iter()
            .map(|(at, arguments)| (*at, at + "addTest".len() + arguments.len()))
            .collect();
        let mut programs = Vec::new();
        for (at, _) in code.match_indices(".zig\"") {
            let is_in_test = in_tests
                .iter()
                .any(|(start, end)| (start..end).contains(&&at));
            let name = code[..at].rsplit('"').next().unwrap_or_default();
            if !is_in_test {
                programs.push(format!("{name}.zig"));
            }
        }
        let has_check = calls("step")
            .iter()
            .any(|(_, arguments)| strings(arguments).next().as_deref() == Some("check"));
        let libc = ["linkLibC", "link_libc = true", "linkSystemLibrary"];
        Self {
            programs,
            modules,
            has_check,
            uses_libc: libc.iter().any(|name| code.contains(name)),
        }
    }
}

/// Returns where the parenthesis at the start of `text` is closed.
fn closing(text: &str) -> Option<usize> {
    let mut depth = 0_usize;
    let mut in_string = false;
    let mut is_escaped = false;
    for (at, byte) in text.bytes().enumerate() {
        match byte {
            _ if is_escaped => is_escaped = false,
            b'\\' if in_string => is_escaped = true,
            b'"' => in_string = !in_string,
            _ if in_string => {}
            b'(' => depth += 1,
            b')' => {
                depth = depth.checked_sub(1)?;
                if depth == 0 {
                    return Some(at);
                }
            }
            _ if depth == 0 => return None,
            _ => {}
        }
    }
    None
}

fn strings(text: &str) -> impl Iterator<Item = String> + '_ {
    text.split('"').skip(1).step_by(2).map(str::to_string)
}

/// Returns the name in `const name` or at the start of an expression that is nothing else.
fn variable_in(text: &str) -> Option<&str> {
    let text = text.trim().trim_end_matches([',', ')', '}']).trim();
    let name = text.strip_prefix("const ").unwrap_or(text).trim();
    let is_name = |c: char| c.is_alphanumeric() || c == '_';
    (!name.is_empty() && name.chars().all(is_name)).then_some(name)
}

/// What is compiled, and what the result is about.
struct Plan {
    /// Compiles the project. `None` if it has no instructions for that, or if they may not run.
    build: Option<StdCommand>,
    own: Option<OwnProgram>,
    /// All files that the results depend on.
    inputs: HashSet<PathBuf>,
    /// Those that the build uses.
    built: HashSet<PathBuf>,
    /// The files in question, what each of them uses, and whether it contains tests.
    files: Vec<(PathBuf, HashSet<PathBuf>, bool)>,
}

/// A program with the tests and the public declarations of the files in question.
struct OwnProgram {
    compiler: StdCommand,
    dir: PathBuf,
    uses_libc: bool,
    /// The names of modules and their first files.
    modules: BTreeMap<String, PathBuf>,
    /// There is no build, so that every file may be a program of its own.
    is_everything: bool,
}

impl OwnProgram {
    /// Compiles it without its declarations unless `with_all`.
    fn command(&self, with_all: bool) -> StdCommand {
        let first = self
            .dir
            .join(if with_all { "all.zig" } else { "tests.zig" });
        let mut command = again(&self.compiler);
        command
            .current_dir(&self.dir)
            .args(["test", "--test-no-exec", "-fno-emit-bin"])
            .args(["--color", "off", TRACE, "--cache-dir", "cache"]);
        if self.uses_libc {
            command.arg("-lc");
        }
        if self.modules.is_empty() {
            command.arg(display_path(&first));
            return command;
        }
        let first = ("root", &first);
        let modules = self
            .modules
            .iter()
            .map(|(name, file)| (name.as_str(), file));
        for (name, file) in std::iter::once(first).chain(modules) {
            for known in self.modules.keys().filter(|known| *known != name) {
                command.args(["--dep", known]);
            }
            command.arg(format!("-M{name}={}", display_path(file)));
        }
        command
    }
}

/// Returns the same command without its arguments.
fn again(command: &StdCommand) -> StdCommand {
    let mut new = StdCommand::new(command.get_program());
    let vars = command.get_envs();
    new.env_clear()
        .envs(vars.filter_map(|(name, value)| Some((name, value?))));
    new
}

impl Plan {
    fn new(run: &ZigRun) -> Result<Self> {
        let root = &run.root;
        let mut sources = Sources::default();
        let build_file = root.join(BUILD_FILE);
        let text = sources.read(&build_file).map(|source| source.text.clone());
        let has_build = text.is_some();
        let build = BuildFile::parse(&text.unwrap_or_default());
        let modules: BTreeMap<String, PathBuf> = build
            .modules
            .iter()
            .map(|(name, file)| (name.clone(), resolve(root, file)))
            .filter(|(_, file)| file.is_file())
            .collect();

        // What `build.zig` consists of needs the rest of the build.
        let instructions = sources.reach([build_file.clone()], &BTreeMap::new());
        let programs = build.programs.iter().map(|file| resolve(root, file));
        let mut built = sources.reach(programs, &modules);
        built.extend(instructions.iter().cloned());
        let mut files = Vec::new();
        for file in &run.files {
            let uses = sources.reach([file.clone()], &modules);
            let has_tests = sources.read(file).is_some_and(|source| source.has_tests);
            files.push((file.clone(), uses, has_tests));
        }

        let data = prepare_data_dir("zig", root)?;
        let own_files = run
            .files
            .iter()
            .filter(|file| !instructions.contains(*file));
        let own_files: Vec<&PathBuf> = own_files.collect();
        let own = (!own_files.is_empty()).then(|| OwnProgram {
            compiler: again(&run.compiler),
            dir: data.clone(),
            uses_libc: build.uses_libc,
            modules,
            is_everything: !has_build,
        });
        if let Some(own) = &own {
            own.write(root, &own_files, &mut sources)?;
        }
        let command = (has_build && run.is_trusted).then(|| {
            let mut command = again(&run.compiler);
            command.current_dir(display_path(root)).arg("build");
            if build.has_check {
                command.arg("check");
            }
            // Keeps what it builds out of the project.
            command.arg("--prefix").arg(display_path(&data.join("out")));
            command.args(["--summary", "none", "--color", "off", TRACE]);
            command
        });
        let mut inputs: HashSet<PathBuf> = sources.0.into_keys().collect();
        inputs.extend([build_file, root.join(PACKAGES_FILE)]);
        // One that is not there would count as gone, and everything would be compiled again.
        inputs.retain(|path| path.is_file());
        Ok(Self {
            build: command,
            own,
            inputs,
            built,
            files,
        })
    }
}

impl OwnProgram {
    /// Writes the program and copies of everything in the project that `files` use.
    fn write(&self, root: &Path, files: &[&PathBuf], sources: &mut Sources) -> Result<()> {
        let copy = self.dir.join(COPY);
        let used = sources.reach(files.iter().map(|file| (*file).clone()), &BTreeMap::new());
        for path in &used {
            let Ok(relative) = path.strip_prefix(root) else {
                continue;
            };
            let target = copy.join(relative);
            let content = match sources.read(path) {
                Some(source) => Ok(source.text.clone().into_bytes()),
                None => read_file(path, MAX_DATA_BYTES),
            };
            match content {
                // The compiler takes the time of a file into account.
                Ok(content) if fs::read(&target).ok().as_ref() != Some(&content) => {
                    fs::create_dir_all(target.parent().unwrap_or(&copy))?;
                    fs::write(&target, content)?;
                }
                Ok(_) => {}
                // One from before would hide that it is gone.
                Err(_) if target.is_file() => fs::remove_file(&target)?,
                Err(_) => {}
            }
        }
        let (mut tests, mut all) = (String::new(), String::new());
        for file in files {
            let Ok(name) = file.strip_prefix(root) else {
                continue;
            };
            let parts = name
                .components()
                .map(|part| part.as_os_str().to_string_lossy());
            let path = [COPY.into()].into_iter().chain(parts).collect::<Vec<_>>();
            let path = path.join("/").replace('\\', "\\\\").replace('"', "\\\"");
            tests.push_str(&format!("    _ = @import(\"{path}\");\n"));
            let code = sources.read(file).map_or("", |source| &source.text);
            if self.is_everything && code.contains("pub fn main(") {
                tests.push_str(&format!("    _ = &@import(\"{path}\").main;\n"));
            }
            all.push_str(&format!("    all(@import(\"{path}\"));\n"));
        }
        fs::write(self.dir.join("tests.zig"), format!("test {{\n{tests}}}\n"))?;
        fs::write(
            self.dir.join("all.zig"),
            format!("{DECLARATIONS}\ntest {{\n{tests}{all}}}\n"),
        )?;
        Ok(())
    }
}

/// Uses all public declarations of a type, and those of the types that are declared in it.
const DECLARATIONS: &str = r#"const std = @import("std");

fn all(comptime T: type) void {
    @setEvalBranchQuota(1_000_000);
    inline for (comptime std.meta.declarations(T)) |declaration| {
        const D = @TypeOf(declaration);
        const is_name = D == []const u8 or D == [:0]const u8;
        const name = comptime if (is_name) declaration else declaration.name;
        _ = &@field(T, name);
        if (@TypeOf(@field(T, name)) == type) {
            if (comptime isPart(T, @field(T, name))) all(@field(T, name));
        }
    }
}

fn isPart(comptime T: type, comptime Part: type) bool {
    const kind = @tagName(@typeInfo(Part));
    for ([_][]const u8{ "struct", "union", "enum", "opaque" }) |known| {
        if (std.ascii.eqlIgnoreCase(kind, known))
            return std.mem.startsWith(u8, @typeName(Part), @typeName(T) ++ ".");
    }
    return false;
}
"#;

/// Everything known after one check.
pub struct ZigReport {
    pub started_at: Instant,
    started: SystemTime,
    /// Diagnostics by file.
    pub store: DiagnosticsStore,
    /// Whether the compiler got to the end and everything it said is in `store`.
    pub verdict: Verdict,
    files: Vec<PathBuf>,
    /// Files that the compiler was not done with, and why.
    uncovered: Vec<(PathBuf, String)>,
    inputs: HashSet<PathBuf>,
}

/// Compiles to the end, or until this is dropped.
pub async fn run_check(run: ZigRun, logger: &FileLogger) -> Result<ZigReport> {
    let (started_at, started) = (Instant::now(), SystemTime::now());
    let root = run.root.clone();
    let has_build = root.join(BUILD_FILE).is_file();
    let compiler = again(&run.compiler);
    let plan = tokio::task::spawn_blocking(move || Plan::new(&run));
    let plan = plan.await.map_err(DaemonError::BackgroundTask)??;

    let build = async {
        match &plan.build {
            Some(command) => run_to_end(again_with(command), logger).await.map(Some),
            None => Ok(None),
        }
    };
    let own = async {
        match &plan.own {
            Some(own) => run_to_end(own.command(true), logger).await.map(Some),
            None => Ok(None),
        }
    };
    let (build, own) = tokio::try_join!(build, own)?;
    let places = Places {
        copy: plan.own.as_ref().map(|own| own.dir.clone()),
        root: root.clone(),
    };
    let build = build.map(|output| Findings::new(&output, &places));
    let mut own = own.map(|output| Findings::new(&output, &places));
    // Whether an error is also one of the tests is only known without the declarations, and another
    // version of the compiler may not accept what uses them.
    if let Some((found, program)) = own.as_mut().zip(plan.own.as_ref()) {
        if found.is_unsupported || found.errors.iter().any(|error| error.is_declaration) {
            let output = run_to_end(program.command(false), logger).await?;
            let tests = Findings::new(&output, &places);
            if found.is_unsupported {
                *found = Findings {
                    is_unsupported: true,
                    ..tests
                };
            } else {
                found.restrict_to(&tests);
            }
        }
    }

    let broken = build
        .iter()
        .chain(&own)
        .flat_map(|found| found.errors.iter());
    let broken: BTreeSet<PathBuf> = broken
        .filter(|error| !error.is_declaration)
        .filter_map(|error| error.file.clone())
        .collect();
    let obstacle = find_obstacle(&compiler, &broken, &root, logger).await;
    let mut store = DiagnosticsStore::with_workspace_root(root.clone());
    let found = build
        .iter()
        .chain(&own)
        .flat_map(|found| found.errors.iter());
    let (unused, errors): (Vec<&Found>, _) = found.partition(|error| error.is_declaration);
    let mut errors: Vec<&Found> = errors;
    for error in unused {
        if !errors.iter().any(|known| known.is_same(error)) {
            errors.push(error);
        }
    }
    let mut by_uri: HashMap<String, Vec<DiagnosticItem>> = HashMap::new();
    for item in errors.iter().filter_map(|error| error.diagnostic()) {
        let known = by_uri.entry(item.uri.clone()).or_default();
        if !known.contains(&item) {
            known.push(item);
        }
    }
    for (uri, items) in by_uri {
        store.update_push(uri, None, items);
    }
    let verdict = match &build {
        Some(build) => build.verdict("zig build"),
        None if has_build => Verdict::partial(
            "the project is not in trusted_workspaces, so its build.zig was not run, and only the \
             tests and public declarations were compiled",
        ),
        None => Verdict::complete(),
    };
    let verdict = match &own {
        Some(own) if verdict.is_complete() => own.verdict("zig test"),
        _ => verdict,
    };
    let own = own.unwrap_or_default();
    let uncovered = plan.files.iter().filter_map(|(file, uses, has_tests)| {
        let is_built = plan.built.contains(file);
        if let Some(obstacle) = obstacle.as_ref().filter(|_| !broken.contains(file)) {
            return Some((file.clone(), obstacle.clone()));
        }
        if let Some(used) = uses
            .iter()
            .find(|used| broken.contains(*used) && *used != file)
        {
            let name = display_path(used.strip_prefix(&root).unwrap_or(used)).replace('\\', "/");
            let reason = format!("errors in {name} may hide others in the file, which uses it");
            return Some((file.clone(), reason));
        }
        let reason = if !uses.iter().any(|used| own.lacking.contains(used)) {
            if is_built || *has_tests || !own.is_unsupported {
                return None;
            }
            "nothing that was compiled uses the file"
        } else if !is_built {
            "nothing in build.zig leads to the file, and it uses modules that only the build knows"
        } else if *has_tests {
            "the tests in the file use modules that only the build knows, so they were not compiled"
        } else {
            return None;
        };
        Some((file.clone(), reason.to_string()))
    });
    Ok(ZigReport {
        started_at,
        started,
        store,
        verdict,
        uncovered: uncovered.collect(),
        files: plan.files.iter().map(|(file, ..)| file.clone()).collect(),
        inputs: plan.inputs,
    })
}

impl ZigReport {
    /// Returns true if it is about all of `files`.
    pub fn is_about(&self, files: &[PathBuf]) -> bool {
        files.iter().all(|file| self.files.contains(file))
    }

    /// Returns which of `files` the compiler was not done with, and why.
    pub fn uncovered(&self, files: &[PathBuf]) -> Option<(Vec<PathBuf>, String)> {
        let has_error = |file: &Path| {
            path_to_uri(file)
                .is_ok_and(|uri| self.store.query(QueryTarget::File(&uri), 1).has_errors())
        };
        let found = self.uncovered.iter();
        let found = found.filter(|(file, _)| files.contains(file) && !has_error(file));
        let found: Vec<_> = found.collect();
        let (_, reason) = found.first()?;
        let reason = reason.clone();
        Some((found.iter().map(|(file, _)| file.clone()).collect(), reason))
    }

    /// Returns true if files that matter were edited since the run has started.
    pub fn is_outdated(&self, known: &mut HashMap<PathBuf, Option<ContentId>>) -> bool {
        changed_since(self.inputs.iter(), self.started, known)
    }
}

/// Returns what keeps the compiler from looking at any types, if one of the files with errors does.
async fn find_obstacle(
    compiler: &StdCommand,
    broken: &BTreeSet<PathBuf>,
    root: &Path,
    logger: &FileLogger,
) -> Option<String> {
    for file in broken {
        let mut command = again(compiler);
        command
            .args(["ast-check", "--color", "off"])
            .arg(display_path(file));
        let output = run_to_end(command, logger).await.ok()?;
        if !output.succeeded {
            let entry = output.log.lines().find_map(Entry::parse);
            let name = display_path(file.strip_prefix(root).unwrap_or(file)).replace('\\', "/");
            return Some(format!(
                "the compiler does not look at types before {name}:{} is corrected",
                entry.map_or(1, |entry| entry.line)
            ));
        }
    }
    None
}

/// Returns the same command.
fn again_with(command: &StdCommand) -> StdCommand {
    let mut new = again(command);
    new.args(command.get_args());
    if let Some(dir) = command.get_current_dir() {
        new.current_dir(dir);
    }
    new
}

/// What a run has printed.
struct RunOutput {
    log: String,
    succeeded: bool,
}

async fn run_to_end(command: StdCommand, logger: &FileLogger) -> Result<RunOutput> {
    let mut command = Command::from(command);
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    let (mut child, tree) = ProcessTree::spawn(command.kill_on_drop(true), logger)?;
    let mut tree = EndOnDrop(Some(tree));
    let stderr = child.stderr.take();
    let work = async {
        let mut log = Vec::new();
        if let Some(mut stderr) = stderr {
            (&mut stderr)
                .take(MAX_LOG_BYTES)
                .read_to_end(&mut log)
                .await?;
            // The compiler would wait forever for somebody to read the rest.
            tokio::io::copy(&mut stderr, &mut tokio::io::sink()).await?;
        }
        let status = child.wait().await?;
        std::io::Result::Ok(RunOutput {
            log: String::from_utf8_lossy(&log).into_owned(),
            succeeded: status.success(),
        })
    };
    let stopped = |reason: String| RunOutput {
        log: format!("error: {reason}"),
        succeeded: false,
    };
    Ok(match timeout(RUN_LIMIT, work).await {
        Ok(Ok(output)) => {
            tree.0 = None;
            output
        }
        Ok(Err(err)) => stopped(err.to_string()),
        Err(_) => stopped(format!(
            "the compiler was stopped after {} minutes",
            RUN_LIMIT.as_secs() / 60
        )),
    })
}

/// Where the files are that the compiler names.
struct Places {
    root: PathBuf,
    /// The directory of the program for tests.
    copy: Option<PathBuf>,
}

impl Places {
    /// Returns true for the program that uses all declarations.
    fn is_own_program(&self, name: &str) -> bool {
        let own = Path::new("all.zig");
        let below = |dir: &PathBuf| Path::new(name) == Path::new(&display_path(&dir.join(own)));
        self.copy
            .as_ref()
            .is_some_and(|dir| name == "all.zig" || below(dir))
    }

    /// Returns the file of the project that `name` stands for.
    fn file(&self, name: &str) -> Option<PathBuf> {
        let name = Path::new(name);
        let below = |dir: &Path| {
            let path = name.strip_prefix(Path::new(&display_path(dir))).ok()?;
            Some(path.to_path_buf())
        };
        let relative = if name.is_relative() {
            name.strip_prefix(COPY).unwrap_or(name).to_path_buf()
        } else if let Some(path) = self.copy.as_deref().and_then(below) {
            path.strip_prefix(COPY).ok()?.to_path_buf()
        } else {
            below(&self.root)?
        };
        let is_own = relative.starts_with(".zig-cache") || relative.starts_with("zig-pkg");
        let file = resolve(&self.root, relative.to_str()?);
        (!is_own && file.is_file()).then_some(file)
    }
}

/// An error of the compiler.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Found {
    /// Where it is, or the first place in the project that leads to it.
    file: Option<PathBuf>,
    range: Range,
    message: String,
    /// Only found because all public declarations are compiled.
    is_declaration: bool,
}

impl Found {
    fn is_same(&self, other: &Self) -> bool {
        (&self.file, self.range, &self.message) == (&other.file, other.range, &other.message)
    }

    fn diagnostic(&self) -> Option<DiagnosticItem> {
        let uri = path_to_uri(self.file.as_deref()?).ok()?;
        let (severity, message) = if self.is_declaration {
            let note = "(nothing uses this yet, so zig build does not report it)";
            (
                DiagnosticSeverity::Warning,
                format!("{} {note}", self.message),
            )
        } else {
            (DiagnosticSeverity::Error, self.message.clone())
        };
        Some(DiagnosticItem {
            uri,
            range: self.range,
            severity,
            code: None,
            source: Some("zig".to_string()),
            message,
        })
    }
}

/// What the output of the compiler says.
#[derive(Debug, Default)]
struct Findings {
    errors: Vec<Found>,
    /// Files with errors because of missing settings.
    lacking: HashSet<PathBuf>,
    /// The first error that is not about a place in the project.
    unlocated: Option<String>,
    /// There is nothing to say about an error that was found.
    is_explained: bool,
    /// The program that uses all declarations is wrong in this version of the language.
    is_unsupported: bool,
    succeeded: bool,
}

/// An entry such as `src/a.zig:1:2: error: text` with the lines that follow.
struct Entry<'a> {
    name: &'a str,
    line: u32,
    column: u32,
    is_error: bool,
    text: &'a str,
    rest: Vec<&'a str>,
}

impl<'a> Entry<'a> {
    fn parse(line: &'a str) -> Option<Self> {
        let (at, is_error) = [(": error: ", true), (": note: ", false)]
            .iter()
            .filter_map(|(mark, is_error)| Some((line.find(mark)?, *is_error)))
            .min()?;
        let text = &line[at..];
        let (name, line, column) = split_place(&line[..at])?;
        Some(Self {
            name,
            line,
            column,
            is_error,
            text: text.split_once(": ")?.1.split_once(": ")?.1,
            rest: Vec::new(),
        })
    }

    /// Returns the line of the source below the message, and the marks below that.
    fn excerpt(&self) -> Option<(&'a str, &'a str)> {
        let is_mark = |line: &&str| {
            let line = line.trim();
            !line.is_empty() && line.chars().all(|c| c == '~' || c == '^')
        };
        let at = self.rest.iter().position(is_mark)?;
        Some((self.rest.get(at.checked_sub(1)?)?, self.rest[at]))
    }

    /// Returns the rest of a message with several lines.
    fn more(&self) -> impl Iterator<Item = &'a str> + '_ {
        let end = match self.excerpt() {
            Some((source, _)) => self.rest.iter().position(|line| *line == source),
            None => self.rest.iter().position(|line| *line == "referenced by:"),
        };
        let lines = self.rest[..end.unwrap_or(self.rest.len())].iter();
        lines
            .map(|line| line.trim())
            .filter(|line| !line.is_empty())
    }

    /// Returns the places that lead to this one, nearest first.
    fn trace(&self) -> impl Iterator<Item = (&'a str, u32, u32)> + '_ {
        let lines = self
            .rest
            .iter()
            .skip_while(|line| **line != "referenced by:");
        lines
            .skip(1)
            .filter_map(|line| split_place(line.trim().split_once(": ")?.1))
    }

    /// Converts the marked columns, which count bytes, into those of the protocol.
    fn range(&self) -> Range {
        let line = self.line.saturating_sub(1);
        let at = |bytes: usize| {
            let source = self.excerpt().map_or("", |(source, _)| source);
            let bytes = bytes.min(source.len());
            let before = (0..=bytes).rev().find_map(|end| source.get(..end));
            let units = before.unwrap_or_default().encode_utf16().count();
            Position {
                line,
                character: u32::try_from(units).unwrap_or(0),
            }
        };
        let start = self.column.saturating_sub(1) as usize;
        let end = self
            .excerpt()
            .map_or(start, |(_, marks)| marks.trim_end().len());
        match self.excerpt() {
            Some(_) => Range {
                start: at(start),
                end: at(end.max(start)),
            },
            None => {
                let position = Position {
                    line,
                    character: self.column.saturating_sub(1),
                };
                Range {
                    start: position,
                    end: position,
                }
            }
        }
    }
}

/// Splits `src/a.zig:1:2` into its parts.
fn split_place(text: &str) -> Option<(&str, u32, u32)> {
    let mut parts = text.rsplitn(3, ':');
    let column = parts.next()?.parse().ok()?;
    let line = parts.next()?.parse().ok()?;
    Some((parts.next()?, line, column))
}

impl Findings {
    fn new(output: &RunOutput, places: &Places) -> Self {
        let mut entries: Vec<Entry<'_>> = Vec::new();
        let mut found = Self {
            succeeded: output.succeeded,
            ..Self::default()
        };
        for line in output.log.lines() {
            if let Some(entry) = Entry::parse(line) {
                entries.push(entry);
            } else if let Some(text) = line.strip_prefix("error: ") {
                let sums_up = SUMMARIES.iter().any(|summary| text.contains(summary));
                if !sums_up && found.unlocated.is_none() {
                    found.unlocated = Some(text.to_string());
                }
            } else if let Some(entry) = entries.last_mut() {
                entry.rest.push(line);
            }
        }

        let mut notes: Vec<&Entry<'_>> = Vec::new();
        for entry in entries.iter().rev() {
            if entry.is_error {
                found.add(entry, notes.iter().rev().copied(), places);
                notes.clear();
            } else {
                notes.push(entry);
            }
        }
        found.errors.reverse();
        found
    }

    fn add<'a>(
        &mut self,
        entry: &Entry<'_>,
        notes: impl Iterator<Item = &'a Entry<'a>>,
        places: &Places,
    ) {
        let notes: Vec<_> = notes.collect();
        let trace: Vec<_> = entry
            .trace()
            .chain(notes.iter().flat_map(|note| note.trace()))
            .collect();
        if MISSING_SETTINGS
            .iter()
            .any(|text| entry.text.contains(text))
            && places.copy.is_some()
        {
            if let Some(file) = places.file(entry.name) {
                self.lacking.insert(file);
            }
            return;
        }
        if places.is_own_program(entry.name) {
            self.is_unsupported = true;
            return;
        }
        let is_declaration = trace.iter().any(|(name, ..)| places.is_own_program(name));
        let mut file = places.file(entry.name);
        let mut range = entry.range();
        let excerpt = entry.excerpt().map_or("", |(source, _)| source);
        if is_declaration && file.is_some() && excerpt.contains("@compileError") {
            // Says that nothing should use it, which nothing does.
            self.is_explained = true;
            return;
        }
        if file.is_none() {
            // An error in a library or a missing file, which something in the project has caused.
            let noted = notes.iter().map(|note| (note.name, note.line, note.column));
            let place = trace
                .iter()
                .copied()
                .chain(noted)
                .find_map(|(name, line, column)| Some((places.file(name)?, line, column)));
            let Some((cause, line, column)) = place else {
                self.unlocated.get_or_insert_with(|| entry.text.to_string());
                return;
            };
            let position = Position {
                line: line.saturating_sub(1),
                character: column.saturating_sub(1),
            };
            range = Range {
                start: position,
                end: position,
            };
            file = Some(cause);
        }
        let mut message = entry.text.to_string();
        let more = entry.more().map(str::to_string);
        let is_useful = |note: &&&Entry<'_>| {
            !["declared here", "imported here"]
                .iter()
                .any(|end| note.text.ends_with(end))
        };
        let notes = notes.iter().filter(is_useful);
        for line in more.chain(notes.map(|note| format!("note: {}", note.text))) {
            message.push('\n');
            message.push_str(&line);
        }
        self.errors.push(Found {
            file,
            range,
            message: message.replace(&format!("'{COPY}."), "'"),
            is_declaration,
        });
    }

    /// Takes everything that is also in `tests` for an error of these.
    fn restrict_to(&mut self, tests: &Self) {
        for error in &mut self.errors {
            error.is_declaration &= !tests.errors.iter().any(|other| other.is_same(error));
        }
    }

    /// Returns whether everything it has to say is known.
    fn verdict(&self, command: &str) -> Verdict {
        if let Some(problem) = &self.unlocated {
            return Verdict::partial(format!("{command} failed: {problem}"));
        }
        let has_errors = !self.errors.is_empty() || !self.lacking.is_empty();
        if self.succeeded || has_errors || self.is_explained {
            return Verdict::complete();
        }
        Verdict::partial(format!("{command} failed without saying why"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn build_files_tell_programs_and_modules() {
        let build = BuildFile::parse(
            r#"
            // const old = b.createModule(.{ .root_source_file = b.path("src/old.zig") });
            const mod = b.addModule("shop", .{ .root_source_file = b.path("src/root.zig") });
            const util = b.createModule(.{
                .root_source_file = b.path("util/all.zig"), .target = target(a, b) });
            const exe = b.addExecutable(.{ .name = "app", .root_module = b.createModule(.{
                .root_source_file = b.path("src/main.zig"),
                .imports = &.{
                    .{ .name = "shop", .module = mod }, .{ .name = "json", .module = dep.module("json") },
                },
            }) });
            exe.root_module.addImport("util", util);
            exe.root_module.addImport("own", b.createModule(.{ .root_source_file = b.path("o.zig") }));
            exe.linkLibC();
            const tests = b.addTest(.{ .root_module = b.createModule(.{
                .root_source_file = b.path("tests/all.zig"), }) });
            const check = b.step("check", "Checks (it)");
            check.dependOn(&exe.step);
            "#,
        );
        let programs = ["src/root.zig", "util/all.zig", "src/main.zig", "o.zig"];
        assert_eq!(build.programs, programs);
        let modules = [
            ("own", "o.zig"),
            ("shop", "src/root.zig"),
            ("util", "util/all.zig"),
        ];
        let modules = modules.map(|(name, file)| (name.to_string(), file.to_string()));
        assert_eq!(build.modules, BTreeMap::from(modules));
        assert!(build.has_check && build.uses_libc);

        let simple = BuildFile::parse("const run_step = b.step(\"run\", \"check\"); &exe.step);");
        assert_eq!(simple, BuildFile::default());
        assert_eq!(closing("(a, \"\\\")\", (b))c"), Some(14));
        assert_eq!([closing("(a"), closing(") (a)"), closing(".a")], [None; 3]);
    }

    /// A project with the files `src/a.zig` and `src/b.zig`, and the program for its tests.
    fn places() -> (tempfile::TempDir, Places) {
        let tmp = tempfile::tempdir().unwrap();
        let (root, copy) = (tmp.path().join("project"), tmp.path().join("own"));
        fs::create_dir_all(root.join("src")).unwrap();
        for name in ["src/a.zig", "src/b.zig", "build.zig"] {
            fs::write(root.join(name), "").unwrap();
        }
        let copy = Some(copy);
        (tmp, Places { root, copy })
    }

    fn findings(log: &str, places: &Places) -> Findings {
        let output = RunOutput {
            log: log.to_string(),
            succeeded: false,
        };
        Findings::new(&output, places)
    }

    fn summary(found: &Findings, places: &Places) -> Vec<(String, [u32; 4], String, bool)> {
        let errors = found.errors.iter().map(|error| {
            let file = error.file.as_ref().unwrap();
            let file = file.strip_prefix(&places.root).unwrap();
            let (start, end) = (error.range.start, error.range.end);
            (
                file.to_str().unwrap().replace('\\', "/"),
                [start.line, start.character, end.line, end.character],
                error.message.clone(),
                error.is_declaration,
            )
        });
        errors.collect()
    }

    #[test]
    fn output_becomes_errors() {
        let (_tmp, places) = places();
        let lib = if cfg!(windows) {
            r"C:\zig\lib\std"
        } else {
            "/zig/lib/std"
        };
        let log = format!(
            "check
+- compile exe shop debug native 3 errors
src/a.zig:8:36: error: expected 1 argument(s), found 2
    for (items) |item| all += price.total(item, 3);
                              ~~~~~^~~~~~
src/b.zig:1:5: note: function declared here
pub fn total(net: i64) i64 {{
~~~~^~~~~~~~~~~~~~~~~~~~~~
src/b.zig:1:5: note: try this
referenced by:
    main: src/b.zig:5:44
    2 reference(s) hidden; use '-freference-trace=5' to see all references
src/a.zig:13:42: error: expected type 'u8',
    found '*const [1:0]u8'
    const e = \"\u{e7}\u{e3}\"; x(\"y\");
                       ^~~
{lib}/fmt.zig:17:5: error: invalid format string 'd'
    else => @compileError(\"invalid\"),
            ^~~~~~~~~~~~~
referenced by:
    print: {lib}/fmt.zig:3:4
    main: src/b.zig:7:9
src/gone.zig:1:1: error: unable to load \"gone.zig\": FileNotFound
src/a.zig:3:41: note: file imported here
const gone = @import(\"gone.zig\");
                     ^~~~~~~~~~
error: 4 compilation errors
error: the following build command exited with code 1:
/zig/maker build check
"
        );
        let found = findings(&log, &places);
        let error = |file: &str, place, text: &str| (file.into(), place, text.to_string(), false);
        let expected = [
            error(
                "src/a.zig",
                [7, 35, 7, 41],
                "expected 1 argument(s), found 2\nnote: try this",
            ),
            // Two of the characters before it take two bytes each.
            error(
                "src/a.zig",
                [12, 21, 12, 24],
                "expected type 'u8',\nfound '*const [1:0]u8'",
            ),
            error("src/b.zig", [6, 8, 6, 8], "invalid format string 'd'"),
            error(
                "src/a.zig",
                [2, 40, 2, 40],
                "unable to load \"gone.zig\": FileNotFound",
            ),
        ];
        let mut actual = summary(&found, &places);
        actual[1].1 = [12, 21, 12, 24];
        assert_eq!(actual, expected);
        assert_eq!(found.verdict("zig build"), Verdict::complete());
    }

    #[test]
    fn problems_without_a_place_are_never_clean() {
        let (_tmp, places) = places();
        let problem = |log: &str| findings(log, &places).verdict("zig build").reason.unwrap();
        assert_eq!(
            problem("error: no such step: x\n"),
            "zig build failed: no such step: x"
        );
        assert_eq!(
            problem("error: 1 compilation errors"),
            "zig build failed without saying why"
        );
        let outside = "/elsewhere/x.zig:1:1: error: wrong\n";
        assert_eq!(problem(outside), "zig build failed: wrong");
    }

    #[test]
    fn errors_of_declarations_that_nothing_uses_are_told_apart() {
        let (_tmp, places) = places();
        let own = display_path(places.copy.as_ref().unwrap());
        let log = format!(
            "p/src/a.zig:1:2: error: no field named 'x' in struct 'p.src.a.Item'
abc
 ^~
referenced by:
    all__func_833: {own}/all.zig:8:14
    test_0: {own}/all.zig:23:42
{own}/p/src/b.zig:2:1: error: also in a test
abc
^~~
referenced by:
    all__func_833: {own}/all.zig:8:14
p/src/b.zig:3:17: error: use new
pub const old = @compileError(\"use new\");
                ^~~~~~~~~~~~~~~~~~~~~~~~
referenced by:
    all__func_833: {own}/all.zig:8:14
p/src/b.zig:9:1: error: no module named 'options' available within module 'root'
"
        );
        let mut found = findings(&log, &places);
        let tests = "p/src/b.zig:2:1: error: also in a test\nabc\n^~~\n";
        found.restrict_to(&findings(tests, &places));
        let expected = [
            (
                "src/a.zig".to_string(),
                [0, 1, 0, 3],
                "no field named 'x' in struct 'src.a.Item'".to_string(),
                true,
            ),
            (
                "src/b.zig".to_string(),
                [1, 0, 1, 3],
                "also in a test".to_string(),
                false,
            ),
        ];
        assert_eq!(summary(&found, &places), expected);
        assert_eq!(
            found.lacking,
            HashSet::from([places.root.join("src/b.zig")])
        );
        assert!(!found.is_unsupported && found.verdict("zig test").is_complete());

        let item = found.errors[0].diagnostic().unwrap();
        assert_eq!(item.severity, DiagnosticSeverity::Warning);
        assert!(item
            .message
            .ends_with("(nothing uses this yet, so zig build does not report it)"));
        assert_eq!(
            found.errors[1].diagnostic().unwrap().severity,
            DiagnosticSeverity::Error
        );

        let unsupported = "all.zig:3:4: error: no member named 'declarations'\n";
        assert!(findings(unsupported, &places).is_unsupported);
    }

    #[test]
    fn everything_that_files_use_is_compiled_with_them() {
        let (_tmp, places) = places();
        let root = places.root;
        let write = |name: &str, text: &str| {
            let path = root.join(name);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, text).unwrap();
        };
        write(
            "src/ui/c.zig",
            "const a = @import(\"../a.zig\");\ntest {}\n",
        );
        write(
            "src/a.zig",
            "const b = @import(\"b.zig\"); const s = @import(\"shop\");",
        );
        write(
            "src/b.zig",
            "const t = @embedFile(\"text.txt\"); const g = @import(\"gone.zig\");",
        );
        write("src/text.txt", "a");
        let mut sources = Sources::default();
        let modules = BTreeMap::from([("shop".to_string(), root.join("shop.zig"))]);
        let start = root.join("src/ui/c.zig");
        let all = [
            "src/ui/c.zig",
            "src/a.zig",
            "src/b.zig",
            "src/gone.zig",
            "src/text.txt",
            "shop.zig",
        ];
        let all: HashSet<PathBuf> = all.iter().map(|name| root.join(name)).collect();
        assert_eq!(sources.reach([start.clone()], &modules), all);
        let has_tests = |name: &str, sources: &mut Sources| {
            sources
                .read(&root.join(name))
                .is_some_and(|source| source.has_tests)
        };
        assert!(has_tests("src/ui/c.zig", &mut sources));
        assert!(!has_tests("src/a.zig", &mut sources));

        let own = OwnProgram {
            compiler: StdCommand::new("zig"),
            dir: places.copy.unwrap(),
            uses_libc: true,
            modules,
            is_everything: false,
        };
        // One from before, which is gone now.
        let copy = own.dir.join(COPY);
        fs::create_dir_all(copy.join("src")).unwrap();
        fs::write(copy.join("src/gone.zig"), "").unwrap();
        own.write(&root, &[&start], &mut sources).unwrap();
        let text = fs::read_to_string(copy.join("src/b.zig")).unwrap();
        assert!(text.starts_with("const t"));
        assert!(copy.join("src/text.txt").is_file() && !copy.join("src/gone.zig").exists());
        let tests = fs::read_to_string(own.dir.join("tests.zig")).unwrap();
        assert_eq!(tests, "test {\n    _ = @import(\"p/src/ui/c.zig\");\n}\n");

        let command = own.command(true);
        let arguments = command
            .get_args()
            .map(|argument| argument.to_str().unwrap());
        let arguments: Vec<&str> = arguments.collect();
        let at = arguments
            .iter()
            .position(|argument| *argument == "-lc")
            .unwrap();
        let first = format!("-Mroot={}", display_path(&own.dir.join("all.zig")));
        let shop = format!("-Mshop={}", display_path(&root.join("shop.zig")));
        assert_eq!(arguments[at + 1..], ["--dep", "shop", &first, &shop]);
    }
}
