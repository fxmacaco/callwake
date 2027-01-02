//! What is special about `sourcekit-lsp`, the server of the Swift project.
//!
//! It builds an index of the package in the background, and prepares the modules that a file
//! imports. One of its requests returns once all of that is up to date.
//!
//! Two of its answers look like a file without errors, and are not: of a file that it cannot
//! compile because no target has it, it only checks the syntax, and while the compiler behind it
//! starts again after a crash, it finds nothing at all. So it is asked about both.
//!
//! No target has any file if the package cannot be loaded, which it only writes into its own log.

use std::env;
use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use tokio::process::Command;
use tokio::sync::Mutex as AsyncMutex;
use tokio::time::timeout;

use crate::daemon::languages::Language;
use crate::daemon::registry::{version_output, ResolvedServer};
use crate::error::{CallwakeError, Result};
use crate::lsp::client::LspClient;
use crate::lsp::launch::Launch;
use crate::lsp::masking::mask_comments;
use crate::lsp::readiness::ReadinessSignal;
use crate::lsp::settle::{NO_REPORT, STILL_ANALYZING};
use crate::lsp::uri::{normalize_uri, uri_to_path};
use crate::lsp::verdict::Verdict;

/// Requests that return once the index is up to date, latest first.
const SYNCHRONIZE_REQUESTS: [(&str, &str); 2] = [
    ("workspace/synchronize", "index"),
    ("workspace/_pollIndex", ""),
];

/// Returns the arguments of the compiler for a file, and whether they are only a guess.
const OPTIONS_REQUEST: &str = "workspace/_sourceKitOptions";

/// Returns the directories that the server may be in, other than those of `PATH`: installers often
/// only put a link to the compiler there. `compiler` is the one that was found.
pub fn server_dirs(compiler: Option<&Path>) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    let real = compiler.and_then(|compiler| compiler.canonicalize().ok());
    dirs.extend(real.and_then(|real| Some(real.parent()?.to_path_buf())));
    if cfg!(target_os = "macos") {
        // The compiler in `PATH` is a small program there that starts the one of the chosen Xcode.
        let chosen = env::var_os("DEVELOPER_DIR").map(PathBuf::from);
        let known = [
            "/var/db/xcode_select_link",
            "/Applications/Xcode.app/Contents/Developer",
            "/Library/Developer/CommandLineTools",
        ];
        for dir in chosen.into_iter().chain(known.map(PathBuf::from)) {
            dirs.push(dir.join("Toolchains/XcodeDefault.xctoolchain/usr/bin"));
            dirs.push(dir.join("usr/bin"));
        }
    }
    dirs
}

/// Since when the server builds the index if it is told to, and since when it answers
/// [`OPTIONS_REQUEST`].
const INDEX_VERSION: (u32, u32) = (6, 1);
const OPTIONS_VERSION: (u32, u32) = (6, 2);

/// Settings of a project for the server, which come before those that it is started with.
const CONFIG_FILE: &str = ".sourcekit-lsp/config.json";

/// How long a server is kept whose compiler does not answer. After a crash, it waits for 10 seconds,
/// for 20 after the next one, and so on.
const RESTART_DELAY: Duration = Duration::from_secs(30);

/// Time to find out whether the package was loaded.
const PACKAGE_LIMIT: Duration = Duration::from_secs(20);

pub fn configure(server: &ResolvedServer, root: &Path, launch: &mut Launch) {
    let version = version_of(server);
    launch.options = options(version);
    let config = fs::read_to_string(root.join(CONFIG_FILE)).unwrap_or_default();
    launch.index_problem = index_problem(version, &config);
    if version.is_none_or(|version| version < OPTIONS_VERSION) {
        launch.swift_package = Some(PackageCheck {
            compiler: compiler_of(server),
            environment: server.environment.clone(),
            last: Arc::default(),
        });
    }
}

/// Finds out whether a package can be loaded, for servers that do not answer [`OPTIONS_REQUEST`].
#[derive(Debug, Clone)]
pub struct PackageCheck {
    compiler: PathBuf,
    environment: Vec<(OsString, OsString)>,
    last: Arc<AsyncMutex<Option<KnownPackage>>>,
}

#[derive(Debug)]
struct KnownPackage {
    dir: PathBuf,
    manifest: Vec<u8>,
    is_right: bool,
}

impl PackageCheck {
    /// Runs the `Package.swift` in `dir`, like the server does, unless that is known.
    async fn is_right(&self, dir: &Path, deadline: Instant) -> bool {
        let Ok(manifest) = fs::read(dir.join("Package.swift")) else {
            return false;
        };
        let mut last = self.last.lock().await;
        let is_known = |last: &&KnownPackage| last.dir == dir && last.manifest == manifest;
        if let Some(known) = last.as_ref().filter(is_known) {
            return known.is_right;
        }
        let mut command = Command::new(&self.compiler);
        command
            .args(["package", "dump-package"])
            .current_dir(dir)
            .env_clear()
            .envs(self.environment.iter().cloned())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        #[cfg(windows)]
        command.creation_flags(windows_sys::Win32::System::Threading::CREATE_NO_WINDOW);
        let left = deadline.saturating_duration_since(Instant::now());
        let Ok(Ok(status)) = timeout(left, command.status()).await else {
            return false;
        };
        let is_right = status.success();
        *last = Some(KnownPackage {
            dir: dir.to_path_buf(),
            manifest,
            is_right,
        });
        is_right
    }
}

fn options(version: Option<(u32, u32)>) -> Value {
    let mut options = json!({ "backgroundIndexing": true });
    // It ignores all options if there is one that it does not know, or a number of another kind.
    if version.is_some_and(|version| version >= OPTIONS_VERSION) {
        options["experimentalFeatures"] = json!(["sourcekit-options-request"]);
    }
    options
}

/// Returns why there is no index with this version and this [`CONFIG_FILE`]. The server would say that
/// nothing is used anywhere.
fn index_problem(version: Option<(u32, u32)>, config: &str) -> Option<String> {
    if let Some((major, minor)) = version.filter(|version| *version < INDEX_VERSION) {
        return Some(format!(
            "sourcekit-lsp needs Swift 6.1 or newer to know where names are used, and this is \
             {major}.{minor}"
        ));
    }
    let config: Value = serde_json::from_str(config).unwrap_or_default();
    (config["backgroundIndexing"] == false).then(|| {
        format!(
            "{CONFIG_FILE} turns backgroundIndexing off, so sourcekit-lsp does not know where names \
             are used"
        )
    })
}

/// Returns the compiler next to `server`.
fn compiler_of(server: &ResolvedServer) -> PathBuf {
    let compiler = server.executable.with_file_name("swift");
    compiler.with_extension(env::consts::EXE_EXTENSION)
}

/// Returns the version of the compiler next to `server`, which has none of its own.
fn version_of(server: &ResolvedServer) -> Option<(u32, u32)> {
    let output = version_output(&compiler_of(server), server.environment.clone())?;
    compiler_version(&String::from_utf8_lossy(&output.stdout))
}

fn compiler_version(output: &str) -> Option<(u32, u32)> {
    let (_, version) = output.split_once("Swift version ")?;
    let mut numbers = version.split(|c: char| !c.is_ascii_digit());
    let mut next = || numbers.next()?.parse().ok();
    Some((next()?, next()?))
}

/// Returns the texts in quotes in `code`.
fn strings(code: &str) -> impl Iterator<Item = &str> {
    code.split('"').skip(1).step_by(2)
}

/// Tells whether a target has the file at `path`, which begins in the directory of the package with
/// this `manifest`, as far as that can be read there.
fn is_in_target(path: &str, manifest: &str) -> bool {
    const SOURCES: [&str; 5] = ["Sources", "Source", "src", "srcs", "Tests"];
    let code = mask_comments(manifest, Language::Swift);
    if path == "Package.swift" {
        return true;
    }
    // Only some of the files that are there.
    if code.contains("sources:") {
        return false;
    }
    let is_below = |dir: &str| {
        let dir = dir.trim_start_matches("./").trim_end_matches('/');
        dir.is_empty() || dir == "." || {
            let rest = path.strip_prefix(dir);
            rest.is_some_and(|rest| rest.starts_with('/'))
        }
    };
    let excluded = code.split("exclude:").skip(1).flat_map(|rest| {
        let end = rest.find(']').unwrap_or(rest.len());
        strings(&rest[..end])
    });
    let is_part =
        |inner: &str| format!("/{path}/").contains(&format!("/{}/", inner.trim_matches('/')));
    if excluded.into_iter().any(is_part) {
        return false;
    }
    let paths = code.split("path:").skip(1).filter_map(|rest| {
        let rest = rest.trim_start().strip_prefix('"')?;
        rest.split('"').next()
    });
    let named = strings(&code).filter(|name| !name.is_empty());
    let mut named = named.flat_map(|name| SOURCES.map(|dir| format!("{dir}/{name}")));
    let mut paths = paths.filter(|dir| !dir.starts_with(".."));
    // The only target of a package can do without a directory of its own.
    let targets = ["Target(", ".target("].map(|call| code.matches(call).count());
    let is_only_one = targets.iter().sum::<usize>() - code.matches(".testTarget(").count() == 1;
    named.any(|dir| is_below(&dir))
        || paths.any(is_below)
        || (is_only_one
            && path
                .strip_prefix("Sources/")
                .is_some_and(|rest| !rest.contains('/')))
}

/// Returns the directory of the package with `file`, and whether one of its targets has the file, as
/// far as `Package.swift` tells.
fn package_of(file: &Path, root: &Path) -> Option<(PathBuf, bool)> {
    let dirs = file.ancestors().skip(1);
    let mut dirs = dirs.take_while(|dir| dir.starts_with(root));
    dirs.find_map(|dir| {
        let manifest = fs::read_to_string(dir.join("Package.swift")).ok()?;
        let path = file.strip_prefix(dir).ok()?.to_str()?.replace('\\', "/");
        Some((dir.to_path_buf(), is_in_target(&path, &manifest)))
    })
}

const NO_TARGET: &str = "no target of the package has this file, so only its syntax was checked";
const BROKEN_PACKAGE: &str =
    "Package.swift has an error or does not tell how to compile this file, \
                              so only its syntax was checked";
const UNKNOWN_TARGET: &str = "this version of sourcekit-lsp does not tell whether it knows how to \
                              compile this file, those of Swift 6.2 and newer do";

impl LspClient {
    /// Asks for the errors in `uri` once the index is up to date.
    pub(crate) async fn settle_sourcekit(&self, uri: &str, deadline: Instant) -> Result<Verdict> {
        let left = || deadline.saturating_duration_since(Instant::now());
        if !self.settle_swift(deadline).await? {
            return Ok(Verdict::partial(STILL_ANALYZING));
        }
        match timeout(left(), self.pull_diagnostics(uri)).await {
            Ok(Ok(())) => {}
            Ok(Err(CallwakeError::ServerExited(reason))) => {
                return Err(CallwakeError::ServerExited(reason))
            }
            Ok(Err(_)) => return Ok(Verdict::partial(NO_REPORT)),
            Err(_) => return Ok(Verdict::partial(STILL_ANALYZING)),
        }
        let own = normalize_uri(uri).unwrap_or_else(|_| uri.to_string());
        let is_clean = !self.lock_diagnostics()?.has_pull_items(&own);
        if is_clean && !self.has_compiler(uri, deadline).await? {
            if self.initialized_at().elapsed() > RESTART_DELAY {
                return Err(self.give_up("the compiler behind the language server has crashed"));
            }
            return Ok(Verdict::partial(
                "the compiler behind the language server is starting again",
            ));
        }
        Ok(match self.missing_target(uri, deadline).await? {
            Some(reason) => Verdict::partial(reason),
            None => Verdict::complete(),
        })
    }

    /// Returns true if the server does not know where anything in `uri` is used, because it could
    /// not load the package.
    pub(crate) async fn lacks_package(&self, uri: &str) -> Result<bool> {
        if self.progress().signal() != ReadinessSignal::IndexRequest {
            return Ok(false);
        }
        let deadline = Instant::now() + PACKAGE_LIMIT;
        let problem = self.missing_target(uri, deadline).await?;
        Ok(problem.is_some_and(|problem| problem == BROKEN_PACKAGE))
    }

    /// Tells whether the compiler answers requests. The server reports it as an error if it does not,
    /// but not in its answers to requests for errors.
    async fn has_compiler(&self, uri: &str, deadline: Instant) -> Result<bool> {
        let start = json!({ "line": 0, "character": 0 });
        let params = json!({ "textDocument": { "uri": uri }, "position": start });
        let left = deadline.saturating_duration_since(Instant::now());
        match self
            .request_within("textDocument/hover", params, left)
            .await
        {
            Ok(_) => Ok(true),
            Err(CallwakeError::ServerExited(reason)) => Err(CallwakeError::ServerExited(reason)),
            Err(_) => Ok(false),
        }
    }

    /// Returns why the server cannot know how `uri` is compiled.
    async fn missing_target(&self, uri: &str, deadline: Instant) -> Result<Option<&'static str>> {
        let params = json!({
            "textDocument": { "uri": uri },
            "prepareTarget": false,
            "allowFallbackSettings": true
        });
        let left = deadline.saturating_duration_since(Instant::now());
        match self.request_within(OPTIONS_REQUEST, params, left).await {
            Ok(answer) if answer["kind"] == "normal" => return Ok(None),
            Err(CallwakeError::ServerExited(reason)) => {
                return Err(CallwakeError::ServerExited(reason))
            }
            Ok(_) if self.swift_package().is_none() => {
                let package = package_of(&uri_to_path(uri)?, self.root());
                let should_have_one = package.is_some_and(|(_, is_in_target)| is_in_target);
                return Ok(Some(if should_have_one {
                    BROKEN_PACKAGE
                } else {
                    NO_TARGET
                }));
            }
            _ => {}
        }
        // Not every version has it.
        let Some((dir, is_in_target)) = package_of(&uri_to_path(uri)?, self.root()) else {
            return Ok(Some(UNKNOWN_TARGET));
        };
        let is_right = match self.swift_package() {
            Some(package) => package.is_right(&dir, deadline).await,
            None => true,
        };
        Ok(match (is_right, is_in_target) {
            (false, _) => Some(BROKEN_PACKAGE),
            (true, false) => Some(NO_TARGET),
            (true, true) => None,
        })
    }

    /// Waits until the index of the package takes all changes into account. Returns false if that
    /// takes until `deadline`.
    pub(crate) async fn settle_swift(&self, deadline: Instant) -> Result<bool> {
        for (method, option) in SYNCHRONIZE_REQUESTS {
            let params = match option {
                "" => json!({}),
                option => json!({ option: true }),
            };
            let left = deadline.saturating_duration_since(Instant::now());
            match self.request_within(method, params, left).await {
                Ok(_) => return Ok(true),
                Err(CallwakeError::ServerExited(reason)) => {
                    return Err(CallwakeError::ServerExited(reason))
                }
                // Not every version has it.
                Err(CallwakeError::LspRpc { .. }) => {}
                Err(_) => return Ok(false),
            }
        }
        Ok(false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn targets_are_read_from_the_manifest() {
        let usual =
            "let package = Package(name: \"Shop\", targets: [\n  .target(name: \"Core\"),\n  \
                     .executableTarget(name: \"App\", dependencies: [\"Core\"]),\n  \
                     // .target(name: \"Old\"),\n  .testTarget(name: \"CoreTests\")])";
        for (path, expected) in [
            ("Sources/Core/a/Cart.swift", true),
            ("Sources/App/main.swift", true),
            ("Tests/CoreTests/CartTests.swift", true),
            ("Package.swift", true),
            ("Sources/CoreData/Cart.swift", false),
            ("Sources/Old/Cart.swift", false),
            ("Sources/Cart.swift", false),
            ("scripts/tool.swift", false),
        ] {
            assert_eq!(is_in_target(path, usual), expected, "{path}");
        }
        let special =
            "Package(dependencies: [.package(path: \"../Core\")], targets: [.target(name: \
                       \"Shop\", path: \"./lib/\", exclude: [\"old\", \"a/Draft.swift\"])])";
        for (path, expected) in [
            ("lib/Cart.swift", true),
            ("lib/old/Cart.swift", false),
            ("lib/a/Draft.swift", false),
            ("lib/a/Cart.swift", true),
            ("Sources/Cart.swift", true),
            ("Core/Cart.swift", false),
        ] {
            assert_eq!(is_in_target(path, special), expected, "{path}");
        }
        let some = "Package(targets: [.target(name: \"Shop\", sources: [\"a.swift\"])])";
        assert!(!is_in_target("Sources/Shop/b.swift", some));
    }

    #[test]
    fn old_versions_only_get_options_that_they_know() {
        for (output, expected) in [
            (
                "Apple Swift version 6.1.2 (swiftlang-6.1.2.1.2 clang-1700.0.13.5)\nTarget: arm64\n",
                Some((6, 1)),
            ),
            ("Swift version 6.4.3 (swift-6.4.3-RELEASE)\n", Some((6, 4))),
            ("Swift version 6.5-dev (LLVM abc, Swift def)\n", Some((6, 5))),
            ("xcrun: error: no developer tools\n", None),
        ] {
            assert_eq!(compiler_version(output), expected, "{output}");
        }
        let has_feature = |version| options(version).get("experimentalFeatures").is_some();
        assert!(has_feature(Some((6, 2))) && has_feature(Some((7, 0))));
        assert!(!has_feature(Some((6, 1))) && !has_feature(None));
        assert_eq!(options(None)["backgroundIndexing"], true);
    }

    #[test]
    fn a_missing_index_is_noticed() {
        let problem = |version, config| index_problem(version, config).unwrap_or_default();
        assert!(problem(Some((6, 0)), "").ends_with("this is 6.0"));
        assert_eq!(problem(Some((6, 1)), ""), "");
        assert_eq!(problem(None, "{\"backgroundIndexing\": true}"), "");
        let off = problem(Some((6, 4)), "{\"backgroundIndexing\": false}");
        assert!(off.starts_with(CONFIG_FILE), "{off}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_package_is_only_loaded_again_after_a_change() {
        let tmp = tempfile::tempdir().unwrap();
        let deadline = Instant::now() + PACKAGE_LIMIT;
        let mut package = PackageCheck {
            compiler: PathBuf::from("/usr/bin/false"),
            environment: Vec::new(),
            last: Arc::default(),
        };
        assert!(!package.is_right(tmp.path(), deadline).await);
        let manifest = tmp.path().join("Package.swift");
        fs::write(&manifest, "let a = [[[").unwrap();
        assert!(!package.is_right(tmp.path(), deadline).await);
        package.compiler = PathBuf::from("/usr/bin/true");
        assert!(!package.is_right(tmp.path(), deadline).await);
        fs::write(&manifest, "let a = 1").unwrap();
        assert!(package.is_right(tmp.path(), deadline).await);
        package.compiler = PathBuf::from("/usr/bin/false");
        assert!(package.is_right(tmp.path(), deadline).await);
    }

    #[test]
    fn the_package_of_a_file_is_found() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let file = root
            .join("app")
            .join("Sources")
            .join("Shop")
            .join("Cart.swift");
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        assert_eq!(package_of(&file, root), None);
        let manifest = root.join("app").join("Package.swift");
        fs::write(&manifest, "Package(targets: [.target(name: \"Shop\")])").unwrap();
        let package = root.join("app");
        assert_eq!(package_of(&file, root), Some((package.clone(), true)));
        fs::write(&manifest, "Package(targets: [.target(name: \"Core\")])").unwrap();
        assert_eq!(package_of(&file, root), Some((package, false)));
    }
}
