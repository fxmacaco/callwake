//! Puts together what it takes to start a language server for a project.

use std::ffi::OsString;
use std::path::{Path, PathBuf};

use serde_json::{json, Value};

use crate::daemon::registry::ResolvedServer;
use crate::daemon::root::Language;
use crate::error::Result;
use crate::lsp::client::workspace_settings;
use crate::lsp::components::Components;
use crate::lsp::untrusted::{check_trust, initialization_options};
use crate::lsp::{
    bash, clangd, components, csharp, dart, elixir, java, kotlin, lua, php, powershell, ruby,
    scala, svelte, swift, zig,
};

/// How to start a server, and what to tell it.
#[derive(Debug, Clone)]
pub struct Launch {
    pub program: PathBuf,
    pub args: Vec<String>,
    /// Variables that are set besides those of [`ResolvedServer::environment`], or instead of them.
    pub environment: Vec<(OsString, OsString)>,
    /// The `initializationOptions`.
    pub options: Value,
    /// What `workspace/configuration` requests are answered from.
    pub settings: Value,
    /// The server only learns its settings if it is told that they have changed.
    pub announces_settings: bool,
    /// What the results leave out because the server has to do without something.
    pub gap: Option<String>,
    /// Why the server does not know where names are used in files that are not open.
    pub index_problem: Option<String>,
    /// How to find out whether a package can be loaded, if the server does not tell.
    pub swift_package: Option<swift::PackageCheck>,
    /// What a server for TypeScript can do with components.
    pub components: Components,
}

impl Launch {
    pub(super) fn of(server: &ResolvedServer) -> Self {
        let (program, args) = server.launch_command();
        Self {
            program,
            args,
            environment: Vec::new(),
            options: json!({}),
            settings: json!({}),
            announces_settings: false,
            gap: None,
            index_problem: None,
            swift_package: None,
            components: Components::default(),
        }
    }

    pub fn set_env(&mut self, name: &str, value: impl Into<OsString>) {
        self.environment.push((name.into(), value.into()));
    }

    /// Sets what the server is told after it was initialized, and whenever it asks.
    pub fn set_settings(&mut self, settings: Value) {
        self.settings = settings;
        self.announces_settings = true;
    }
}

/// Returns how to start `server` for the project in `root`. Fails if it would run something that
/// the user does not trust.
pub fn prepare(server: &ResolvedServer, language: Language, root: &Path) -> Result<Launch> {
    check_trust(server)?;
    let mut launch = Launch::of(server);
    if let Some(custom) = server.custom {
        // Both were read from TOML, so they are valid.
        let parse = |json: &str| serde_json::from_str(json).unwrap_or_else(|_| json!({}));
        launch.options = parse(&custom.options);
        launch.set_settings(parse(&custom.settings));
        return Ok(launch);
    }
    match server.known_preset_id() {
        Some("dart") => dart::configure(server, root, &mut launch)?,
        Some("phpantom") => php::configure(server, root, &mut launch)?,
        Some("svelte-language-server") => svelte::configure(server, &mut launch),
        Some("lua-language-server") => lua::configure(root, &mut launch)?,
        Some("luau-lsp") => lua::configure_luau(server, root, &mut launch),
        Some("expert") => elixir::configure(&mut launch),
        Some("sourcekit-lsp") => swift::configure(server, root, &mut launch),
        Some("zls") => zig::configure(server, &mut launch),
        Some("metals") => scala::configure(&mut launch),
        Some("ruby-lsp") => ruby::configure(root, &mut launch)?,
        Some("powershell-editor-services") => powershell::configure(server, root, &mut launch)?,
        Some("bash-language-server") => bash::configure(&mut launch),
        id => {
            launch.options = match id {
                Some("kotlin-lsp") => kotlin::initialization_options(root)?,
                _ => initialization_options(server, language)?,
            };
            launch.settings = workspace_settings(language, launch.options.clone());
            match id {
                Some("jdtls") => {
                    (launch.program, launch.args) = java::launch_command(server, root)?;
                }
                Some("kotlin-lsp") => {
                    let extra = kotlin::extra_args(root, &launch.args)?;
                    launch.args.extend(extra);
                }
                Some("clangd") => launch.args.extend(clangd::extra_args(server)),
                _ => {}
            }
            if language.session_language() == Language::TypeScript {
                components::configure(server, &mut launch);
            }
            if language == Language::CSharp {
                if let Some(root) = csharp::missing_root(server) {
                    launch.set_env(csharp::ROOT_ENV, root);
                }
            }
        }
    }
    Ok(launch)
}
