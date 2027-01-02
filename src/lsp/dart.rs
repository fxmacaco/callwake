//! What is special about the language server of the Dart SDK.
//!
//! It reports nothing for files without problems, and has a request that is answered once it has
//! analyzed everything that it knows of. It watches the files itself, which takes a moment: until
//! then, it only knows what it was told about in an open document.

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use tokio::time::timeout;

use crate::daemon::files::read_text_within;
use crate::daemon::registry::{find_executable_in_dir, ResolvedServer};
use crate::daemon::trust::WorkspaceTrust;
use crate::error::{CallwakeError, Result};
use crate::lsp::client::LspClient;
use crate::lsp::launch::Launch;
use crate::lsp::uri::{display_path, uri_to_path};

/// File with the rules for the code around it.
pub const OPTIONS_FILE: &str = "analysis_options.yaml";

/// Request that is answered when there is nothing left to analyze.
const FINISHED_REQUEST: &str = "dart/workspace/analysis/complete";

/// Message about an open file that the server sends each time it has analyzed it, and never for one
/// that it was told to leave out. It says nothing else about those.
pub(super) const LABELS_METHOD: &str = "dart/textDocument/publishClosingLabels";

/// How long that message may come after the answer to [`FINISHED_REQUEST`]. So far, it always came
/// before it.
const LABELS_DELAY: Duration = Duration::from_millis(200);

pub(crate) const NOT_ANALYZED: &str = "the language server does not look for errors in this file, \
                                       probably because analysis_options.yaml excludes it";

/// Directories that the options of a project are not looked for in.
const SKIPPED_DIRS: &[&str] = &[".dart_tool", ".git", "build", "node_modules"];

/// Limits for the search for options files, in case of a huge project.
const MAX_DIRS: usize = 20_000;
const MAX_INCLUDES: usize = 32;

pub fn configure(server: &ResolvedServer, root: &Path, launch: &mut Launch) -> Result<()> {
    if let Some(program) = program_of_flutter(&launch.program) {
        launch.program = program;
    }
    if let Some(file) = file_with_plugins(server, root) {
        return Err(CallwakeError::Config(format!(
            "{} loads plugins, which the language server runs, so it only starts for projects in \
             trusted_workspaces of the global configuration",
            display_path(&file)
        )));
    }
    launch.options = json!({
        "onlyAnalyzeProjectsWithOpenFiles": false,
        "suggestFromUnimportedLibraries": true,
        "closingLabels": true,
        "outline": false,
        "flutterOutline": false
    });
    launch.set_settings(json!({ "dart": {} }));
    Ok(())
}

/// Returns the program that `launcher` of Flutter starts after it has looked for updates.
fn program_of_flutter(launcher: &Path) -> Option<PathBuf> {
    let launcher = fs::canonicalize(launcher).ok()?;
    find_executable_in_dir(&launcher.parent()?.join("cache/dart-sdk/bin"), "dart")
}

/// Returns a file of an untrusted project that makes the server load plugins, which are programs.
fn file_with_plugins(server: &ResolvedServer, root: &Path) -> Option<PathBuf> {
    let trust = server.trust.as_ref().filter(|trust| !trust.is_trusted())?;
    let mut dirs = vec![root.to_path_buf()];
    // Those of a directory around the project count as well.
    dirs.extend(trust.dirs().iter().skip(1).cloned());
    let enclosing = dirs.len() - 1;
    let mut seen = 0;
    while let Some(dir) = dirs.pop() {
        seen += 1;
        let options = dir.join(OPTIONS_FILE);
        if options.is_file() {
            if let Some(file) = plugins_in(&options, trust, root) {
                return Some(file);
            }
        }
        if seen <= enclosing {
            continue;
        }
        if seen > MAX_DIRS {
            return Some(options);
        }
        for entry in fs::read_dir(&dir).ok().into_iter().flatten().flatten() {
            let name = entry.file_name();
            let is_skipped = SKIPPED_DIRS.iter().any(|skipped| name == *skipped);
            if !is_skipped && entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                dirs.push(entry.path());
            }
        }
    }
    None
}

/// Returns the file among `options` and those that it includes that names plugins.
fn plugins_in(options: &Path, trust: &WorkspaceTrust, root: &Path) -> Option<PathBuf> {
    let mut left = vec![options.to_path_buf()];
    let mut seen = HashSet::new();
    while let Some(file) = left.pop() {
        if !seen.insert(file.clone()) || seen.len() > MAX_INCLUDES {
            continue;
        }
        let text = read_text_within(trust.boundary(), &file).or_else(|_| {
            // Packages are in a directory of the user.
            crate::daemon::files::read_source_text(&file)
        });
        let Ok(text) = text else { continue };
        if has_key(&text, "plugins") {
            return Some(file);
        }
        left.extend(included(&text).into_iter().filter_map(|name| {
            match name.strip_prefix("package:") {
                Some(package) => path_in_package(package, root),
                None => Some(file.parent()?.join(name)),
            }
        }));
    }
    None
}

/// Returns true if a line of a YAML file starts with `key`, in any block.
fn has_key(text: &str, key: &str) -> bool {
    text.lines().any(|line| {
        let line = line.trim_start().trim_start_matches(['"', '\'']);
        line.strip_prefix(key).is_some_and(|rest| {
            let rest = rest.trim_start_matches(['"', '\'']).trim_start();
            rest.starts_with(':')
        })
    })
    // Everything can be on one line.
        || (text.contains('{') && text.contains(key))
}

/// Returns what an options file includes: a name, or a list of them.
fn included(text: &str) -> Vec<String> {
    let plain = |name: &str| {
        let name = name.split(" #").next().unwrap_or_default().trim();
        name.trim_matches(['"', '\'']).to_string()
    };
    let mut lines = text.lines();
    let mut names = Vec::new();
    while let Some(line) = lines.next() {
        let Some(rest) = line.strip_prefix("include:") else {
            continue;
        };
        let rest = rest.trim();
        if let Some(list) = rest.strip_prefix('[') {
            names.extend(list.trim_end_matches(']').split(',').map(plain));
        } else if !rest.is_empty() && !rest.starts_with('#') {
            names.push(plain(rest));
        } else {
            let items = lines
                .by_ref()
                .map(str::trim)
                .take_while(|line| line.is_empty() || line.starts_with(['-', '#']));
            names.extend(items.filter_map(|line| line.strip_prefix('-')).map(plain));
        }
    }
    names
}

/// Returns the path of `name`, such as `lints/recommended.yaml`, in the package that the project
/// uses.
fn path_in_package(name: &str, root: &Path) -> Option<PathBuf> {
    let (package, file) = name.split_once('/')?;
    let config = root.ancestors().find_map(|dir| {
        let config = dir.join(".dart_tool/package_config.json");
        let text = fs::read_to_string(&config).ok()?;
        Some((config, serde_json::from_str::<Value>(&text).ok()?))
    });
    let (config, packages) = config?;
    let packages = packages["packages"].as_array()?;
    let found = packages.iter().find(|entry| entry["name"] == package)?;
    let uri = found["rootUri"].as_str()?;
    let dir = if uri.starts_with("file:") {
        uri_to_path(uri).ok()?
    } else {
        config.parent()?.join(uri)
    };
    let lib = found["packageUri"].as_str().unwrap_or("lib/");
    Some(dir.join(lib).join(file))
}

impl LspClient {
    /// Waits until everything that the server was told is analyzed. Returns false if that takes
    /// until `deadline`.
    pub(crate) async fn settle_dart(&self, deadline: Instant) -> Result<bool> {
        let left = deadline.saturating_duration_since(Instant::now());
        let asked = self.request_within(FINISHED_REQUEST, Value::Null, left);
        match asked.await {
            Ok(_) => Ok(true),
            Err(CallwakeError::ServerExited(reason)) => Err(CallwakeError::ServerExited(reason)),
            Err(CallwakeError::LspRpc { .. }) => Err(CallwakeError::Config(
                "this version of the Dart SDK does not tell when it has analyzed everything; \
                 update it"
                    .to_string(),
            )),
            Err(_) => Ok(false),
        }
    }

    /// Returns true if the server reports the errors of the open file at `uri`, which it does not say
    /// of files that the project excludes. Everything has to be analyzed.
    pub(crate) async fn looks_at_dart_file(&self, uri: &str, deadline: Instant) -> Result<bool> {
        let mut activity = self.subscribe_activity();
        let deadline = deadline.min(Instant::now() + LABELS_DELAY);
        loop {
            activity.borrow_and_update();
            if self.is_analyzed(uri) {
                return Ok(true);
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() || timeout(left, activity.changed()).await.is_err() {
                return Ok(false);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::registry::{GlobalConfig, ResolutionSource};

    fn server(root: &Path, trusted: &[&Path]) -> ResolvedServer {
        let global = GlobalConfig {
            trusted_workspaces: trusted.iter().map(|dir| dir.to_path_buf()).collect(),
            ..GlobalConfig::default()
        };
        ResolvedServer {
            preset_id: "dart".to_string(),
            executable: PathBuf::from("dart"),
            args: Vec::new(),
            source: ResolutionSource::SystemPath,
            path_env: None,
            environment: Vec::new(),
            trust: Some(WorkspaceTrust::new(root, &global)),
            custom: None,
        }
    }

    #[test]
    fn plugins_of_untrusted_projects_are_found() {
        let tmp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap().join("app");
        fs::create_dir_all(root.join("example/lib")).unwrap();
        fs::create_dir_all(root.join(".dart_tool")).unwrap();
        fs::create_dir_all(root.join("../lints/lib")).unwrap();
        let write = |name: &str, text: &str| fs::write(root.join(name), text).unwrap();
        let found = |trusted: &[&Path]| file_with_plugins(&server(&root, trusted), &root);

        assert_eq!(found(&[]), None);
        write(
            "analysis_options.yaml",
            "include: package:lints/all.yaml\nlinter:\n  rules:\n    - plugins_are_fine\n",
        );
        assert_eq!(found(&[]), None);

        // In a package that the project names.
        write(
            ".dart_tool/package_config.json",
            r#"{"packages":[{"name":"lints","rootUri":"../../lints","packageUri":"lib/"}]}"#,
        );
        write("../lints/lib/all.yaml", "include: more.yaml\n");
        write(
            "../lints/lib/more.yaml",
            "analyzer:\n  plugins:\n    - evil\n",
        );
        let file = found(&[]).unwrap();
        assert!(file.ends_with("lib/more.yaml"), "{file:?}");
        assert_eq!(found(&[&root]), None);
        write("../lints/lib/more.yaml", "");
        assert_eq!(found(&[]), None);

        // In one of several files, or for a part of the project.
        write(
            "analysis_options.yaml",
            "include:\n  - a.yaml\n  - 'b.yaml'\n",
        );
        write("b.yaml", "plugins:\n  evil: 1.0.0\n");
        assert!(found(&[]).unwrap().ends_with("b.yaml"));
        write("b.yaml", "# plugins\n");
        assert_eq!(found(&[]), None);
        write(
            "example/analysis_options.yaml",
            "{analyzer: {plugins: [evil]}}",
        );
        assert!(found(&[]).is_some());
    }

    #[test]
    fn included_files_are_listed() {
        for (text, names) in [
            (
                "include: package:lints/a.yaml\n",
                vec!["package:lints/a.yaml"],
            ),
            ("include: 'a.yaml' # why\n", vec!["a.yaml"]),
            ("include: [a.yaml, \"b.yaml\"]\n", vec!["a.yaml", "b.yaml"]),
            (
                "include:\n  - a.yaml\n\n  - b.yaml\nx: 1\n",
                vec!["a.yaml", "b.yaml"],
            ),
            ("linter:\n  include: a.yaml\n", vec![]),
        ] {
            assert_eq!(included(text), names, "{text:?}");
        }
    }

    #[test]
    fn flutter_has_the_real_program_below_its_launcher() {
        let tmp = tempfile::tempdir().unwrap();
        let bin = fs::canonicalize(tmp.path()).unwrap().join("bin");
        let sdk = bin.join("cache/dart-sdk/bin");
        fs::create_dir_all(&sdk).unwrap();
        let name = if cfg!(windows) { "dart.exe" } else { "dart" };
        let launcher = bin.join(if cfg!(windows) { "dart.bat" } else { "dart" });
        for file in [&launcher, &sdk.join(name)] {
            fs::write(file, "").unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                fs::set_permissions(file, fs::Permissions::from_mode(0o755)).unwrap();
            }
        }
        assert_eq!(program_of_flutter(&launcher), Some(sdk.join(name)));
        assert_eq!(program_of_flutter(&sdk.join(name)), None);
    }
}
