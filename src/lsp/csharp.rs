//! What is special about the servers for C#, above all `roslyn-language-server` of Microsoft.
//!
//! That one loads the projects of a solution with MSBuild and keeps them. A new or deleted source file
//! only counts once its project was loaded again, which the server does if the project file was
//! changed, but not on its own.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::{json, Value};

use crate::daemon::registry::{find_executable_in_dir, ResolvedServer};
use crate::daemon::root::{find_manifest, is_path_within_root, resolve_parent_dirs};
use crate::daemon::sync::FileChangeType;
use crate::error::{CallwakeError, Result};
use crate::lsp::client::LspClient;
use crate::lsp::uri::display_path;

/// Request for the projects that a file belongs to, which `roslyn-language-server` answers.
const CONTEXTS_REQUEST: &str = "textDocument/_vs_getProjectContexts";

/// The variable with the directory of .NET for programs that need it.
pub const ROOT_ENV: &str = "DOTNET_ROOT";

/// Where the launchers of .NET tools look for it on their own.
const DEFAULT_ROOTS: &[&str] = if cfg!(windows) {
    &["C:\\Program Files\\dotnet"]
} else if cfg!(target_os = "macos") {
    &["/usr/local/share/dotnet"]
} else {
    &["/usr/share/dotnet", "/usr/lib/dotnet", "/usr/lib64/dotnet"]
};

/// What the server has to do about a changed file to know it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Effect {
    /// Nothing, or it only has to read the file.
    None,
    /// Load this project again.
    Reload(PathBuf),
    /// Start anew, because it does not notice this.
    Restart,
}

/// Returns the directory of .NET if `server`, which is a tool of .NET, would not find it on its own.
/// Homebrew and the install script of Microsoft do not use the default place, and both leave it to
/// the user to set [`ROOT_ENV`].
pub fn missing_root(server: &ResolvedServer) -> Option<String> {
    let mut variables = server.environment.iter();
    let has_runtime = |dir: &Path| dir.join("host/fxr").is_dir();
    if variables.any(|(name, _)| name.eq_ignore_ascii_case(ROOT_ENV))
        || DEFAULT_ROOTS.iter().any(|dir| has_runtime(Path::new(dir)))
    {
        return None;
    }
    root_in_path(server).map(|root| display_path(&root))
}

fn root_in_path(server: &ResolvedServer) -> Option<PathBuf> {
    let mut dirs = std::env::split_paths(server.path_env.as_deref()?);
    let dotnet = dirs.find_map(|dir| {
        find_executable_in_dir(&dir, "dotnet").filter(|dotnet| server.may_run(dotnet))
    })?;
    // Leads out of directories that only contain links to the real one.
    let dotnet = std::fs::canonicalize(dotnet).ok()?;
    let dir = dotnet.parent()?;
    // The second one is that of Homebrew.
    let mut roots = [dir.to_path_buf(), dir.parent()?.join("libexec")].into_iter();
    roots.find(|root| root.join("host/fxr").is_dir())
}

/// Returns what a change of the file at `path` means for a server that has loaded `root`.
pub fn effect_of(path: &Path, change: FileChangeType, root: &Path) -> Effect {
    let name = path.file_name().and_then(|name| name.to_str());
    let is_in_obj = path.components().any(|part| part.as_os_str() == "obj");
    let own_project = |start: Option<&Path>| {
        let dirs = start.into_iter().flat_map(Path::ancestors);
        let mut dirs = dirs.take_while(|dir| dir.starts_with(root));
        dirs.find_map(|dir| find_manifest(dir, "*.csproj"))
    };
    match path.extension().and_then(|extension| extension.to_str()) {
        // The libraries of a project, which `dotnet restore` has found.
        Some("json") if name == Some("project.assets.json") => {
            own_project(path.parent()).map_or(Effect::None, Effect::Reload)
        }
        // Builds write the rest.
        _ if is_in_obj => Effect::None,
        Some("cs") if change != FileChangeType::Changed => {
            own_project(path.parent()).map_or(Effect::None, Effect::Reload)
        }
        Some("csproj") if change == FileChangeType::Changed => Effect::Reload(path.to_path_buf()),
        Some("csproj" | "sln" | "slnx" | "props" | "targets") => Effect::Restart,
        Some("json") if name == Some("global.json") => Effect::Restart,
        _ => Effect::None,
    }
}

/// Returns true if a server that loads a solution as a whole has to do that again after a change of
/// the file at `path`, which `csharp-ls` does at some time later without a word about it.
pub fn outdates_solution(path: &Path, change: FileChangeType, root: &Path) -> bool {
    match effect_of(path, change, root) {
        Effect::None => false,
        Effect::Reload(_) => path.extension().is_some_and(|extension| extension != "cs"),
        Effect::Restart => true,
    }
}

/// Reads from a message in the log of the server how long it took to load projects again, such as
/// `[LanguageServerProjectSystem] Completed (re)load of 1 project(s) in 00:00:01.2789283`. The
/// words depend on the language of the user.
pub fn reload_time(message: &str) -> Option<Duration> {
    if !message.contains("[LanguageServerProjectSystem]") {
        return None;
    }
    let time = message.split_whitespace().next_back()?;
    let [hours, minutes, seconds] = time.split(':').collect::<Vec<_>>().try_into().ok()?;
    let (hours, minutes): (u32, u32) = (hours.parse().ok()?, minutes.parse().ok()?);
    let seconds = seconds.parse().ok()?;
    let rest = Duration::try_from_secs_f64(seconds).ok()?;
    Some(Duration::from_secs(u64::from(hours * 60 + minutes) * 60) + rest)
}

/// Projects to look at for one that could not be loaded.
const MAX_PROJECTS: usize = 200;

/// What `csharp-ls` writes into its log before a project that it could not load.
const FAILED_IN_MSBUILD: &str = "[Failure] Msbuild failed when processing the file";

/// Reads from a message in the log of the server which project it is about, and what is said after
/// its name, such as `[LanguageServerProjectSystem] Error while loading /a/a.csproj: Not found.` or
/// `[Failure] Msbuild failed when processing the file '/a/a.csproj' with message: Not found.`
fn project_in(message: &str) -> Option<(&str, &str)> {
    const END: &str = ".csproj";
    let mut parts = ["[LanguageServerProjectSystem]", FAILED_IN_MSBUILD].into_iter();
    let (_, text) = parts.find_map(|start| message.split_once(start))?;
    let start = match text.find(":\\") {
        Some(colon) => colon.checked_sub(1)?,
        None => text.find('/')?,
    };
    let path = text.get(start..)?;
    let end = path.find(END)? + END.len();
    Some((path.get(..end)?, path.get(end..)?))
}

/// Projects that the server could not load, with the reason. It then takes each file in them on its
/// own, and does not know the types in it.
#[derive(Debug, Clone, Default)]
pub struct FailedProjects(HashMap<PathBuf, String>);

impl FailedProjects {
    pub fn note(&mut self, is_error: bool, message: &str) {
        let Some((project, rest)) = project_in(message) else {
            return;
        };
        let project = PathBuf::from(project);
        if is_error || message.contains(FAILED_IN_MSBUILD) {
            let rest = rest.trim_start_matches("' with message");
            let reason = rest.trim_start_matches(':').lines().next();
            self.0
                .insert(project, reason.unwrap_or_default().trim().to_string());
        } else {
            self.0.remove(&project);
        }
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Returns why the project that the file at `path` belongs to was not loaded, or one that it
    /// refers to.
    pub fn problem_for(&self, path: &Path) -> Option<String> {
        let mut dirs = path.ancestors().skip(1);
        let mut projects = vec![dirs.find_map(|dir| find_manifest(dir, "*.csproj"))?];
        let mut next = 0;
        while let Some(project) = projects.get(next).filter(|_| next < MAX_PROJECTS).cloned() {
            let is_same = |other: &Path| {
                is_path_within_root(other, &project) && is_path_within_root(&project, other)
            };
            if let Some((_, reason)) = self.0.iter().find(|(failed, _)| is_same(failed)) {
                let name = project.file_name().unwrap_or_default().to_string_lossy();
                return Some(format!("{name}: {reason}"));
            }
            let text = fs::read_to_string(&project).unwrap_or_default();
            for path in references_in(&text, &project) {
                if !projects.contains(&path) {
                    projects.push(path);
                }
            }
            next += 1;
        }
        None
    }
}

impl LspClient {
    /// Returns true if the server has no project with the file at `uri`. It then only looks at its
    /// syntax, without saying so.
    pub(super) async fn is_in_no_csharp_project(&self, uri: &str) -> Result<bool> {
        let document = json!({ "uri": uri });
        let params = json!({ "_vs_textDocument": document, "textDocument": document });
        match self.request(CONTEXTS_REQUEST, params).await {
            Ok(answer) => Ok(has_only_strays(&answer)),
            // Other servers take it for a part of the project.
            Err(CallwakeError::LspRpc { .. }) => Ok(false),
            Err(err) => Err(err),
        }
    }
}

fn has_only_strays(answer: &Value) -> bool {
    let contexts = answer["_vs_projectContexts"].as_array();
    contexts.is_some_and(|contexts| {
        let mut contexts = contexts.iter();
        contexts.len() > 0 && contexts.all(|context| context["_vs_is_miscellaneous"] == true)
    })
}

/// Returns the projects that the one at `path` refers to according to its `text`.
fn references_in(text: &str, path: &Path) -> Vec<PathBuf> {
    let dir = path.parent().unwrap_or(path);
    let references = text.split("<ProjectReference").skip(1);
    let included = references.filter_map(|rest| {
        let (attributes, _) = rest.split_once('>')?;
        let (_, value) = attributes.split_once("Include=")?;
        let quote = value.chars().next()?;
        let (name, _) = value.get(1..)?.split_once(quote)?;
        // Written like on Windows everywhere. The server does not follow links either.
        resolve_parent_dirs(&dir.join(name.replace('\\', "/")))
    });
    included.collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn files_without_a_project_are_told_by_the_server() {
        let strays = |kinds: &[bool]| {
            let contexts = kinds
                .iter()
                .map(|kind| json!({ "_vs_is_miscellaneous": kind }));
            has_only_strays(&json!({ "_vs_projectContexts": contexts.collect::<Value>() }))
        };
        assert!(strays(&[true]));
        assert!(!strays(&[false]));
        // The same file can be in several projects.
        assert!(!strays(&[true, false]));
        assert!(!strays(&[]));
        assert!(!has_only_strays(&Value::Null));
    }
    use crate::daemon::registry::ResolutionSource;

    #[test]
    fn dotnet_is_found_where_its_tools_do_not_look() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = std::fs::canonicalize(tmp.path()).unwrap();
        let program = if cfg!(windows) {
            "dotnet.exe"
        } else {
            "dotnet"
        };
        let install = |bin: &str, root: &str| {
            std::fs::create_dir_all(dir.join(bin)).unwrap();
            std::fs::create_dir_all(dir.join(root).join("host/fxr")).unwrap();
            let program = dir.join(bin).join(program);
            std::fs::write(&program, "").unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
            }
        };
        install("script", "script");
        install("brew/bin", "brew/libexec");
        install("broken", "elsewhere");
        let server = |bin: &str| ResolvedServer {
            preset_id: "roslyn-language-server".to_string(),
            executable: dir.join("tools/roslyn-language-server"),
            args: Vec::new(),
            source: ResolutionSource::SystemPath,
            path_env: Some(dir.join(bin).into_os_string()),
            environment: Vec::new(),
            trust: None,
            custom: None,
        };
        assert_eq!(root_in_path(&server("script")), Some(dir.join("script")));
        let brew = Some(dir.join("brew/libexec"));
        assert_eq!(root_in_path(&server("brew/bin")), brew);
        assert_eq!(root_in_path(&server("broken")), None);
        assert_eq!(root_in_path(&server("none")), None);

        let mut with_root = server("script");
        with_root.environment = vec![(ROOT_ENV.into(), "/opt/dotnet".into())];
        assert_eq!(missing_root(&with_root), None);
    }

    #[test]
    fn projects_that_could_not_be_loaded_are_known() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("my shop");
        for name in ["App/App.csproj", "Shop/Shop.csproj"] {
            let path = root.join(name);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, "").unwrap();
        }
        let project = root.join("Shop").join("Shop.csproj");
        let message = |words: &str, rest: &str| {
            let project = project.display();
            format!("[initialized] [LanguageServerProjectSystem] {words} {project}{rest}")
        };
        let mut failed = FailedProjects::default();
        failed.note(false, &message("Loading", "..."));
        assert!(failed.is_empty());
        failed.note(
            true,
            &message("Error while loading", ": Data is invalid.\nMore"),
        );
        let problem = failed.problem_for(&root.join("Shop/Features/Order.cs"));
        assert_eq!(problem.as_deref(), Some("Shop.csproj: Data is invalid."));
        let program = root.join("App/Program.cs");
        assert_eq!(failed.problem_for(&program), None);
        let reference = "<Project><ItemGroup><ProjectReference Include=\"..\\Shop\\Shop.csproj\" /></ItemGroup></Project>";
        fs::write(root.join("App/App.csproj"), reference).unwrap();
        let problem = failed.problem_for(&program);
        assert_eq!(problem.as_deref(), Some("Shop.csproj: Data is invalid."));
        failed.note(true, "[Other] Error while loading /a/App.csproj: No.");
        failed.note(false, &message("Successfully completed load of", ""));
        assert!(failed.is_empty());

        // The other server writes this as a mere note.
        let project = project.display();
        let message = format!(
            "csharp-ls: msbuildWorkspace.Diagnostics: [Failure] Msbuild failed when processing \
             the file '{project}' with message: Data is invalid. Line 1."
        );
        failed.note(false, &message);
        let problem = failed.problem_for(&program);
        let expected = "Shop.csproj: Data is invalid. Line 1.";
        assert_eq!(problem.as_deref(), Some(expected));
    }

    #[test]
    fn the_end_of_a_reload_is_recognized_in_any_language() {
        let time = |message: &str| reload_time(message).map(|time| time.as_millis());
        let prefix = "[workspace/didChangeWatchedFiles] [LanguageServerProjectSystem]";
        for text in [
            "Completed (re)load of 1 project(s) in 00:01:01.2789283",
            "Carregamento de 1 projeto concluído em 00:01:01.2789283",
        ] {
            assert_eq!(time(&format!("{prefix} {text}")), Some(61_278));
            assert_eq!(time(text), None);
        }
        let other = "Successfully completed load of C:\\shop\\Shop.csproj";
        assert_eq!(time(&format!("{prefix} {other}")), None);
        assert_eq!(time(prefix), None);
    }

    #[test]
    fn changes_are_told_to_the_project_they_belong_to() {
        use FileChangeType::{Changed, Created, Deleted};
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("app/deep")).unwrap();
        let project = root.join("app/App.csproj");
        std::fs::write(&project, "").unwrap();
        let effect = |path: &str, change| effect_of(&root.join(path), change, root);
        let reload = Effect::Reload(project);
        assert_eq!(effect("app/deep/New.cs", Created), reload);
        for (path, expected) in [
            ("app/deep/New.cs", false),
            ("app/app.csproj", true),
            ("app/obj/project.assets.json", true),
            ("Directory.Build.props", true),
            ("README.md", false),
        ] {
            let outdates = outdates_solution(&root.join(path), Changed, root);
            assert_eq!(outdates, expected, "{path}");
        }
        assert_eq!(effect("app/deep/Old.cs", Deleted), reload);
        assert_eq!(effect("app/App.csproj", Changed), reload);
        assert_eq!(effect("app/obj/project.assets.json", Changed), reload);
        assert_eq!(effect("app/deep/Old.cs", Changed), Effect::None);
        assert_eq!(effect("app/obj/Debug/App.g.cs", Created), Effect::None);
        assert_eq!(
            effect("app/obj/App.csproj.nuget.g.props", Changed),
            Effect::None
        );
        assert_eq!(effect("other/New.cs", Created), Effect::None);
        assert_eq!(effect("new/New.csproj", Created), Effect::Restart);
        assert_eq!(effect("Directory.Build.props", Changed), Effect::Restart);
        assert_eq!(effect("Shop.slnx", Changed), Effect::Restart);
    }
}
