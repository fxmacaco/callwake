use std::collections::{BTreeSet, HashMap, HashSet};
use std::env;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use serde::{Deserialize, Serialize};
use toml_edit::{DocumentMut, Item, TableLike};

use crate::daemon::files::read_text_within;
use crate::daemon::languages::{custom_languages, parse_custom_languages, CustomLanguage};
use crate::daemon::root::{
    canonicalize_best_effort, confine_path_to_workspace, enclosing_checkout, language_root,
    leads_off_disk, metadata_on_disk, Language,
};
use crate::daemon::trust::{is_native_typescript, WithheldTools, WorkspaceTrust, VENV_DIRS};
use crate::environment::{self, ClientEnv};
use crate::error::{CallwakeError, Result};
use crate::lsp::components::{self, SVELTE, VUE};
use crate::lsp::untrusted::check_trust;
use crate::lsp::uri::{display_path, strip_windows_verbatim_prefix};
use crate::lsp::{bash, powershell, ruby, swift};
use crate::setup;

/// Built-in trusted language server preset definition.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ServerPreset {
    pub id: &'static str,
    pub binary_name: &'static str,
    pub default_args: &'static [&'static str],
    pub languages: &'static [Language],
    /// Command that installs this server.
    pub install_hint: &'static str,
}

impl ServerPreset {
    fn owned_default_args(&self) -> Vec<String> {
        self.default_args.iter().map(ToString::to_string).collect()
    }

    /// Returns the names that the program may have.
    fn program_names(&self) -> impl Iterator<Item = &'static str> {
        // The download of JetBrains calls it so, and has the other name only for now.
        let other = (self.id == "kotlin-lsp").then_some("intellij-server");
        std::iter::once(self.binary_name).chain(other)
    }

    /// Names what was looked for in messages to the user.
    pub fn searched_program(&self) -> String {
        match self.id {
            // There may well be an older one.
            "tsc" => "tsc of TypeScript 7 or later".to_string(),
            _ => self.binary_name.to_string(),
        }
    }
}

/// All trusted built-in language server presets.
pub const BUILTIN_PRESETS: &[ServerPreset] = &[
    ServerPreset {
        id: "vtsls",
        binary_name: "vtsls",
        default_args: &["--stdio"],
        languages: &[Language::TypeScript, Language::JavaScript, Language::Vue],
        install_hint: "npm install -g @vtsls/language-server",
    },
    ServerPreset {
        id: "tsc",
        binary_name: "tsc",
        default_args: &["--lsp", "--stdio"],
        languages: &[Language::TypeScript, Language::JavaScript],
        install_hint: "npm install -g typescript",
    },
    ServerPreset {
        id: "typescript-language-server",
        binary_name: "typescript-language-server",
        default_args: &["--stdio"],
        languages: &[Language::TypeScript, Language::JavaScript, Language::Vue],
        // Version 7 does not have the program that this server needs.
        install_hint: "npm install -g typescript-language-server typescript@6",
    },
    ServerPreset {
        id: "basedpyright",
        binary_name: "basedpyright-langserver",
        default_args: &["--stdio"],
        languages: &[Language::Python],
        install_hint: "npm install -g basedpyright",
    },
    ServerPreset {
        id: "pyright",
        binary_name: "pyright-langserver",
        default_args: &["--stdio"],
        languages: &[Language::Python],
        install_hint: "npm install -g pyright",
    },
    ServerPreset {
        id: "rust-analyzer",
        binary_name: "rust-analyzer",
        default_args: &[],
        languages: &[Language::Rust],
        install_hint: "rustup component add rust-analyzer",
    },
    ServerPreset {
        id: "gopls",
        binary_name: "gopls",
        default_args: &["serve"],
        languages: &[Language::Go],
        install_hint: "go install golang.org/x/tools/gopls@latest",
    },
    ServerPreset {
        id: "jdtls",
        binary_name: "jdtls",
        default_args: &[],
        languages: &[Language::Java],
        install_hint: "callwake setup",
    },
    ServerPreset {
        id: "roslyn-language-server",
        binary_name: "roslyn-language-server",
        default_args: &[
            "--stdio",
            "--autoLoadProjects",
            // Says when a project was loaded again, see `lsp::csharp`.
            "--logLevel",
            "Information",
            "--telemetryLevel",
            "off",
        ],
        languages: &[Language::CSharp],
        // There are no other versions.
        install_hint: "dotnet tool install --global roslyn-language-server --prerelease",
    },
    ServerPreset {
        id: "csharp-ls",
        binary_name: "csharp-ls",
        default_args: &[],
        languages: &[Language::CSharp],
        install_hint: "dotnet tool install --global csharp-ls",
    },
    ServerPreset {
        id: "kotlin-lsp",
        binary_name: "kotlin-lsp",
        default_args: &["--stdio"],
        languages: &[Language::Kotlin],
        install_hint: "https://github.com/Kotlin/kotlin-lsp",
    },
    ServerPreset {
        id: "clangd",
        binary_name: "clangd",
        default_args: &[],
        languages: &[Language::Cpp, Language::C],
        install_hint: "callwake setup",
    },
    ServerPreset {
        id: "dart",
        binary_name: "dart",
        default_args: &["language-server", "--protocol=lsp", "--client-id=callwake"],
        languages: &[Language::Dart],
        install_hint: "https://dart.dev/get-dart",
    },
    ServerPreset {
        id: "phpantom",
        binary_name: "phpantom_lsp",
        default_args: &[],
        languages: &[Language::Php],
        install_hint: "callwake setup",
    },
    ServerPreset {
        id: "svelte-language-server",
        binary_name: "svelteserver",
        default_args: &["--stdio"],
        languages: &[Language::Svelte],
        install_hint: SVELTE.install_hint,
    },
    ServerPreset {
        id: "lua-language-server",
        binary_name: "lua-language-server",
        default_args: &[],
        languages: &[Language::Lua],
        install_hint: "callwake setup",
    },
    ServerPreset {
        id: "luau-lsp",
        binary_name: "luau-lsp",
        default_args: &["lsp"],
        languages: &[Language::Luau],
        install_hint: "callwake setup",
    },
    ServerPreset {
        id: "expert",
        binary_name: "expert",
        default_args: &["--stdio"],
        languages: &[Language::Elixir],
        install_hint: "callwake setup",
    },
    ServerPreset {
        id: "sourcekit-lsp",
        binary_name: "sourcekit-lsp",
        default_args: &[],
        languages: &[Language::Swift],
        install_hint: "https://www.swift.org/install",
    },
    ServerPreset {
        id: "zls",
        binary_name: "zls",
        default_args: &[],
        languages: &[Language::Zig],
        // It has to fit the version of the compiler.
        install_hint: "https://zigtools.org/zls/install/",
    },
    ServerPreset {
        id: "metals",
        binary_name: "metals",
        default_args: &[],
        languages: &[Language::Scala],
        install_hint: "cs install metals",
    },
    ServerPreset {
        id: "sorbet",
        binary_name: "srb",
        // It says nothing about the files after the first 1,000 errors otherwise.
        default_args: &["tc", "--lsp", "--disable-watchman", "--lsp-error-cap=0"],
        languages: &[Language::Ruby],
        install_hint: "gem install sorbet",
    },
    ServerPreset {
        id: "ruby-lsp",
        binary_name: "ruby-lsp",
        default_args: &[],
        languages: &[Language::Ruby],
        install_hint: "gem install ruby-lsp",
    },
    ServerPreset {
        id: "powershell-editor-services",
        binary_name: "Start-EditorServices.ps1",
        default_args: &[],
        languages: &[Language::PowerShell],
        install_hint: "callwake setup",
    },
    ServerPreset {
        id: "bash-language-server",
        binary_name: "bash-language-server",
        default_args: &["start"],
        languages: &[Language::Bash],
        install_hint: "npm install -g bash-language-server",
    },
];

/// Returns the server to suggest to users who have none for `language`. `has_old_typescript` tells
/// that the project uses a version of TypeScript that is no server itself.
fn suggested_preset(language: Language, has_old_typescript: bool) -> Option<&'static ServerPreset> {
    preset_by_id(match language {
        Language::Vue => "vtsls",
        Language::TypeScript | Language::JavaScript if has_old_typescript => "vtsls",
        Language::TypeScript | Language::JavaScript => "tsc",
        Language::Python => "pyright",
        Language::Rust => "rust-analyzer",
        Language::Go => "gopls",
        Language::Java => "jdtls",
        Language::Kotlin => "kotlin-lsp",
        Language::CSharp => "roslyn-language-server",
        Language::C | Language::Cpp => "clangd",
        Language::Dart => "dart",
        Language::Php => "phpantom",
        Language::Svelte => "svelte-language-server",
        Language::Lua => "lua-language-server",
        Language::Luau => "luau-lsp",
        Language::Elixir => "expert",
        Language::Swift => "sourcekit-lsp",
        Language::Zig => "zls",
        Language::Scala => "metals",
        Language::Ruby => "ruby-lsp",
        Language::PowerShell => "powershell-editor-services",
        Language::Bash => "bash-language-server",
        Language::Custom(_) => return None,
    })
}

/// Looks up a trusted built-in preset by identifier.
pub fn preset_by_id(id: &str) -> Option<&'static ServerPreset> {
    BUILTIN_PRESETS.iter().find(|p| p.id == id)
}

/// Looks up the built-in preset whose server binary has the file name of `path`, ignoring
/// the extension that Windows executables and launchers carry.
fn preset_by_binary(path: &Path) -> Option<&'static ServerPreset> {
    let has_launcher_extension = path
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("exe"))
        || has_batch_extension(path);
    let name = if has_launcher_extension {
        path.file_stem()
    } else {
        path.file_name()
    }?
    .to_str()?;
    BUILTIN_PRESETS.iter().find(|p| {
        p.program_names()
            .any(|known| known.eq_ignore_ascii_case(name))
    })
}

/// Returns built-in presets ordered by preference for `language`.
pub fn presets_for_language(language: Language) -> Vec<&'static ServerPreset> {
    BUILTIN_PRESETS
        .iter()
        .filter(|p| p.languages.contains(&language))
        .collect()
}

/// User-level global configuration (`~/.config/callwake/config.toml` or
/// `%APPDATA%\callwake\config.toml`).
///
/// Only the user's global configuration may allowlist custom binary paths or trust a workspace.
#[derive(Debug, Clone, Default)]
pub struct GlobalConfig {
    pub allowlisted_binaries: Vec<PathBuf>,
    /// Directories whose own servers and tools may run, including everything below them.
    pub trusted_workspaces: Vec<PathBuf>,
    /// Environment variables that language servers get in addition to those known to be harmless.
    pub pass_env: Vec<String>,
    pub preferred_presets: HashMap<String, String>,
    /// Languages that the user has added, with their servers.
    pub languages: Vec<CustomLanguage>,
}

/// Returns the platform-standard global user configuration path, or `None` if this user has no home
/// directory. A path relative to the current directory would belong to some project.
pub fn default_global_config_path() -> Option<PathBuf> {
    // The directory for configuration files, and the home directory.
    let [config, home] = if cfg!(windows) {
        ["APPDATA", "USERPROFILE"]
    } else {
        ["XDG_CONFIG_HOME", "HOME"]
    };
    let dir = |name| {
        env::var_os(name)
            .map(PathBuf::from)
            .filter(|dir| dir.is_absolute())
    };
    let config = dir(config).or_else(|| Some(dir(home)?.join(".config")))?;
    Some(config.join("callwake").join("config.toml"))
}

/// Loads the configuration of this user, or returns defaults if there is none.
pub fn load_user_config() -> Result<GlobalConfig> {
    default_global_config_path().map_or_else(
        || Ok(GlobalConfig::default()),
        |path| load_global_config(&path),
    )
}

/// Loads `GlobalConfig` from disk if present, otherwise returns defaults.
pub fn load_global_config(path: &Path) -> Result<GlobalConfig> {
    if !path.is_file() {
        return Ok(GlobalConfig::default());
    }
    let raw = fs::read_to_string(path)?;
    parse_global_config(&raw)
}

/// Parses user global TOML configuration.
pub fn parse_global_config(toml_str: &str) -> Result<GlobalConfig> {
    let doc = toml_str
        .parse::<DocumentMut>()
        .map_err(|e| CallwakeError::Config(format!("invalid global config TOML: {e}")))?;

    let mut cfg = GlobalConfig::default();

    // Also finds an inline table, such as `security = { pass_env = ["A"] }`.
    let security = doc.get("security").and_then(Item::as_table_like);
    if let Some(list) = security.and_then(|table| table.get("trusted_workspaces")) {
        for dir in string_list("trusted_workspaces", list)? {
            let dir = absolute_entry("trusted_workspaces", &dir)?;
            cfg.trusted_workspaces.push(dir);
        }
    }
    if let Some(list) = security.and_then(|table| table.get("pass_env")) {
        cfg.pass_env = string_list("pass_env", list)?;
    }

    if let Some(list) = security
        .and_then(|table| table.get("allowlisted_binaries"))
        .or_else(|| doc.get("allowlisted_binaries"))
    {
        for binary in string_list("allowlisted_binaries", list)? {
            let binary = absolute_entry("allowlisted_binaries", &binary)?;
            cfg.allowlisted_binaries.push(binary);
        }
    }

    if let Some(presets_tbl) = doc.get("presets").and_then(Item::as_table_like) {
        for (lang, item) in presets_tbl.iter() {
            let preset_id = item.as_str().ok_or_else(|| {
                CallwakeError::Config(format!("preset for '{lang}' must be a string"))
            })?;
            if preset_by_id(preset_id).is_none() {
                return Err(CallwakeError::Config(format!(
                    "unknown built-in preset '{preset_id}' in global config"
                )));
            }
            cfg.preferred_presets
                .insert(lang.to_string(), preset_id.to_string());
        }
    }
    cfg.languages = parse_custom_languages(doc.get("languages"))?;

    Ok(cfg)
}

/// Describes the entries of the user's configuration that have no effect, for `doctor`. They are no
/// errors, so that a file for a newer version still works, but a typo should not go unnoticed.
pub fn ignored_settings(toml_str: &str) -> Vec<String> {
    let Ok(doc) = toml_str.parse::<DocumentMut>() else {
        return Vec::new();
    };
    let mut ignored = Vec::new();
    let known = ["security", "presets", "languages", "allowlisted_binaries"];
    for (key, item) in doc.iter() {
        if !known.contains(&key) {
            ignored.push(format!(
                "'{key}' is unknown, expected [presets], [security] or [languages]"
            ));
        } else if key != "allowlisted_binaries" && !item.is_table_like() {
            ignored.push(format!("'{key}' is not a table"));
        }
    }
    let entries = |table: &str| {
        let table = doc.get(table).and_then(Item::as_table_like);
        table.into_iter().flat_map(TableLike::iter)
    };
    let known = ["trusted_workspaces", "pass_env", "allowlisted_binaries"];
    for (key, _) in entries("security") {
        if !known.contains(&key) {
            let known = known.join(", ");
            ignored.push(format!(
                "'{key}' in [security] is unknown, expected {known}"
            ));
        }
    }
    let languages = Language::WITH_SERVERS;
    for (key, item) in entries("presets") {
        let language = languages
            .iter()
            .find(|language| language.config_key() == key);
        let Some(language) = language else {
            let known: Vec<_> = languages.iter().map(|known| known.config_key()).collect();
            let known = known.join(", ");
            ignored.push(format!("'{key}' in [presets] is unknown, expected {known}"));
            continue;
        };
        let preset = item.as_str().and_then(preset_by_id);
        if let Some(preset) = preset.filter(|preset| !preset.languages.contains(language)) {
            ignored.push(format!(
                "'{}' in [presets] is no server for {key}",
                preset.id
            ));
        }
    }
    ignored
}

/// Relative paths would mean something else in every project.
fn absolute_entry(list: &str, entry: &str) -> Result<PathBuf> {
    let path = PathBuf::from(entry);
    if path.is_absolute() {
        return Ok(path);
    }
    Err(CallwakeError::Config(format!(
        "{list} entry '{entry}' must be an absolute path"
    )))
}

/// Reads a list whose entries have to be strings, so that a typo does not go unnoticed.
fn string_list(name: &str, list: &Item) -> Result<Vec<String>> {
    let entries = list.as_array().map(|list| {
        list.iter()
            .map(|entry| entry.as_str().map(str::to_string))
            .collect::<Option<Vec<_>>>()
    });
    entries
        .flatten()
        .ok_or_else(|| CallwakeError::Config(format!("{name} must be a list of strings")))
}

/// Loads the `callwake.toml` in `manifest_root`, which has to stay in the repository, if there is
/// one.
pub fn load_repo_config(manifest_root: &Path, global: &GlobalConfig) -> Result<Option<RepoConfig>> {
    let root = enclosing_checkout(manifest_root).unwrap_or(manifest_root);
    let path = manifest_root.join("callwake.toml");
    match read_text_within(root, &path) {
        Ok(raw) => match parse_repo_config(&raw, global) {
            Err(CallwakeError::Config(problem)) => Err(CallwakeError::Config(format!(
                "{}: {problem}",
                display_path(&path)
            ))),
            parsed => parsed.map(Some),
        },
        Err(CallwakeError::FileNotFound(_)) => Ok(None),
        // Ignoring it would start another server than the project asks for.
        Err(err) => Err(err),
    }
}

/// Validated per-language selection from a repository `callwake.toml`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RepoServerSelection {
    Preset(&'static str),
    AllowlistedBinary(PathBuf),
}

/// Validated repository configuration parsed under the strict anti-RCE policy.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RepoConfig {
    pub servers: HashMap<String, RepoServerSelection>,
}

const ALWAYS_FORBIDDEN_KEYS: &[&str] = &["cmd", "exec", "shell", "args"];

const REPO_CONFIG_KEYS: &[&str] = &["servers"];

const SERVER_KEYS: &[&str] = &["preset", "binary", "command"];

/// Rejects a key that would otherwise be ignored, so that a typo does not go unnoticed.
fn verify_known_key(key: &str, table: &str, known: &[&str]) -> Result<()> {
    if known.contains(&key) {
        return Ok(());
    }
    Err(CallwakeError::Config(format!(
        "unknown key '{key}' {table}, expected {}",
        known.join(", ")
    )))
}

/// Parses and validates a repository `callwake.toml` against the anti-RCE policy.
///
/// Security rules:
/// - Rejects any `cmd`, `exec`, `shell`, or `args` directives unconditionally.
/// - Rejects any `command` or `binary` directive unless its normalized path is
///   explicitly present in `global.allowlisted_binaries`.
/// - Only accepts known built-in presets in `preset = "..."`.
///
/// Anything else it does not know is an error as well.
pub fn parse_repo_config(toml_str: &str, global: &GlobalConfig) -> Result<RepoConfig> {
    let doc = toml_str
        .parse::<DocumentMut>()
        .map_err(|e| CallwakeError::Config(format!("invalid repo callwake.toml: {e}")))?;

    // Check top-level keys for prohibited command execution attempts.
    for (key, item) in doc.iter() {
        if ALWAYS_FORBIDDEN_KEYS.contains(&key) {
            return Err(CallwakeError::SecurityPolicy(format!(
                "repository callwake.toml cannot specify '{key}'"
            )));
        }
        if key == "command" || key == "binary" {
            let raw = item.as_str().ok_or_else(|| {
                CallwakeError::SecurityPolicy(format!(
                    "repository callwake.toml '{key}' is not allowed"
                ))
            })?;
            verify_allowlisted_binary(Path::new(raw), global)?;
        }
        if key == "languages" {
            return Err(CallwakeError::SecurityPolicy(
                "a repository cannot add a language, only your own configuration can".to_string(),
            ));
        }
        verify_known_key(key, "at the top level", REPO_CONFIG_KEYS)?;
    }

    let mut cfg = RepoConfig::default();
    let languages: Vec<_> = BUILTIN_PRESETS
        .iter()
        .map(|preset| preset.languages[0].config_key())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();

    if let Some(servers) = doc.get("servers") {
        let servers_tbl = servers
            .as_table_like()
            .ok_or_else(|| CallwakeError::Config("[servers] must be a TOML table".to_string()))?;
        for (lang, entry) in servers_tbl.iter() {
            let tbl = entry.as_table_like().ok_or_else(|| {
                CallwakeError::Config(format!("[servers.{lang}] must be a TOML table"))
            })?;

            for (k, _) in tbl.iter() {
                if ALWAYS_FORBIDDEN_KEYS.contains(&k) {
                    return Err(CallwakeError::SecurityPolicy(format!(
                        "repository callwake.toml cannot specify '[servers.{lang}].{k}'"
                    )));
                }
                verify_known_key(k, &format!("in [servers.{lang}]"), SERVER_KEYS)?;
            }
            verify_known_key(lang, "in [servers]", &languages)?;

            if let Some(cmd_item) = tbl.get("command").or_else(|| tbl.get("binary")) {
                let raw_path = cmd_item.as_str().ok_or_else(|| {
                    CallwakeError::SecurityPolicy(format!(
                        "non-string command/binary rejected in [servers.{lang}]"
                    ))
                })?;
                let verified = verify_allowlisted_binary(Path::new(raw_path), global)?;
                cfg.servers.insert(
                    lang.to_string(),
                    RepoServerSelection::AllowlistedBinary(verified),
                );
                continue;
            }

            if let Some(preset_item) = tbl.get("preset") {
                let preset_id = preset_item.as_str().ok_or_else(|| {
                    CallwakeError::Config(format!("[servers.{lang}].preset must be a string"))
                })?;
                let preset = preset_by_id(preset_id).ok_or_else(|| {
                    CallwakeError::SecurityPolicy(format!(
                        "untrusted preset '{preset_id}' in [servers.{lang}]"
                    ))
                })?;
                cfg.servers
                    .insert(lang.to_string(), RepoServerSelection::Preset(preset.id));
            }
        }
    }

    Ok(cfg)
}

/// Returns the allowlisted path of the user for the same file as `candidate`. The one of the
/// repository may be a link that later leads elsewhere.
fn verify_allowlisted_binary(candidate: &Path, global: &GlobalConfig) -> Result<PathBuf> {
    if !candidate.is_absolute() {
        return Err(CallwakeError::SecurityPolicy(format!(
            "repository binary '{}' must be an absolute path explicitly allowlisted in global config",
            candidate.display()
        )));
    }
    let find = |key: &dyn Fn(&Path) -> String| {
        let candidate = key(candidate);
        let mut allowed = global.allowlisted_binaries.iter();
        allowed.find(|allowed| key(allowed) == candidate).cloned()
    };
    // Nobody but the user can make callwake open a path on another machine, not even to find out
    // whether it is the same as an allowed one.
    let found = find(&|path| allowlist_key(path)).or_else(|| {
        let may_look =
            !global.allowlisted_binaries.is_empty() && !leads_off_disk(candidate, Path::new(""));
        may_look.then(|| find(&|path| allowlist_key(&canonicalize_best_effort(path))))?
    });
    found.ok_or_else(|| {
        CallwakeError::SecurityPolicy(format!(
            "repository binary '{}' is not allowlisted in user global config",
            candidate.display()
        ))
    })
}

fn allowlist_key(path: &Path) -> String {
    let raw = path.to_string_lossy();
    let stripped = strip_windows_verbatim_prefix(&raw).replace('\\', "/");
    #[cfg(windows)]
    {
        stripped.to_ascii_lowercase()
    }
    #[cfg(not(windows))]
    {
        stripped
    }
}

/// Resolved executable command ready to spawn directly (never through a shell).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolvedServer {
    pub preset_id: String,
    pub executable: PathBuf,
    pub args: Vec<String>,
    pub source: ResolutionSource,
    /// `PATH` to start the server with, or `None` to pass on the one of this process.
    #[serde(skip)]
    pub path_env: Option<OsString>,
    /// The other variables to start the server with.
    #[serde(skip)]
    pub environment: Vec<(OsString, OsString)>,
    /// What the user allows to run in the project, if the server is for one.
    #[serde(skip)]
    pub trust: Option<WorkspaceTrust>,
    /// The language that the user has added with this server.
    #[serde(skip)]
    pub custom: Option<&'static CustomLanguage>,
}

impl ResolvedServer {
    /// Returns the server with this preset and its name as the program, for the project at `root`.
    #[cfg(test)]
    pub fn for_tests(preset: &str, root: &Path, is_trusted: bool) -> Self {
        let trusted = is_trusted.then(|| root.to_path_buf());
        let global = GlobalConfig {
            trusted_workspaces: trusted.into_iter().collect(),
            ..GlobalConfig::default()
        };
        Self {
            preset_id: preset.to_string(),
            executable: PathBuf::from(preset),
            args: Vec::new(),
            source: ResolutionSource::SystemPath,
            path_env: None,
            environment: Vec::new(),
            trust: Some(WorkspaceTrust::new(root, &global)),
            custom: None,
        }
    }

    /// Returns the built-in preset this server belongs to, judging allowlisted binaries by
    /// their file name. Nothing is taken for granted about the servers of other languages.
    pub fn known_preset_id(&self) -> Option<&'static str> {
        if self.custom.is_some() {
            return None;
        }
        preset_by_id(&self.preset_id)
            .or_else(|| preset_by_binary(&self.executable))
            .map(|preset| preset.id)
    }

    /// Returns the tools of the project that the user has not allowed to run.
    pub fn withheld(&self) -> Option<WithheldTools> {
        self.trust.as_ref()?.withheld()
    }

    /// Returns true unless `program` is part of a project that the user does not trust.
    pub fn may_run(&self, program: &Path) -> bool {
        self.trust
            .as_ref()
            .is_none_or(|trust| trust.allows(program))
    }

    /// Returns the first program called `name` in the `PATH` of this server that may run.
    pub fn find_in_path(&self, name: &str) -> Option<PathBuf> {
        env::split_paths(self.path_env.as_deref()?)
            .filter_map(|dir| find_executable_in_dir(&dir, name))
            .find(|program| self.may_run(program))
    }

    /// Returns the program and arguments to start this server with.
    ///
    /// npm installs servers on Windows as `.cmd` launchers, which only `cmd.exe` can run.
    /// A launcher in the standard npm format is replaced by the `node` command it stands
    /// for, so no shell is involved and the child process is the server itself. Any other
    /// launcher is started as is; the standard library quotes its arguments for `cmd.exe`
    /// and refuses those it cannot pass on safely.
    pub fn launch_command(&self) -> (PathBuf, Vec<String>) {
        #[cfg(windows)]
        if let Some((node, script)) =
            resolve_npm_launcher(&self.executable, self.path_env.as_deref(), |program| {
                self.may_run(program)
            })
        {
            let mut args = vec![script.to_string_lossy().into_owned()];
            args.extend(self.args.iter().cloned());
            return (node, args);
        }
        (self.executable.clone(), self.args.clone())
    }
}

/// Resolves an npm `.cmd` launcher to its `node` executable and entry script.
#[cfg(windows)]
fn resolve_npm_launcher(
    launcher: &Path,
    path_env: Option<&OsStr>,
    may_run: impl Fn(&Path) -> bool,
) -> Option<(PathBuf, PathBuf)> {
    if !has_batch_extension(launcher) {
        return None;
    }
    // Neither `node` nor the batch parser accepts extended-length paths.
    let launcher = PathBuf::from(strip_windows_verbatim_prefix(launcher.to_str()?));
    let dir = launcher.parent()?;
    let script = dir.join(parse_npm_launcher(&fs::read_to_string(&launcher).ok()?)?);
    if !script.is_file() {
        return None;
    }
    let path_env = path_env
        .map(OsStr::to_os_string)
        .or_else(|| env::var_os("PATH"))
        .unwrap_or_default();
    // Launchers prefer a `node` next to them over the one in `PATH`.
    let node = Some(dir.join("node.exe"))
        .filter(|local| local.is_file() && may_run(local))
        .or_else(|| {
            env::split_paths(&path_env)
                .filter_map(|dir| find_executable_in_dir(&dir, "node"))
                .find(|node| !has_batch_extension(node) && may_run(node))
        })?;
    Some((node, script))
}

fn has_batch_extension(path: &Path) -> bool {
    path.extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("cmd") || ext.eq_ignore_ascii_case("bat"))
}

/// Extracts the entry script, relative to the launcher, from the `node` invocation in an
/// npm, pnpm, or Yarn `.cmd` launcher.
///
/// Returns `None` for anything a plain `node <script> <args>` would not reproduce, such as
/// extra `node` flags or a customized module search path.
#[cfg(any(windows, test))]
fn parse_npm_launcher(contents: &str) -> Option<&str> {
    const LAUNCHER_DIRS: &[&str] = &["%~dp0\\", "%dp0%\\"];
    if contents.contains("NODE_PATH") {
        return None;
    }

    let mut script = None;
    for line in contents.lines() {
        let Some(command) = line.trim_end().strip_suffix("%*") else {
            continue;
        };
        let (program, quoted) = command.trim_end().strip_suffix('"')?.rsplit_once('"')?;
        let relative = LAUNCHER_DIRS
            .iter()
            .find_map(|dir| quoted.strip_prefix(dir))?;
        // Some scripts have no extension, such as that of TypeScript.
        let name = relative.rsplit(['\\', '/']).next()?;
        let is_script = !name.contains('.')
            || [".js", ".cjs", ".mjs"]
                .iter()
                .any(|extension| name.ends_with(extension));
        // The program directly precedes the script: `node`, a quoted path to it, or the
        // variable that holds one of both.
        let program = program.trim_end();
        let is_node = program.ends_with("\"%_prog%\"")
            || program.ends_with("\\node.exe\"")
            || matches!(program.split_whitespace().last(), Some("node" | "@node"));
        // Both branches of a launcher have to start the same script.
        if !is_script || !is_node || script.is_some_and(|known| known != relative) {
            return None;
        }
        script = Some(relative);
    }
    // A percent sign would be expanded by `cmd.exe` but not by `node`.
    script.filter(|path| !path.contains('%'))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResolutionSource {
    WorkspaceVenv,
    WorkspaceNodeModules,
    /// `PATH` of the client that sent the request, but not that of the daemon.
    ClientPath,
    SystemPath,
    AllowlistedConfig,
    /// Installed by `callwake setup`.
    Setup,
    /// Part of an extension of VS Code.
    Extension,
}

impl ResolutionSource {
    /// Returns the name used in logs and reports.
    pub fn label(self) -> &'static str {
        match self {
            Self::WorkspaceVenv => "workspace virtual environment",
            Self::WorkspaceNodeModules => "workspace node_modules",
            Self::ClientPath => "client PATH",
            Self::SystemPath => "PATH",
            Self::AllowlistedConfig => "allowlisted in config",
            Self::Setup => "callwake setup",
            Self::Extension => "VS Code extension",
        }
    }
}

/// Directories outside the workspace to look for executables in, best first.
///
/// The daemon keeps the `PATH` of whichever process happened to start it, so it searches the
/// `PATH` of the requesting client before its own.
#[derive(Debug, Clone, Default)]
pub struct SearchPath {
    dirs: Vec<(PathBuf, ResolutionSource)>,
    /// Variables of the client, if it sent any.
    client_env: Option<ClientEnv>,
}

impl SearchPath {
    /// Uses `client_path`, if any, followed by the `PATH` of this process and what `callwake setup`
    /// has installed.
    pub fn from_env(client_path: Option<&str>) -> Self {
        let mut search = Self::new(client_path, env::var_os("PATH").as_deref());
        let own = setup::installed_dirs().into_iter();
        search
            .dirs
            .extend(own.map(|dir| (dir, ResolutionSource::Setup)));
        search
    }

    /// Starts servers with the variables of the client.
    #[must_use]
    pub fn with_env(self, client_env: Option<ClientEnv>) -> Self {
        Self { client_env, ..self }
    }

    fn new(client_path: Option<&str>, own_path: Option<&OsStr>) -> Self {
        // Relative entries refer to a working directory that the daemon does not share.
        let split = |path: Option<&OsStr>| -> Vec<PathBuf> {
            env::split_paths(path.unwrap_or_default())
                .filter(|dir| dir.is_absolute())
                .collect()
        };
        let own = split(own_path);
        let mut dirs: Vec<(PathBuf, ResolutionSource)> = Vec::new();
        for dir in split(client_path.map(OsStr::new)) {
            let source = if own.contains(&dir) {
                ResolutionSource::SystemPath
            } else {
                ResolutionSource::ClientPath
            };
            dirs.push((dir, source));
        }
        dirs.extend(
            own.into_iter()
                .map(|dir| (dir, ResolutionSource::SystemPath)),
        );
        let mut seen = HashSet::new();
        dirs.retain(|(dir, _)| seen.insert(dir.clone()));
        Self {
            dirs,
            client_env: None,
        }
    }
}

/// Returns the directories below any of `dirs` that may hold a server for `language`, in the
/// order of `dirs`.
fn tool_dirs<'a>(
    language: Language,
    dirs: impl Iterator<Item = &'a PathBuf> + Clone,
) -> Vec<(PathBuf, ResolutionSource)> {
    // Native layout first. The other one occurs too, e.g. `bin` with MSYS2 on Windows.
    const VENV_BIN_DIRS: [&str; 2] = if cfg!(windows) {
        ["Scripts", "bin"]
    } else {
        ["bin", "Scripts"]
    };
    let mut found = Vec::new();
    if language == Language::Python {
        for dir in dirs.clone() {
            for venv in VENV_DIRS {
                for bin in VENV_BIN_DIRS {
                    found.push((dir.join(venv).join(bin), ResolutionSource::WorkspaceVenv));
                }
            }
        }
    }
    // Pyright is an npm package as well, and so are many servers of other languages.
    if matches!(
        language,
        Language::Python
            | Language::TypeScript
            | Language::JavaScript
            | Language::Vue
            | Language::Svelte
            | Language::Bash
            | Language::Custom(_)
    ) {
        for dir in dirs {
            let bin = dir.join("node_modules").join(".bin");
            found.push((bin, ResolutionSource::WorkspaceNodeModules));
        }
    }
    found
}

/// The directories to look for the server of one workspace in.
struct ToolSearch<'a> {
    trust: WorkspaceTrust,
    global: &'a GlobalConfig,
    client_env: Option<&'a ClientEnv>,
    /// Directories of the workspace that the user trusts, best first.
    workspace: Vec<(PathBuf, ResolutionSource)>,
    /// Directories in `PATH` that are not part of a workspace the user does not trust.
    elsewhere: Vec<(PathBuf, ResolutionSource)>,
    /// All directories that must not be used.
    ignored: Vec<(PathBuf, ResolutionSource)>,
}

impl<'a> ToolSearch<'a> {
    fn new(
        language: Language,
        workspace_root: &Path,
        global: &'a GlobalConfig,
        search: &'a SearchPath,
    ) -> Self {
        let trust = WorkspaceTrust::new(workspace_root, global);
        let (trusted, untrusted): (Vec<&PathBuf>, Vec<&PathBuf>) =
            trust.dirs().iter().partition(|dir| trust.allows(dir));
        let mut workspace = tool_dirs(language, trusted.into_iter());
        workspace.retain(|(dir, _)| dir.is_dir());
        let mut ignored = tool_dirs(language, untrusted.into_iter());
        let extensions = (language == Language::PowerShell).then(powershell::extension_dirs);
        let extensions = extensions.into_iter().flatten();
        let (mut elsewhere, ignored_in_path): (Vec<_>, Vec<_>) = search
            .dirs
            .iter()
            .cloned()
            .chain(extensions.map(|dir| (dir, ResolutionSource::Extension)))
            .partition(|(dir, _)| trust.allows(dir));
        ignored.extend(ignored_in_path);
        if language == Language::Swift {
            let mut dirs = elsewhere.iter();
            let compiler = dirs.find_map(|(dir, _)| find_executable_in_dir(dir, "swift"));
            let dirs = swift::server_dirs(compiler.as_deref()).into_iter();
            let dirs = dirs.filter(|dir| trust.allows(dir));
            elsewhere.extend(dirs.map(|dir| (dir, ResolutionSource::SystemPath)));
        }
        Self {
            trust,
            global,
            client_env: search.client_env.as_ref(),
            workspace,
            elsewhere,
            ignored,
        }
    }

    fn locate(&self, preset: &ServerPreset) -> Option<(PathBuf, ResolutionSource)> {
        self.locate_in(&self.workspace, preset)
            .or_else(|| self.locate_in(&self.elsewhere, preset))
    }

    /// Finds the first working binary of `preset` in `dirs`, using native `PATHEXT` resolution
    /// on Windows (no `cmd /c`).
    fn locate_in(
        &self,
        dirs: &[(PathBuf, ResolutionSource)],
        preset: &ServerPreset,
    ) -> Option<(PathBuf, ResolutionSource)> {
        dirs.iter()
            .filter_map(|(dir, source)| {
                let mut names = preset.program_names();
                let found = names.find_map(|name| find_program(dir, name))?;
                Some((found, *source))
            })
            // Directories in `PATH` can contain links into the workspace.
            .filter(|(exe, _)| self.trust.allows(exe))
            .find(|(exe, _)| match preset.id {
                // A broken rustup proxy must not shadow a working binary later in `PATH`.
                "rust-analyzer" => self.is_runnable_rust_analyzer(exe),
                "tsc" => self.is_native_typescript(exe),
                _ => true,
            })
    }

    /// Returns true if the compiler `tsc` is recent enough to be a language server as well.
    fn is_native_typescript(&self, tsc: &Path) -> bool {
        #[cfg(windows)]
        let script = resolve_npm_launcher(tsc, Some(&self.path_env()), |program| {
            self.trust.allows(program)
        })
        .map(|(_, script)| script);
        #[cfg(not(windows))]
        let script: Option<PathBuf> = None;
        let version = typescript_package_version(script.as_deref().unwrap_or(tsc)).or_else(|| {
            let output = version_output(tsc, self.variables())?;
            let text = String::from_utf8(output.stdout).ok()?;
            Some(text.trim().strip_prefix("Version ")?.to_string())
        });
        version.is_some_and(|version| is_native_typescript(&version))
    }

    /// Returns the presets for `language`, the best one for the project first.
    fn presets(&self, language: Language) -> Vec<&'static ServerPreset> {
        let mut presets = presets_for_language(language);
        if matches!(language, Language::TypeScript | Language::JavaScript) {
            // Only one that runs the version of the project reports the same as its compiler. The
            // compiler that is a server itself knows nothing of components.
            let typescript = self.trust.typescript();
            let has_components = components::are_used_in(&self.trust);
            presets.sort_by_key(|preset| match &typescript {
                Some(found) => (found.is_native() && !has_components) != (preset.id == "tsc"),
                None => false,
            });
        }
        // It reports nothing about projects that were not set up for it.
        if !ruby::uses_sorbet(&self.trust) {
            presets.retain(|preset| preset.id != "sorbet");
        }
        presets
    }

    /// Finds the server of a language that the user has added.
    fn locate_custom(&self, language: &CustomLanguage) -> Option<(PathBuf, ResolutionSource)> {
        let program = Path::new(&language.program);
        if !program.is_absolute() {
            return self.locate_tool(&language.program);
        }
        let may_run = program.is_file() && self.trust.allows(program);
        may_run.then(|| (program.to_path_buf(), ResolutionSource::AllowlistedConfig))
    }

    /// Finds a tool that is not a language server.
    fn locate_tool(&self, name: &str) -> Option<(PathBuf, ResolutionSource)> {
        self.workspace
            .iter()
            .chain(&self.elsewhere)
            .filter_map(|(dir, source)| Some((find_executable_in_dir(dir, name)?, *source)))
            .find(|(exe, _)| self.trust.allows(exe))
    }

    fn is_runnable_rust_analyzer(&self, exe: &Path) -> bool {
        is_runnable_rust_analyzer_with(exe, self.variables())
    }

    /// Returns the whole environment for a program.
    fn variables(&self) -> Vec<(OsString, OsString)> {
        let mut vars = self.environment();
        vars.push(("PATH".into(), self.path_env()));
        vars
    }

    /// Returns a server that would have been found if the user trusted the workspace.
    fn find_ignored(&self, presets: &[&ServerPreset]) -> Option<PathBuf> {
        let is_server = |preset: &ServerPreset| {
            let typescript = || self.trust.typescript();
            preset.id != "tsc" || typescript().is_some_and(|found| found.is_native())
        };
        let presets = presets.iter().filter(|preset| is_server(preset));
        let names: Vec<_> = presets.flat_map(|preset| preset.program_names()).collect();
        self.find_ignored_program(&names)
    }

    /// Returns the first program with one of the `names` that the user does not trust.
    fn find_ignored_program(&self, names: &[&str]) -> Option<PathBuf> {
        self.ignored
            .iter()
            // Do not look at what links of the workspace lead to.
            .filter(|(dir, _)| confine_path_to_workspace(dir, self.trust.boundary()).is_ok())
            .find_map(|(dir, _)| {
                let mut names = names.iter();
                names.find_map(|name| find_executable(dir, name, metadata_on_disk))
            })
    }

    /// Joins all searched directories into the `PATH` for a server.
    ///
    /// Servers start tools of their own: a launcher script needs `node`, and Pyright asks the
    /// first `python` for the installed packages.
    fn path_env(&self) -> OsString {
        let mut seen = HashSet::new();
        let dirs = self
            .workspace
            .iter()
            .chain(&self.elsewhere)
            // Many programs cannot handle extended-length paths.
            .map(|(dir, _)| match dir.to_str() {
                Some(dir) => PathBuf::from(strip_windows_verbatim_prefix(dir)),
                None => dir.clone(),
            })
            .filter(|dir| seen.insert(dir.clone()))
            // A directory with a separator in its name cannot be part of the list.
            .filter(|dir| env::join_paths([dir]).is_ok());
        env::join_paths(dirs).unwrap_or_default()
    }

    /// Returns the environment for a server, without `PATH`.
    fn environment(&self) -> Vec<(OsString, OsString)> {
        let mut vars = environment::for_child(self.client_env, &self.global.pass_env, |dir| {
            self.trust.allows(dir)
        });
        vars.retain(|(name, _)| !name.eq_ignore_ascii_case("PATH"));
        vars
    }
}

/// Resolves the best available language server executable for `language` within `workspace_root`.
///
/// Servers installed in the workspace take priority over those in `search`, but only if the user
/// trusts the workspace. Otherwise, they are ignored.
pub fn resolve_server(
    language: Language,
    workspace_root: &Path,
    global: &GlobalConfig,
    repo: Option<&RepoConfig>,
    search: &SearchPath,
) -> Result<ResolvedServer> {
    let lang_key = language.config_key();
    let tools = ToolSearch::new(language, workspace_root, global, search);
    let found = |(preset_id, executable, args, source): (&str, PathBuf, Vec<String>, _)| {
        Ok(ResolvedServer {
            preset_id: preset_id.to_string(),
            executable,
            args,
            source,
            path_env: Some(tools.path_env()),
            environment: tools.environment(),
            trust: Some(tools.trust.clone()),
            custom: match language {
                Language::Custom(custom) => Some(custom),
                _ => None,
            },
        })
    };
    if let Language::Custom(custom) = language {
        return match tools.locate_custom(custom) {
            Some((executable, source)) => found((
                custom.program_name(),
                executable,
                custom.args.clone(),
                source,
            )),
            None => Err(CallwakeError::ServerNotFound {
                language: custom.name.clone(),
                tried: vec![custom.program.clone()],
                install_hint: custom.install_hint.clone(),
                ignored: tools.find_ignored_program(&[&custom.program]),
            }),
        };
    }
    let found_preset = |preset: &ServerPreset, (executable, source)| {
        found((preset.id, executable, preset.owned_default_args(), source))
    };

    // 1. Honor validated repository config first (preset or user-allowlisted binary).
    match repo.and_then(|repo| repo.servers.get(lang_key)) {
        Some(RepoServerSelection::AllowlistedBinary(path)) => {
            // Known servers do not speak LSP over stdio without their usual flags,
            // and a repository must not be able to supply any itself.
            let args = preset_by_binary(path)
                .map(ServerPreset::owned_default_args)
                .unwrap_or_default();
            return found((
                "custom-allowlisted",
                path.clone(),
                args,
                ResolutionSource::AllowlistedConfig,
            ));
        }
        Some(RepoServerSelection::Preset(preset_id)) => {
            if let Some(preset) = preset_by_id(preset_id) {
                return match tools.locate(preset) {
                    Some(location) => found_preset(preset, location),
                    None => Err(CallwakeError::ServerNotFound {
                        language: lang_key.to_string(),
                        tried: vec![preset.searched_program()],
                        install_hint: preset.install_hint.to_string(),
                        ignored: tools.find_ignored(&[preset]),
                    }),
                };
            }
        }
        None => {}
    }

    // 2. The server the user prefers, wherever it is installed.
    let presets = tools.presets(language);
    let preferred = global
        .preferred_presets
        .get(lang_key)
        .and_then(|id| presets.iter().find(|preset| preset.id == id));
    if let Some(preset) = preferred {
        if let Some(location) = tools.locate(preset) {
            return found_preset(preset, location);
        }
    }

    // 3. Any server of the workspace before any other one.
    for dirs in [&tools.workspace, &tools.elsewhere] {
        for preset in &presets {
            if let Some(location) = tools.locate_in(dirs, preset) {
                return found_preset(preset, location);
            }
        }
    }

    Err(CallwakeError::ServerNotFound {
        language: lang_key.to_string(),
        tried: presets
            .iter()
            .map(|preset| preset.searched_program())
            .collect(),
        install_hint: preferred
            .copied()
            .or_else(|| {
                let typescript = tools.trust.typescript();
                suggested_preset(language, typescript.is_some_and(|found| !found.is_native()))
            })
            .map_or_else(String::new, |preset| preset.install_hint.to_string()),
        ignored: tools.find_ignored(&presets),
    })
}

/// Whether there is a server for a project.
pub enum ServerSearch {
    Found(Box<ResolvedServer>),
    /// The one to install.
    Missing(&'static ServerPreset),
    /// The one of a language that the user has added.
    MissingCustom(&'static CustomLanguage),
}

/// Looks for a server for the files in `language` of the project in `root`, or for one to install.
pub fn search_server(
    language: Language,
    root: &Path,
    global: &GlobalConfig,
) -> Result<ServerSearch> {
    let repo = load_repo_config(root, global)?;
    let search = SearchPath::from_env(None);
    match resolve_server(language, root, global, repo.as_ref(), &search) {
        Ok(server) => Ok(ServerSearch::Found(Box::new(server))),
        Err(CallwakeError::ServerNotFound { install_hint, .. }) => {
            if let Language::Custom(custom) = language {
                return Ok(ServerSearch::MissingCustom(custom));
            }
            presets_for_language(language)
                .into_iter()
                .find(|preset| preset.install_hint == install_hint)
                .map(ServerSearch::Missing)
                .ok_or_else(|| CallwakeError::Config(format!("install one with: {install_hint}")))
        }
        Err(err) => Err(err),
    }
}

/// Tells whether the program `name` is there for files in `language`, with the `PATH` of this process.
pub fn has_tool(language: Language, root: &Path, global: &GlobalConfig, name: &str) -> bool {
    let search = SearchPath::from_env(None);
    let tools = ToolSearch::new(language, root, global, &search);
    tools.locate_tool(name).is_some()
}

/// Adds `dir` to `trusted_workspaces` in the text of the global configuration.
pub fn add_trusted_workspace(toml_str: &str, dir: &str) -> Result<String> {
    let invalid =
        |problem: &str| CallwakeError::Config(format!("invalid global config TOML: {problem}"));
    // Reports what is wrong with the file instead of adding to it.
    parse_global_config(toml_str)?;
    let mut doc = toml_str
        .parse::<DocumentMut>()
        .map_err(|err| invalid(&err.to_string()))?;
    let mut table = toml_edit::Table::new();
    table.set_implicit(false);
    let security = doc
        .entry("security")
        .or_insert(Item::Table(table))
        .as_table_like_mut()
        .ok_or_else(|| invalid("'security' is not a table"))?;
    security
        .entry("trusted_workspaces")
        .or_insert(toml_edit::value(toml_edit::Array::new()))
        .as_array_mut()
        .ok_or_else(|| invalid("'trusted_workspaces' is not a list"))?
        .push(dir);
    Ok(doc.to_string())
}

/// Identifies the servers and tools outside of the workspace that `search` leads to, and the
/// variables they get. Clients with the same id can share a server.
///
/// Comparing `PATH` itself would give nearly every client a server of its own, because editors and
/// shells add directories that make no difference.
pub fn toolchain_id(
    language: Language,
    workspace_root: &Path,
    global: &GlobalConfig,
    search: &SearchPath,
) -> u64 {
    let tools = ToolSearch::new(language, workspace_root, global, search);
    // Servers run these to learn about installed packages, build scripts and the like.
    let programs: &[&str] = match language {
        Language::Python => &["python", "python3", "node"],
        Language::TypeScript | Language::JavaScript | Language::Vue => {
            &["node", VUE.launcher, SVELTE.launcher]
        }
        Language::Rust => &["cargo", "rustc"],
        Language::Go => &["go"],
        Language::Java | Language::Kotlin => &["java"],
        Language::CSharp => &["dotnet"],
        Language::Scala => &["java", "sbt", "scala-cli", "mill"],
        Language::Elixir => &["elixir", "erl"],
        Language::Zig => &["zig"],
        Language::Swift => &["swift"],
        Language::Ruby => &["ruby", "bundle"],
        Language::PowerShell => powershell::PROGRAMS,
        Language::Bash => &["node", bash::CHECKER],
        // Many servers are written in JavaScript.
        Language::Svelte | Language::Custom(_) => &["node"],
        Language::C
        | Language::Cpp
        | Language::Dart
        | Language::Php
        | Language::Lua
        | Language::Luau => &[],
    };
    let servers = presets_for_language(language)
        .into_iter()
        .flat_map(ServerPreset::program_names);
    let custom = match language {
        Language::Custom(custom) => Some(custom.program.as_str()),
        _ => None,
    };
    let mut hasher = DefaultHasher::new();
    for name in servers.chain(custom).chain(programs.iter().copied()) {
        let found = tools
            .elsewhere
            .iter()
            .filter_map(|(dir, _)| find_program(dir, name))
            .filter(|exe| tools.trust.allows(exe));
        // Any of these may be the first one that runs, which takes long to find out.
        let candidates = if matches!(name, "rust-analyzer" | "tsc") {
            usize::MAX
        } else {
            1
        };
        for exe in found.take(candidates) {
            // Version managers create a link to the same directory for every shell. The program
            // itself may be a link that says more than its target, as in virtual environments.
            let dir = exe.parent().map(canonicalize_best_effort);
            (dir, exe.file_name()).hash(&mut hasher);
        }
        name.hash(&mut hasher);
    }
    // A client that says nothing about its variables gets those of the daemon.
    search.client_env.is_some().hash(&mut hasher);
    if let Some(client_env) = &search.client_env {
        for entry in environment::relevant_to_servers(client_env) {
            entry.hash(&mut hasher);
        }
    }
    hasher.finish()
}

/// Prepares to run a tool for `language` that is not a language server, such as `cargo`, for the
/// project in `dir`. The same rules apply to it as to servers.
pub fn tool_command(
    name: &str,
    language: Language,
    dir: &Path,
    global: &GlobalConfig,
    search: &SearchPath,
) -> Option<Command> {
    let tools = ToolSearch::new(language, dir, global, search);
    let (exe, _) = tools.locate_tool(name)?;
    let mut cmd = Command::new(exe);
    cmd.env_clear()
        .envs(tools.environment())
        .env("PATH", tools.path_env());
    Some(cmd)
}

/// Verifies that a discovered `rust-analyzer` executable is genuinely installed
/// and runnable rather than an unpopulated `rustup` proxy shim (which may live
/// in `~/.cargo/bin`, Homebrew's `opt/rustup/bin`, or a custom `CARGO_HOME`).
pub fn is_runnable_rust_analyzer(exe: &Path) -> bool {
    is_runnable_rust_analyzer_with(exe, environment::for_child(None, &[], Path::is_absolute))
}

fn is_runnable_rust_analyzer_with(exe: &Path, vars: Vec<(OsString, OsString)>) -> bool {
    let Some(output) = version_output(exe, vars) else {
        return false;
    };
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    is_valid_rust_analyzer_version_output(output.status.success(), &stdout, &stderr)
}

/// Runs `exe --version` with nothing but `vars` as its environment.
pub(crate) fn version_output(exe: &Path, vars: Vec<(OsString, OsString)>) -> Option<Output> {
    let mut command = Command::new(exe);
    command
        .arg("--version")
        .env_clear()
        .envs(vars)
        .stdin(std::process::Stdio::null());
    // The daemon has no console, so Windows would open one for this.
    #[cfg(windows)]
    std::os::windows::process::CommandExt::creation_flags(
        &mut command,
        windows_sys::Win32::System::Threading::CREATE_NO_WINDOW,
    );
    command.output().ok()
}

/// Returns the version of the TypeScript package that contains the program `tsc`, which may be a
/// link to it. `None` if it is not laid out like one.
fn typescript_package_version(tsc: &Path) -> Option<String> {
    let tsc = fs::canonicalize(tsc).ok()?;
    let package = tsc.parent()?.parent()?;
    let manifest = fs::read_to_string(package.join("package.json")).ok()?;
    let manifest: serde_json::Value = serde_json::from_str(&manifest).ok()?;
    let name = manifest["name"].as_str()?;
    let is_typescript = name == "typescript" || name.starts_with("@typescript/");
    let version = manifest["version"].as_str().filter(|_| is_typescript)?;
    Some(version.to_string())
}

fn is_valid_rust_analyzer_version_output(success: bool, stdout: &str, stderr: &str) -> bool {
    if !success || stdout.trim().is_empty() {
        return false;
    }
    let combined = format!("{stdout}\n{stderr}").to_ascii_lowercase();
    !combined.contains("unknown binary") && !combined.contains("not installed")
}

/// Probes `PATH` directories for the first matching `binary_name` without spawning any shell.
pub fn resolve_in_path(binary_name: &str) -> Option<PathBuf> {
    resolve_all_in_path(binary_name).into_iter().next()
}

/// Probes all `PATH` directories for matching `binary_name` executables in order.
pub fn resolve_all_in_path(binary_name: &str) -> Vec<PathBuf> {
    let Some(path_var) = env::var_os("PATH") else {
        return Vec::new();
    };
    let mut matches = Vec::new();
    for dir in env::split_paths(&path_var) {
        if let Some(found) = find_executable_in_dir(&dir, binary_name) {
            matches.push(found);
        }
    }
    matches
}

/// Finds the program `name` in `dir`, which may be a script that another program runs.
fn find_program(dir: &Path, name: &str) -> Option<PathBuf> {
    if name.ends_with(".ps1") {
        return Some(dir.join(name)).filter(|script| script.is_file());
    }
    find_executable_in_dir(dir, name)
}

/// Probes a single directory for an executable using native Windows `PATHEXT`
/// (without `cmd /c`) or Unix executable permission checks.
pub fn find_executable_in_dir(dir: &Path, binary_name: &str) -> Option<PathBuf> {
    find_executable(dir, binary_name, |path| fs::metadata(path).ok())
}

fn find_executable(
    dir: &Path,
    binary_name: &str,
    metadata: impl Fn(&Path) -> Option<fs::Metadata>,
) -> Option<PathBuf> {
    if !metadata(dir)?.is_dir() {
        return None;
    }

    #[cfg(windows)]
    {
        let is_file = |path: &Path| metadata(path).is_some_and(|metadata| metadata.is_file());
        let direct = dir.join(binary_name);
        if direct.extension().is_some() && is_file(&direct) {
            return Some(direct);
        }

        let pathext = env::var("PATHEXT").unwrap_or_else(|_| ".EXE;.CMD;.BAT;.COM".to_string());
        // Skip script types such as `.JS`, which need an interpreter to be started.
        let startable = |ext: &str| {
            ["exe", "com", "cmd", "bat"]
                .iter()
                .any(|known| ext.trim_start_matches('.').eq_ignore_ascii_case(known))
        };
        for ext in pathext.split(';').filter(|ext| startable(ext)) {
            let ext_clean = if ext.starts_with('.') {
                ext.to_string()
            } else {
                format!(".{ext}")
            };
            let candidate_lower =
                dir.join(format!("{binary_name}{}", ext_clean.to_ascii_lowercase()));
            if is_file(&candidate_lower) {
                return Some(candidate_lower);
            }
            let candidate_orig = dir.join(format!("{binary_name}{ext_clean}"));
            if is_file(&candidate_orig) {
                return Some(candidate_orig);
            }
        }
        is_file(&direct).then_some(direct)
    }

    #[cfg(not(windows))]
    {
        use std::os::unix::fs::PermissionsExt;
        let candidate = dir.join(binary_name);
        let found = metadata(&candidate)?;
        (found.is_file() && found.permissions().mode() & 0o111 != 0).then_some(candidate)
    }
}

/// Diagnostic status of a single language server reported by `callwake doctor`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ServerDetection {
    /// The preset, or the name of a language that the user has added.
    pub preset_id: String,
    pub binary_name: String,
    pub languages: Vec<String>,
    pub installed: bool,
    pub resolved_path: Option<PathBuf>,
    pub source: Option<ResolutionSource>,
    /// Command that installs the server if it is missing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub install_hint: Option<String>,
    /// A server in the workspace that does not run because the user does not trust it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ignored_path: Option<PathBuf>,
}

/// Looks for all built-in presets and the servers of other languages the way the daemon does for
/// files in `dir`: in the workspace around it if the user trusts it, and then on the `PATH` of this
/// process.
pub fn detect_installed_servers(dir: Option<&Path>, global: &GlobalConfig) -> Vec<ServerDetection> {
    let dir = dir.unwrap_or_else(|| Path::new("."));
    let search = SearchPath::from_env(None);
    let tools = |language: Language| {
        let root = language_root(dir, language);
        ToolSearch::new(language, &root, global, &search)
    };
    let presets = BUILTIN_PRESETS.iter().map(|preset| {
        let tools = tools(preset.languages[0]);
        let found = tools.locate(preset);
        ServerDetection {
            preset_id: preset.id.to_string(),
            binary_name: preset.binary_name.to_string(),
            languages: preset
                .languages
                .iter()
                .map(|l| l.display_name().to_string())
                .collect(),
            installed: found.is_some(),
            install_hint: found.is_none().then(|| preset.install_hint.to_string()),
            ignored_path: tools.find_ignored(&[preset]),
            source: found.as_ref().map(|(_, source)| *source),
            resolved_path: found.map(|(exe, _)| exe),
        }
    });
    let custom = custom_languages().into_iter().filter_map(|language| {
        let Language::Custom(custom) = language else {
            return None;
        };
        let tools = tools(language);
        let found = tools.locate_custom(custom);
        Some(ServerDetection {
            preset_id: custom.name.clone(),
            binary_name: custom.program_name().to_string(),
            languages: vec![custom.name.clone()],
            installed: found.is_some(),
            install_hint: found.is_none().then(|| custom.install_hint.clone()),
            ignored_path: tools.find_ignored_program(&[&custom.program]),
            source: found.as_ref().map(|(_, source)| *source),
            resolved_path: found.map(|(exe, _)| exe),
        })
    });
    presets.chain(custom).collect()
}

/// The program that answers for files of a language in one directory.
#[derive(Debug, Clone, Serialize)]
pub struct ToolInUse {
    pub language: &'static str,
    /// Preset of the language server, or the name of [`checker_of`] its language.
    pub name: String,
    /// Only `check` runs it.
    pub is_checker: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<PathBuf>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<ResolutionSource>,
    /// Why there is none, such as a mistake in `callwake.toml`, or why it does not start.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub problem: Option<String>,
}

/// Returns the program that `check` runs for a language instead of asking its server.
fn checker_of(language: Language) -> Option<&'static str> {
    match language {
        Language::Rust => Some("cargo"),
        Language::Zig => Some("zig"),
        Language::Bash => Some("shellcheck"),
        _ => None,
    }
}

/// Returns what runs for files in `dir` with the `PATH` of this process, taking into account the
/// `callwake.toml` of the project.
pub fn tools_in_use(dir: &Path, global: &GlobalConfig) -> Vec<ToolInUse> {
    let search = SearchPath::from_env(None);
    let mut tools = Vec::new();
    let languages = Language::WITH_SERVERS.iter().copied();
    for language in languages.chain(custom_languages()) {
        let root = language_root(dir, language);
        let tool = |name: &str, path, source, problem| ToolInUse {
            language: language.config_key(),
            name: name.to_string(),
            is_checker: checker_of(language) == Some(name),
            path,
            source,
            problem,
        };
        let server = load_repo_config(&root, global)
            .and_then(|repo| resolve_server(language, &root, global, repo.as_ref(), &search));
        let is_misconfigured = matches!(
            server,
            Err(CallwakeError::Config(_) | CallwakeError::SecurityPolicy(_))
        );
        tools.push(match server {
            Ok(found) => {
                let problem = check_trust(&found).err().map(|err| err.user_message());
                let path = Some(found.executable);
                tool(&found.preset_id, path, Some(found.source), problem)
            }
            Err(err) => tool("none", None, None, Some(err.user_message())),
        });
        // A mistake in the configuration keeps `check` from running as well.
        if let Some(name) = checker_of(language).filter(|_| !is_misconfigured) {
            let found = ToolSearch::new(language, &root, global, &search).locate_tool(name);
            tools.push(match found {
                Some((path, source)) => tool(name, Some(path), Some(source), None),
                None => tool(name, None, None, Some("not found on PATH".to_string())),
            });
        }
    }
    tools
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_arbitrary_command_in_repo_config() {
        let global = GlobalConfig::default();
        let malicious = r#"
[servers.rust]
command = "C:/Windows/System32/calc.exe"
"#;
        let err = parse_repo_config(malicious, &global).unwrap_err();
        assert!(matches!(err, CallwakeError::SecurityPolicy(_)));
    }

    #[test]
    fn rejects_shell_or_args_in_repo_config() {
        let global = GlobalConfig::default();
        let malicious = r#"
[servers.python]
preset = "basedpyright"
args = ["--malicious"]
"#;
        let err = parse_repo_config(malicious, &global).unwrap_err();
        assert!(matches!(err, CallwakeError::SecurityPolicy(_)));
    }

    #[test]
    fn unknown_keys_in_repo_config_are_reported() {
        let tmp = tempfile::tempdir().unwrap();
        let global = GlobalConfig::default();
        for (text, expected) in [
            (
                "[server.rust]\npreset = \"rust-analyzer\"\n",
                "unknown key 'server' at the top level, expected servers",
            ),
            (
                "[servers.javascript]\npreset = \"vtsls\"\n",
                "unknown key 'javascript' in [servers], expected bash, cpp, csharp, dart, elixir, go, java, kotlin, lua, luau, php, powershell, python, ruby, rust, scala, svelte, swift, typescript, zig",
            ),
            (
                "servers = { rust = { presett = \"rust-analyzer\" } }\n",
                "unknown key 'presett' in [servers.rust], expected preset, binary, command",
            ),
            ("servers = 1\n", "[servers] must be a TOML table"),
        ] {
            let path = tmp.path().join("callwake.toml");
            fs::write(&path, text).unwrap();
            let err = load_repo_config(tmp.path(), &global).unwrap_err();
            let message = err.to_string();
            assert!(message.contains(expected), "{message}");
            assert!(message.contains(&display_path(&path)), "{message}");
        }
    }

    #[test]
    fn accepts_valid_builtin_preset_in_repo_config() {
        let global = GlobalConfig::default();
        let valid = r#"
[servers.typescript]
preset = "vtsls"

[servers.python]
preset = "basedpyright"
"#;
        let parsed = parse_repo_config(valid, &global).unwrap();
        assert_eq!(
            parsed.servers.get("typescript"),
            Some(&RepoServerSelection::Preset("vtsls"))
        );
        assert_eq!(
            parsed.servers.get("python"),
            Some(&RepoServerSelection::Preset("basedpyright"))
        );
    }

    #[test]
    fn rejects_unknown_preset_in_repo_config() {
        let global = GlobalConfig::default();
        let invalid = r#"
[servers.rust]
preset = "evil-custom-lsp"
"#;
        let err = parse_repo_config(invalid, &global).unwrap_err();
        assert!(matches!(err, CallwakeError::SecurityPolicy(_)));
    }

    #[test]
    fn repositories_cannot_add_a_language() {
        let text = "[languages.evil]\nextensions = [\"evil\"]\ncommand = [\"evil\"]\n";
        let err = parse_repo_config(text, &GlobalConfig::default()).unwrap_err();
        assert!(matches!(err, CallwakeError::SecurityPolicy(_)), "{err}");
    }

    #[test]
    fn permits_binary_explicitly_allowlisted_in_global_config() {
        let tmp = tempfile::tempdir().unwrap();
        let custom_bin = tmp.path().join("my-custom-lsp");
        fs::write(&custom_bin, "binary").unwrap();

        let global = GlobalConfig {
            allowlisted_binaries: vec![custom_bin.clone()],
            ..GlobalConfig::default()
        };

        let escaped = custom_bin.display().to_string().replace('\\', "\\\\");
        let repo_toml = format!("[servers.rust]\nbinary = \"{escaped}\"\n");
        let parsed = parse_repo_config(&repo_toml, &global).unwrap();
        assert_eq!(
            parsed.servers.get("rust"),
            Some(&RepoServerSelection::AllowlistedBinary(custom_bin))
        );
    }

    /// Launchers start what lies next to them.
    #[test]
    fn repositories_cannot_move_an_allowlisted_binary() {
        let tmp = tempfile::tempdir().unwrap();
        let [tools, repo] = ["tools", "repo"].map(|name| tmp.path().join(name));
        fs::create_dir_all(&tools).unwrap();
        fs::create_dir_all(&repo).unwrap();
        let allowed = install(&tools, "my-lsp");
        let linked = repo.join("tools");
        assert!(crate::daemon::root::tests::link_dir(&tools, &linked));
        let global = GlobalConfig {
            allowlisted_binaries: vec![allowed.clone()],
            ..GlobalConfig::default()
        };
        let candidate = linked.join(allowed.file_name().unwrap());
        let config = format!("[servers.rust]\nbinary = '{}'\n", candidate.display());
        let parsed = parse_repo_config(&config, &global).unwrap();
        assert_eq!(
            parsed.servers.get("rust"),
            Some(&RepoServerSelection::AllowlistedBinary(allowed))
        );
        // Even to compare it, nothing is opened off the disk. The test shows this with the same
        // file, because only opening it would tell that it is allowed.
        #[cfg(windows)]
        {
            let link = repo.join("device");
            let tools = fs::canonicalize(&tools).unwrap();
            crate::daemon::root::tests::link_device(&tools, &link);
            let through_link = link.join(candidate.file_name().unwrap());
            assert!(through_link.is_file());
            let config = format!("binary = '{}'\n", through_link.display());
            let err = parse_repo_config(&config, &global).unwrap_err();
            assert!(matches!(err, CallwakeError::SecurityPolicy(_)), "{err}");
        }
    }

    #[test]
    fn allowlisted_known_servers_keep_their_required_flags() {
        let tmp = tempfile::tempdir().unwrap();
        let resolve = |name: &str| {
            let repo = RepoConfig {
                servers: HashMap::from([(
                    "typescript".to_string(),
                    RepoServerSelection::AllowlistedBinary(tmp.path().join(name)),
                )]),
            };
            resolve_server(
                Language::TypeScript,
                tmp.path(),
                &GlobalConfig::default(),
                Some(&repo),
                &SearchPath::default(),
            )
            .unwrap()
        };

        for name in [
            "typescript-language-server",
            "typescript-language-server.cmd",
            "vtsls.CMD",
            "pyright-langserver.exe",
        ] {
            let resolved = resolve(name);
            assert_eq!(resolved.args, ["--stdio"], "{name}");
            assert_eq!(resolved.executable, tmp.path().join(name));
        }
        assert_eq!(resolve("tsc.exe").args, ["--lsp", "--stdio"]);
        assert_eq!(resolve("gopls").args, ["serve"]);
        for name in ["rust-analyzer", "my-custom-lsp", "vtsls.old"] {
            assert!(resolve(name).args.is_empty(), "{name}");
        }
    }

    const NPM_LAUNCHER: &str = r#"@ECHO off
GOTO start
:find_dp0
SET dp0=%~dp0
EXIT /b
:start
SETLOCAL
CALL :find_dp0

IF EXIST "%dp0%\node.exe" (
  SET "_prog=%dp0%\node.exe"
) ELSE (
  SET "_prog=node"
  SET PATHEXT=%PATHEXT:;.JS;=;%
)

endLocal & goto #_undefined_# 2>NUL || title %COMSPEC% & "%_prog%"  "%dp0%\..\pyright\langserver.index.js" %*
"#;

    const PNPM_LAUNCHER: &str = r#"@IF EXIST "%~dp0\node.exe" (
  "%~dp0\node.exe"  "%~dp0\..\vtsls\bin\vtsls.mjs" %*
) ELSE (
  @SET PATHEXT=%PATHEXT:;.JS;=;%
  node  "%~dp0\..\vtsls\bin\vtsls.mjs" %*
)
"#;

    #[test]
    fn npm_launchers_are_reduced_to_their_entry_script() {
        assert_eq!(
            parse_npm_launcher(NPM_LAUNCHER),
            Some(r"..\pyright\langserver.index.js")
        );
        assert_eq!(
            parse_npm_launcher(PNPM_LAUNCHER),
            Some(r"..\vtsls\bin\vtsls.mjs")
        );
        assert_eq!(
            parse_npm_launcher(&NPM_LAUNCHER.replace('\n', "\r\n")),
            Some(r"..\pyright\langserver.index.js")
        );
        let tsc = NPM_LAUNCHER.replace(r"..\pyright\langserver.index.js", r"..\typescript\bin\tsc");
        assert_eq!(parse_npm_launcher(&tsc), Some(r"..\typescript\bin\tsc"));

        for unsupported in [
            // Flags, a module path, or another interpreter would be lost.
            NPM_LAUNCHER.replace("\"%_prog%\" ", "\"%_prog%\" --max-old-space-size=4096 "),
            PNPM_LAUNCHER.replacen("@IF", "@SET NODE_PATH=C:\\x\n@IF", 1),
            NPM_LAUNCHER.replace(".js\"", ".sh\""),
            PNPM_LAUNCHER.replacen("vtsls.mjs", "other.mjs", 1),
            "@\"C:\\tools\\vtsls.exe\" %*\r\n".to_string(),
            String::new(),
        ] {
            assert_eq!(parse_npm_launcher(&unsupported), None, "{unsupported}");
        }
    }

    #[cfg(windows)]
    #[test]
    fn windows_launcher_starts_node_directly_with_the_server_flags() {
        let tmp = tempfile::tempdir().unwrap();
        // Discovery works on canonical paths, which carry an extended-length prefix.
        let root = fs::canonicalize(tmp.path()).unwrap();
        let bin = root.join("node_modules").join(".bin");
        let package = root.join("node_modules").join("pyright");
        fs::create_dir_all(&bin).unwrap();
        let launcher = bin.join("pyright-langserver.cmd");
        fs::write(&launcher, NPM_LAUNCHER).unwrap();
        fs::write(bin.join("node.exe"), "stub").unwrap();
        let server = ResolvedServer {
            preset_id: "pyright".to_string(),
            executable: launcher.clone(),
            args: vec!["--stdio".to_string()],
            source: ResolutionSource::WorkspaceNodeModules,
            path_env: None,
            environment: Vec::new(),
            trust: None,
            custom: None,
        };

        // Without the script the launcher is left alone and reports the problem itself.
        assert_eq!(
            server.launch_command(),
            (launcher, vec!["--stdio".to_string()])
        );

        fs::create_dir_all(&package).unwrap();
        fs::write(package.join("langserver.index.js"), "").unwrap();
        let (program, args) = server.launch_command();
        assert_eq!(program.file_name().unwrap(), "node.exe");
        assert!(!program.to_string_lossy().starts_with(r"\\?\"));
        assert_eq!(args.len(), 2);
        assert!(!args[0].starts_with(r"\\?\"), "{}", args[0]);
        assert!(Path::new(&args[0]).is_file(), "{}", args[0]);
        assert_eq!(args[1], "--stdio");
    }

    /// Creates an executable stub for `binary` as package managers install it.
    fn install(dir: &Path, binary: &str) -> PathBuf {
        fs::create_dir_all(dir).unwrap();
        // Virtual environments contain native executables, npm writes batch files.
        let extension = match (cfg!(windows), dir.ends_with("node_modules/.bin")) {
            (true, true) => ".cmd",
            (true, false) => ".exe",
            (false, _) => "",
        };
        let path = dir.join(format!("{binary}{extension}"));
        fs::write(&path, "stub").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        }
        path
    }

    fn trusting(dir: &Path) -> GlobalConfig {
        GlobalConfig {
            trusted_workspaces: vec![dir.to_path_buf()],
            ..GlobalConfig::default()
        }
    }

    /// Looks for a server in `root` and `search` for a user who trusts `root`.
    fn resolve_in(language: Language, root: &Path, search: &SearchPath) -> Result<ResolvedServer> {
        resolve_server(language, root, &trusting(root), None, search)
    }

    fn joined(dirs: &[&Path]) -> String {
        env::join_paths(dirs).unwrap().into_string().unwrap()
    }

    #[test]
    fn python_servers_are_found_in_every_virtual_environment_layout() {
        let native = if cfg!(windows) { "Scripts" } else { "bin" };
        for venv in [".venv", "venv", ".conda"] {
            for bin in ["Scripts", "bin"] {
                for binary in ["basedpyright-langserver", "pyright-langserver"] {
                    let tmp = tempfile::tempdir().unwrap();
                    let exe = install(&tmp.path().join(venv).join(bin), binary);
                    let resolved =
                        resolve_in(Language::Python, tmp.path(), &SearchPath::default()).unwrap();
                    assert_eq!(resolved.executable, exe);
                    assert_eq!(resolved.source, ResolutionSource::WorkspaceVenv);
                    assert_eq!(resolved.args, ["--stdio"]);
                }
            }
            // With both layouts present, the native one wins.
            let tmp = tempfile::tempdir().unwrap();
            let [_, _, expected] = ["Scripts", "bin", native]
                .map(|bin| install(&tmp.path().join(venv).join(bin), "pyright-langserver"));
            let resolved =
                resolve_in(Language::Python, tmp.path(), &SearchPath::default()).unwrap();
            assert_eq!(resolved.executable, expected);
        }
    }

    #[test]
    fn npm_servers_are_found_in_node_modules() {
        for (language, binary) in [
            (Language::TypeScript, "vtsls"),
            (Language::JavaScript, "typescript-language-server"),
            (Language::Python, "pyright-langserver"),
        ] {
            let tmp = tempfile::tempdir().unwrap();
            let exe = install(&tmp.path().join("node_modules").join(".bin"), binary);
            let resolved = resolve_in(language, tmp.path(), &SearchPath::default()).unwrap();
            assert_eq!(resolved.executable, exe);
            assert_eq!(resolved.source, ResolutionSource::WorkspaceNodeModules);
        }
    }

    #[test]
    fn typescript_projects_get_a_server_for_their_version() {
        let tmp = tempfile::tempdir().unwrap();
        let [root, client] = ["root", "client"].map(|name| tmp.path().join(name));
        let [project, installed] =
            [&root, &client].map(|dir| dir.join("node_modules").join("typescript"));
        for package in [&project, &installed] {
            fs::create_dir_all(package.join("lib")).unwrap();
        }
        let set_version = |package: &Path, version: &str| {
            let manifest = format!(r#"{{ "name": "typescript", "version": "{version}" }}"#);
            fs::write(package.join("package.json"), manifest).unwrap();
        };
        let tsc = install(&installed.join("bin"), "tsc");
        let search = SearchPath::new(installed.join("bin").to_str(), None);
        let resolve = |search: &SearchPath| resolve_in(Language::TypeScript, &root, search);
        let hint = || match resolve(&search).unwrap_err() {
            CallwakeError::ServerNotFound { install_hint, .. } => install_hint,
            err => panic!("{err}"),
        };

        // An older one only compiles.
        set_version(&installed, "6.0.3");
        assert_eq!(hint(), "npm install -g typescript");
        fs::write(project.join("lib/tsserver.js"), "").unwrap();
        set_version(&project, "5.9.3");
        assert_eq!(hint(), "npm install -g @vtsls/language-server");

        set_version(&installed, "7.1.2");
        let resolved = resolve(&search).unwrap();
        assert_eq!(resolved.executable, tsc);
        assert_eq!(resolved.args, ["--lsp", "--stdio"]);

        // Both are there.
        let vtsls = install(&client, "vtsls");
        let both = joined(&[&installed.join("bin"), &client]);
        let both = SearchPath::new(Some(&both), None);
        let found = || resolve(&both).unwrap().executable;
        assert_eq!(found(), vtsls);
        set_version(&project, "7.1.2");
        assert_eq!(found(), tsc);
        // Nothing tells which version is wanted.
        fs::remove_dir_all(&project).unwrap();
        assert_eq!(found(), vtsls);
    }

    #[test]
    fn packages_find_tools_of_their_repository_but_not_beyond() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        let package = repo.join("services").join("group").join("deep").join("api");
        fs::create_dir_all(&package).unwrap();
        install(&tmp.path().join(".venv").join("bin"), "pyright-langserver");
        fs::create_dir_all(repo.join(".git")).unwrap();
        // Not even if the user trusts what is around the repository.
        let global = trusting(tmp.path());
        let find = || {
            let search = SearchPath::default();
            resolve_server(Language::Python, &package, &global, None, &search)
        };
        let err = find().unwrap_err();
        assert!(matches!(err, CallwakeError::ServerNotFound { .. }));
        assert!(err.to_string().contains("; install one with: "), "{err}");

        let shared = install(&repo.join(".venv").join("bin"), "pyright-langserver");
        assert_eq!(find().unwrap().executable, shared);
        let own = install(&package.join("venv").join("bin"), "pyright-langserver");
        assert_eq!(find().unwrap().executable, own);

        // Doctor starts from any directory of the workspace.
        fs::write(package.join("pyproject.toml"), "").unwrap();
        let source = package.join("src");
        fs::create_dir_all(&source).unwrap();
        let detected = detect_installed_servers(Some(&source), &global);
        let pyright = detected.iter().find(|s| s.preset_id == "pyright").unwrap();
        assert_eq!(pyright.resolved_path.as_ref(), Some(&own));
        assert_eq!(pyright.source, Some(ResolutionSource::WorkspaceVenv));
        assert_eq!(pyright.ignored_path, None);
        let detected = detect_installed_servers(Some(&source), &GlobalConfig::default());
        let pyright = detected.iter().find(|s| s.preset_id == "pyright").unwrap();
        assert_ne!(pyright.resolved_path.as_ref(), Some(&own));
        assert_eq!(pyright.ignored_path.as_ref(), Some(&own));
    }

    #[test]
    fn servers_of_a_workspace_are_ignored_until_the_user_trusts_it() {
        let tmp = tempfile::tempdir().unwrap();
        let [repo, client] = ["repo", "client"].map(|name| tmp.path().join(name));
        fs::create_dir_all(repo.join(".git")).unwrap();
        let package = repo.join("package");
        let scripts = repo.join("scripts");
        let cases = [
            (
                Language::Python,
                package.join(".venv").join("bin"),
                "pyright-langserver",
            ),
            (
                Language::JavaScript,
                repo.join("node_modules").join(".bin"),
                "vtsls",
            ),
            (Language::Go, scripts.clone(), "gopls"),
        ];
        // Activated environments and tools such as direnv add directories of the workspace.
        let search = SearchPath::new(Some(&joined(&[&scripts, &client])), None);
        for (language, dir, binary) in cases {
            fs::create_dir_all(&package).unwrap();
            let own = install(&dir, binary);
            let resolve =
                |global: &GlobalConfig| resolve_server(language, &package, global, None, &search);
            let err = resolve(&GlobalConfig::default()).unwrap_err();
            assert!(
                matches!(&err, CallwakeError::ServerNotFound { ignored: Some(path), .. } if *path == own),
                "{err}"
            );
            let elsewhere = install(&client, binary);
            let resolved = resolve(&GlobalConfig::default()).unwrap();
            assert_eq!(resolved.executable, elsewhere);
            assert!(resolved.withheld().is_some());
            assert_eq!(resolved.path_env.unwrap(), client);

            let resolved = resolve(&trusting(&repo)).unwrap();
            assert_eq!(resolved.executable, own);
            assert_eq!(resolved.withheld(), None);
        }
    }

    #[test]
    fn servers_of_added_languages_are_found_like_all_others() {
        let tmp = tempfile::tempdir().unwrap();
        let [repo, tools] = ["repo", "tools"].map(|name| tmp.path().join(name));
        fs::create_dir_all(repo.join(".git")).unwrap();
        let bin = repo.join("node_modules").join(".bin");
        let own = install(&bin, "added-by-name-ls");
        let by_name = crate::daemon::languages::add_text_for_tests(
            "[languages.byname]\nextensions = 'byname'\ncommand = ['added-by-name-ls', '--stdio']",
        );
        let search = SearchPath::new(None, Some(tools.as_os_str()));
        let find = |global: &GlobalConfig| resolve_server(by_name, &repo, global, None, &search);
        let err = find(&GlobalConfig::default()).unwrap_err();
        assert!(
            matches!(&err, CallwakeError::ServerNotFound { ignored: Some(path), .. } if *path == own),
            "{err}"
        );
        // What the user trusts comes first, and nobody else's server starts for an untrusted one.
        let elsewhere = install(&tools, "added-by-name-ls");
        let found = find(&GlobalConfig::default()).unwrap();
        assert_eq!(
            (&found.executable, &found.args),
            (&elsewhere, &vec!["--stdio".to_string()])
        );
        assert!(check_trust(&found).is_err());
        let found = find(&trusting(&repo)).unwrap();
        assert_eq!(found.executable, own);
        assert!(check_trust(&found).is_ok());

        // A path is meant as it is. Nothing of the project runs for a harmless server.
        let exe = install(&tools, "added-by-path-ls");
        let text = format!(
            "[languages.bypath]\nextensions = 'bypath'\ncommand = '{}'\nruns_project_code = false",
            exe.display()
        );
        let by_path = crate::daemon::languages::add_text_for_tests(&text);
        let nothing = SearchPath::default();
        let global = GlobalConfig::default();
        let found = resolve_server(by_path, &repo, &global, None, &nothing).unwrap();
        assert_eq!((&found.executable, found.known_preset_id()), (&exe, None));
        assert!(check_trust(&found).is_ok());
        fs::remove_file(&exe).unwrap();
        assert!(resolve_server(by_path, &repo, &global, None, &nothing).is_err());
    }

    #[test]
    fn every_language_names_what_runs_for_it() {
        let tmp = tempfile::tempdir().unwrap();
        let added = crate::daemon::languages::add_text_for_tests(
            "[languages.inuse]\nextensions = 'inuse'\ncommand = 'no-such-program-of-callwake'",
        );
        let tools = tools_in_use(tmp.path(), &GlobalConfig::default());
        let of = |language: Language| {
            let all = tools
                .iter()
                .filter(|tool| tool.language == language.config_key());
            all.collect::<Vec<_>>()
        };
        for language in Language::WITH_SERVERS {
            let checkers = of(*language);
            let checkers = checkers.iter().filter(|tool| tool.is_checker);
            let names: Vec<&str> = checkers.map(|tool| tool.name.as_str()).collect();
            let expected: Vec<&str> = checker_of(*language).into_iter().collect();
            assert_eq!(names, expected, "{language:?}");
        }
        let [missing] = of(added)[..] else {
            panic!("{tools:?}");
        };
        assert!(missing.path.is_none());
        let problem = missing.problem.as_deref().unwrap();
        assert!(problem.contains("no-such-program-of-callwake"), "{problem}");
    }

    #[test]
    fn sorbet_answers_where_the_project_has_set_it_up() {
        let tmp = tempfile::tempdir().unwrap();
        let [repo, tools] = ["repo", "tools"].map(|name| tmp.path().join(name));
        fs::create_dir_all(repo.join(".git")).unwrap();
        install(&tools, "ruby-lsp");
        install(&tools, "srb");
        let search = SearchPath::new(None, Some(tools.as_os_str()));
        let find = || {
            let found = resolve_server(Language::Ruby, &repo, &trusting(&repo), None, &search);
            found.unwrap().preset_id
        };
        assert_eq!(find(), "ruby-lsp");
        fs::create_dir_all(repo.join("sorbet")).unwrap();
        fs::write(repo.join("sorbet").join("config"), ".\n").unwrap();
        assert_eq!(find(), "sorbet");
    }

    #[test]
    fn the_server_for_swift_is_found_next_to_its_compiler() {
        let tmp = tempfile::tempdir().unwrap();
        let toolchain = tmp.path().join("swift").join("bin");
        let compiler = install(&toolchain, "swift");
        let server = install(&toolchain, "sourcekit-lsp");
        let path = tmp.path().join("path");
        fs::create_dir_all(&path).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&compiler, path.join("swift")).unwrap();
        #[cfg(windows)]
        let path = compiler.parent().unwrap();
        let search = SearchPath::new(None, Some(path.as_os_str()));
        let found = resolve_in(Language::Swift, tmp.path(), &search).unwrap();
        let real = |path: &Path| fs::canonicalize(path).unwrap();
        assert_eq!(real(&found.executable), real(&server));
    }

    #[cfg(windows)]
    #[test]
    fn the_scripts_of_the_server_for_powershell_are_found() {
        let tmp = tempfile::tempdir().unwrap();
        let script = tmp.path().join("Start-EditorServices.ps1");
        fs::write(&script, "").unwrap();
        let search = SearchPath::new(None, Some(tmp.path().as_os_str()));
        let other = tempfile::tempdir().unwrap();
        let global = GlobalConfig::default();
        let found = resolve_server(Language::PowerShell, other.path(), &global, None, &search);
        assert_eq!(found.unwrap().executable, script);
    }

    #[test]
    fn servers_get_no_path_and_no_secrets_with_their_other_variables() {
        let tmp = tempfile::tempdir().unwrap();
        install(&tmp.path().join("bin"), "gopls");
        let root = tmp.path().join("root");
        fs::create_dir(&root).unwrap();
        let search = SearchPath::new(tmp.path().join("bin").to_str(), None);
        let resolved = resolve_in(Language::Go, &root, &search).unwrap();
        let has = |expected: &str| {
            let mut names = resolved.environment.iter().map(|(name, _)| name);
            names.any(|name| name.eq_ignore_ascii_case(expected))
        };
        assert!(!has("PATH"));
        assert!(has(if cfg!(windows) { "SystemRoot" } else { "HOME" }));
        // Cargo sets this one for tests.
        assert!(env::var_os("CARGO_PKG_NAME").is_none() || has("CARGO_PKG_NAME"));
    }

    #[test]
    fn workspace_comes_before_client_path_and_client_path_before_own() {
        let tmp = tempfile::tempdir().unwrap();
        let [root, client, own] = ["root", "client", "own"].map(|name| tmp.path().join(name));
        for dir in [&root, &client, &own] {
            fs::create_dir_all(dir).unwrap();
        }
        let search = SearchPath::new(
            Some(&joined(&[Path::new("relative"), &client])),
            Some(own.as_os_str()),
        );
        let resolve = || resolve_in(Language::Python, &root, &search);
        assert!(resolve().is_err());

        let in_own = install(&own, "basedpyright-langserver");
        let resolved = resolve().unwrap();
        assert_eq!(resolved.executable, in_own);
        assert_eq!(resolved.source, ResolutionSource::SystemPath);

        let in_client = install(&client, "basedpyright-langserver");
        let resolved = resolve().unwrap();
        assert_eq!(resolved.executable, in_client);
        assert_eq!(resolved.source, ResolutionSource::ClientPath);

        // Even a less preferred server of the workspace beats any other.
        let bin = root.join(".venv").join("bin");
        let in_root = install(&bin, "pyright-langserver");
        let resolved = resolve().unwrap();
        assert_eq!(resolved.executable, in_root);
        assert_eq!(resolved.preset_id, "pyright");

        // The server itself searches in the same order.
        let path_env = resolved.path_env.unwrap();
        assert_eq!(
            env::split_paths(&path_env).collect::<Vec<_>>(),
            [bin, client, own]
        );

        // Only an explicit preference of the user counts more.
        let mut global = parse_global_config("[presets]\npython = \"basedpyright\"\n").unwrap();
        global.trusted_workspaces.push(root.clone());
        let resolved = resolve_server(Language::Python, &root, &global, None, &search).unwrap();
        assert_eq!(resolved.executable, in_client);
    }

    #[test]
    fn directories_shared_with_the_client_are_searched_once() {
        let tmp = tempfile::tempdir().unwrap();
        let [a, b] = ["a", "b"].map(|name| tmp.path().join(name));
        let search = SearchPath::new(
            Some(&joined(&[&b, &a, &b])),
            Some(OsStr::new(&joined(&[&a]))),
        );
        assert_eq!(
            search.dirs,
            [
                (b, ResolutionSource::ClientPath),
                (a, ResolutionSource::SystemPath)
            ]
        );
        assert!(SearchPath::new(None, None).dirs.is_empty());
    }

    #[cfg(windows)]
    #[test]
    fn windows_launcher_uses_node_from_the_client_path() {
        let tmp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        let bin = root.join("node_modules").join(".bin");
        fs::create_dir_all(&bin).unwrap();
        fs::write(bin.join("typescript-language-server.cmd"), NPM_LAUNCHER).unwrap();
        let package = root.join("node_modules").join("pyright");
        fs::create_dir_all(&package).unwrap();
        fs::write(package.join("langserver.index.js"), "").unwrap();
        let node_dir = tmp.path().join("portable node");
        let node = install(&node_dir, "node");

        let search = SearchPath::new(node_dir.to_str(), None);
        let resolved = resolve_in(Language::TypeScript, &root, &search).unwrap();
        assert_eq!(resolved.launch_command().0, node);
        // Programs started by the server cannot handle extended-length paths.
        let path_env = resolved.path_env.unwrap().into_string().unwrap();
        assert!(!path_env.contains(r"\\?\"), "{path_env}");
        assert!(path_env.contains("node_modules"), "{path_env}");
    }

    #[test]
    fn parses_global_config_allowlist_and_presets() {
        let binary = env::temp_dir().join("lsp-server");
        let toml = format!(
            r#"
[security]
allowlisted_binaries = ['{}']

[presets]
python = "basedpyright"
typescript = "vtsls"
"#,
            binary.display()
        );
        let cfg = parse_global_config(&toml).unwrap();
        assert_eq!(cfg.allowlisted_binaries, [binary]);
        assert_eq!(
            cfg.preferred_presets.get("python").map(String::as_str),
            Some("basedpyright")
        );
    }

    #[test]
    fn inline_tables_in_the_global_config_count() {
        let config = "security = { pass_env = ['A'] }\npresets = { python = 'pyright' }\n";
        let cfg = parse_global_config(config).unwrap();
        assert_eq!(cfg.pass_env, ["A"]);
        assert_eq!(cfg.preferred_presets["python"], "pyright");
        assert_eq!(ignored_settings(config), Vec::<String>::new());
    }

    #[test]
    fn settings_without_an_effect_are_named() {
        for (config, expected) in [
            ("", None),
            (
                "[presets]\ntypescript = 'vtsls'\ngo = 'gopls'\nrust = 'rust-analyzer'",
                None,
            ),
            ("[security]\npass_env = []\ntrusted_workspaces = []", None),
            ("not toml", None),
            ("[securty]\npass_env = []", Some("'securty' is unknown")),
            ("security = 1", Some("'security' is not a table")),
            (
                "[security]\ntrusted_workspace = []",
                Some("'trusted_workspace' in [security] is unknown"),
            ),
            (
                "[presets]\njavascript = 'vtsls'",
                Some("'javascript' in [presets] is unknown, expected typescript, "),
            ),
            (
                "[presets]\npython = 'gopls'",
                Some("'gopls' in [presets] is no server for python"),
            ),
        ] {
            let ignored = ignored_settings(config);
            assert_eq!(
                ignored.len(),
                usize::from(expected.is_some()),
                "{ignored:?}"
            );
            if let (Some(expected), [ignored]) = (expected, ignored.as_slice()) {
                assert!(ignored.starts_with(expected), "{ignored}");
            }
            // None of them keeps the rest from working.
            assert!(config == "not toml" || parse_global_config(config).is_ok());
        }
    }

    #[test]
    fn mistakes_in_security_settings_are_reported() {
        let root = env::temp_dir();
        let settings = |line: &str| parse_global_config(&format!("[security]\n{line}\n"));
        let cfg = settings(&format!(
            "trusted_workspaces = ['{}']\npass_env = [\"A\", \"B\"]",
            root.display()
        ))
        .unwrap();
        assert_eq!(cfg.trusted_workspaces, [root]);
        assert_eq!(cfg.pass_env, ["A", "B"]);
        for (line, message) in [
            (
                "trusted_workspaces = [\"code\"]",
                "'code' must be an absolute path",
            ),
            (
                "trusted_workspaces = [\"~/code\"]",
                "must be an absolute path",
            ),
            (
                "trusted_workspaces = \"/code\"",
                "must be a list of strings",
            ),
            ("pass_env = [1]", "pass_env must be a list of strings"),
            (
                "allowlisted_binaries = '/opt/lsp'",
                "allowlisted_binaries must be a list of strings",
            ),
            (
                "allowlisted_binaries = [\"tools/lsp\"]",
                "allowlisted_binaries entry 'tools/lsp' must be an absolute path",
            ),
        ] {
            let err = settings(line).unwrap_err().to_string();
            assert!(err.contains(message), "{line}: {err}");
        }
    }

    #[test]
    fn validates_rust_analyzer_version_output_against_rustup_proxies() {
        assert!(is_valid_rust_analyzer_version_output(
            true,
            "rust-analyzer 1.100.1 (20ddd0171 2026-11-25)\n",
            ""
        ));
        assert!(!is_valid_rust_analyzer_version_output(
            false,
            "",
            "error: Unknown binary 'rust-analyzer' in official toolchain 'stable'.\n"
        ));
        assert!(!is_valid_rust_analyzer_version_output(
            true,
            "",
            "error: component 'rust-analyzer' is not installed\n"
        ));
        assert!(!is_valid_rust_analyzer_version_output(
            true,
            "error: 'rust-analyzer' is not installed for the toolchain 'stable'\n",
            ""
        ));
        assert!(!is_valid_rust_analyzer_version_output(true, "   \n", ""));
    }
}
