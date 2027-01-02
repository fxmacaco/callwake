//! What is special about the servers for Lua and for Luau, the language of Roblox.
//!
//! Both answer requests for the problems of a file from the latest state of all files.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{json, Value};

use crate::daemon::files::{read_source_text, read_text_within};
use crate::daemon::registry::ResolvedServer;
use crate::daemon::root::{find_manifest, Language};
use crate::error::{DaemonError, Result};
use crate::lsp::client::LspClient;
use crate::lsp::data::prepare_data_dir;
use crate::lsp::diagnostics::DiagnosticsSummary;
use crate::lsp::launch::Launch;
use crate::lsp::masking::mask_comments;
use crate::lsp::uri::{display_path, path_to_uri, uri_to_path};
use crate::lsp::verdict::Verdict;
use crate::setup;
use crate::tools::sources::collect_source_files;
use crate::tools::tsconfig::parse_jsonc;

/// Settings of the server for a project.
pub(super) const CONFIG_FILES: [&str; 2] = [".luarc.json", ".luarc.jsonc"];

/// Files that tell how the scripts of a Roblox game belong together.
pub const SOURCEMAP: &str = "sourcemap.json";

/// The package of `callwake setup` with the types of the Roblox API, and the file in it.
pub const ROBLOX_PACKAGE: &str = "roblox-types";
pub const ROBLOX_TYPES: &str = "globalTypes.d.luau";

/// Time after which the server for Lua has noticed a change. It watches the files itself, and takes no
/// notice of what it is told about them, except for the content of open documents.
pub const WATCHER_DELAY: Duration = Duration::from_secs(3);

/// Most files of a project in which `luau-lsp` looks for uses of a name.
const MAX_INDEXED_FILES: u32 = 100_000;

/// Modules that are usually installed next to Lua, or are a part of the program that runs the scripts.
const KNOWN_MODULES: [&str; 32] = [
    "argparse",
    "bit",
    "bit32",
    "busted",
    "cjson",
    "debug",
    "dkjson",
    "ffi",
    "inspect",
    "jit",
    "lfs",
    "logging",
    "love",
    "lpeg",
    "lpeglabel",
    "lsqlite3",
    "ltn12",
    "luasql",
    "luassert",
    "luaunit",
    "lyaml",
    "mime",
    "ngx",
    "pl",
    "posix",
    "resty",
    "rex_pcre2",
    "socket",
    "ssl",
    "table",
    "utf8",
    "zlib",
];

/// A module that a file requires and that is not in the project.
#[derive(Debug, Clone, PartialEq, Eq)]
struct MissingModule {
    name: String,
    line: usize,
    /// There is a directory for it, so that it is not one of a library.
    is_own: bool,
}

/// The scripts of a project, as of the last time that they were needed.
#[derive(Debug, Clone, Default)]
pub struct Modules(Arc<Mutex<Listing>>);

#[derive(Debug, Default)]
struct Listing {
    /// How often files had changed when the scripts were listed, or zero if they never were.
    edits: u64,
    files: Arc<Vec<PathBuf>>,
}

impl Modules {
    /// Returns the paths of the scripts below `root`, relative to it and without their extension.
    fn listed(&self, root: &Path, edits: u64) -> Arc<Vec<PathBuf>> {
        if let Ok(known) = self.0.lock() {
            if known.edits == edits {
                return Arc::clone(&known.files);
            }
        }
        let files = collect_source_files(root, root).files.into_iter();
        let names = files.filter_map(|file| {
            let is_script = matches!(Language::from_path(&file), Ok(Language::Lua));
            let name = file.strip_prefix(root).ok()?.with_extension("");
            is_script.then_some(name)
        });
        let files = Arc::new(names.collect::<Vec<_>>());
        if let Ok(mut known) = self.0.lock() {
            *known = Listing {
                edits,
                files: Arc::clone(&files),
            };
        }
        files
    }
}

/// Returns the modules that `text` requires by a name that is written out, and the lines of these.
/// Leaves out those that may be missing.
fn required_modules(text: &str) -> Vec<(String, usize)> {
    let code = mask_comments(text, Language::Lua);
    let is_word = |c: char| c.is_alphanumeric() || c == '_';
    let mut found = Vec::new();
    for (number, line) in code.lines().enumerate() {
        if line.contains("pcall") {
            continue;
        }
        for (at, call) in line.match_indices("require") {
            let rest = line[at + call.len()..].trim_start();
            let rest = rest.strip_prefix('(').unwrap_or(rest).trim_start();
            let quote = rest.chars().next().filter(|c| matches!(c, '"' | '\''));
            let literal = quote.and_then(|quote| rest[1..].split_once(quote));
            let Some((name, after)) = literal else {
                continue;
            };
            let is_call = !line[..at].ends_with(|c| is_word(c) || matches!(c, '.' | ':'));
            if is_call && !name.is_empty() && !after.trim_start().starts_with("..") {
                found.push((name.to_string(), number + 1));
            }
        }
    }
    found
}

/// Returns the first module that the script `file` in the project `root` requires and that is not
/// there, one of the project before one of a library.
fn missing_module(
    file: &Path,
    text: &str,
    root: &Path,
    scripts: impl Fn() -> Arc<Vec<PathBuf>>,
) -> Option<MissingModule> {
    let around = file.ancestors().skip(1);
    let around = around.take_while(|dir| dir.starts_with(root));
    let mut bases: Vec<_> = around.map(Path::to_path_buf).collect();
    bases.extend(["src", "lua", "lib"].map(|name| root.join(name)));
    // Also `money.so`.
    let has_file = |path: &Path| {
        let named = |extension: &str| path.with_file_name(name_of(path) + extension).is_file();
        [".lua", ".luau", ".so", ".dll", ""].into_iter().any(named)
            || path.join("init.lua").is_file()
    };
    let mut missing = Vec::new();
    for (name, line) in required_modules(text) {
        let path = name.strip_suffix(".lua").unwrap_or(&name);
        let path = match path.contains('/') {
            true => path.to_string(),
            false => path.replace('.', "/"),
        };
        let parts = path
            .split('/')
            .filter(|part| !matches!(*part, "" | "." | ".."));
        let path: PathBuf = parts.collect();
        let Some(first) = path.iter().next() else {
            continue;
        };
        let is_known = first
            .to_str()
            .is_some_and(|first| KNOWN_MODULES.contains(&first));
        if is_known || bases.iter().any(|base| has_file(&base.join(&path))) {
            continue;
        }
        // The server takes any file whose path ends like that.
        let scripts = scripts();
        let init = path.join("init");
        if scripts
            .iter()
            .any(|file| file.ends_with(&path) || file.ends_with(&init))
        {
            continue;
        }
        let mut dirs = scripts.iter().filter_map(|file| file.parent());
        let is_own = path.iter().count() > 1 && dirs.any(|dir| dir.iter().any(|dir| dir == first));
        missing.push(MissingModule { name, line, is_own });
    }
    let own = missing.iter().position(|module| module.is_own);
    (!missing.is_empty()).then(|| missing.swap_remove(own.unwrap_or(0)))
}

fn name_of(path: &Path) -> String {
    let name = path.file_name().unwrap_or_default();
    name.to_string_lossy().into_owned()
}

impl LspClient {
    /// Waits until the server has noticed what changed before, see [`WATCHER_DELAY`].
    pub(crate) async fn await_lua_watcher(&self) {
        if let Some(at) = self.told_at() {
            tokio::time::sleep_until((at + WATCHER_DELAY).into()).await;
        }
    }

    /// Adds to `summary` that the file at `uri` requires a module that is not there.
    /// `lua-language-server` never says so.
    pub(crate) async fn check_lua_modules(
        &self,
        uri: &str,
        summary: &mut DiagnosticsSummary,
    ) -> Result<()> {
        let file = uri_to_path(uri)?;
        let root = uri_to_path(&path_to_uri(self.root())?)?;
        let modules = self.lua_modules().clone();
        let (edits, _) = self.edits_sent_and_built();
        let find = move || {
            let text = read_source_text(&file)?;
            Ok(missing_module(&file, &text, &root, || {
                modules.listed(&root, edits)
            }))
        };
        let found: Result<_> = tokio::task::spawn_blocking(find)
            .await
            .map_err(DaemonError::BackgroundTask)?;
        let Some(MissingModule { name, line, is_own }) = found? else {
            return Ok(());
        };
        let problem = format!("no file for the module {name} in line {line}");
        if is_own {
            summary.set_verdict(Verdict::partial(format!(
                "{problem}, which the language server does not report"
            )));
        } else {
            summary.limits = Some(problem);
        }
        Ok(())
    }
}

/// Returns true if the configuration at `file` has the server report nothing at all. The names of
/// settings may be written as one key, and start with that of the server.
fn is_silent(root: &Path, file: &Path) -> bool {
    let text = read_text_within(root, file).ok();
    let Some(config) = text.and_then(|text| parse_jsonc(&text)) else {
        return false;
    };
    let is_off = |config: &Value| {
        let names = ["diagnostics.enable", "Lua.diagnostics.enable"];
        let mut keys = names.iter().map(|name| &config[*name]);
        config["diagnostics"]["enable"] == false || keys.any(|value| value == false)
    };
    is_off(&config) || is_off(&config["Lua"])
}

pub fn configure(root: &Path, launch: &mut Launch) -> Result<()> {
    let silent = CONFIG_FILES
        .iter()
        .find(|name| is_silent(root, &root.join(name)));
    if let Some(name) = silent {
        launch.gap = Some(format!("{name} switches off all diagnostics"));
    }
    let data = prepare_data_dir("lua-language-server", root)?;
    for (option, name) in [("--logpath", "log"), ("--metapath", "meta")] {
        if !launch.args.iter().any(|arg| arg.starts_with(option)) {
            let dir = display_path(&data.join(name));
            launch.args.push(format!("{option}={dir}"));
        }
    }
    // Answers requests for diagnostics only with this.
    launch.args.push("--preview".to_string());
    // A project can name a plugin, which is a program that the server runs.
    launch.options = json!({ "changeConfiguration": false, "workspaceTrusted": false });
    launch.set_settings(json!({
        "Lua": {
            "workspace": { "checkThirdParty": false, "maxPreload": 100_000 },
            "telemetry": { "enable": false },
            "diagnostics": { "delay": 0, "workspaceDelay": -1 }
        }
    }));
    Ok(())
}

pub fn configure_luau(server: &ResolvedServer, root: &Path, launch: &mut Launch) {
    let is_roblox = is_roblox_project(root);
    if is_roblox
        && !launch
            .args
            .iter()
            .any(|arg| arg.starts_with("--definitions"))
    {
        if let Some(types) = roblox_types(&server.executable) {
            let types = display_path(&types);
            launch.args.push(format!("--definitions:@roblox={types}"));
        } else {
            launch.gap = Some(
                "the types of the Roblox API are not installed; run 'callwake setup'".to_string(),
            );
        }
    }
    launch.set_settings(luau_settings(is_roblox, root.join(SOURCEMAP).is_file()));
}

fn luau_settings(is_roblox: bool, has_sourcemap: bool) -> Value {
    json!({
        "luau-lsp": {
            "platform": { "type": if is_roblox { "roblox" } else { "standard" } },
            // Otherwise, an editor would run Rojo to make the file.
            "sourcemap": { "enabled": has_sourcemap, "autogenerate": false },
            "diagnostics": { "workspace": false, "includeDependents": true },
            "index": { "enabled": true, "maxFiles": MAX_INDEXED_FILES }
        }
    })
}

/// Returns true if the project in `root` is for Roblox: it is built with Rojo.
fn is_roblox_project(root: &Path) -> bool {
    find_manifest(root, "*.project.json").is_some() || root.join(SOURCEMAP).is_file()
}

/// Returns the types of the Roblox API: those next to the server, or else those that `callwake setup`
/// has installed.
fn roblox_types(executable: &Path) -> Option<PathBuf> {
    let own = executable.parent().map(|dir| dir.join(ROBLOX_TYPES));
    own.filter(|types| types.is_file())
        .or_else(|| setup::installed_file(ROBLOX_PACKAGE, ROBLOX_TYPES))
}

/// Returns true if the project in `root` uses the Roblox API and its types are not installed.
pub fn lacks_roblox_types(root: &Path, executable: &Path) -> bool {
    is_roblox_project(root) && roblox_types(executable).is_none()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn switched_off_diagnostics_are_noticed() {
        let dir = tempfile::tempdir().unwrap();
        let silent = |text: &str| {
            let file = dir.path().join(CONFIG_FILES[0]);
            std::fs::write(&file, text).unwrap();
            is_silent(dir.path(), &file)
        };
        assert!(silent("{ \"diagnostics\": { \"enable\": false } }"));
        assert!(silent("// Old\n{ \"diagnostics.enable\": false }"));
        assert!(silent("{ \"Lua.diagnostics.enable\": false }"));
        assert!(silent("{ \"Lua\": { \"diagnostics.enable\": false } }"));
        assert!(!silent(
            "{ \"diagnostics\": { \"disable\": [\"lowercase-global\"] } }"
        ));
        assert!(!silent("{}"));
        assert!(!silent("{"));
        assert!(!is_silent(dir.path(), &dir.path().join(CONFIG_FILES[1])));
    }
    use std::fs;

    #[test]
    fn modules_are_read_from_calls_that_need_them() {
        let text = "local a = require(\"shop.a\")\nlocal b = require 'b'\n-- require(\"c\")\n\
                    local ok, d = pcall(require, \"d\")\nlocal e = require(\"e.\" .. name)\n\
                    local f = require(name)\nlocal g = game.require(\"g\") or my_require(\"h\")\n";
        let expected = [("shop.a".to_string(), 1), ("b".to_string(), 2)];
        assert_eq!(required_modules(text), expected);
    }

    #[test]
    fn missing_modules_are_those_of_the_project() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        for name in [
            "src/shop/core/cart.lua",
            "src/shop/init.lua",
            "src/main.lua",
            "src/player.lua",
            "vendor/deep/json.lua",
            "native/fast.so",
        ] {
            let path = root.join(name);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, "return {}\n").unwrap();
        }
        let modules = Modules::default();
        let find = |text: &str| {
            let file = root.join("src").join("main.lua");
            let found = missing_module(&file, text, root, || modules.listed(root, 1));
            found.map(|module| (module.name, module.is_own))
        };
        for found in [
            "shop.core.cart",
            "shop/core/cart",
            "shop",
            "player",
            "./player",
            "deep.json",
            "native.fast",
            "socket.http",
            "cjson",
        ] {
            assert_eq!(find(&format!("require(\"{found}\")\n")), None, "{found}");
        }
        let missing = |name: &str, is_own: bool| Some((name.to_string(), is_own));
        assert_eq!(
            find("require('shop.core.money')"),
            missing("shop.core.money", true)
        );
        assert_eq!(find("require('enemy')"), missing("enemy", false));
        assert_eq!(
            find("require('penlight.path')"),
            missing("penlight.path", false)
        );
        let both = "require('enemy')\nrequire('shop.gone')\n";
        assert_eq!(find(both), missing("shop.gone", true));
    }
}
