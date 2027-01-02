//! Starts `jdtls`, the language server for Java, and waits for its results.
//!
//! It differs from all others in four ways. It is a Java program that comes with a script which
//! needs Python, so it is started without that. It loads a project by running its Gradle or Maven
//! build, together with any annotation processors, so only projects that the user trusts get one. And
//! it reports without saying on which version of a file, so it is asked instead, see
//! [`LspClient::settle_java`]. Finally, it puts the changes of files that it is told about into a
//! queue, and answers whatever it is asked in the meantime from what it knew before, see
//! [`change_mark`].

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use tokio::time::timeout;

use crate::daemon::registry::{find_executable_in_dir, ResolvedServer};
use crate::daemon::root::{is_file_on_disk, is_path_within_root};
use crate::error::{CallwakeError, Result};
use crate::lsp::client::LspClient;
use crate::lsp::data::prepare_data_dir;
use crate::lsp::diagnostics::DiagnosticItem;
use crate::lsp::readiness::QueryScope;
use crate::lsp::untrusted::check_trust;
use crate::lsp::uri::{display_path, path_to_uri};
use crate::lsp::verdict::Verdict;

/// Oldest version of Java that the server runs on, from the given version of the server on. Its own
/// script asks for less than it needs.
const MIN_JAVA: [((u32, u32), u32); 2] = [((0, 0), 21), ((1, 64), 25)];

/// Start of the name of the file that has the version of the server in its name.
const CORE: &str = "org.eclipse.jdt.ls.core_";

/// Start of the name of a file that does not exist, followed by a number. See [`change_mark`].
const CHANGE_MARK: &str = ".callwake-change-";

/// Java versions from this one on limit the size of XML files to less than some libraries have.
const JAVA_WITH_XML_LIMITS: u32 = 24;

/// Start of the name of the program to run, followed by its version.
const LAUNCHER: &str = "org.eclipse.equinox.launcher_";

/// Notification that tells when the project is loaded, and how that went.
pub const STATUS_METHOD: &str = "language/status";

/// Notification that makes the server look at a build again, and tell how that went. It loads a
/// changed one without that, but does not say when it has become broken or is corrected.
const UPDATE_METHOD: &str = "java/projectConfigurationsUpdate";

/// What is said about a file that the build does not know.
pub(super) const OUTSIDE_SOURCES: &str =
    "outside of the source folders of the project, so only its syntax was checked";

/// What is said about a build that is not applied as it is written.
pub const BUILD_FAILED: &str = "the Gradle or Maven build could not be loaded without errors";

/// Request that returns once all changes are taken into account.
const BUILD_REQUEST: &str = "java/buildWorkspace";

/// Results of [`BUILD_REQUEST`]: succeeded, and finished with errors in the code.
const BUILD_FINISHED: [u64; 2] = [1, 2];

/// Command that reports on a file before it returns.
const REPORT_COMMAND: &str = "java.project.refreshDiagnostics";

/// Reported in place of the numbers of the compiler.
const SYNTAX_CODE: &str = "syntax";

/// Returns true for files that say how a project is built with Gradle or Maven.
pub fn is_build_file(path: &Path) -> bool {
    const ENDS: [&str; 3] = [".gradle", ".gradle.kts", ".versions.toml"];
    const NAMES: [&str; 3] = ["pom.xml", "gradle.properties", "gradle-wrapper.properties"];
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    NAMES.contains(&&*name) || ENDS.iter().any(|end| name.ends_with(end))
}

/// Returns true for a message in the log about a build with Gradle that is broken, such as
/// `Synchronize project shop failed due to an error connecting to the Gradle build.`
pub fn has_failed_to_load(message: &str) -> bool {
    message.contains("Synchronize ") && message.contains(" failed due to ")
}

/// Returns true for a message in the log about loading a build for an [`UPDATE_METHOD`] that ended
/// without a status.
pub fn has_given_up(message: &str) -> bool {
    message.contains("An internal error occurred during: \"Updating project configurations\"")
}

/// Every [`UPDATE_METHOD`] that was sent, and how loading the build went.
///
/// The server does one after another, and answers each of them, but does not say which one it means.
#[derive(Debug, Clone, Default)]
pub struct BuildUpdates {
    unanswered: u32,
    /// It said that the build could not be loaded, and has yet to answer.
    has_failed: bool,
}

impl BuildUpdates {
    pub fn note_sent(&mut self) {
        self.unanswered += 1;
    }

    /// Notes a message as in [`has_failed_to_load`]. Returns false if an answer will follow.
    pub fn note_failure(&mut self) -> bool {
        self.has_failed = true;
        self.unanswered == 0
    }

    /// Returns whether the build was loaded without errors, or `None` if that is about a state from
    /// before the latest change.
    pub fn on_answer(&mut self, is_ok: bool) -> Option<bool> {
        let has_failed = std::mem::take(&mut self.has_failed);
        self.unanswered = self.unanswered.saturating_sub(1);
        (self.unanswered == 0).then_some(is_ok && !has_failed)
    }
}

/// Returns the files for which the server has to load builds again after `changed` in `root`.
pub fn builds_to_load<'a>(changed: impl Iterator<Item = &'a Path>, root: &Path) -> Vec<PathBuf> {
    let mut files: Vec<PathBuf> = changed
        .filter(|path| is_build_file(path))
        .map(|path| {
            let is_maven = path.file_name().is_some_and(|name| name == "pom.xml");
            let all = path.ancestors().skip(1);
            let mut dirs = all.take_while(|dir| is_path_within_root(dir, root));
            // A build with Gradle is loaded as a whole.
            let has_settings = |dir: &&Path| {
                let names = ["settings.gradle", "settings.gradle.kts"];
                names.iter().any(|name| dir.join(name).is_file())
            };
            let build = (!is_maven).then(|| dirs.find(has_settings).unwrap_or(root));
            build
                .and_then(main_build_file)
                .unwrap_or_else(|| path.to_path_buf())
        })
        .collect();
    files.sort();
    files.dedup();
    files
}

/// Returns the file that the build of the project in `root` begins with.
fn main_build_file(root: &Path) -> Option<PathBuf> {
    const NAMES: [&str; 5] = [
        "build.gradle",
        "build.gradle.kts",
        "settings.gradle",
        "settings.gradle.kts",
        "pom.xml",
    ];
    let mut files = NAMES.iter().map(|name| root.join(name));
    files.find(|file| is_file_on_disk(file))
}

pub fn initialization_options() -> Value {
    json!({
        "settings": {
            "java": {
                "autobuild": { "enabled": true },
                // Builds are loaded again at [`UPDATE_METHOD`]. On its own, it does not tell when it
                // is done with that, and answers the method without having done anything.
                "configuration": { "updateBuildConfiguration": "disabled" },
                "import": {
                    "gradle": { "enabled": true },
                    "maven": { "enabled": true },
                    "exclusions": [
                        "**/node_modules/**",
                        "**/.metadata/**",
                        "**/archetype-resources/**",
                        "**/META-INF/maven/**"
                    ]
                },
                "maven": { "downloadSources": false },
                "eclipse": { "downloadSources": false },
                "references": { "includeDecompiledSources": false },
                "telemetry": { "enabled": false }
            }
        },
        "extendedClientCapabilities": { "shouldLanguageServerExitOnShutdown": true }
    })
}

/// Returns the program and arguments that start `server` for the project in `root`.
pub fn launch_command(server: &ResolvedServer, root: &Path) -> Result<(PathBuf, Vec<String>)> {
    check_trust(server)?;
    let data = prepare_data_dir("jdtls", root)?;
    let workspace = display_path(&data.join("data"));
    let Some((home, launcher)) = find_home(&server.executable) else {
        // Some systems install a script of their own, which knows where everything is.
        let mut args = server.args.clone();
        args.extend(["-data".to_string(), workspace]);
        return Ok((server.executable.clone(), args));
    };
    let needed = needed_java(&home);
    let (java, version) = find_java(server, needed).ok_or_else(|| {
        CallwakeError::Config(format!(
            "jdtls needs Java {needed} or later, which is neither in JAVA_HOME nor in PATH"
        ))
    })?;
    let mut args = vec![
        "-Declipse.application=org.eclipse.jdt.ls.core.id1".to_string(),
        "-Dosgi.bundles.defaultStartLevel=4".to_string(),
        "-Declipse.product=org.eclipse.jdt.ls.core.product".to_string(),
        "-Dosgi.checkConfiguration=true".to_string(),
        format!(
            "-Dosgi.sharedConfiguration.area={}",
            display_path(&home.join(config_dir(&home)))
        ),
        "-Dosgi.sharedConfiguration.area.readOnly=true".to_string(),
        "-Dosgi.configuration.cascaded=true".to_string(),
        // Keeps `.project`, `.classpath` and `.settings` out of the project.
        "-Djava.import.generatesMetadataFilesAtProjectRoot=false".to_string(),
        "-XX:+UseParallelGC".to_string(),
        "-XX:GCTimeRatio=4".to_string(),
        "-XX:AdaptiveSizePolicyWeight=90".to_string(),
        "-Xmx2G".to_string(),
    ];
    if version >= JAVA_WITH_XML_LIMITS {
        args.push("-Djdk.xml.maxGeneralEntitySizeLimit=0".to_string());
        args.push("-Djdk.xml.totalEntitySizeLimit=0".to_string());
    }
    let rest = [
        "--add-modules=ALL-SYSTEM",
        "--add-opens",
        "java.base/java.util=ALL-UNNAMED",
        "--add-opens",
        "java.base/java.lang=ALL-UNNAMED",
        "-jar",
        &display_path(&launcher),
        "-configuration",
        &display_path(&data.join("config")),
        "-data",
        &workspace,
    ];
    args.extend(rest.map(str::to_string));
    args.extend(server.args.iter().cloned());
    Ok((java, args))
}

/// Finds the directory that contains the server which `executable` starts, and the program in it.
fn find_home(executable: &Path) -> Option<(PathBuf, PathBuf)> {
    let executable = fs::canonicalize(executable).ok()?;
    let around = executable.ancestors().skip(1).take(3);
    let mut homes = around.flat_map(|dir| {
        // The latter two are those of Homebrew and Arch Linux.
        [
            dir.to_path_buf(),
            dir.join("libexec"),
            dir.join("share/java/jdtls"),
        ]
    });
    homes.find_map(|home| {
        let plugins = fs::read_dir(home.join("plugins")).ok()?;
        let mut launchers: Vec<PathBuf> = plugins
            .filter_map(|entry| Some(entry.ok()?.path()))
            .filter(|path| {
                let name = path.file_name().unwrap_or_default().to_string_lossy();
                name.starts_with(LAUNCHER) && name.ends_with(".jar")
            })
            .collect();
        launchers.sort();
        Some((home, launchers.pop()?))
    })
}

/// Returns the name of the configuration for this system.
fn config_dir(home: &Path) -> &'static str {
    let (name, arm_name) = if cfg!(windows) {
        ("config_win", "config_win")
    } else if cfg!(target_os = "macos") {
        ("config_mac", "config_mac_arm")
    } else {
        ("config_linux", "config_linux_arm")
    };
    if cfg!(target_arch = "aarch64") && home.join(arm_name).is_dir() {
        arm_name
    } else {
        name
    }
}

/// Returns what keeps `server` from starting on this system, if anything.
pub fn missing_java(server: &ResolvedServer) -> Option<String> {
    let (home, _) = find_home(&server.executable)?;
    let needed = needed_java(&home);
    let is_missing = find_java(server, needed).is_none();
    is_missing.then(|| format!("needs Java {needed} or later, in PATH or JAVA_HOME"))
}

/// Returns the oldest version of Java that the server in `home` runs on.
fn needed_java(home: &Path) -> u32 {
    let files = fs::read_dir(home.join("plugins")).ok();
    let version = files.into_iter().flatten().flatten().find_map(|file| {
        let name = file.file_name().into_string().ok()?;
        let mut parts = name.strip_prefix(CORE)?.split('.');
        let mut number = || parts.next()?.parse().ok();
        Some((number()?, number()?))
    });
    let mut newest_first = MIN_JAVA.iter().rev();
    let known = newest_first.find(|(since, _)| version.is_some_and(|version| version >= *since));
    known.map_or(MIN_JAVA[0].1, |(_, java)| *java)
}

/// Finds a Java that is at least as recent as `needed`: the one of the user, or any that is
/// installed next to it.
fn find_java(server: &ResolvedServer, needed: u32) -> Option<(PathBuf, u32)> {
    let mut variables = server.environment.iter();
    let java_home = variables.find(|(name, _)| name.eq_ignore_ascii_case("JAVA_HOME"));
    let java_home = java_home.map(|(_, dir)| PathBuf::from(dir).join("bin"));
    let path = server.path_env.as_deref().unwrap_or_default();
    let dirs: Vec<PathBuf> = java_home
        .into_iter()
        .chain(std::env::split_paths(path))
        .collect();
    let mut found = dirs.iter().filter_map(|dir| {
        let java = find_executable_in_dir(dir, "java").filter(|java| server.may_run(java))?;
        // Leads out of directories that only contain links to the real one.
        let real = fs::canonicalize(&java).ok()?;
        Some((java, java_version(real.parent()?.parent()?)?))
    });
    if let Some(found) = found.find(|(_, version)| *version >= needed) {
        return Some(found);
    }
    let siblings = dirs
        .iter()
        .filter(|dir| find_executable_in_dir(dir, "java").is_some())
        .filter_map(|dir| dir.parent()?.parent());
    let system: &[&str] = if cfg!(windows) {
        &[]
    } else {
        &["/usr/lib/jvm", "/Library/Java/JavaVirtualMachines"]
    };
    let mut newest: Option<(PathBuf, u32)> = None;
    for dir in siblings.chain(system.iter().map(Path::new)) {
        for home in fs::read_dir(dir).ok().into_iter().flatten().flatten() {
            for home in [home.path(), home.path().join("Contents/Home")] {
                let java = find_executable_in_dir(&home.join("bin"), "java");
                let Some(java) = java.filter(|java| server.may_run(java)) else {
                    continue;
                };
                let version = java_version(&home).unwrap_or_default();
                let best = newest.as_ref().map_or(needed - 1, |(_, version)| *version);
                if version > best {
                    newest = Some((java, version));
                }
            }
        }
    }
    newest
}

/// Reads the version from the file that every Java installation contains.
fn java_version(home: &Path) -> Option<u32> {
    let release = fs::read_to_string(home.join("release")).ok()?;
    let mut lines = release.lines();
    let version = lines.find_map(|line| line.strip_prefix("JAVA_VERSION="))?;
    let version = version.trim().trim_matches('"');
    // Java 8 calls itself 1.8.
    let version = version.strip_prefix("1.").unwrap_or(version);
    let digits = version.split(|c: char| !c.is_ascii_digit()).next()?;
    digits.parse().ok()
}

/// Returns the URI of a file next to the project in `root` that never existed. Told after some
/// changes that it was deleted, the server reports that it has no errors once it has taken in all of
/// them, because it goes through its queue in order.
pub fn change_mark(root: &Path, number: u64) -> Result<String> {
    path_to_uri(
        &root
            .parent()
            .unwrap_or(root)
            .join(format!("{CHANGE_MARK}{number}")),
    )
}

/// Returns the number of a [`change_mark`].
pub fn marked_change(uri: &str) -> Option<u64> {
    let (_, name) = uri.rsplit_once('/')?;
    name.strip_prefix(CHANGE_MARK)?.parse().ok()
}

impl LspClient {
    /// Waits until the server has taken all changes of files into account. Returns false if that
    /// takes longer than `limit`.
    ///
    /// Opening a file is no change, so that a directory is only built once for all of its files.
    pub(crate) async fn build_java(&self, limit: Duration) -> Result<bool> {
        let deadline = Instant::now() + limit;
        // Most of those that wait for a build then need none of their own.
        let Ok(_turn) = timeout(limit, self.build_turn().lock()).await else {
            return Ok(false);
        };
        let (edits, built) = self.edits_sent_and_built();
        if edits == built {
            return Ok(true);
        }
        // It starts with the build it knows, and does not say so if that has become broken since.
        if !self.has_asked_for_build().swap(true, Ordering::SeqCst) {
            let has_failed = self.progress().config_problem().is_some();
            if let Some(file) = main_build_file(self.diagnostics_root()).filter(|_| !has_failed) {
                self.update_java_builds(&[file]).await?;
            }
        }
        if !self.wait_until_loaded(QueryScope::File, deadline).await? {
            return Ok(false);
        }
        if !self.await_marked_changes(deadline).await? {
            return Ok(false);
        }
        let left = deadline.saturating_duration_since(Instant::now());
        match self.request_within(BUILD_REQUEST, json!(false), left).await {
            Ok(status) => {
                let status = status.as_u64();
                let is_built = status.is_some_and(|status| BUILD_FINISHED.contains(&status));
                if is_built {
                    self.note_built(edits);
                }
                Ok(is_built)
            }
            Err(CallwakeError::Timeout(_) | CallwakeError::LspRpc { .. }) => Ok(false),
            Err(err) => Err(err),
        }
    }

    /// Makes the server load the builds with these files again, and counts the project as loading
    /// until it has told how that went.
    pub(crate) async fn update_java_builds(&self, files: &[PathBuf]) -> Result<()> {
        if files.is_empty() {
            return Ok(());
        }
        let mut files = files.to_vec();
        if self.progress().config_problem().is_some() {
            // With Maven, a broken module also leaves errors in those that use it.
            let main = main_build_file(self.diagnostics_root());
            files.extend(main.filter(|main| !files.contains(main)));
        }
        let uris = files.iter().map(|file| path_to_uri(file));
        let files: Vec<_> = uris
            .map(|uri| uri.map(|uri| json!({ "uri": uri })))
            .collect::<Result<_>>()?;
        self.expect_project_reload();
        self.notify(UPDATE_METHOD, json!({ "identifiers": files }))
            .await
    }

    /// Asks for the diagnostics of `uri`. Whatever the server reports on its own may be about an
    /// earlier version of any file.
    pub(crate) async fn settle_java(&self, uri: &str, deadline: Instant) -> Result<Verdict> {
        let left = || deadline.saturating_duration_since(Instant::now());
        if !self.build_java(left()).await? {
            return Ok(Verdict::partial(
                "the language server is still building the project",
            ));
        }
        let before = self.lock_diagnostics()?.push_revision(uri);
        let params = json!({
            "command": REPORT_COMMAND,
            "arguments": [uri, "thisFile", false]
        });
        match self
            .request_within("workspace/executeCommand", params, left())
            .await
        {
            Ok(_) | Err(CallwakeError::Timeout(_) | CallwakeError::LspRpc { .. }) => {}
            Err(err) => return Err(err),
        }
        let store = self.lock_diagnostics()?;
        if store.push_revision(uri) == before {
            return Ok(Verdict::partial(
                "the language server has not reported on this version of the file",
            ));
        }
        Ok(store
            .push_gap(uri)
            .map_or_else(Verdict::complete, Verdict::partial))
    }
}

/// Returns the name to report for an error number of the compiler. It has no others, and nothing
/// can be looked up with the numbers.
pub(super) fn code_name(code: &str) -> Option<&'static str> {
    const SYNTAX: u32 = 0x4000_0000;
    let code: u32 = code.parse().ok()?;
    (code & SYNTAX != 0).then_some(SYNTAX_CODE)
}

/// Returns the number of the compiler for a name that it does not know, by which the server decides
/// what to suggest. Reports lack it, see [`code_name`].
pub(super) fn unknown_name_code(message: &str) -> Option<&'static str> {
    const UNDEFINED_TYPE: &str = "16777218";
    const UNDEFINED_NAME: &str = "570425394";
    if message.ends_with(" cannot be resolved to a type") {
        return Some(UNDEFINED_TYPE);
    }
    message
        .ends_with(" cannot be resolved")
        .then_some(UNDEFINED_NAME)
}

/// Removes the note that the server could not look at all of a file from `items`, together with
/// what it wrongly takes for errors because of that. Returns what is missing.
pub(super) fn take_gap(items: &mut Vec<DiagnosticItem>) -> Option<&'static str> {
    let is_java = |item: &DiagnosticItem| item.source.as_deref() == Some("Java");
    let mut has = |text: &str| {
        let count = items.len();
        items.retain(|item| !(is_java(item) && item.message.contains(text)));
        items.len() < count
    };
    if has("is not on the classpath of project") {
        // Everything that the file imports seems to be missing.
        items.retain(|item| !is_java(item) || item.code.as_deref() == Some(SYNTAX_CODE));
        return Some(OUTSIDE_SOURCES);
    }
    has("only syntax errors are reported").then_some(
        "the file belongs to no Java project that could be loaded, so only its syntax was checked",
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::registry::{GlobalConfig, ResolutionSource};
    use crate::daemon::trust::WorkspaceTrust;

    #[test]
    fn a_build_is_loaded_as_a_whole() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        for file in [
            "settings.gradle",
            "build.gradle",
            "tools/settings.gradle.kts",
        ] {
            let path = root.join(file);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, "").unwrap();
        }
        let builds = |changed: &[&str]| -> Vec<PathBuf> {
            let changed: Vec<_> = changed.iter().map(|file| root.join(file)).collect();
            builds_to_load(changed.iter().map(PathBuf::as_path), root)
        };
        let main = root.join("build.gradle");
        let changed = [
            "core/build.gradle",
            "app/build.gradle",
            "core/src/Price.java",
        ];
        assert_eq!(builds(&changed), std::slice::from_ref(&main));
        assert_eq!(builds(&["gradle/libs.versions.toml"]), [main]);
        let tools = root.join("tools/settings.gradle.kts");
        assert_eq!(builds(&["tools/a/build.gradle.kts"]), [tools]);
        // With Maven, each module is.
        let modules = ["a/pom.xml", "b/pom.xml"];
        assert_eq!(builds(&modules), modules.map(|file| root.join(file)));
        assert!(builds(&["core/src/Price.java"]).is_empty());
    }

    #[test]
    fn files_of_the_build_are_known() {
        for (name, expected) in [
            ("build.gradle", true),
            ("app/settings.gradle.kts", true),
            ("gradle/libs.versions.toml", true),
            ("gradle/wrapper/gradle-wrapper.properties", true),
            ("pom.xml", true),
            ("Cargo.toml", false),
            ("src/Gradle.java", false),
        ] {
            assert_eq!(is_build_file(Path::new(name)), expected, "{name}");
        }
        let tmp = tempfile::tempdir().unwrap();
        assert_eq!(main_build_file(tmp.path()), None);
        for name in ["pom.xml", "settings.gradle.kts"] {
            let file = tmp.path().join(name);
            fs::write(&file, "").unwrap();
            assert_eq!(main_build_file(tmp.path()), Some(file));
        }
    }

    #[test]
    fn only_syntax_errors_of_files_outside_the_project_are_kept() {
        let report = |lines: &[(&str, &str)]| -> Vec<DiagnosticItem> {
            let items = lines.iter().map(|(code, message)| {
                let position = json!({ "line": 0, "character": 0 });
                let range = json!({ "start": position, "end": position });
                let item = json!({
                    "range": range, "code": code, "message": message, "source": "Java"
                });
                DiagnosticItem::from_lsp_value("file:///a/Old.java".into(), &item).unwrap()
            });
            items.collect()
        };
        let codes = |items: &[DiagnosticItem]| -> Vec<Option<String>> {
            items.iter().map(|item| item.code.clone()).collect()
        };
        let missing = ("570425394", "Missing cannot be resolved");
        let syntax = ("1610612976", "Syntax error, insert \")\"");
        let syntax_code = Some(SYNTAX_CODE.to_string());

        let mut items = report(&[missing, syntax]);
        assert_eq!(take_gap(&mut items), None);
        assert_eq!(codes(&items), [None, syntax_code.clone()]);

        let outside = "Old.java is not on the classpath of project shop, it will not be compiled";
        let mut items = report(&[("32", outside), missing, syntax]);
        assert!(take_gap(&mut items).unwrap().contains("source folders"));
        assert_eq!(codes(&items), std::slice::from_ref(&syntax_code));

        let alone = "Old.java is a non-project file, only syntax errors are reported";
        let mut items = report(&[("16", alone), syntax]);
        assert!(take_gap(&mut items).unwrap().contains("no Java project"));
        assert_eq!(codes(&items), [syntax_code]);
    }

    fn java_home(dir: &Path, version: &str) -> PathBuf {
        let bin = dir.join("bin");
        fs::create_dir_all(&bin).unwrap();
        fs::write(dir.join("release"), format!("JAVA_VERSION=\"{version}\"\n")).unwrap();
        let java = bin.join(if cfg!(windows) { "java.exe" } else { "java" });
        fs::write(&java, "").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&java, fs::Permissions::from_mode(0o755)).unwrap();
        }
        java
    }

    fn server(dir: &Path, javas: &[&Path]) -> ResolvedServer {
        let bins = javas.iter().map(|home| home.join("bin"));
        ResolvedServer {
            preset_id: "jdtls".to_string(),
            executable: dir.join("jdtls/bin/jdtls"),
            args: Vec::new(),
            source: ResolutionSource::SystemPath,
            path_env: Some(std::env::join_paths(bins).unwrap()),
            environment: Vec::new(),
            trust: None,
            custom: None,
        }
    }

    #[test]
    fn a_recent_java_is_found() {
        let tmp = tempfile::tempdir().unwrap();
        // No system has the newest one, which would be found as well.
        let [old, recent, newest] = ["jdk8", "jdk21", "jdk99"].map(|name| tmp.path().join(name));
        java_home(&old, "1.8.0_442");
        let recent_java = java_home(&recent, "21.0.4");
        assert_eq!(java_version(&old), Some(8));

        let both = server(tmp.path(), &[&old, &recent]);
        assert_eq!(find_java(&both, 21), Some((recent_java.clone(), 21)));
        assert_eq!(find_java(&both, 99), None);
        // Next to one that is too old.
        let only_old = server(tmp.path(), &[&old]);
        let newest_java = java_home(&newest, "99.0.1");
        assert_eq!(find_java(&only_old, 21), Some((newest_java.clone(), 99)));
        // The one of the user is recent, but not enough for this server.
        assert_eq!(find_java(&both, 99), Some((newest_java.clone(), 99)));
        let mut with_home = both;
        with_home.environment = vec![("JAVA_HOME".into(), newest.into())];
        assert_eq!(find_java(&with_home, 21), Some((newest_java, 99)));
    }

    #[test]
    fn newer_servers_need_a_newer_java() {
        let tmp = tempfile::tempdir().unwrap();
        assert_eq!(needed_java(tmp.path()), 21);
        for (version, java) in [
            ("1.9.0.202202", 21),
            ("1.63.0.202610191418", 21),
            ("1.64.0.202612071418", 25),
            ("2.0.0", 25),
        ] {
            let home = tmp.path().join(version);
            fs::create_dir_all(home.join("plugins")).unwrap();
            let core = format!("org.eclipse.jdt.ls.core_{version}.jar");
            fs::write(home.join("plugins").join(core), "").unwrap();
            assert_eq!(needed_java(&home), java, "{version}");
        }
    }

    #[test]
    fn marks_are_told_from_files() {
        let root = Path::new(if cfg!(windows) {
            "C:\\a b\\shop"
        } else {
            "/a b/shop"
        });
        let mark = change_mark(root, 12).unwrap();
        assert!(mark.ends_with("/.callwake-change-12"), "{mark}");
        assert!(!mark.contains("shop"), "{mark}");
        assert_eq!(marked_change(&mark), Some(12));
        assert_eq!(marked_change("file:///a/Shop.java"), None);
        assert!(change_mark(Path::new(if cfg!(windows) { "C:\\" } else { "/" }), 1).is_ok());
    }

    #[test]
    fn the_server_is_started_without_its_script() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("jdtls");
        for dir in ["bin", "plugins"] {
            fs::create_dir_all(home.join(dir)).unwrap();
        }
        fs::write(home.join("bin/jdtls"), "").unwrap();
        assert_eq!(find_home(&home.join("bin/jdtls")), None);
        for name in [
            "org.eclipse.equinox.launcher.win32.win32.x86_64_1.2.jar",
            "org.eclipse.equinox.launcher_1.7.0.jar",
        ] {
            fs::write(home.join("plugins").join(name), "").unwrap();
        }
        let (found, launcher) = find_home(&home.join("bin/jdtls")).unwrap();
        assert_eq!(found, fs::canonicalize(&home).unwrap());
        assert!(launcher.ends_with("org.eclipse.equinox.launcher_1.7.0.jar"));
    }

    #[test]
    fn builds_of_other_languages_only_run_in_trusted_projects() {
        let tmp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        for id in [
            "roslyn-language-server",
            "csharp-ls",
            "kotlin-lsp",
            "expert",
            "sourcekit-lsp",
            "metals",
            "zls",
            "ruby-lsp",
            "sorbet",
        ] {
            let mut server = server(tmp.path(), &[]);
            server.preset_id = id.to_string();
            server.executable = tmp.path().join(id);
            server.trust = Some(WorkspaceTrust::new(&root, &GlobalConfig::default()));
            let error = check_trust(&server).unwrap_err().to_string();
            assert!(
                error.contains(id) && error.contains("trusted_workspaces"),
                "{error}"
            );
        }
    }

    #[test]
    fn builds_only_run_in_trusted_projects() {
        let tmp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        let mut server = server(&root, &[]);
        server.trust = Some(WorkspaceTrust::new(&root, &GlobalConfig::default()));
        let error = launch_command(&server, &root).unwrap_err().to_string();
        assert!(error.contains("trusted_workspaces"), "{error}");

        let trusted = GlobalConfig {
            trusted_workspaces: vec![root.clone()],
            ..GlobalConfig::default()
        };
        server.trust = Some(WorkspaceTrust::new(&root, &trusted));
        assert!(check_trust(&server).is_ok());
    }
}
