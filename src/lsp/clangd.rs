//! What is special about `clangd`, the language server for C and C++.
//!
//! It takes every file on its own and learns from `compile_commands.json` how the compiler is called
//! for it. Without that, it has to guess where headers are, and finds uses of a symbol only in files
//! that are open.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};
use std::{env, fs};

use serde_json::{json, Value};
use tokio::time::timeout;

use crate::daemon::files::read_source_text;
use crate::daemon::registry::{find_executable_in_dir, version_output, ResolvedServer};
use crate::daemon::sync::ContentId;
use crate::error::{CallwakeError, DaemonError, Result};
use crate::lsp::client::LspClient;
use crate::lsp::diagnostics::DiagnosticsStore;
use crate::lsp::readiness::ReadinessSignal;
use crate::lsp::settle::DiagnosticsTarget;
use crate::lsp::uri::{display_path, strip_windows_verbatim_prefix, uri_to_path};
use crate::lsp::verdict::Verdict;
use crate::tools::format_path_display;
use crate::tools::sources::has_source_file;

/// Code of the error about a header that does not exist.
const MISSING_HEADER: &str = "pp_file_not_found";

/// Compilers that `clangd` may ask for the directories with their headers.
const COMPILERS: [&str; 6] = ["gcc", "g++", "cc", "c++", "clang", "clang++"];

/// Notification that tells what the server does with a file.
pub const FILE_STATUS_METHOD: &str = "textDocument/clangd.fileStatus";

/// Time without a [`FILE_STATUS_METHOD`] after which the server has nothing left to do for a file,
/// even if it did not say that it has read the headers.
const IDLE_LIMIT: Duration = Duration::from_millis(500);

/// What the server has said about its work on the latest version of a file.
///
/// One thread parses the file, and another one reads its headers again. The first one asks for that,
/// and then reports on the file with the old headers. If the second one only wakes up after that, which
/// happens on a busy machine, the server is idle for a moment although the final report is missing.
///
/// The default is that of a file that was opened just now, for which there are no old headers.
#[derive(Debug, Default)]
pub struct FileWork {
    /// It has read the headers for this version, or is doing it.
    has_headers: bool,
    /// The version before was not done when this one was sent, so that it is not certain which of
    /// them the server means.
    overlaps: bool,
    idle_since: Option<Instant>,
}

impl FileWork {
    /// Has to be called before another version is sent.
    pub fn note_sent(&mut self) {
        let is_done = self.time_left() == Some(Duration::ZERO);
        *self = Self {
            overlaps: !is_done,
            ..Self::default()
        };
    }

    /// Takes the `state` of a [`FILE_STATUS_METHOD`], such as `parsing includes, parsing main file`.
    /// The server keeps the steps that take the least time to itself.
    pub fn on_status(&mut self, state: &str) {
        self.has_headers |= state.contains("parsing includes");
        self.idle_since = (state == "idle").then(Instant::now);
    }

    /// Returns how long the server has to stay idle from now on until its work on the file is done.
    /// `None` if it is not idle.
    fn time_left(&self) -> Option<Duration> {
        let idle_for = self.idle_since?.elapsed();
        Some(match self.has_headers && !self.overlaps {
            true => Duration::ZERO,
            false => IDLE_LIMIT.saturating_sub(idle_for),
        })
    }
}

const COMMANDS_FILE: &str = "compile_commands.json";

/// Contains the options for all files below its directory.
const FLAGS_FILE: &str = "compile_flags.txt";

/// Changes the options from the other files.
const CONFIG_FILE: &str = ".clangd";

/// Files with options that are larger are only told apart by their size and time.
const MAX_COMPARED_BYTES: u64 = 256 * 1024;

pub fn initialization_options(server: &ResolvedServer) -> Value {
    json!({
        "fallbackFlags": fallback_flags(server),
        // Asks for [`FILE_STATUS_METHOD`].
        "clangdFileStatus": true
    })
}

/// Returns the arguments that `server` gets besides those of the user.
pub fn extra_args(server: &ResolvedServer) -> Vec<String> {
    let mut args = vec!["--log=error".to_string()];
    args.extend(no_limits(version_of(server)));
    // The project says with which options to run the compiler, and some of these load code.
    if server.trust.as_ref().is_none_or(|trust| trust.is_trusted()) {
        let compilers: Vec<String> = find_programs(server, &COMPILERS)
            .iter()
            .map(|path| display_path(path))
            // They are separated by commas, and may contain patterns.
            .filter(|path| !path.contains([',', '*']))
            .collect();
        if !compilers.is_empty() {
            args.push(format!("--query-driver={}", compilers.join(",")));
        }
    }
    // It does not start with the same one twice.
    let name = |arg: &str| {
        arg.trim_start_matches('-')
            .split('=')
            .next()
            .map(str::to_string)
    };
    let own: Vec<_> = server.args.iter().map(|arg| name(arg)).collect();
    args.retain(|arg| !own.contains(&name(arg)));
    args
}

/// Returns the first number of the version of `server`.
fn version_of(server: &ResolvedServer) -> Option<u32> {
    let output = version_output(&server.executable, server.environment.clone())?;
    major_version(&String::from_utf8_lossy(&output.stdout))
}

fn major_version(output: &str) -> Option<u32> {
    let (_, version) = output.split_once("clangd version ")?;
    version.split('.').next()?.trim().parse().ok()
}

/// Returns the options that keep `clangd` from leaving out references beyond the first 1,000, and
/// from refusing to rename something in more than 50 files. Older versions do not start with them.
/// Those of Apple count ahead of the others.
fn no_limits(version: Option<u32>) -> impl Iterator<Item = String> {
    let options = [(14, "--limit-references=0"), (16, "--rename-file-limit=0")];
    let is_known = move |since: u32| version.is_some_and(|version| version >= since);
    let known = options
        .into_iter()
        .filter(move |(since, _)| is_known(*since));
    known.map(|(_, option)| option.to_string())
}

/// Returns compiler options for files that nothing else is known about.
fn fallback_flags(server: &ResolvedServer) -> Vec<String> {
    // By default, it uses the headers of Visual Studio, whether there are any or not.
    let has_visual_studio = || {
        let is_set = |name: &str| server.environment.iter().any(|(key, _)| key == name);
        let installer = "Microsoft Visual Studio/Installer/vswhere.exe";
        is_set("INCLUDE")
            || env::var_os("ProgramFiles(x86)")
                .is_some_and(|dir| Path::new(&dir).join(installer).is_file())
    };
    if !cfg!(windows) || has_visual_studio() || find_programs(server, &["gcc"]).is_empty() {
        return Vec::new();
    }
    vec![format!("--target={}-w64-windows-gnu", env::consts::ARCH)]
}

fn find_programs(server: &ResolvedServer, names: &[&str]) -> Vec<PathBuf> {
    let path = server.path_env.as_deref().unwrap_or_default();
    let dirs: Vec<PathBuf> = env::split_paths(path).collect();
    let in_dirs = |name: &&str| {
        let found = dirs.iter().map(|dir| find_executable_in_dir(dir, name));
        found.flatten().collect::<Vec<_>>()
    };
    let found = names.iter().flat_map(in_dirs);
    found.filter(|program| server.may_run(program)).collect()
}

/// Returns true if `clangd` knows all files of the project that `file` belongs to.
pub fn has_compile_commands(file: &Path) -> bool {
    compile_commands_of(file).is_some()
}

/// Returns the file from which `clangd` learns how `file` is compiled.
pub(crate) fn compile_commands_of(file: &Path) -> Option<PathBuf> {
    let mut places = file.ancestors().skip(1).flat_map(|dir| {
        [
            dir.join(COMMANDS_FILE),
            dir.join("build").join(COMMANDS_FILE),
        ]
    });
    places.find(|place| place.is_file())
}

/// Returns the file with the options for everything around `file`, unless the nearest one with any is
/// [`COMMANDS_FILE`].
fn flags_of(file: &Path) -> Option<PathBuf> {
    let flags = file.ancestors().skip(1).map(|dir| dir.join(FLAGS_FILE));
    let flags = flags.clone().find(|flags| flags.is_file())?;
    let commands = compile_commands_of(file);
    let is_nearer = |commands: PathBuf| {
        let dir = commands.parent().map(|dir| match dir.ends_with("build") {
            true => dir.parent().unwrap_or(dir),
            false => dir,
        });
        dir.zip(flags.parent())
            .is_some_and(|(dir, other)| dir.starts_with(other))
    };
    (!commands.is_some_and(is_nearer)).then_some(flags)
}

/// Returns the options in the `text` of [`FLAGS_FILE`], one per line.
fn options_in(text: &str) -> Vec<String> {
    let lines = text.lines().map(str::trim);
    let options = lines.filter(|line| !line.is_empty() && !line.starts_with('#'));
    options.map(str::to_string).collect()
}

/// What `clangd` has read about how to compile the files of a project. It looks at most every five
/// seconds whether that is still true, so it has to be restarted after a change.
#[derive(Debug, Default)]
pub struct KnownOptions(HashMap<PathBuf, Option<Stamp>>);

/// Tells one version of a file from another.
type Stamp = (u64, Option<SystemTime>, Option<ContentId>);

impl KnownOptions {
    /// Returns true if any options for `file` are different from what they were in an earlier call,
    /// for it or for another file.
    pub fn have_changed(&mut self, file: &Path) -> bool {
        let dirs = file.ancestors().skip(1);
        let places = dirs.flat_map(|dir| {
            [
                dir.join(COMMANDS_FILE),
                dir.join("build").join(COMMANDS_FILE),
                dir.join(FLAGS_FILE),
                dir.join(CONFIG_FILE),
            ]
        });
        let mut changed = false;
        for place in places {
            let stamp = stamp_of(&place);
            let known = self.0.entry(place).or_insert(stamp);
            changed |= *known != stamp;
        }
        changed
    }
}

fn stamp_of(path: &Path) -> Option<Stamp> {
    let metadata = fs::metadata(path)
        .ok()
        .filter(|metadata| metadata.is_file())?;
    let size = metadata.len();
    let content = (size <= MAX_COMPARED_BYTES).then(|| ContentId::of_file(path));
    Some((size, metadata.modified().ok(), content.flatten()))
}

/// Returns what to say if uses may be missing from `known`, because the server leaves out parts of
/// files that it does not understand. All `opened` files mention the name.
pub(crate) fn hidden_uses(
    store: &DiagnosticsStore,
    opened: &[String],
    known: &Value,
    root: &Path,
) -> Option<String> {
    let known = known.as_array().into_iter().flatten();
    let known: HashSet<&str> = known.filter_map(|at| at["uri"].as_str()).collect();
    let is_hidden = |uri: &&String| !known.contains(uri.as_str()) && store.has_pushed_error(uri);
    let mut hidden = opened.iter().filter(is_hidden);
    let first = format_path_display(&uri_to_path(hidden.next()?).ok()?, Some(root));
    let files = match hidden.count() {
        0 => format!("{first} has errors and mentions"),
        others => format!("{first} and {others} more have errors and mention"),
    };
    Some(format!(
        "{files} this name without a known use, so uses may be missing"
    ))
}

impl LspClient {
    /// Has to be called before a version of a file is sent, which opens it if it `is_new`.
    pub(crate) fn note_clangd_version(&self, uri: &str, is_new: bool) {
        if self.progress().signal() != ReadinessSignal::EveryVersion {
            return;
        }
        let mut files = self.clangd_files();
        let work = files.entry(uri.to_string()).or_default();
        if is_new {
            *work = FileWork::default();
        } else {
            work.note_sent();
        }
    }

    /// Waits for the report on the version of `target`. There is one for each.
    ///
    /// The first one may still be about the old headers. Once these are read, the server says that it
    /// is idle, see [`FileWork`], although it only now has what it takes for the final report. It works
    /// on that before anything else that it is asked about the file.
    pub(crate) async fn settle_clangd(
        &self,
        target: &DiagnosticsTarget<'_>,
        deadline: Instant,
    ) -> Result<Verdict> {
        let mut activity = self.subscribe_activity();
        loop {
            activity.borrow_and_update();
            if !self.is_alive() {
                return Err(CallwakeError::ServerExited(
                    "process ended while waiting for diagnostics".into(),
                ));
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Ok(Verdict::partial(
                    "the language server has not reported on this version of the file",
                ));
            }
            let has_report = self.lock_diagnostics()?.has_fresh_push(
                target.uri,
                target.push_baseline,
                target.version,
            );
            let work = self.clangd_files().get(target.uri).map(FileWork::time_left);
            let time_left = work.flatten();
            if has_report && time_left == Some(Duration::ZERO) {
                let params = json!({ "textDocument": { "uri": target.uri } });
                let answer = self.request_within("textDocument/documentSymbol", params, remaining);
                match answer.await {
                    // Not every file has symbols, but the answer came in its turn.
                    Ok(_) | Err(CallwakeError::LspRpc { .. }) => {
                        return self.clangd_verdict(target.uri)
                    }
                    Err(CallwakeError::Timeout(_)) => continue,
                    Err(err) => return Err(err),
                }
            }
            let wait = time_left.filter(|left| !left.is_zero());
            let wait = wait.map_or(remaining, |left| left.min(remaining));
            let _ = timeout(wait, activity.changed()).await;
        }
    }

    fn clangd_verdict(&self, uri: &str) -> Result<Verdict> {
        let store = self.lock_diagnostics()?;
        Ok(match store.push_message_with_code(uri, MISSING_HEADER) {
            Some(message) => Verdict::partial(format!(
                "{message}, which may hide errors and lead to others; the include directories come \
                 from {COMMANDS_FILE} or {FLAGS_FILE}"
            )),
            None => Verdict::complete(),
        })
    }

    /// Tells the server which language the header at `path` is in: C if the whole project is, and else
    /// C++. On its own, it would take it for Objective-C++, in which some of both is wrong. The headers
    /// of Windows, for example, do not define `BOOL` there. With [`FLAGS_FILE`], it takes it for C, even
    /// if the options are only for C++.
    pub(crate) async fn tell_header_language(&self, path: &Path) -> Result<()> {
        let is_header = path.extension().is_some_and(|extension| extension == "h");
        if !is_header || self.progress().signal() != ReadinessSignal::EveryVersion {
            return Ok(());
        }
        let (header, root) = (path.to_path_buf(), self.diagnostics_root().to_path_buf());
        let known = self.is_c_project.get().copied();
        let fallback_flags = self.fallback_flags.clone();
        let find = move || {
            if is_objective_c(&header) {
                return None;
            }
            let (options, dir) = if let Some(flags) = flags_of(&header) {
                (options_in(&read_source_text(&flags).ok()?), flags)
            } else if has_compile_commands(&header) {
                return None;
            } else {
                (fallback_flags, header)
            };
            let is_c = match named_language(&options) {
                NamedLanguage::Any => known.unwrap_or_else(|| is_c_project(&root)),
                NamedLanguage::C => true,
                NamedLanguage::Cpp => false,
                NamedLanguage::Explicit => return None,
            };
            Some((is_c, options, dir))
        };
        let found = tokio::task::spawn_blocking(find)
            .await
            .map_err(DaemonError::BackgroundTask)?;
        let Some((is_c, options, place)) = found else {
            return Ok(());
        };
        if named_language(&options) == NamedLanguage::Any {
            let _ = self.is_c_project.set(is_c);
        }
        let (file, dir) = (display(path), display(place.parent().unwrap_or(&place)));
        let mut command = vec!["clang".to_string()];
        command.extend(options);
        command.push(if is_c { "-xc-header" } else { "-xc++-header" }.to_string());
        command.push(file.clone());
        let settings = json!({
            "compilationDatabaseChanges": {
                file: { "workingDirectory": dir, "compilationCommand": command }
            }
        });
        self.notify(
            "workspace/didChangeConfiguration",
            json!({ "settings": settings }),
        )
        .await
    }
}

/// What the options of a compiler say about the language.
#[derive(Debug, PartialEq, Eq)]
enum NamedLanguage {
    Any,
    /// A version of C.
    C,
    /// A version of C++.
    Cpp,
    /// The one to use for every file, no matter what it is called.
    Explicit,
}

fn named_language(options: &[String]) -> NamedLanguage {
    let is_explicit =
        |option: &String| option.starts_with("-x") || option.starts_with("--language");
    if options.iter().any(is_explicit) {
        return NamedLanguage::Explicit;
    }
    let mut versions = options.iter().rev().filter_map(|option| {
        let option = option.trim_start_matches(['-', '/']);
        option.strip_prefix("std=").or(option.strip_prefix("std:"))
    });
    match versions.next() {
        Some(version) if version.contains("++") => NamedLanguage::Cpp,
        Some(_) => NamedLanguage::C,
        None => NamedLanguage::Any,
    }
}

/// Returns `path` in the notation of the system, which the server compares it in.
fn display(path: &Path) -> String {
    strip_windows_verbatim_prefix(&path.to_string_lossy())
}

/// Returns true if the header at `path` contains anything that is neither C nor C++.
fn is_objective_c(path: &Path) -> bool {
    const DIRECTIVES: [&str; 5] = ["#import", "@interface", "@protocol", "@class", "@import"];
    read_source_text(path).is_ok_and(|text| {
        let mut lines = text.lines().map(str::trim_start);
        lines.any(|line| DIRECTIVES.iter().any(|word| line.starts_with(word)))
    })
}

/// Returns true if there is source code in C and none in C++ below `root`.
fn is_c_project(root: &Path) -> bool {
    let has = |extensions: &[&str]| {
        has_source_file(root, |path| {
            let extension = path.extension().and_then(|extension| extension.to_str());
            extension.is_some_and(|extension| extensions.contains(&extension))
        })
    };
    has(&["c"]) && !has(&["cc", "cpp", "cxx", "hh", "hpp", "hxx"])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::registry::{GlobalConfig, ResolutionSource};
    use crate::daemon::trust::WorkspaceTrust;
    use crate::lsp::diagnostics::DiagnosticItem;
    use crate::lsp::uri::path_to_uri;

    #[test]
    fn uses_in_files_with_errors_may_be_hidden() {
        let uris: Vec<String> = ["a", "b", "c", "d"]
            .iter()
            .map(|name| path_to_uri(&env::temp_dir().join(format!("{name}.cpp"))).unwrap())
            .collect();
        let item = |severity: u8| {
            let position = json!({ "line": 0, "character": 0 });
            json!({
                "range": { "start": position, "end": position },
                "severity": severity, "message": "no member named 'x'"
            })
        };
        let mut store = DiagnosticsStore::default();
        for (uri, severity) in [(&uris[0], 1), (&uris[1], 2), (&uris[2], 1)] {
            let item = DiagnosticItem::from_lsp_value(uri.clone(), &item(severity)).unwrap();
            store.update_push(uri.clone(), None, vec![item]);
        }
        let known = |uris: &[&String]| {
            let places = uris.iter().map(|uri| json!({ "uri": uri }));
            places.collect::<Value>()
        };
        let root = env::temp_dir();
        let hidden = |known: &Value| hidden_uses(&store, &uris, known, &root);
        let one = hidden(&known(&[&uris[2]])).unwrap();
        assert!(one.starts_with("a.cpp has errors and mentions"), "{one}");
        let both = hidden(&known(&[])).unwrap();
        assert!(both.starts_with("a.cpp and 1 more have errors"), "{both}");
        assert_eq!(hidden(&known(&[&uris[0], &uris[2]])), None);
    }

    #[test]
    fn compilers_are_only_asked_in_trusted_projects() {
        let tmp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        let [bin, project] = ["bin", "project"].map(|name| root.join(name));
        fs::create_dir_all(&bin).unwrap();
        fs::create_dir_all(&project).unwrap();
        let gcc = bin.join(if cfg!(windows) { "gcc.exe" } else { "gcc" });
        fs::write(&gcc, "").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&gcc, fs::Permissions::from_mode(0o755)).unwrap();
        }
        let mut server = ResolvedServer {
            preset_id: "clangd".to_string(),
            executable: bin.join("clangd"),
            args: Vec::new(),
            source: ResolutionSource::SystemPath,
            path_env: Some(bin.into()),
            environment: Vec::new(),
            trust: Some(WorkspaceTrust::new(&project, &GlobalConfig::default())),
            custom: None,
        };
        assert_eq!(extra_args(&server), ["--log=error"]);
        let trusted = GlobalConfig {
            trusted_workspaces: vec![project.clone()],
            ..GlobalConfig::default()
        };
        server.trust = Some(WorkspaceTrust::new(&project, &trusted));
        let expected = format!("--query-driver={}", display_path(&gcc));
        assert_eq!(extra_args(&server)[1..], [expected]);
    }

    #[test]
    fn limits_are_only_lifted_if_the_version_allows_it() {
        for (output, version) in [
            ("clangd version 22.1.0 (https://x)\nPlatform: a\n", Some(22)),
            ("Ubuntu clangd version 14.0.0-1ubuntu1.1\n", Some(14)),
            (
                "Apple clangd version 17.0.0 (clangd-1700.0.13.3)\n",
                Some(17),
            ),
            ("rustup 1.28\n", None),
        ] {
            assert_eq!(major_version(output), version, "{output}");
        }
        let count = |version| no_limits(version).count();
        assert_eq!([None, Some(13), Some(14)].map(count), [0, 0, 1]);
        assert_eq!([Some(15), Some(16), Some(22)].map(count), [1, 2, 2]);
    }

    #[test]
    fn objective_c_is_recognized_by_its_directives() {
        let tmp = tempfile::tempdir().unwrap();
        let header = tmp.path().join("a.h");
        for (text, expected) in [
            ("#import <Foundation/Foundation.h>\n", true),
            ("#pragma once\n  @interface Shop : NSObject\n@end\n", true),
            ("#include <windows.h>\n// see #import\nBOOL f();\n", false),
            ("", false),
        ] {
            fs::write(&header, text).unwrap();
            assert_eq!(is_objective_c(&header), expected, "{text}");
        }
    }

    /// Returns whether the work is done after each of the `states`.
    fn done_after(work: &mut FileWork, states: &[&str]) -> Vec<bool> {
        let is_done = |state: &&str| {
            work.on_status(state);
            work.time_left() == Some(Duration::ZERO)
        };
        states.iter().map(is_done).collect()
    }

    #[test]
    fn a_file_is_not_done_before_its_headers_are_read() {
        let mut work = FileWork::default();
        let states = ["parsing includes, running Update", "idle"];
        assert_eq!(done_after(&mut work, &states), [false, true]);

        work.note_sent();
        assert_eq!(work.time_left(), None);
        let states = [
            "file is queued",
            "parsing includes, parsing main file",
            "idle",
            "idle",
        ];
        assert_eq!(done_after(&mut work, &states), [false, false, true, true]);

        // The thread for the headers wakes up late.
        work.note_sent();
        let states = ["file is queued", "idle", "parsing includes", "idle"];
        assert_eq!(done_after(&mut work, &states), [false, false, false, true]);
    }

    #[test]
    fn versions_that_overlap_need_more_time() {
        let mut work = FileWork::default();
        done_after(&mut work, &["parsing includes"]);
        work.note_sent();
        let states = ["idle", "file is queued", "parsing includes", "idle"];
        assert_eq!(done_after(&mut work, &states), [false; 4]);
        assert!(work.time_left().is_some_and(|left| left <= IDLE_LIMIT));
        work.idle_since = Instant::now().checked_sub(IDLE_LIMIT);
        assert_eq!(work.time_left(), Some(Duration::ZERO));
        // The next one is certain again.
        work.note_sent();
        assert!(!work.overlaps);
    }

    #[test]
    fn options_name_the_language() {
        let named = |text: &str| named_language(&options_in(text));
        assert_eq!(named("# all\n\n-Icore\n"), NamedLanguage::Any);
        assert_eq!(named("-std=c++17\n  -Icore  \n"), NamedLanguage::Cpp);
        assert_eq!(named("-std=c++17\n-std=gnu11\n"), NamedLanguage::C);
        assert_eq!(named("--std=gnu++20\n"), NamedLanguage::Cpp);
        assert_eq!(named("-std=c++17\n-xc++\n"), NamedLanguage::Explicit);
    }

    #[test]
    fn the_nearest_options_count() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let header = root.join("lib/src/a.h");
        fs::create_dir_all(root.join("lib/build")).unwrap();
        fs::create_dir_all(root.join("lib/src")).unwrap();
        let mut known = KnownOptions::default();
        assert!(!known.have_changed(&header));
        assert_eq!(flags_of(&header), None);

        let flags = root.join(FLAGS_FILE);
        fs::write(&flags, "-Da\n").unwrap();
        assert!(known.have_changed(&header));
        assert_eq!(flags_of(&header), Some(flags.clone()));

        let mut known = KnownOptions::default();
        assert!(!known.have_changed(&header));
        fs::write(&flags, "-Db\n").unwrap();
        assert!(known.have_changed(&root.join("main.cpp")));

        fs::write(root.join("lib/build").join(COMMANDS_FILE), "[]").unwrap();
        assert_eq!(flags_of(&header), None);
        fs::write(root.join("lib/src").join(FLAGS_FILE), "").unwrap();
        assert_eq!(
            flags_of(&header),
            Some(root.join("lib/src").join(FLAGS_FILE))
        );
    }

    #[test]
    fn projects_without_any_cpp_are_c() {
        let tmp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(root.join("src/a.h"), "").unwrap();
        assert!(!is_c_project(&root));
        fs::write(root.join("src/a.c"), "").unwrap();
        assert!(is_c_project(&root));
        fs::write(root.join("b.cpp"), "").unwrap();
        assert!(!is_c_project(&root));
    }

    #[test]
    fn compile_commands_are_found_like_clangd_does() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("src/a/b.c");
        assert!(!has_compile_commands(&file));
        fs::create_dir_all(tmp.path().join("build")).unwrap();
        fs::write(tmp.path().join("build").join(COMMANDS_FILE), "[]").unwrap();
        assert!(has_compile_commands(&file));
    }
}
