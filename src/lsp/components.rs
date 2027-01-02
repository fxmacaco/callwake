//! What is special about projects with components of Vue or Svelte.
//!
//! An extension of `tsserver` makes TypeScript understand them. Vue has no server of its own, so that
//! the one for TypeScript checks its components too. Those of Svelte have one, but only the extension
//! knows how components use what is in scripts. TypeScript 7 cannot load either of them.

use std::fs;
use std::path::{Path, PathBuf};

use serde_json::{json, Value};

use crate::daemon::files::read_text_within;
use crate::daemon::registry::ResolvedServer;
use crate::daemon::root::Language;
use crate::daemon::trust::WorkspaceTrust;
use crate::lsp::launch::Launch;
use crate::lsp::uri::display_path;

/// A library whose components are files of their own.
#[derive(Debug)]
pub struct Framework {
    pub name: &'static str,
    /// The language of the components.
    pub language: Language,
    /// Packages that mean that a project has components.
    packages: &'static [&'static str],
    /// The extension of `tsserver`.
    plugin: &'static str,
    /// Name of the program of a package that is installed next to the extension.
    pub launcher: &'static str,
    /// How to get what it takes.
    pub install_hint: &'static str,
}

pub const VUE: Framework = Framework {
    name: "Vue",
    language: Language::Vue,
    packages: &["vue", "nuxt", "@vue/runtime-dom"],
    plugin: "@vue/typescript-plugin",
    launcher: "vue-language-server",
    install_hint: "npm install -g @vue/language-server @vtsls/language-server",
};

pub const SVELTE: Framework = Framework {
    name: "Svelte",
    language: Language::Svelte,
    packages: &["svelte", "@sveltejs/kit"],
    plugin: "typescript-svelte-plugin",
    launcher: "svelteserver",
    install_hint: "npm install -g svelte-language-server typescript-svelte-plugin \
                   @vtsls/language-server",
};

/// What the temporary documents are called that only have the scripts of a component. A server says so
/// while it loads one, which has nothing to do with the project.
pub const SCRIPTS_DOCUMENT: &str = "callwake-scripts";

static FRAMEWORKS: [&Framework; 2] = [&VUE, &SVELTE];

/// What a server for TypeScript can do with the components of a framework.
#[derive(Debug, Clone)]
pub struct Support {
    framework: &'static Framework,
    /// Whether the project uses the framework.
    is_used: bool,
    /// Why it knows nothing of them.
    obstacle: Option<String>,
}

/// What a server for TypeScript can do with the components of all frameworks.
#[derive(Debug, Clone, Default)]
pub struct Components(Vec<Support>);

impl Components {
    /// Returns why the server knows nothing of components in `language`.
    pub fn obstacle(&self, language: Language) -> Option<&str> {
        let mut all = self.0.iter();
        let support = all.find(|support| support.framework.language == language);
        support?.obstacle.as_deref()
    }

    /// Returns the frameworks of the project whose components the server knows nothing of, and why.
    pub fn unknown(&self) -> Vec<(&'static Framework, &str)> {
        let all = self.0.iter().filter(|support| support.is_used);
        all.filter_map(|support| Some((support.framework, support.obstacle.as_deref()?)))
            .collect()
    }
}

/// Returns why errors in the template of the component at `path` may be missing. Without its packages,
/// the types of everything in there are unknown, which nothing but an import of them complains about.
pub fn missing_packages(path: &Path) -> Option<String> {
    if path.extension()? != "vue" {
        return None;
    }
    let has_packages = |dir: &Path| {
        let packages = dir.join("node_modules");
        let mut names = VUE.packages.iter();
        names.any(|name| packages.join(name).join("package.json").is_file())
            || [".pnp.cjs", ".pnp.js"]
                .iter()
                .any(|name| dir.join(name).is_file())
    };
    if path.ancestors().skip(1).any(has_packages) {
        return None;
    }
    Some("the packages of the project are not installed, so errors in templates are missing".into())
}

/// Returns true if a `package.json` of the project names a framework.
pub fn are_used_in(trust: &WorkspaceTrust) -> bool {
    FRAMEWORKS
        .iter()
        .any(|framework| framework.is_used_in(trust))
}

/// Makes a server for TypeScript load the extensions for the components in the project.
pub fn configure(server: &ResolvedServer, launch: &mut Launch) {
    let mut plugins = Vec::new();
    let is_vtsls = server.known_preset_id() == Some("vtsls");
    let can_load = is_vtsls || server.known_preset_id() == Some("typescript-language-server");
    let all = FRAMEWORKS.into_iter().map(|framework| {
        let found = match can_load {
            true => framework.find_plugin(server),
            false => Err(format!(
                "this language server cannot load the extension for {}; run '{}'",
                framework.name, framework.install_hint
            )),
        };
        let obstacle = match found {
            Ok(dir) => {
                plugins.push(json!({
                    "name": framework.plugin,
                    "location": display_path(&dir),
                    "languages": [framework.language.display_name()],
                    "configNamespace": "typescript",
                    "enableForWorkspaceTypeScriptVersions": true
                }));
                None
            }
            Err(obstacle) => Some(obstacle),
        };
        Support {
            framework,
            is_used: server
                .trust
                .as_ref()
                .is_some_and(|trust| framework.is_used_in(trust)),
            obstacle,
        }
    });
    launch.components = Components(all.collect());
    if plugins.is_empty() {
        return;
    }
    if is_vtsls {
        launch.settings["vtsls"]["tsserver"]["globalPlugins"] = json!(plugins);
    } else {
        launch.options["plugins"] = json!(plugins);
    }
}

/// Returns true if extensions may be loaded for the project. They run the compiler that it has
/// installed, or programs that its configuration names.
pub fn are_allowed(server: &ResolvedServer) -> bool {
    server
        .trust
        .as_ref()
        .is_some_and(WorkspaceTrust::is_trusted)
}

impl Framework {
    fn is_used_in(&self, trust: &WorkspaceTrust) -> bool {
        trust.dirs().iter().any(|dir| {
            let text = read_text_within(trust.boundary(), &dir.join("package.json"));
            let manifest = text.ok().and_then(|text| serde_json::from_str(&text).ok());
            manifest.is_some_and(|manifest: Value| {
                ["dependencies", "devDependencies", "peerDependencies"]
                    .iter()
                    .any(|kind| {
                        let mut names = self.packages.iter();
                        names.any(|name| !manifest[kind][name].is_null())
                    })
            })
        })
    }

    /// Returns the directory from which the extension is found, or why components cannot be checked.
    fn find_plugin(&self, server: &ResolvedServer) -> Result<PathBuf, String> {
        let name = self.name;
        let trust = server.trust.as_ref();
        let Some(trust) = trust.filter(|trust| self.is_used_in(trust)) else {
            return Err(format!(
                "no package.json of the project names {name} as a dependency"
            ));
        };
        if !are_allowed(server) {
            return Err(format!(
                "components of {name} may come with programs of the project that the language \
                 server runs, so they are only checked for projects in trusted_workspaces of the \
                 global configuration"
            ));
        }
        let launcher = server.find_in_path(self.launcher);
        let package = launcher.and_then(|launcher| package_of(server, &launcher));
        let mut places = package.iter().chain(trust.dirs());
        places
            .find_map(|dir| self.plugin_above(dir))
            .ok_or_else(|| {
                format!(
                    "{} is not installed; run '{}'",
                    self.plugin, self.install_hint
                )
            })
    }

    /// Returns the closest directory at or above `dir` with the extension in its `node_modules`.
    fn plugin_above(&self, dir: &Path) -> Option<PathBuf> {
        let mut dirs = dir.ancestors();
        let found = dirs.find(|dir| {
            let plugin = dir.join("node_modules").join(self.plugin);
            plugin.join("package.json").is_file()
        });
        found.map(Path::to_path_buf)
    }
}

/// Returns the directory of the npm package that `launcher` belongs to.
fn package_of(server: &ResolvedServer, launcher: &Path) -> Option<PathBuf> {
    let mut launched = server.clone();
    launched.executable = launcher.to_path_buf();
    launched.args.clear();
    let (program, args) = launched.launch_command();
    let script = args.first().map_or(program, PathBuf::from);
    let script = fs::canonicalize(script).ok()?;
    let mut dirs = script.ancestors().skip(1);
    let package = dirs.find(|dir| dir.join("package.json").is_file())?;
    Some(package.to_path_buf())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn templates_need_the_packages_of_the_project() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let page = root.join("apps").join("shop").join("Page.vue");
        assert!(missing_packages(&page).unwrap().contains("not installed"));
        assert_eq!(missing_packages(&page.with_extension("ts")), None);
        assert_eq!(missing_packages(&page.with_extension("svelte")), None);
        let package = root.join("node_modules").join("vue");
        fs::create_dir_all(&package).unwrap();
        assert!(missing_packages(&page).is_some());
        fs::write(package.join("package.json"), "{}").unwrap();
        assert_eq!(missing_packages(&page), None);
        // They may also be in archives.
        fs::remove_dir_all(root.join("node_modules")).unwrap();
        fs::create_dir(root.join("apps")).unwrap();
        fs::write(root.join("apps").join(".pnp.cjs"), "").unwrap();
        assert_eq!(missing_packages(&page), None);
    }

    #[test]
    fn extensions_are_only_loaded_if_they_can_and_may_be() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let launch = |preset: &str, is_trusted: bool| {
            let server = ResolvedServer::for_tests(preset, root, is_trusted);
            let mut launch = Launch::of(&server);
            configure(&server, &mut launch);
            launch
        };
        let obstacle = |launch: &Launch| {
            let obstacle = launch.components.obstacle(Language::Vue);
            obstacle.unwrap_or_default().to_string()
        };
        // Nobody is told about components in a project without any.
        let unused = launch("vtsls", true);
        assert!(obstacle(&unused).contains("no package.json"));
        assert!(unused.components.unknown().is_empty());

        let manifest = r#"{ "devDependencies": { "vue": "3" } }"#;
        fs::write(root.join("package.json"), manifest).unwrap();
        let missing = launch("vtsls", true);
        assert!(
            obstacle(&missing).contains("npm install"),
            "{}",
            obstacle(&missing)
        );
        assert_eq!(missing.components.unknown().len(), 1);

        let plugin = root.join("node_modules").join(VUE.plugin);
        fs::create_dir_all(&plugin).unwrap();
        fs::write(plugin.join("package.json"), "{}").unwrap();
        let refused = launch("vtsls", false);
        assert!(obstacle(&refused).contains("trusted_workspaces"));
        assert_eq!(refused.settings, json!({}));
        let other = launch("tsc", true);
        assert!(obstacle(&other).contains("cannot load"));

        let loaded = launch("vtsls", true);
        assert_eq!(obstacle(&loaded), "");
        assert!(loaded.components.obstacle(Language::Svelte).is_some());
        let plugins = &loaded.settings["vtsls"]["tsserver"]["globalPlugins"];
        assert_eq!(plugins[0]["name"], VUE.plugin);
        assert_eq!(plugins[0]["location"], display_path(root));
        let loaded = launch("typescript-language-server", true);
        assert_eq!(loaded.options["plugins"][0]["name"], VUE.plugin);
    }
}
