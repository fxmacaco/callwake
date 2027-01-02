//! Chooses the compiler and interpreter that language servers use, so that none of them runs
//! programs of a project that the user does not trust, and tells when results differ from those of
//! the project's own tools.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};

use serde_json::{json, Value};

use crate::daemon::registry::{find_executable_in_dir, ResolvedServer, BUILTIN_PRESETS};
use crate::daemon::root::Language;
use crate::daemon::trust::{
    is_native_typescript, ProjectTypeScript, WithheldTools, WorkspaceTrust,
};
use crate::error::{CallwakeError, Result};
use crate::lsp::clangd;
use crate::lsp::client::default_initialization_options;
use crate::lsp::uri::{display_path, strip_windows_verbatim_prefix};

/// Python interpreters in the order in which Pyright tries them.
const PYTHONS: &[&str] = if cfg!(windows) {
    &["python"]
} else {
    &["python3", "python"]
};

/// Returns the `initializationOptions` for `server`.
///
/// By default, TypeScript servers load the compiler of the project, if they find it, and
/// basedpyright starts the interpreter in its virtual environment.
pub fn initialization_options(server: &ResolvedServer, language: Language) -> Result<Value> {
    let mut options = default_initialization_options(language);
    let withheld = server.withheld();
    match language {
        Language::TypeScript | Language::JavaScript => {
            let typescript = server.trust.as_ref().and_then(WorkspaceTrust::typescript);
            let is_withheld = typescript.as_ref().is_some_and(|found| found.is_withheld);
            let includes_root = withheld.as_ref().is_some_and(WithheldTools::includes_root);
            let tsserver = typescript.and_then(|found| found.tsserver);
            options["vtsls"]["autoUseWorkspaceTsdk"] = json!(!includes_root && !is_withheld);
            // By itself, it only looks into the directory that it is started for, and not into
            // those around it, where most repositories with several packages have their compiler.
            if let Some(library) = tsserver.as_deref().and_then(Path::parent) {
                options["vtsls"]["typescript"] = json!({ "globalTsdk": display_path(library) });
            }
            // This server searches for a compiler up to the root of the file system.
            if server.known_preset_id() == Some("typescript-language-server") {
                let tsserver = tsserver.or_else(|| find_tsserver(server));
                if tsserver.is_none() && withheld.is_some() {
                    return Err(CallwakeError::Config(format!(
                        "typescript-language-server has no TypeScript that it can use at {} and \
                         would run any that it finds in or above the project; run \
                         'npm install -g @vtsls/language-server', which brings its own, or add \
                         the project to trusted_workspaces",
                        display_path(&server.executable)
                    )));
                }
                if let Some(tsserver) = tsserver {
                    options["tsserver"] = json!({ "path": display_path(&tsserver) });
                }
            }
        }
        Language::Python => {
            let is_restricted = withheld.is_some_and(|withheld| {
                withheld.includes_root() || withheld.python_environment().is_some()
            });
            if is_restricted {
                options["python"]["pythonPath"] = json!(python_path(server));
            }
        }
        Language::C | Language::Cpp => return Ok(clangd::initialization_options(server)),
        // See `lsp::launch` for the others.
        _ => {}
    }
    Ok(options)
}

/// Returns what a server runs to load a project, if that can be any program.
fn build_of(preset: &str) -> Option<&'static str> {
    match preset {
        "jdtls" | "kotlin-lsp" => Some("Gradle or Maven build"),
        "roslyn-language-server" | "csharp-ls" => Some("build files (MSBuild)"),
        "expert" => Some("mix.exs"),
        "sourcekit-lsp" => Some("Package.swift"),
        "zls" => Some("build.zig"),
        "metals" => Some("build (sbt or another tool)"),
        "sorbet" | "ruby-lsp" => Some("Gemfile"),
        _ => None,
    }
}

/// Returns true if servers for `language` run code of a project to load it, or may do so.
pub fn runs_projects(language: Language) -> bool {
    match language {
        // See `components::are_allowed`.
        Language::Vue => true,
        Language::Custom(custom) => custom.runs_project_code,
        _ => BUILTIN_PRESETS
            .iter()
            .any(|preset| preset.languages.contains(&language) && build_of(preset.id).is_some()),
    }
}

/// Fails unless the user trusts the project, if the server runs its build.
pub fn check_trust(server: &ResolvedServer) -> Result<()> {
    let is_trusted = server.trust.as_ref().is_none_or(WorkspaceTrust::is_trusted);
    if let Some(custom) = server.custom {
        if custom.runs_project_code && !is_trusted {
            return Err(CallwakeError::Config(format!(
                "the server for {0} may run code of a project, so it only starts for projects in \
                 trusted_workspaces of the global configuration; if it never does, set \
                 'runs_project_code = false' under [languages.{0}] there",
                custom.name
            )));
        }
        return Ok(());
    }
    let build = server.known_preset_id().and_then(build_of);
    match build {
        Some(build) if !is_trusted => Err(CallwakeError::Config(format!(
            "{} runs the {build} of a project to load it, so it only starts for projects in \
             trusted_workspaces of the global configuration",
            server.preset_id
        ))),
        _ => Ok(()),
    }
}

/// Finds the TypeScript package that is installed next to `server`.
fn find_tsserver(server: &ResolvedServer) -> Option<PathBuf> {
    // Windows launchers are not links to the script, but `launch_command` looks into them.
    let (program, args) = server.launch_command();
    let script = args
        .first()
        .map(Path::new)
        .filter(|script| script.is_absolute());
    let script = fs::canonicalize(script.unwrap_or(&program)).ok()?;
    script
        .ancestors()
        .skip(1)
        // Some systems have a wrapper in `bin` and the package in `lib`.
        .flat_map(|dir| [dir.to_path_buf(), dir.join("lib")])
        .map(|dir| dir.join("node_modules/typescript/lib/tsserver.js"))
        .find(|tsserver| tsserver.is_file() && server.may_run(tsserver))
}

/// Returns the interpreter that Pyright would find in the `PATH` of `server`. Without any, returns
/// a path that does not exist, so that it does not look elsewhere.
fn python_path(server: &ResolvedServer) -> String {
    let dirs: Vec<PathBuf> =
        env::split_paths(server.path_env.as_deref().unwrap_or_default()).collect();
    PYTHONS
        .iter()
        .find_map(|name| {
            dirs.iter()
                .filter_map(|dir| find_executable_in_dir(dir, name))
                // `PATH` can contain links into the workspace.
                .find(|python| server.may_run(python))
        })
        .map_or_else(
            || {
                // Nobody can create a file below another one.
                display_path(&server.executable.join("no-python"))
            },
            |python| strip_windows_verbatim_prefix(&python.to_string_lossy()),
        )
}

/// Returns why results for a Python project are not those of its own environment.
pub fn python_problem(withheld: &WithheldTools) -> Option<String> {
    let environment = withheld.python_environment()?;
    Some(format!(
        "the packages in {} were not used, because the project is not in trusted_workspaces",
        display_path(&environment)
    ))
}

/// Returns why results of TypeScript `used` are not those of `expected`, the version of the
/// project. The used version may be unknown.
pub fn typescript_problem(expected: &ProjectTypeScript, used: Option<&str>) -> Option<String> {
    let version = expected.version.as_deref();
    let is_same = match (used, version) {
        (Some(used), Some(version)) => used == version,
        // Whatever it is, the server has loaded it.
        _ => !expected.is_withheld,
    };
    if is_same {
        return None;
    }
    let reason = match (expected.is_native(), used.is_some_and(is_native_typescript)) {
        _ if expected.is_withheld => ", because the project is not in trusted_workspaces",
        (true, false) => ", which this language server cannot run",
        (false, true) => {
            ", because no server for that version is installed; run \
             'npm install -g @vtsls/language-server'"
        }
        _ => "",
    };
    let [used, version] = [used, version].map(|version| version.unwrap_or("of unknown version"));
    Some(format!(
        "TypeScript {used} was used instead of TypeScript {version} of the project{reason}"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::registry::{GlobalConfig, ResolutionSource};

    /// A repository with a package, and a server that is installed outside of it.
    struct Fixture {
        _tmp: tempfile::TempDir,
        repo: PathBuf,
        package: PathBuf,
        bin: PathBuf,
    }

    impl Fixture {
        fn new() -> Self {
            let tmp = tempfile::tempdir().unwrap();
            let top = fs::canonicalize(tmp.path()).unwrap();
            let [repo, bin] = ["repo", "bin"].map(|name| top.join(name));
            let package = repo.join("package");
            for dir in [&repo.join(".git"), &package, &bin] {
                fs::create_dir_all(dir).unwrap();
            }
            fs::write(bin.join("server"), "").unwrap();
            Self {
                _tmp: tmp,
                repo,
                package,
                bin,
            }
        }

        /// Options for the server `preset_id` if the user trusts `trusted`.
        fn options(
            &self,
            preset_id: &str,
            language: Language,
            trusted: Option<&Path>,
        ) -> Result<Value> {
            let global = GlobalConfig {
                trusted_workspaces: trusted.map(Path::to_path_buf).into_iter().collect(),
                ..GlobalConfig::default()
            };
            let server = ResolvedServer {
                preset_id: preset_id.to_string(),
                executable: self.bin.join("server"),
                args: Vec::new(),
                source: ResolutionSource::SystemPath,
                path_env: Some(self.bin.clone().into_os_string()),
                environment: Vec::new(),
                trust: Some(WorkspaceTrust::new(&self.package, &global)),
                custom: None,
            };
            initialization_options(&server, language)
        }
    }

    fn install_typescript(dir: &Path) -> PathBuf {
        let tsserver = dir.join("node_modules/typescript/lib/tsserver.js");
        fs::create_dir_all(tsserver.parent().unwrap()).unwrap();
        fs::write(&tsserver, "").unwrap();
        tsserver
    }

    #[test]
    fn trust_in_a_package_does_not_cover_the_compiler_of_its_repository() {
        let fixture = Fixture::new();
        let auto_use = |trusted| {
            let options = fixture.options("vtsls", Language::TypeScript, trusted);
            options.unwrap()["vtsls"]["autoUseWorkspaceTsdk"].clone()
        };
        let package = Some(fixture.package.as_path());
        assert_eq!(auto_use(package), true);
        // Without a manifest, it still works.
        install_typescript(&fixture.repo);
        assert_eq!(auto_use(package), false);
        assert_eq!(auto_use(None), false);
        assert_eq!(auto_use(Some(&fixture.repo)), true);
        install_typescript(&fixture.package);
        assert_eq!(auto_use(package), true);
        assert_eq!(auto_use(None), false);
    }

    /// `vtsls` does not look for it above the directory that it is started for.
    #[test]
    fn vtsls_is_told_about_the_compiler_of_the_repository() {
        let fixture = Fixture::new();
        let library = |trusted| {
            let options = fixture.options("vtsls", Language::TypeScript, trusted);
            options.unwrap()["vtsls"]["typescript"]["globalTsdk"].clone()
        };
        let tsserver = install_typescript(&fixture.repo);
        let expected = display_path(tsserver.parent().unwrap());
        assert_eq!(library(Some(&fixture.repo)), expected);
        assert_eq!(library(Some(&fixture.package)), Value::Null);
        assert_eq!(library(None), Value::Null);
    }

    #[test]
    fn results_of_another_typescript_version_are_not_taken_for_those_of_the_project() {
        let problem = |expected: Option<&str>, is_withheld, used| {
            let expected = ProjectTypeScript {
                version: expected.map(str::to_string),
                tsserver: None,
                is_withheld,
            };
            typescript_problem(&expected, used)
        };
        for is_withheld in [true, false] {
            assert_eq!(problem(Some("5.9.3"), is_withheld, Some("5.9.3")), None);
        }
        for (expected, is_withheld, used, reason) in [
            (Some("5.8.3"), true, Some("5.9.3"), "trusted_workspaces"),
            (
                None,
                true,
                Some("5.9.3"),
                "TypeScript of unknown version of",
            ),
            (
                Some("5.8.3"),
                true,
                None,
                "TypeScript of unknown version was",
            ),
            (Some("7.1.2"), true, Some("5.9.3"), "trusted_workspaces"),
            (Some("7.1.2"), false, Some("5.9.3"), "cannot run"),
            (
                Some("5.8.3"),
                false,
                Some("7.1.2"),
                "@vtsls/language-server",
            ),
            (Some("5.8.3"), false, Some("5.9.3"), "of the project"),
        ] {
            let found = problem(expected, is_withheld, used).unwrap();
            assert!(found.contains(reason), "{found}");
        }
        // Not known to differ.
        assert_eq!(problem(None, false, Some("5.9.3")), None);
        assert_eq!(problem(Some("5.9.3"), false, None), None);
    }

    #[test]
    fn typescript_language_server_never_searches_for_a_compiler_itself() {
        let id = "typescript-language-server";
        let fixture = Fixture::new();
        let options = |trusted| fixture.options(id, Language::TypeScript, trusted);
        let package = Some(fixture.package.as_path());
        // It would search up to the root of the file system.
        for trusted in [None, package] {
            let err = options(trusted).unwrap_err().to_string();
            assert!(err.contains("no TypeScript that it can use"), "{err}");
        }
        install_typescript(&fixture.repo);
        for trusted in [None, package] {
            options(trusted).unwrap_err();
        }
        let own = install_typescript(&fixture.package);
        options(None).unwrap_err();
        assert_eq!(
            options(package).unwrap()["tsserver"]["path"],
            display_path(&own)
        );
        let global = install_typescript(&fixture.bin);
        assert_eq!(
            options(None).unwrap()["tsserver"]["path"],
            display_path(&global)
        );
    }

    #[test]
    fn trust_in_a_package_does_not_cover_the_python_of_its_repository() {
        let fixture = Fixture::new();
        let python = |trusted| {
            let options = fixture.options("basedpyright", Language::Python, trusted);
            options.unwrap()["python"]["pythonPath"].clone()
        };
        let package = Some(fixture.package.as_path());
        assert_eq!(python(package), Value::Null);
        fs::create_dir(fixture.repo.join(".venv")).unwrap();
        assert!(python(package).is_string());
        assert_eq!(python(Some(&fixture.repo)), Value::Null);
        fs::create_dir(fixture.package.join(".venv")).unwrap();
        assert_eq!(python(package), Value::Null);
        assert!(python(None).is_string());
    }

    /// Other users can write to directories such as `/tmp`.
    #[test]
    fn nobody_can_provide_a_missing_interpreter() {
        let fixture = Fixture::new();
        let options = fixture.options("pyright", Language::Python, None).unwrap();
        let python = PathBuf::from(options["python"]["pythonPath"].as_str().unwrap());
        assert!(python.is_absolute());
        let made = fs::create_dir_all(python.parent().unwrap())
            .and_then(|()| fs::write(&python, "#!/bin/sh\n"));
        let _ = fs::remove_file(&python);
        assert!(made.is_err(), "{python:?} was created");
    }

    #[test]
    fn interpreters_linked_from_the_workspace_are_not_used() {
        let fixture = Fixture::new();
        let name = format!("{}{}", PYTHONS[0], env::consts::EXE_SUFFIX);
        let theirs = fixture.repo.join(&name);
        fs::write(&theirs, "").unwrap();
        let link = fixture.bin.join(&name);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&theirs, fs::Permissions::from_mode(0o755)).unwrap();
            std::os::unix::fs::symlink(&theirs, &link).unwrap();
        }
        #[cfg(windows)]
        if let Err(err) = std::os::windows::fs::symlink_file(&theirs, &link) {
            assert!(env::var_os("GITHUB_ACTIONS").is_none(), "{err}");
            eprintln!("skipped, because links to files need developer mode: {err}");
            return;
        }
        let options = fixture.options("pyright", Language::Python, None).unwrap();
        assert_ne!(options["python"]["pythonPath"], display_path(&link));
    }
}
