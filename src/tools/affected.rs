//! Finds the tests that a change can break, and runs only those.
//!
//! These are the tests that directly or indirectly import a changed file, see
//! [`crate::tools::dependents`]. Tests are programs of the project, so they only run if the user
//! trusts it. For any other project, the report contains the command.

use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant, SystemTime};

use serde::Serialize;
use serde_json::Value;
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::Command;
use tokio::task::spawn_blocking;
use tokio::time::timeout;
use toml_edit::DocumentMut;

use crate::daemon::files::read_text_within;
use crate::daemon::logger::{default_log_dir, FileLogger};
use crate::daemon::registry::{load_user_config, tool_command, GlobalConfig, SearchPath};
use crate::daemon::root::{
    cargo_workspace_root, confine_path_in_workspace, resolve_workspace_root, Language,
};
use crate::daemon::trust::WorkspaceTrust;
use crate::error::{CallwakeError, Result};
use crate::ipc::processes::ProcessTree;
use crate::lsp::uri::display_path;
use crate::tools::build_tests::{
    gradle_failures, is_java_test, java_test, CmakeBuild, CmakeBuilds, JavaTest,
};
use crate::tools::check::describe_files;
use crate::tools::dependents::{c_includes, find_users_at_run, project_dir, History};
use crate::tools::format_path_display;
use crate::tools::path_filter::is_test_file;
use crate::tools::script_tests;
use crate::tools::sources::collect_source_files;

/// Time for all tests of a call. Unlike checks, they may take long, which clients that ask for the
/// progress of a call know about.
const RUN_LIMIT: Duration = Duration::from_secs(110);

/// More files than this are not named one by one. All tests of the project run instead.
const MAX_NAMED_FILES: usize = 150;

/// Output kept of each stream. The end is the part that says what went wrong.
const MAX_OUTPUT_BYTES: usize = 512 * 1024;

/// What is shown of the output of failed tests.
const MAX_SHOWN_LINES: usize = 120;
const MAX_SHOWN_CHARS: usize = 6_000;
const MAX_LINE_CHARS: usize = 400;

/// Test files listed in a report.
const MAX_LISTED: usize = 30;

/// Commands with the same result that are listed in a report.
const MAX_ALIKE: usize = 3;

/// A program that runs tests of JavaScript and TypeScript.
struct ScriptRunner {
    name: &'static str,
    args: &'static [&'static str],
    /// It is installed in the project, and `npx` starts it.
    is_package: bool,
}

/// Runners in the order in which they are looked for. A project may have several for a while, when it
/// moves from one of the later ones to one of the first.
const SCRIPT_RUNNERS: [ScriptRunner; 5] = [
    ScriptRunner {
        name: "vitest",
        args: &["run"],
        is_package: true,
    },
    ScriptRunner {
        name: "jest",
        args: &["--runTestsByPath"],
        is_package: true,
    },
    ScriptRunner {
        name: "mocha",
        args: &[],
        is_package: true,
    },
    ScriptRunner {
        name: "bun",
        args: &["test"],
        is_package: false,
    },
    ScriptRunner {
        name: "node",
        args: &["--test"],
        is_package: false,
    },
];

/// The tests that a change can break.
#[derive(Debug, Default, Serialize)]
pub struct AffectedTests {
    /// The files that were asked about.
    pub changed: Vec<String>,
    /// Files with tests that depend on them, the closest first.
    pub test_files: Vec<String>,
    /// Commands that together run all of these tests.
    pub runs: Vec<TestRun>,
    /// Tests that no command is known for, and other things that are missing here.
    pub notes: Vec<String>,
}

/// One command that runs tests, and its result.
#[derive(Debug, Serialize)]
pub struct TestRun {
    /// Directory to run it in.
    pub dir: String,
    pub command: String,
    pub outcome: TestOutcome,
    /// Why there is no result.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    pub duration_ms: u64,
    /// The failures, or the last lines if there are none.
    pub output: String,
    #[serde(skip)]
    plan: Plan,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TestOutcome {
    Passed,
    Failed,
    NotRun,
}

/// How to run some tests.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct Plan {
    pub(super) dir: PathBuf,
    /// Selects the program among the tools for this language.
    pub(super) program: &'static str,
    is_package: bool,
    args: Vec<String>,
    /// Runs instead of the program, and is a part of the project.
    wrapper: Option<PathBuf>,
    /// Targets of CMake that have to be built before.
    build: Vec<String>,
}

impl Plan {
    pub(super) fn new(dir: &Path, program: &'static str, args: &[&str]) -> Self {
        Self {
            dir: dir.to_path_buf(),
            program,
            is_package: false,
            args: args.iter().map(ToString::to_string).collect(),
            wrapper: None,
            build: Vec::new(),
        }
    }

    /// Returns the arguments with which `cmake` builds what the tests need.
    fn build_args(&self) -> Vec<String> {
        let mut args = vec!["--build".to_string(), ".".to_string()];
        if let Some(at) = self.args.iter().position(|arg| arg == "-C") {
            args.push("--config".to_string());
            args.extend(self.args.get(at + 1).cloned());
        }
        args.push("--target".to_string());
        args.extend(self.build.iter().cloned());
        args
    }

    /// Returns the command for a shell.
    pub(super) fn command_line(&self, targets: &[String]) -> String {
        let launcher = if self.is_package { "npx " } else { "" };
        let quoted = |arg: &String| {
            let is_plain = |c: char| c.is_alphanumeric() || "-_./:=@,".contains(c);
            if arg.chars().all(is_plain) {
                arg.clone()
            } else {
                format!("\"{arg}\"")
            }
        };
        let program = match &self.wrapper {
            Some(wrapper) => {
                let up = self
                    .dir
                    .ancestors()
                    .position(|dir| Some(dir) == wrapper.parent());
                let name = wrapper.file_stem().unwrap_or_default().to_string_lossy();
                match up.unwrap_or_default() {
                    0 => format!("./{name}"),
                    up => format!("{}{name}", "../".repeat(up)),
                }
            }
            None => self.program.to_string(),
        };
        let args: Vec<String> = self.args.iter().chain(targets).map(quoted).collect();
        let command = format!("{launcher}{program} {}", args.join(" "));
        let command = command.trim_end();
        if self.build.is_empty() {
            return command.to_string();
        }
        let build: Vec<String> = self.build_args().iter().map(quoted).collect();
        format!("cmake {} && {command}", build.join(" "))
    }
}

/// Finds the tests that depend on `files`, some of which may be gone, and runs them if `run` is set.
pub async fn execute_tests(files: &[PathBuf], run: bool) -> Result<AffectedTests> {
    let root = resolve_workspace_root(&std::env::current_dir()?)?;
    execute_tests_in(root, files, run).await
}

/// Finds and runs tests like [`execute_tests`], but only looks for them in the directory `root`.
pub(crate) async fn execute_tests_in(
    root: PathBuf,
    files: &[PathBuf],
    run: bool,
) -> Result<AffectedTests> {
    let cwd = std::env::current_dir()?;
    let files = files.to_vec();
    let changed = files.iter();
    let changed = changed.filter_map(|file| confine_maybe_gone(file, &cwd, &root).ok());
    let history = History::of(&root, &changed.collect::<Vec<_>>()).await;
    let history = history.without_guesses();
    let find = move || find_tests(&root, &cwd, &files, &history);
    let mut found = spawn_blocking(find).await.map_err(std::io::Error::from)??;
    if run {
        let global = load_user_config()?;
        let started = Instant::now();
        for test in &mut found.runs {
            let left = RUN_LIMIT.saturating_sub(started.elapsed());
            test.run(&global, left).await;
        }
    }
    Ok(found)
}

fn find_tests(
    root: &Path,
    cwd: &Path,
    files: &[PathBuf],
    history: &History,
) -> Result<AffectedTests> {
    if files.is_empty() {
        return Err(CallwakeError::Protocol(
            "name the files that were changed".to_string(),
        ));
    }
    let mut changed = Vec::new();
    for file in files {
        Language::from_path(file)?;
        changed.push(confine_maybe_gone(file, cwd, root)?);
    }
    let mut causes = changed.clone();
    causes.extend(headers_of(&changed, root));
    let found = find_users_at_run(root, &causes, history);
    let display = |path: &Path| format_path_display(path, Some(cwd));

    let mut tests = AffectedTests {
        changed: changed.iter().map(|file| display(file)).collect(),
        ..AffectedTests::default()
    };
    let mut plans: BTreeMap<Plan, Vec<String>> = BTreeMap::new();
    let mut without_runner = Vec::new();
    let mut lacks_build = false;
    let mut crate_files = Vec::new();
    let mut builds = CmakeBuilds::default();
    let affected = changed.iter().filter(|file| file.is_file());
    for file in affected.chain(&found.files) {
        let Ok(language) = Language::from_path(file) else {
            continue;
        };
        if language == Language::Rust {
            crate_files.push(file);
        }
        if matches!(language, Language::C | Language::Cpp) {
            let Some(build) = builds.of(file, root) else {
                let name = file.file_name().unwrap_or_default().to_string_lossy();
                if is_test_file(&name.to_ascii_lowercase()) {
                    tests.test_files.push(display(file));
                    without_runner.push(display(file));
                    lacks_build = true;
                }
                continue;
            };
            let targets = build.test_targets(file);
            if !targets.is_empty() {
                tests.test_files.push(display(file));
                let names = plans.entry(ctest_plan(build)).or_default();
                names.extend(targets.into_iter().map(str::to_string));
                names.sort();
                names.dedup();
            }
            continue;
        }
        match plan_for(file, language, root) {
            Planned::NoTest => {}
            Planned::NoRunner => {
                tests.test_files.push(display(file));
                without_runner.push(display(file));
            }
            Planned::Run(plan, target) => {
                tests.test_files.push(display(file));
                let targets = plans.entry(plan).or_default();
                if let Some(target) = target.filter(|target| !targets.contains(target)) {
                    targets.push(target);
                }
            }
        }
    }
    let has_tests =
        |file: &&&PathBuf| read_text_within(root, file).is_ok_and(|text| has_rust_tests(&text));
    let mentioned: Vec<String> = crate_files
        .iter()
        .filter(has_tests)
        .map(|file| display(file))
        .collect();
    if !mentioned.is_empty() {
        // The other files only matter to Cargo.
        let others: HashSet<String> = crate_files.iter().map(|file| display(file)).collect();
        let is_shown = |file: &String| !others.contains(file) || mentioned.contains(file);
        tests.test_files.retain(is_shown);
    }
    tests.runs = plans
        .into_iter()
        .map(|(mut plan, mut targets)| {
            if plan.program == "ctest" {
                let build = builds.in_dir(&plan.dir);
                let pattern = build.map(|build| build.pattern(&targets));
                plan.build = std::mem::take(&mut targets);
                targets.extend(["-R".to_string(), pattern.unwrap_or_default()]);
            }
            TestRun::new(plan, targets, cwd)
        })
        .collect();
    if !without_runner.is_empty() {
        tests.notes.push(format!(
            "no command is known for {}",
            shorten_list(&without_runner)
        ));
    }
    if lacks_build {
        let note = "tests in C and C++ need a build directory that CMake has configured";
        tests.notes.push(note.to_string());
    }
    if found.truncated {
        tests
            .notes
            .push("the project has too many files to look at all of them".to_string());
    }
    Ok(tests)
}

/// Returns true if `text` in Rust looks like it has tests, including those in comments.
fn has_rust_tests(text: &str) -> bool {
    let marks = [
        "test]",
        "test(",
        "(test)",
        "[rstest",
        "test_case",
        "proptest!",
        "quickcheck!",
        "/// ```",
        "//! ```",
    ];
    marks.iter().any(|mark| text.contains(mark))
}

/// Returns the headers that tell others about what the `changed` files of C and C++ contain. Tests
/// include these, and not the files themselves.
fn headers_of(changed: &[PathBuf], root: &Path) -> Vec<PathBuf> {
    let is_header = |path: &Path| {
        let extension = path.extension().unwrap_or_default().to_string_lossy();
        extension.starts_with('h') || matches!(&*extension, "inl" | "ipp")
    };
    let mut wanted: Vec<String> = Vec::new();
    for file in changed {
        let language = Language::from_path(file);
        if !matches!(language, Ok(Language::C | Language::Cpp)) || is_header(file) {
            continue;
        }
        let text = read_text_within(root, file).unwrap_or_default();
        let included = c_includes(&text).into_iter().filter_map(|name| {
            let name = Path::new(&name).file_name()?.to_str()?;
            Some(name.to_string())
        });
        let included: Vec<String> = included.collect();
        let is_own = |name: &&String| Path::new(name).file_stem() == file.file_stem();
        let own: Vec<String> = included.iter().filter(is_own).cloned().collect();
        wanted.extend(if own.is_empty() { included } else { own });
    }
    if wanted.is_empty() {
        return Vec::new();
    }
    let mut files = collect_source_files(root, root).files;
    files.retain(|file| {
        let name = file.file_name().unwrap_or_default().to_string_lossy();
        is_header(file) && wanted.iter().any(|wanted| **wanted == *name)
    });
    files
}

fn ctest_plan(build: &CmakeBuild) -> Plan {
    let mut plan = Plan::new(&build.dir, "ctest", &["--output-on-failure"]);
    if build.has_variants {
        plan.args.extend(["-C".to_string(), "Debug".to_string()]);
    }
    plan
}

/// Confines `file` to the workspace, even if it does not exist any more.
fn confine_maybe_gone(file: &Path, cwd: &Path, root: &Path) -> Result<PathBuf> {
    let confined = confine_path_in_workspace(file, cwd, root);
    let (Err(CallwakeError::FileNotFound(_)), Some(name)) = (&confined, file.file_name()) else {
        return confined;
    };
    let dir = file.parent().filter(|dir| !dir.as_os_str().is_empty());
    let dir = confine_path_in_workspace(dir.unwrap_or(Path::new(".")), cwd, root);
    dir.map(|dir| dir.join(name)).or(confined)
}

fn has_extension_in(dir: &Path, extension: &str) -> bool {
    let entries = fs::read_dir(dir).into_iter().flatten().flatten();
    let mut names = entries.map(|entry| PathBuf::from(entry.file_name()));
    names.any(|name| name.extension().is_some_and(|end| end == extension))
}

pub(super) enum Planned {
    /// The file has no tests of its own.
    NoTest,
    NoRunner,
    /// Run this with the given argument, or by itself.
    Run(Plan, Option<String>),
}

impl Planned {
    pub(super) fn run(plan: Plan, target: String) -> Self {
        Self::Run(plan, Some(target))
    }

    pub(super) fn alone(plan: Plan) -> Self {
        Self::Run(plan, None)
    }

    pub(super) fn of_java(test: JavaTest) -> Self {
        let plan = Plan {
            wrapper: test.wrapper,
            args: test.args,
            ..Plan::new(&test.dir, test.program, &[])
        };
        Self::run(plan, test.class)
    }
}

fn plan_for(file: &Path, language: Language, root: &Path) -> Planned {
    let name = file.file_name().unwrap_or_default().to_string_lossy();
    let is_test = is_test_file(&name.to_ascii_lowercase());
    let below = |dir: &Path| {
        let path = file.strip_prefix(dir).unwrap_or(file);
        path.to_string_lossy().replace('\\', "/")
    };
    match language {
        Language::TypeScript | Language::JavaScript => {
            let in_dir = |name: &str| {
                let dirs = file.ancestors().skip(1);
                let mut dirs = dirs.take_while(|dir| dir.starts_with(root));
                dirs.any(|dir| dir.file_name().is_some_and(|dir| dir == name))
            };
            let (dir, runner) = match script_runner(file, root) {
                Some(found) => found,
                None if is_test => return Planned::NoRunner,
                None => return Planned::NoTest,
            };
            let is_test = is_test
                || match runner.name {
                    "jest" => in_dir("__tests__"),
                    "node" | "mocha" => in_dir("test"),
                    _ => false,
                };
            if !is_test {
                return Planned::NoTest;
            }
            let plan = Plan {
                is_package: runner.is_package,
                ..Plan::new(&dir, runner.name, runner.args)
            };
            let target = below(&dir);
            Planned::run(plan, target)
        }
        Language::Python if is_test && name != "conftest.py" => {
            let dir = closest_with(
                file,
                root,
                &["pytest.ini", "pyproject.toml", "tox.ini", "setup.cfg"],
            );
            let dir = dir.unwrap_or_else(|| project_dir(file, root));
            Planned::run(
                Plan::new(&dir, "pytest", &["-q", "--tb=short"]),
                below(&dir),
            )
        }
        Language::Go if is_test => match closest_with(file, root, &["go.mod"]) {
            Some(dir) => {
                let package = file.parent().unwrap_or(file).strip_prefix(&dir);
                let package = package.unwrap_or(Path::new("")).to_string_lossy();
                let target = format!("./{}", package.replace('\\', "/"));
                Planned::run(Plan::new(&dir, "go", &["test"]), target)
            }
            None => Planned::NoRunner,
        },
        // Tests are among the code that they test, so Cargo has to find them.
        Language::Rust => {
            let package = file.ancestors().skip(1).find_map(|dir| {
                let is_inside = dir.starts_with(root);
                let manifest = read_text_within(root, &dir.join("Cargo.toml"));
                let manifest = manifest.ok().filter(|_| is_inside)?;
                let manifest = manifest.parse::<DocumentMut>().ok()?;
                let name = manifest.get("package")?.get("name")?.as_str()?;
                Some((dir, name.to_string()))
            });
            match package {
                Some((dir, name)) => {
                    let plan = Plan::new(&cargo_workspace_root(dir), "cargo", &["test"]);
                    Planned::run(plan, format!("-p {name}"))
                }
                None => Planned::NoTest,
            }
        }
        Language::CSharp => {
            // `CartTests.cs`, in a project of its own.
            let stem = name.trim_end_matches(".cs");
            if !(stem.ends_with("Test") || stem.ends_with("Tests")) {
                return Planned::NoTest;
            }
            let dirs = file.ancestors().skip(1);
            let mut dirs = dirs.take_while(|dir| dir.starts_with(root));
            match dirs.find(|dir| has_extension_in(dir, "csproj")) {
                Some(dir) => Planned::run(Plan::new(dir, "dotnet", &["test"]), stem.to_string()),
                None => Planned::NoRunner,
            }
        }
        Language::Java | Language::Kotlin => {
            if !is_java_test(name.trim_end_matches(".java").trim_end_matches(".kt")) {
                return Planned::NoTest;
            }
            java_test(file, root).map_or(Planned::NoRunner, Planned::of_java)
        }
        // Those of C and C++ are planned by their build.
        Language::Python | Language::Go | Language::C | Language::Cpp => Planned::NoTest,
        _ => script_tests::plan(file, language, root),
    }
}

/// Returns the closest directory around `file` that contains one of `names`.
pub(super) fn closest_with(file: &Path, root: &Path, names: &[&str]) -> Option<PathBuf> {
    let dirs = file.ancestors().skip(1);
    let mut dirs = dirs.take_while(|dir| dir.starts_with(root));
    let found = dirs.find(|dir| names.iter().any(|name| dir.join(name).is_file()));
    found.map(Path::to_path_buf)
}

/// Returns what runs the tests of the closest package around `file` that mentions any runner.
fn script_runner(file: &Path, root: &Path) -> Option<(PathBuf, &'static ScriptRunner)> {
    let dirs = file.ancestors().skip(1);
    let mut dirs = dirs.take_while(|dir| dir.starts_with(root));
    dirs.find_map(|dir| {
        let manifest = read_text_within(root, &dir.join("package.json")).ok()?;
        let manifest: Value = serde_json::from_str(&manifest).ok()?;
        let script = manifest["scripts"]["test"].as_str().unwrap_or_default();
        let has_config = |name: &str| {
            let endings = ["ts", "mts", "js", "mjs", "cjs", "json"];
            let mut files = endings.iter().map(|end| format!("{name}.config.{end}"));
            files.any(|file| dir.join(file).is_file())
        };
        let runner = SCRIPT_RUNNERS.iter().find(|runner| {
            let name = runner.name;
            if !runner.is_package {
                let start = format!("{name} {}", runner.args[0]);
                return script.contains(&start);
            }
            ["dependencies", "devDependencies"]
                .iter()
                .any(|kind| manifest[kind].get(name).is_some())
                || script.split_whitespace().any(|word| word == name)
                || has_config(name)
        });
        runner.map(|runner| (dir.to_path_buf(), runner))
    })
}

impl TestRun {
    fn new(mut plan: Plan, targets: Vec<String>, cwd: &Path) -> Self {
        // Cargo and Go build what they are told to, and name packages instead of files.
        let targets = if targets.len() > MAX_NAMED_FILES {
            match plan.program {
                "jest" => plan.args.clear(),
                "go" => plan.args.push("./...".to_string()),
                "cargo" => plan.args.push("--workspace".to_string()),
                _ => {}
            }
            Vec::new()
        } else if plan.program == "cargo" {
            let packages = targets.iter().flat_map(|target| target.split(' '));
            packages.map(str::to_string).collect()
        } else if plan.program == "gradle" {
            let classes = targets.into_iter();
            classes
                .flat_map(|class| ["--tests".to_string(), class])
                .collect()
        } else if plan.program == "dotnet" {
            let classes: Vec<String> = targets
                .iter()
                .map(|class| format!("FullyQualifiedName~{class}"))
                .collect();
            vec!["--filter".to_string(), classes.join("|")]
        } else if plan.program == "mvn" {
            vec![format!("-Dtest={}", targets.join(","))]
        } else if targets.is_empty() {
            targets
        } else {
            script_tests::arguments(plan.program, &targets).unwrap_or(targets)
        };
        let command = plan.command_line(&targets);
        plan.args.extend(targets);
        Self {
            dir: if is_same_dir(&plan.dir, cwd) {
                ".".to_string()
            } else {
                format_path_display(&plan.dir, Some(cwd))
            },
            command,
            outcome: TestOutcome::NotRun,
            reason: None,
            duration_ms: 0,
            output: String::new(),
            plan,
        }
    }

    async fn run(&mut self, global: &GlobalConfig, limit: Duration) {
        let started = Instant::now();
        match run_plan(&self.plan, global, limit).await {
            Ok((success, output)) => {
                self.outcome = if success {
                    TestOutcome::Passed
                } else {
                    TestOutcome::Failed
                };
                self.output = condense(&output, success);
            }
            Err(reason) => self.reason = Some(reason),
        }
        let duration = started.elapsed().as_millis();
        self.duration_ms = u64::try_from(duration).unwrap_or(u64::MAX);
    }
}

/// Runs tests and returns whether they passed, with what they printed. The error is the reason why
/// there is no result.
async fn run_plan(
    plan: &Plan,
    global: &GlobalConfig,
    limit: Duration,
) -> std::result::Result<(bool, String), String> {
    if !WorkspaceTrust::new(&plan.dir, global).is_trusted() {
        return Err(
            "tests are programs of the project, which only run here once it is in \
             trusted_workspaces of the global configuration"
                .to_string(),
        );
    }
    if limit.is_zero() {
        return Err("the tests before took too long".to_string());
    }
    let language = match plan.program {
        "pytest" => Language::Python,
        "cargo" => Language::Rust,
        "go" => Language::Go,
        "gradle" | "mvn" => Language::Java,
        "dotnet" => Language::CSharp,
        "ctest" => Language::Cpp,
        other => script_tests::language_of(other).unwrap_or(Language::TypeScript),
    };
    let search = SearchPath::from_env(None);
    let locate = |name: &str| {
        let tool = tool_command(name, language, &plan.dir, global, &search);
        let tool = tool.ok_or_else(|| format!("{name} is not installed"))?;
        Ok::<_, String>(PathBuf::from(tool.get_program()))
    };
    let started = Instant::now();
    if !plan.build.is_empty() {
        let (success, output) =
            run_program(&locate("cmake")?, &plan.build_args(), &plan.dir, limit).await?;
        if !success {
            return Ok((false, output));
        }
    }
    let program = match &plan.wrapper {
        // The path with which Windows would start a script must not be a verbatim one.
        Some(wrapper) => PathBuf::from(display_path(wrapper)),
        // Windows comes with an older one that has another name.
        None if plan.program == "pwsh" => locate("pwsh").or_else(|_| locate("powershell"))?,
        None => locate(plan.program)?,
    };
    let time = SystemTime::now();
    let left = limit.saturating_sub(started.elapsed());
    let (success, mut output) = run_program(&program, &plan.args, &plan.dir, left).await?;
    if !success && plan.program == "gradle" {
        let failures = gradle_failures(&plan.dir, time);
        if !failures.is_empty() {
            output = format!("{}\n{output}", failures.join("\n"));
        }
    }
    if plan.program == "mvn" {
        output = without_maven_summary(&output).to_string();
    }
    Ok((success, output))
}

/// Runs a program in `dir`, and returns whether it succeeded, with what it printed.
async fn run_program(
    program: &Path,
    args: &[String],
    dir: &Path,
    limit: Duration,
) -> std::result::Result<(bool, String), String> {
    let name = program.file_stem().unwrap_or_default().to_string_lossy();
    // Unlike a server, they get all variables, like in the terminal of the user.
    let mut command = Command::new(program);
    // The process that Gradle keeps for the next build would be ended with all others.
    let mut gradle = std::env::var("GRADLE_OPTS").unwrap_or_default();
    gradle.push_str(" -Dorg.gradle.daemon=false -Dorg.gradle.console=plain");
    command
        .args(args)
        .current_dir(display_path(dir))
        .env("GRADLE_OPTS", gradle.trim())
        .env("CI", "1")
        .env("NO_COLOR", "1")
        .env("CARGO_TERM_COLOR", "never")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let logger = FileLogger::new(default_log_dir());
    let failed = |err: std::io::Error| format!("{name} cannot be started: {err}");
    let (mut child, tree) = ProcessTree::spawn(&mut command, &logger).map_err(failed)?;
    let (stdout, stderr) = (child.stdout.take(), child.stderr.take());
    let work = async { tokio::join!(read_end(stdout), read_end(stderr), child.wait()) };
    let result = timeout(limit, work).await;
    // Servers that a test has started, for example.
    tree.end().await;
    let Ok((stdout, stderr, status)) = result else {
        let _ = child.kill().await;
        return Err(format!("no result within {} s", limit.as_secs()));
    };
    let status = status.map_err(failed)?;
    Ok((status.success(), format!("{stdout}\n{stderr}")))
}

/// Reads everything, and returns the last part of it.
async fn read_end(stream: Option<impl AsyncRead + Unpin>) -> String {
    let Some(mut stream) = stream else {
        return String::new();
    };
    let mut kept = Vec::new();
    let mut chunk = vec![0; 64 * 1024];
    while let Ok(count) = stream.read(&mut chunk).await {
        if count == 0 {
            break;
        }
        kept.extend_from_slice(&chunk[..count]);
        if kept.len() > 2 * MAX_OUTPUT_BYTES {
            kept.drain(..kept.len() - MAX_OUTPUT_BYTES);
        }
    }
    String::from_utf8_lossy(&kept).into_owned()
}

/// Leaves out the end, in which Maven repeats all errors and explains how to get help, unless it is
/// the only one that tells what went wrong.
fn without_maven_summary(output: &str) -> &str {
    let end = output.find("[ERROR] Failed to execute goal");
    let before = end.map(|end| &output[..end]);
    before
        .filter(|before| before.contains("[ERROR]"))
        .unwrap_or(output)
}

/// Returns the part of `output` that tells what went wrong, or how much was fine.
fn condense(output: &str, success: bool) -> String {
    let output = without_escapes(output);
    let lines = output.lines().map(|line| {
        // Progress that is written over itself.
        let line = line.trim_end();
        let line = line.rsplit('\r').next().unwrap_or(line);
        match line.char_indices().nth(MAX_LINE_CHARS) {
            Some((end, _)) => format!("{}...", &line[..end]),
            None => line.to_string(),
        }
    });
    let lines = lines.filter(|line| {
        let line = line.trim();
        !line.is_empty() && !is_about_success(line) && !is_library_frame(line)
    });
    let lines = without_phpunit_remarks(without_empty_groups(lines.collect()));
    if success {
        return lines[lines.len().saturating_sub(3)..].join("\n");
    }
    // The first failures explain the others, and the end sums up.
    let fits = |count: usize| {
        let (head, tail) = (count - count / 3, count / 3);
        let shown = lines[..head].iter().chain(&lines[lines.len() - tail..]);
        shown.map(|line| line.len() + 1).sum::<usize>() <= MAX_SHOWN_CHARS
    };
    let mut count = lines.len().min(MAX_SHOWN_LINES);
    while count > 1 && !fits(count) {
        count -= 1;
    }
    if count == lines.len() {
        return lines.join("\n");
    }
    let (head, tail) = (count - count / 3, count / 3);
    let left_out = format!("... {} lines left out ...", lines.len() - count);
    let head = lines[..head].iter().map(String::as_str);
    let tail = lines[lines.len() - tail..].iter().map(String::as_str);
    let shown = head.chain([left_out.as_str()]).chain(tail);
    shown.collect::<Vec<_>>().join("\n")
}

/// Removes the headings of Pester that have no failure below them.
fn without_empty_groups(lines: Vec<String>) -> Vec<String> {
    let depth = |line: &str| match line.trim() {
        line if line.starts_with("Describing ") => 0,
        line if line.starts_with("Context ") => 1,
        _ => 2,
    };
    let mut kept: Vec<String> = Vec::new();
    for line in lines.into_iter().rev() {
        let next = kept.last().map_or(0, |next| depth(next));
        if depth(&line) == 2 || depth(&line) < next {
            kept.push(line);
        }
    }
    kept.reverse();
    kept
}

/// Removes the lists in which PHPUnit names tests that did not fail, such as those without an
/// assertion. Its last line still counts them.
fn without_phpunit_remarks(mut lines: Vec<String>) -> Vec<String> {
    if !lines.iter().any(|line| line.starts_with("PHPUnit ")) {
        return lines;
    }
    let mut is_remark = false;
    lines.retain(|line| {
        if line.starts_with("There w") && line.ends_with(':') {
            is_remark = !line.contains("failure") && !line.contains("error");
        } else if matches!(line.as_str(), "--" | "FAILURES!" | "ERRORS!") || line.starts_with("OK")
        {
            is_remark = false;
        }
        !is_remark
    });
    lines
}

/// Tells whether a runner says with `line` that a single test passed, or that it has begun.
fn is_about_success(line: &str) -> bool {
    const STARTS: &[&str] = &[
        "\u{2713}",
        "\u{2714}",
        "\u{221a}",
        "PASS ",
        "ok ",
        "ok\t",
        "--- PASS",
        "=== RUN",
        "=== PAUSE",
        "=== CONT",
        "> Task ",
        "* Try:",
        "> Run with --",
        "> Get more help",
        "BUILD FAILED",
        "To honour the JVM settings",
        "Daemon will be stopped",
        "WARNING: A restricted method in java",
        "WARNING: java.lang.System::load",
        "WARNING: Use --enable-native-access",
        "WARNING: Restricted methods will",
        "[ERROR] -> [Help",
        "[ERROR] [Help",
        "[ERROR] To see the full stack trace",
        "[ERROR] Re-run Maven",
        "[ERROR] For more information about the errors",
        "ninja: ",
        "Internal ctest changing",
        "Test project ",
        "Compiling ",
        "Finished ",
        "Running ",
        "Doc-tests ",
        // Pester
        "[+] ",
        // XCTest and Swift Testing
        "Building for debugging",
        "Build complete!",
        "\u{25c7} ",
        // sbt
        "[info] welcome to sbt",
        "[info] loading ",
        "[info] set current project",
        "[info] resolving ",
        "[info] compiling ",
        "[info] done compiling",
        "Picked up JAVA_TOOL_OPTIONS",
        "Picked up _JAVA_OPTIONS",
    ];
    STARTS.iter().any(|start| line.starts_with(start))
        || (line.starts_with("test ") && line.ends_with("... ok"))
        || line == "[ERROR]"
        || is_about_munit_success(line)
        || is_about_swift_success(line)
        || is_progress_of_dart(line)
}

/// `Test Case 'A.test' passed (0.1 seconds)`, and `[3/20] Compiling Shop Cart.swift`.
fn is_about_munit_success(line: &str) -> bool {
    if let Some((suite, "started")) = line
        .strip_prefix("Test run ")
        .and_then(|run| run.split_once(' '))
    {
        return !suite.is_empty();
    }
    if let Some((suite, time)) = line.split_once(": finished ") {
        let time = time.strip_suffix('s').map(str::parse::<f64>);
        return !suite.contains(' ') && time.is_some_and(|time| time.is_ok());
    }
    line.starts_with("Test run ") && line.contains(" finished: 0 failed,")
}

fn is_about_swift_success(line: &str) -> bool {
    if let Some(rest) = line.strip_prefix('[') {
        let count = rest.split(']').next().unwrap_or_default();
        return count.contains('/')
            && count
                .chars()
                .all(|c| c.is_ascii_digit() || c == '/' || c.is_whitespace());
    }
    let is_about_test = line.starts_with("Test Case '") || line.starts_with("Test Suite '");
    is_about_test
        && [" started", "' passed"]
            .iter()
            .any(|end| line.contains(end))
}

/// `00:01 +12 -1: test/cart_test.dart: adds`, unless it is the line of a failure or the result.
fn is_progress_of_dart(line: &str) -> bool {
    let Some((time, rest)) = line.split_once(" +") else {
        return false;
    };
    let is_time = time.contains(':') && time.chars().all(|c| c.is_ascii_digit() || c == ':');
    let text = rest.split_once(": ").map_or("", |(_, text)| text);
    is_time && !text.ends_with("[E]") && !text.ends_with("failed.") && !text.ends_with("passed!")
}

/// Tells whether `line` belongs to a stack trace, but names code that is not part of the project.
fn is_library_frame(line: &str) -> bool {
    const PACKAGES: &[&str] = &[
        "java.",
        "jdk.",
        "org.junit.",
        "org.testng.",
        "org.assertj.",
        "org.hamcrest.",
        "org.gradle.",
        "org.apache.maven.",
    ];
    line.strip_prefix("at ").is_some_and(|place| {
        PACKAGES.iter().any(|package| place.starts_with(package))
            || place.contains("node:internal/")
            || place.replace('\\', "/").contains("/node_modules/")
    })
}

/// Removes the sequences that color text in a terminal.
fn without_escapes(text: &str) -> String {
    let mut plain = String::with_capacity(text.len());
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        if c != '\u{1b}' {
            plain.push(c);
        } else if chars.next() == Some('[') {
            // Ends with a letter.
            chars.by_ref().find(char::is_ascii_alphabetic);
        }
    }
    plain
}

fn is_same_dir(a: &Path, b: &Path) -> bool {
    // The current directory may be in another notation.
    std::fs::canonicalize(b).is_ok_and(|b| a == b)
}

fn shorten_list(names: &[String]) -> String {
    let count = names.len().min(MAX_LISTED);
    let mut list = names[..count].join(", ");
    if names.len() > count {
        list.push_str(&format!(" and {} more", names.len() - count));
    }
    list
}

impl AffectedTests {
    /// Returns the outcome of all runs together: the worst one.
    pub fn outcome(&self) -> TestOutcome {
        let is = |outcome| self.runs.iter().any(|run| run.outcome == outcome);
        if is(TestOutcome::Failed) {
            TestOutcome::Failed
        } else if is(TestOutcome::NotRun) || self.runs.is_empty() {
            TestOutcome::NotRun
        } else {
            TestOutcome::Passed
        }
    }
}

/// Formats the report. The last line states the outcome.
pub fn format_tests_text(tests: &AffectedTests, run: bool) -> String {
    let changed = shorten_list(&tests.changed);
    let mut lines = Vec::new();
    if tests.test_files.is_empty() {
        lines.push(format!("No tests depend on {changed}."));
        lines.extend(tests.notes.iter().map(|note| format!("[note: {note}]")));
        lines.push("[status: no tests]".to_string());
        return lines.join("\n");
    }
    let is_rust =
        tests.runs.iter().all(|run| run.plan.program == "cargo") && !tests.runs.is_empty();
    if !run && !is_rust {
        lines.push(format!("Tests that depend on {changed}:"));
        let files = tests.test_files.iter().take(MAX_LISTED);
        lines.extend(files.map(|file| format!("  {file}")));
        if tests.test_files.len() > MAX_LISTED {
            let more = tests.test_files.len() - MAX_LISTED;
            lines.push(format!("  ...and {more} more"));
        }
    }
    // Languages without a runner have a command for each file, most of which pass.
    let is_alike = |one: &TestRun, other: &TestRun| {
        one.outcome != TestOutcome::Failed
            && (one.outcome, &one.reason) == (other.outcome, &other.reason)
    };
    for (index, test) in tests.runs.iter().enumerate() {
        let before = tests.runs[..index].iter();
        let before = before.filter(|other| is_alike(other, test)).count();
        if before >= MAX_ALIKE {
            let more = tests.runs[index..].iter();
            let more = more.filter(|other| is_alike(other, test)).count();
            if before == MAX_ALIKE {
                lines.push(format!("  ...and {more} more like this"));
            }
            continue;
        }
        let place = match test.dir.as_str() {
            "." => String::new(),
            dir => format!(" (in {dir})"),
        };
        let command = &test.command;
        let seconds = Duration::from_millis(test.duration_ms).as_secs_f64();
        lines.push(match (test.outcome, &test.reason) {
            (TestOutcome::Passed, _) => format!("Passed in {seconds:.1} s: {command}{place}"),
            (TestOutcome::Failed, _) => format!("FAILED in {seconds:.1} s: {command}{place}"),
            (TestOutcome::NotRun, Some(reason)) => {
                format!("Not run: {command}{place}\n  {reason}")
            }
            (TestOutcome::NotRun, None) => format!("Run: {command}{place}"),
        });
        if !test.output.is_empty() {
            lines.push(test.output.clone());
        }
    }
    lines.extend(tests.notes.iter().map(|note| format!("[note: {note}]")));
    let status = match tests.outcome() {
        TestOutcome::Passed => "passed",
        TestOutcome::Failed => "failed",
        TestOutcome::NotRun => "not run",
    };
    let extent = if is_rust {
        "the packages that depend on it".to_string()
    } else {
        describe_files(tests.test_files.len())
    };
    lines.push(format!(
        "[status: {status} | {extent}, for changes in {changed}]"
    ));
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    /// Creates the files, and returns the commands for changes in `changed`.
    fn commands(files: &[(&str, &str)], changed: &str) -> (Vec<String>, AffectedTests) {
        let tmp = tempfile::tempdir().unwrap();
        for (name, text) in files {
            let path = tmp.path().join(name);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, text).unwrap();
        }
        let cwd = fs::canonicalize(tmp.path()).unwrap();
        let found = find_tests(&cwd, &cwd, &[PathBuf::from(changed)], &History::default());
        let found = found.unwrap();
        let commands = found.runs.iter().map(|run| {
            let dir = run.plan.dir.strip_prefix(&cwd).unwrap().to_string_lossy();
            format!("{dir}> {}", run.command)
        });
        (commands.collect(), found)
    }

    #[test]
    fn script_tests_run_with_the_runner_of_their_package() {
        let files = [
            (
                "package.json",
                r#"{ "devDependencies": { "vitest": "4" } }"#,
            ),
            ("src/price.ts", "export const price = 1;"),
            ("src/cart.ts", "import './price';"),
            ("src/cart.test.ts", "import './cart';"),
            ("src/a (b).spec.ts", "import './price';"),
            ("src/other.test.ts", "export {};"),
            (
                "old/package.json",
                r#"{ "scripts": { "test": "node --test" } }"#,
            ),
            ("old/test/price.js", "require('../../src/price')"),
        ];
        let (found, tests) = commands(&files, "src/price.ts");
        assert_eq!(
            found,
            [
                "> npx vitest run \"src/a (b).spec.ts\" src/cart.test.ts",
                "old> node --test test/price.js"
            ]
        );
        assert_eq!(tests.test_files.len(), 3);
        // A test that was changed itself, and one of a file that is gone.
        let (found, _) = commands(&files, "src/other.test.ts");
        assert_eq!(found, ["> npx vitest run src/other.test.ts"]);
        let gone = [files[0], ("a.test.ts", "import './gone';")];
        let (found, _) = commands(&gone, "gone.ts");
        assert_eq!(found, ["> npx vitest run a.test.ts"]);
    }

    #[test]
    fn unknown_runners_are_mentioned() {
        let files = [
            ("package.json", "{}"),
            ("a.ts", "export {};"),
            ("a.test.ts", "import './a';"),
        ];
        let (found, tests) = commands(&files, "a.ts");
        assert!(found.is_empty());
        assert_eq!(tests.notes, ["no command is known for a.test.ts"]);
        let text = format_tests_text(&tests, true);
        assert!(text.contains("[status: not run | 1 file"), "{text}");
    }

    #[test]
    fn tests_in_c_are_found_through_the_files_behind_headers() {
        let files = [
            ("src/tax.h", "int tax(int net);"),
            ("src/tax.c", "#include \"tax.h\"\n"),
            ("src/cart.h", "int total(void);"),
            ("src/cart.c", "#include \"cart.h\"\n#include \"tax.h\"\n"),
            ("src/other.h", "int other(void);"),
            ("src/other.c", "#include \"other.h\"\n"),
            ("test/cart_test.c", "#include \"../src/cart.h\"\n"),
            ("test/test_other.c", "#include \"../src/other.h\"\n"),
        ];
        for changed in ["src/tax.h", "src/tax.c", "src/cart.c"] {
            let (found, tests) = commands(&files, changed);
            assert!(found.is_empty(), "{changed}: {found:?}");
            assert_eq!(tests.test_files, ["test/cart_test.c"], "{changed}");
            assert_eq!(
                tests.notes,
                [
                    "no command is known for test/cart_test.c",
                    "tests in C and C++ need a build directory that CMake has configured"
                ]
            );
        }
    }

    #[test]
    fn only_files_of_crates_that_have_tests_are_named() {
        let files = [
            ("Cargo.toml", "[package]\nname = \"a\"\n"),
            ("src/lib.rs", "pub mod cart;\npub mod price;\n"),
            (
                "src/cart.rs",
                "use crate::price::tax;\n#[cfg(test)]\nmod tests {}\n",
            ),
            ("src/price.rs", "pub fn tax() {}\n"),
        ];
        let (found, tests) = commands(&files, "src/price.rs");
        assert_eq!(found, ["> cargo test -p a"]);
        assert_eq!(tests.test_files, ["src/cart.rs"]);
    }

    #[test]
    fn other_languages_have_one_runner() {
        let files = [
            ("pyproject.toml", ""),
            ("app/price.py", ""),
            ("tests/conftest.py", "import app.price"),
            ("tests/test_price.py", ""),
        ];
        let (found, _) = commands(&files, "app/price.py");
        assert_eq!(found, ["> pytest -q --tb=short tests/test_price.py"]);

        let files = [
            ("go.mod", "module shop\n"),
            ("price/price.go", "package price"),
            ("price/price_test.go", "package price"),
            ("cart/cart.go", "package cart\nimport \"shop/price\"\n"),
            ("cart/a_test.go", "package cart"),
            ("cart/b_test.go", "package cart"),
        ];
        let (found, _) = commands(&files, "price/price.go");
        assert_eq!(found, ["> go test ./price ./cart"]);

        let files = [
            ("Cargo.toml", "[workspace]\nmembers = [\"a\", \"b\"]\n"),
            ("a/Cargo.toml", "[package]\nname = \"a\"\n"),
            ("a/src/lib.rs", ""),
            (
                "b/Cargo.toml",
                "[package]\nname = \"b\"\n[dependencies]\na = { path = \"../a\" }\n",
            ),
            ("b/src/lib.rs", ""),
        ];
        let (found, tests) = commands(&files, "a/src/lib.rs");
        assert_eq!(found, ["> cargo test -p a -p b"]);
        let text = format_tests_text(&tests, false);
        assert!(text.starts_with("Run: cargo test -p a -p b"), "{text}");
        let (found, _) = commands(&files, "b/src/lib.rs");
        assert_eq!(found, ["> cargo test -p b"]);
    }

    #[test]
    fn java_tests_run_with_the_build_of_their_project() {
        let price = "package shop;\npublic class Price {}";
        let test = "package shop;\nclass PriceTest { Price price; }";
        let files = [
            ("settings.gradle", "include 'app'"),
            ("gradlew", ""),
            ("gradlew.bat", ""),
            ("app/build.gradle", ""),
            ("app/src/main/java/shop/Price.java", price),
            ("app/src/test/java/shop/PriceTest.java", test),
        ];
        let (found, _) = commands(&files, "app/src/main/java/shop/Price.java");
        assert_eq!(found, ["app> ../gradlew test --tests shop.PriceTest"]);

        let files = [
            (
                "pom.xml",
                "<project><modules><module>app</module></modules></project>",
            ),
            ("app/pom.xml", "<project/>"),
            ("app/src/main/java/shop/Price.java", price),
            ("app/src/test/java/shop/PriceTest.java", test),
            (
                "app/src/test/java/shop/TestPrice.java",
                "package shop;\nclass TestPrice { Price a; }",
            ),
        ];
        let (found, _) = commands(&files, "app/src/main/java/shop/Price.java");
        assert_eq!(
            found,
            [
                "> mvn -q -B -pl app -am -Dsurefire.failIfNoSpecifiedTests=false \
                 -DfailIfNoTests=false test -Dtest=shop.PriceTest,shop.TestPrice"
            ]
        );
        let (found, _) = commands(&files[1..], "app/src/test/java/shop/PriceTest.java");
        assert_eq!(found, ["app> mvn -q -B test -Dtest=shop.PriceTest"]);

        let (found, tests) = commands(&files[2..], "app/src/main/java/shop/Price.java");
        assert!(found.is_empty());
        assert_eq!(tests.notes.len(), 1);
    }

    #[test]
    fn tests_of_csharp_and_kotlin_run_with_their_build() {
        let test = "using Shop;\nnamespace Shop.Tests;\npublic class CartTests { Cart c; }";
        let files = [
            ("Shop.slnx", ""),
            ("Shop/Shop.csproj", ""),
            ("Shop/Cart.cs", "namespace Shop;\npublic class Cart {}"),
            ("Shop.Tests/Shop.Tests.csproj", ""),
            ("Shop.Tests/CartTests.cs", test),
            (
                "Shop.Tests/Helper.cs",
                "using Shop;\nclass Helper { Cart c; }",
            ),
        ];
        let (found, _) = commands(&files, "Shop/Cart.cs");
        assert_eq!(
            found,
            ["Shop.Tests> dotnet test --filter \"FullyQualifiedName~CartTests\""]
        );

        let files = [
            ("build.gradle.kts", ""),
            ("src/main/kotlin/shop/Cart.kt", "package shop\nclass Cart"),
            (
                "src/test/kotlin/shop/CartTest.kt",
                "package shop\nclass CartTest { val cart = Cart() }",
            ),
        ];
        let (found, _) = commands(&files, "src/main/kotlin/shop/Cart.kt");
        assert_eq!(found, ["> gradle test --tests shop.CartTest"]);
    }

    #[test]
    fn tests_in_c_are_built_first() {
        let commands_file = r#"[
{ "directory": "build", "file": "../src/price.c", "output": "CMakeFiles/price.dir/price.c.o" },
{ "directory": "build", "file": "../test/price.c",
  "command": "cc -o test/CMakeFiles/price_test.dir/price.c.o -c ../test/price.c" },
{ "directory": "build", "file": "../test/other.c",
  "arguments": ["cc", "-o", "test\\CMakeFiles\\other.dir\\other.c.o"] }
]"#;
        let tmp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        let build = display_path(&root.join("build")).replace('\\', "/");
        // CMake writes absolute paths.
        let commands_file = commands_file
            .replace("\"build\"", &format!("\"{build}\""))
            .replace("\"../", &format!("\"{}/", build.trim_end_matches("/build")));
        for (name, text) in [
            ("src/price.h", "int total(void);"),
            ("src/price.c", "#include \"price.h\""),
            ("test/price.c", "#include \"../src/price.h\""),
            ("test/other.c", ""),
            ("build/compile_commands.json", &commands_file),
            (
                "build/CMakeCache.txt",
                "A:STRING=\nCMAKE_CONFIGURATION_TYPES:STRING=Debug\n",
            ),
            (
                "build/test/CTestTestfile.cmake",
                "add_test(total \"/x/price_test\" \"1\")\nadd_test([=[a b]=] /x/price_test.exe)\n\
                 add_test(other /x/other)",
            ),
        ] {
            let path = root.join(name);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, text).unwrap();
        }
        let find = |changed: &str| {
            let found = find_tests(&root, &root, &[PathBuf::from(changed)], &History::default());
            let found = found.unwrap();
            let runs = found.runs.into_iter();
            runs.map(|run| format!("{}> {}", run.dir, run.command))
                .collect::<Vec<_>>()
        };
        let expected = "build> cmake --build . --config Debug --target price_test && \
                        ctest --output-on-failure -C Debug -R \"^(a b|total)$\"";
        assert_eq!(find("src/price.c"), [expected]);
        assert_eq!(find("src/price.h"), [expected]);
        assert_eq!(find("test/other.c").len(), 1);
    }

    #[test]
    fn code_without_tests_is_told_apart() {
        let files = [("tsconfig.json", "{}"), ("a.ts", "export {};")];
        let (_, tests) = commands(&files, "a.ts");
        let text = format_tests_text(&tests, false);
        assert_eq!(text, "No tests depend on a.ts.\n[status: no tests]");
    }

    #[test]
    fn output_is_cut_to_the_failures() {
        let output = "\u{1b}[32m\u{2713} fine\u{1b}[0m\n\n  \u{2713} fine too\nFAIL a.test.ts\n  \
                      expected 1 to be 2\ntest a ... ok\n 1 failed\n";
        assert_eq!(
            condense(output, false),
            "FAIL a.test.ts\n  expected 1 to be 2\n 1 failed"
        );
        let long: String = (0..1000).map(|line| format!("line {line}\n")).collect();
        let short = condense(&long, false);
        assert!(short.starts_with("line 0\nline 1\n"), "{short}");
        assert!(short.contains("\n... 880 lines left out ...\n"), "{short}");
        assert!(short.ends_with("line 999"), "{short}");
        assert_eq!(condense(&long, true), "line 997\nline 998\nline 999");
        let wide = "x".repeat(100_000);
        assert!(condense(&wide, false).len() < 1_000);
        assert_eq!(condense("", false), "");
    }

    #[test]
    fn tests_that_pass_are_left_out_for_all_runners() {
        let phpunit = "PHPUnit 12.5.52 by Sebastian Bergmann and contributors.\n\nFRR  3 / 3\n\n\
                       There was 1 failure:\n\n1) MoneyTest::testTax\nFailed asserting that 125 is \
                       identical to 120.\n\n--\n\nThere were 2 risky tests:\n\n1) ATest::testA\n\
                       This test did not perform any assertions\n\nFAILURES!\nTests: 3, Risky: 2.\n";
        let shown = condense(phpunit, false);
        assert!(shown.contains("There was 1 failure:\n1) MoneyTest::testTax\nFailed"));
        assert!(
            shown.ends_with("120.\n--\nFAILURES!\nTests: 3, Risky: 2."),
            "{shown}"
        );
        let pester = "Describing Cart\n  [+] adds 12ms\nDescribing Money\n  Context Tax\n    [+] runs 3ms\n  \
                      Context Price\n    [-] adds 5ms\n      wrong tax\nDescribing End\n  [+] runs 1ms\n\
                      Passed: 3 Failed: 1\n";
        assert_eq!(
            condense(pester, false),
            "Describing Money\n  Context Price\n    [-] adds 5ms\n      wrong tax\nDescribing End\n\
             Passed: 3 Failed: 1"
        );
        let dart = "00:00 +0: loading test/a_test.dart\n00:01 +1 -1: test/a_test.dart: adds [E]\n  \
                    Expected: <1>\n00:01 +2 -1: test/a_test.dart: shows\n00:01 +2 -1: Some tests failed.\n";
        assert_eq!(
            condense(dart, false),
            "00:01 +1 -1: test/a_test.dart: adds [E]\n  Expected: <1>\n00:01 +2 -1: Some tests failed."
        );
        let swift = "Building for debugging...\n[3/20] Compiling Shop Cart.swift\nBuild complete! (2 s)\n\
                     Test Suite 'CartTests' started at 2027-01-02\nTest Case 'CartTests.testA' started at \
                     2027\nTest Case 'CartTests.testA' passed (0.1 seconds)\n/p/A.swift:9: error: CartTests.testB \
                     : XCTAssertEqual failed\nTest Case 'CartTests.testB' failed (0.1 seconds)\n";
        assert_eq!(
            condense(swift, false),
            "/p/A.swift:9: error: CartTests.testB : XCTAssertEqual failed\n\
             Test Case 'CartTests.testB' failed (0.1 seconds)"
        );
        let munit = "Picked up JAVA_TOOL_OPTIONS: -Xmx1g\nTest run shop.ATest started\n\
                     shop.ATest: finished 0.038s\n\
                     Test run shop.ATest finished: 0 failed, 0 ignored, 1 total 0.054s\n\
                     Test run shop.BTest started\n==> X shop.BTest.adds the tax 0.04s\n\
                     job: finished in 3 days\n\
                     Test run shop.BTest finished: 1 failed, 0 ignored, 1 total 0.041s";
        assert_eq!(
            condense(munit, false),
            "==> X shop.BTest.adds the tax 0.04s\njob: finished in 3 days\n\
             Test run shop.BTest finished: 1 failed, 0 ignored, 1 total 0.041s"
        );
    }

    #[test]
    fn commands_with_the_same_result_are_counted() {
        let run = |file: usize, outcome, reason: Option<&str>| TestRun {
            dir: ".".to_string(),
            command: format!("bash test/{file}.sh"),
            outcome,
            reason: reason.map(str::to_string),
            duration_ms: 100,
            output: String::new(),
            plan: Plan::new(Path::new("."), "bash", &[]),
        };
        let report = |runs: Vec<TestRun>| {
            let tests = AffectedTests {
                changed: vec!["lib.sh".to_string()],
                test_files: runs.iter().map(|run| run.command.clone()).collect(),
                runs,
                notes: Vec::new(),
            };
            format_tests_text(&tests, true)
        };
        let failed = [7, 9];
        let runs = (0..10).map(|file| match failed.contains(&file) {
            true => run(file, TestOutcome::Failed, None),
            false => run(file, TestOutcome::Passed, None),
        });
        let text = report(runs.collect());
        assert_eq!(text.matches("Passed in").count(), 3, "{text}");
        assert!(text.contains("\n  ...and 5 more like this\n"), "{text}");
        assert_eq!(text.matches("FAILED in").count(), 2, "{text}");
        let runs = (0..9).map(|file| run(file, TestOutcome::NotRun, Some("no bash")));
        let text = report(runs.collect());
        assert_eq!(text.matches("no bash").count(), 3, "{text}");
        assert!(text.contains("...and 6 more like this"), "{text}");
    }

    #[test]
    fn failures_of_maven_are_not_repeated() {
        let failure = "[ERROR] shop.PriceTest.adds <<< FAILURE!
org.opentest4j.AssertionFailedError: expected: <3> but was: <-1>
\tat org.junit.jupiter.api.Assertions.assertEquals(Assertions.java:531)
\tat shop.PriceTest.adds(PriceTest.java:9)
\tat java.base/java.util.ArrayList.forEach(ArrayList.java:1604)
[ERROR]   PriceTest.adds:9 expected: <3> but was: <-1>
";
        let end = "[ERROR] Failed to execute goal a:b:1 on project shop: No such goal
[ERROR]
[ERROR] To see the full stack trace of the errors, re-run Maven with the -e switch.
[ERROR] [Help 1] http://cwiki.apache.org/confluence/display/MAVEN/MojoFailureException
";
        let both = format!("{failure}{end}");
        assert_eq!(
            condense(without_maven_summary(&both), false),
            "[ERROR] shop.PriceTest.adds <<< FAILURE!
org.opentest4j.AssertionFailedError: expected: <3> but was: <-1>
\tat shop.PriceTest.adds(PriceTest.java:9)
[ERROR]   PriceTest.adds:9 expected: <3> but was: <-1>"
        );
        assert_eq!(
            condense(without_maven_summary(end), false),
            "[ERROR] Failed to execute goal a:b:1 on project shop: No such goal"
        );
        assert!(is_library_frame(
            "at run (C:\\a\\node_modules\\vitest\\x.js:1:2)"
        ));
        assert!(!is_library_frame("at run (C:\\a\\src\\x.js:1:2)"));
    }

    #[tokio::test]
    async fn nothing_runs_in_projects_that_are_not_trusted() {
        let tmp = tempfile::tempdir().unwrap();
        let plan = Plan::new(tmp.path(), "node", &["--version"]);
        let limit = Duration::from_secs(20);
        let reason = run_plan(&plan, &GlobalConfig::default(), limit).await;
        assert!(reason.unwrap_err().contains("trusted_workspaces"));
        let global = GlobalConfig {
            trusted_workspaces: vec![fs::canonicalize(tmp.path()).unwrap()],
            ..GlobalConfig::default()
        };
        let (success, output) = run_plan(
            &Plan::new(tmp.path(), "cargo", &["--version"]),
            &global,
            limit,
        )
        .await
        .unwrap();
        assert!(success);
        assert!(output.starts_with("cargo "), "{output}");
    }
}
