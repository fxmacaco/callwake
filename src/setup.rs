//! `callwake setup`: installs the language servers that the projects in a directory need, and sets
//! up the clients.
//!
//! Everything it is about to do is listed before it does anything. Many servers have an installer,
//! which is run. Others have none that works everywhere, so they are downloaded from their makers,
//! but only the exact versions whose checksums are part of this program.

use std::io::{self, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use std::{env, fs};

use tokio::process::Command;

use crate::daemon::registry::{
    add_trusted_workspace, default_global_config_path, has_tool, load_user_config, resolve_in_path,
    search_server, GlobalConfig, ServerPreset, ServerSearch,
};
use crate::daemon::root::{resolve_workspace, Language};
use crate::daemon::trust::WorkspaceTrust;
use crate::error::{CallwakeError, Result};
use crate::install::{
    detect_installed_clients, format_install_run_report, resolve_home_dir, run_install_full,
    InstallOptions, InstallRunReport,
};
use crate::lsp::components::{self, VUE};
use crate::lsp::untrusted::{check_trust, runs_projects};
use crate::lsp::uri::display_path;
use crate::lsp::{bash, java, lua};
use crate::tools::sources::languages_in;
use crate::update::{
    curl_command, extract_archive, run_tool, sha256_hex, stop_daemon_and_wait, TempWorkspace,
};

/// Overrides the directory that servers are installed to.
pub const TOOLS_DIR_ENV: &str = "CALLWAKE_TOOLS_DIR";

const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(1800);

/// Time until nobody uses the programs of a server any more.
const MOVE_TIMEOUT: Duration = Duration::from_secs(20);

/// Time for a program to tell its version. Some unpack themselves when they are started first.
const START_TIMEOUT: Duration = Duration::from_secs(120);

/// Names the installed version, in the directory of a server.
const VERSION_FILE: &str = "callwake-version.txt";

/// What a download contains, and where the program in it goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Layout {
    /// A directory `bin` with the program, possibly below another one.
    Bin,
    /// The program with this name, possibly below a directory, and nothing that it needs.
    Program(&'static str),
    /// Several directories, and a script in the one with this name.
    Tree(&'static str),
    /// It is no archive, but the file with this path itself.
    File(&'static str),
}

/// A server, or something that one needs, which is downloaded from its maker.
struct Package {
    id: &'static str,
    version: &'static str,
    layout: Layout,
    /// What all addresses start with.
    base: &'static str,
    /// For which system (empty for all) and processor (empty for all), followed by the rest of the
    /// address, the checksum and the size in megabytes.
    files: &'static [(&'static str, &'static str, &'static str, &'static str, u32)],
}

const PACKAGES: &[Package] = &[
    Package {
        id: "clangd",
        version: "23.1.0",
        layout: Layout::Bin,
        base: "https://github.com/clangd/clangd/releases/download/23.1.0/",
        files: &[
            // It also runs on ARM, where Windows translates it.
            (
                "windows",
                "",
                "clangd-windows-23.1.0.zip",
                "23412a240756a162e7b98a282f36aa2a23a88db5ce16a0cbc4fef7253768c810",
                28,
            ),
            // Contains the programs for both architectures.
            (
                "macos",
                "",
                "clangd-mac-23.1.0.zip",
                "1082e6638223b785ca2daf0939f13afcd0bb95c84ee9a4bbaff4745365159253",
                95,
            ),
            (
                "linux",
                "x86_64",
                "clangd-linux-23.1.0.zip",
                "e53b1a96196095faedb7642cf64964f7fb9ad4a0c1f00dd2c172a3d9dcbafdfd",
                112,
            ),
        ],
    },
    Package {
        id: "jdtls",
        version: "1.64.0",
        layout: Layout::Bin,
        base: "https://download.eclipse.org/jdtls/milestones/1.64.0/",
        // One archive with everything, because it is written in Java.
        files: &[(
            "",
            "",
            "jdt-language-server-1.64.0-202612071418.tar.gz",
            "3621cbc4649c676873676bfde8bcf07bf3ed08da19e04bd98ab8aff5debdf6fd",
            48,
        )],
    },
    Package {
        id: "phpantom",
        version: "1.1.0",
        layout: Layout::Program("phpantom_lsp"),
        base: "https://github.com/PHPantom-dev/phpantom_lsp/releases/download/1.1.0/",
        files: &[
            (
                "windows",
                "x86_64",
                "phpantom_lsp-x86_64-pc-windows-msvc.zip",
                "9b5b93400171881517a36dc34ac330db733399a6faaec7e88eec18d3189d11bd",
                20,
            ),
            (
                "windows",
                "aarch64",
                "phpantom_lsp-aarch64-pc-windows-msvc.zip",
                "d6c1b8fedca8cb01f8128f863ed5eed2abd2b8b6f00c537ab518ef74c59ace73",
                19,
            ),
            (
                "macos",
                "x86_64",
                "phpantom_lsp-x86_64-apple-darwin.tar.gz",
                "6f66e490f41b2d013b3aba0abe60d5909af1a83f10417dc253a0dfbaebab7866",
                21,
            ),
            (
                "macos",
                "aarch64",
                "phpantom_lsp-aarch64-apple-darwin.tar.gz",
                "7ce64bbb0aea4e421cbc055f1b5b0cde36eaeb0ccb14da235f136447d29c6b70",
                19,
            ),
            (
                "linux",
                "x86_64",
                "phpantom_lsp-x86_64-unknown-linux-gnu.tar.gz",
                "f374e72ebd51d5e991bb0e7e395ec3a49b3dc75f101e69e4743f908515e9d7e7",
                22,
            ),
            (
                "linux",
                "aarch64",
                "phpantom_lsp-aarch64-unknown-linux-gnu.tar.gz",
                "888633fd40b9af4709338af7cc76a34e9096f4259812cd24911109af1d068c5f",
                21,
            ),
        ],
    },
    Package {
        id: "lua-language-server",
        version: "3.19.4",
        layout: Layout::Bin,
        base: "https://github.com/LuaLS/lua-language-server/releases/download/3.19.4/",
        files: &[
            (
                "windows",
                "",
                "lua-language-server-3.19.4-win32-x64.zip",
                "2e4c5e5bf7c0efc88af194c16e5defe2bda684ed9c26bdcdfeb8408ca889e95c",
                5,
            ),
            (
                "macos",
                "x86_64",
                "lua-language-server-3.19.4-darwin-x64.tar.gz",
                "3072a274b6b912a3b5c683d908f54d25be24b09df89a2f4eef39376766087bd4",
                2,
            ),
            (
                "macos",
                "aarch64",
                "lua-language-server-3.19.4-darwin-arm64.tar.gz",
                "989887857042ee424e0685f2c75cf0081e4e939a56ffcbac4b4a393988066993",
                3,
            ),
            (
                "linux",
                "x86_64",
                "lua-language-server-3.19.4-linux-x64.tar.gz",
                "a43117ea088ff99c5b312e57c2d491d5fe4d31c9014550778d95aee1e356a558",
                4,
            ),
            (
                "linux",
                "aarch64",
                "lua-language-server-3.19.4-linux-arm64.tar.gz",
                "daf2d6378fb77f33276918503e2bef365c68f5b53961e0a6a66ae22657340e6d",
                3,
            ),
        ],
    },
    Package {
        id: "luau-lsp",
        version: "1.71.0",
        layout: Layout::Program("luau-lsp"),
        base: "https://github.com/JohnnyMorganz/luau-lsp/releases/download/1.71.0/",
        files: &[
            (
                "windows",
                "",
                "luau-lsp-win64.zip",
                "161e790671463b39b2f5060df1846c2e7cb1caa62bb579d0e49c695045cf1693",
                6,
            ),
            (
                "macos",
                "",
                "luau-lsp-macos.zip",
                "612629aebc90b80d5925409d42958bacbca4921879ed01474308af1324dea726",
                8,
            ),
            (
                "linux",
                "x86_64",
                "luau-lsp-linux-x86_64.zip",
                "8da6ed202c577bca5907ba40d43eb8f50c8807f427a866622c8831fdc11418c2",
                5,
            ),
            (
                "linux",
                "aarch64",
                "luau-lsp-linux-arm64.zip",
                "840f1a91119fccf677bedebc695bc7ec74cb72be130cab890d7dcc733517036b",
                4,
            ),
        ],
    },
    Package {
        id: lua::ROBLOX_PACKAGE,
        version: "1.71.0",
        layout: Layout::File(lua::ROBLOX_TYPES),
        base: "https://raw.githubusercontent.com/JohnnyMorganz/luau-lsp/1.71.0/scripts/",
        files: &[(
            "",
            "",
            "globalTypes.PluginSecurity.d.luau",
            "84bbaf1220752dd5ebc0c2e2141babc4be5913080f518f4d65d601419eefed72",
            1,
        )],
    },
    Package {
        id: "expert",
        version: "0.2.7",
        layout: Layout::File("bin/expert"),
        base: "https://github.com/expert-lsp/expert/releases/download/v0.2.7/",
        files: &[
            (
                "windows",
                "",
                "expert_windows_amd64.exe",
                "850e920e918321b1b1a4628a579f89f7544a77ed5f96b3067c2da5ee6303d4c3",
                62,
            ),
            (
                "macos",
                "x86_64",
                "expert_darwin_amd64",
                "57404a84ee1f2b15e665e81ada9f78b1de2107cd337618380227cb76d84a9a44",
                47,
            ),
            (
                "macos",
                "aarch64",
                "expert_darwin_arm64",
                "2fad5251f0f9c429c6833a541b495cb2bc592abb73c6f85c92871f9175271085",
                45,
            ),
            (
                "linux",
                "x86_64",
                "expert_linux_amd64",
                "67e0af6ceea6209055538db24b936c6e8dc18b21cc81756ac403bbd5c8708d70",
                54,
            ),
            (
                "linux",
                "aarch64",
                "expert_linux_arm64",
                "e44b4ba88e6aea1c044c3fbee095cecf0219f579b5b5f82f4dc5ee341c77d462",
                53,
            ),
        ],
    },
    Package {
        id: "powershell-editor-services",
        version: "4.7.0",
        layout: Layout::Tree("PowerShellEditorServices"),
        base: "https://github.com/PowerShell/PowerShellEditorServices/releases/download/v4.7.0/",
        files: &[(
            "",
            "",
            "PowerShellEditorServices.zip",
            "5084f0326cc88539e9d880b08f6c52ce5be4672bb8ecee8921e35f8895a6b9d7",
            21,
        )],
    },
    Package {
        id: bash::CHECKER,
        version: "0.12.0",
        layout: Layout::Program(bash::CHECKER),
        base: "https://github.com/koalaman/shellcheck/releases/download/v0.12.0/",
        files: &[
            (
                "windows",
                "",
                "shellcheck-v0.12.0.zip",
                "42c9b96f4fe8a066c2895af28eb6ddfc95cc90ec17d0b7ddb8ced40237418507",
                2,
            ),
            (
                "macos",
                "x86_64",
                "shellcheck-v0.12.0.darwin.x86_64.tar.gz",
                "5d7d970bb3b1f4bbc085bb832931732628969873df9e13678cd0204ab540fc65",
                2,
            ),
            (
                "macos",
                "aarch64",
                "shellcheck-v0.12.0.darwin.aarch64.tar.gz",
                "c014f7e5f766d68c9ce6f2cd322f8c2b7e531dc7ad7f008b30ec76b6d606a307",
                10,
            ),
            (
                "linux",
                "x86_64",
                "shellcheck-v0.12.0.linux.x86_64.tar.gz",
                "11b3672390576d2dc9d7172d52d51a90f917100b07e0f840a1a96bcc6bc9294e",
                2,
            ),
            (
                "linux",
                "aarch64",
                "shellcheck-v0.12.0.linux.aarch64.tar.gz",
                "67c620344c90f87fe229844d537bc45499c9e6bb93efeb136d0ccf05b6f51aed",
                2,
            ),
        ],
    },
];

impl Layout {
    /// Returns the directory with the program, below that of its package. `None` if there is none.
    fn program_dir(self) -> Option<&'static str> {
        match self {
            Self::Bin | Self::Program(_) => Some("bin"),
            Self::Tree(dir) => Some(dir),
            Self::File(path) => path.split_once('/').map(|(dir, _)| dir),
        }
    }
}

/// The download of a package for one system.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Archive {
    id: &'static str,
    version: &'static str,
    layout: Layout,
    url: String,
    sha256: &'static str,
    megabytes: u32,
}

/// Returns the download of the package `id` for a system.
fn archive(id: &str, os: &str, arch: &str) -> Option<Archive> {
    let package = PACKAGES.iter().find(|package| package.id == id)?;
    let is_wanted = |known: &str, wanted: &str| known.is_empty() || known == wanted;
    let mut files = package.files.iter();
    let (_, _, file, sha256, megabytes) =
        files.find(|(for_os, for_arch, ..)| is_wanted(for_os, os) && is_wanted(for_arch, arch))?;
    Some(Archive {
        id: package.id,
        version: package.version,
        layout: package.layout,
        url: format!("{}{file}", package.base),
        sha256,
        megabytes: *megabytes,
    })
}

/// Returns the directory that servers are installed to.
fn tools_dir() -> Option<PathBuf> {
    let absolute = |dir: PathBuf| Some(dir).filter(|dir| dir.is_absolute());
    match env::var_os(TOOLS_DIR_ENV).filter(|dir| !dir.is_empty()) {
        Some(dir) => absolute(dir.into()),
        None => {
            absolute(resolve_home_dir(None).ok()?).map(|home| home.join(".callwake").join("tools"))
        }
    }
}

/// Returns the directories with the programs that were installed by `callwake setup`.
pub fn installed_dirs() -> Vec<PathBuf> {
    let Some(tools) = tools_dir() else {
        return Vec::new();
    };
    let dirs = PACKAGES.iter().filter_map(|package| {
        let dir = package.layout.program_dir()?;
        Some(tools.join(package.id).join(dir))
    });
    dirs.filter(|dir| dir.is_dir()).collect()
}

/// Returns the file `name` of the package `id` if `callwake setup` has installed it.
pub fn installed_file(id: &str, name: &str) -> Option<PathBuf> {
    let file = tools_dir()?.join(id).join(name);
    file.is_file().then_some(file)
}

#[derive(Debug, Clone, Default)]
pub struct SetupOptions {
    /// Directory with one or more projects. Without it, the current one counts, unless it
    /// contains everything that the user has.
    pub dir: Option<PathBuf>,
    /// Do everything that is listed without asking.
    pub yes: bool,
    pub dry_run: bool,
    /// Add the directory to `trusted_workspaces`.
    pub trust: bool,
    pub no_clients: bool,
    pub home: Option<PathBuf>,
}

/// How to get a server.
#[derive(Debug, PartialEq, Eq)]
enum Source {
    Archive(Archive),
    /// Its usual installer.
    Command {
        program: PathBuf,
        line: String,
    },
    /// The user has to do something first.
    Manual(String),
}

/// What the files in one language need.
struct Need {
    language: Language,
    files: usize,
    /// Directory that decides which server is used.
    root: PathBuf,
    state: State,
}

impl Need {
    fn missing(&self) -> &[Missing] {
        match &self.state {
            State::Missing(missing) => missing,
            _ => &[],
        }
    }
}

enum State {
    Ready {
        server: String,
        path: PathBuf,
    },
    /// There is a server, but it does not start for this project.
    Untrusted,
    /// The server is missing, or something that it needs, or both.
    Missing(Vec<Missing>),
    /// Something is wrong that no installation would change.
    Broken(String),
}

struct Missing {
    name: &'static str,
    source: Source,
}

pub async fn run_setup(opts: &SetupOptions) -> Result<()> {
    let dir = match &opts.dir {
        Some(dir) => Some(fs::canonicalize(dir)?),
        None => project_dir(!opts.dry_run)?,
    };
    let shown = dir.as_deref().map(display_path).unwrap_or_default();
    let global = load_user_config()?;
    let find = |global: &GlobalConfig| {
        let needs = dir.as_deref().map(|dir| find_needs(dir, global));
        needs.unwrap_or_default()
    };
    let needs = find(&global);
    if dir.is_none() {
        println!(
            "For the languages of your projects, run callwake setup again in their directory."
        );
    } else {
        println!("Source files in {shown}:");
        if needs.is_empty() {
            println!("  none in a language that callwake supports");
        }
    }
    for need in &needs {
        println!("  {}", describe(need));
    }

    let clients = if opts.no_clients {
        None
    } else {
        Some(client_options(opts.home.as_deref())?)
    };
    let changes = match &clients {
        Some(clients) => client_changes(clients)?,
        None => Vec::new(),
    };
    let untrusted: Vec<&str> = needs
        .iter()
        .filter(|need| runs_projects(need.language))
        .filter(|need| !WorkspaceTrust::new(&need.root, &global).is_trusted())
        .map(|need| need.language.display_name())
        .collect();
    let wants_trust = !untrusted.is_empty();
    let trust_hint = trust_hint(&untrusted, &shown);
    let steps = steps(&needs, &changes);
    if steps.is_empty() {
        println!("\nNothing to install or configure.");
    } else {
        println!("\nTo do:");
        for step in &steps {
            println!("  - {step}");
        }
    }
    if opts.dry_run {
        if wants_trust {
            println!("\n{trust_hint}");
        }
        println!("\nNothing was changed (--dry-run).");
        return Ok(());
    }
    if !steps.is_empty() {
        if !opts.yes && !confirm("\nGo ahead?")? {
            println!("Nothing was changed. Use --yes to go ahead without being asked.");
            return Ok(());
        }
        install_missing(&needs).await;
        if let Some(clients) = clients.filter(|_| !changes.is_empty()) {
            let report = run_install_full(&clients)?;
            println!("\n{}", format_install_run_report(&report, false));
        }
    }
    if wants_trust {
        // Never part of `--yes`: it lets programs of others run.
        println!("\n{trust_hint}");
        if opts.trust || confirm("Trust this directory?")? {
            trust(&shown)?;
        }
    }

    println!("\nResult:");
    let global = load_user_config()?;
    let mut is_complete = true;
    for need in find(&global) {
        is_complete &= matches!(need.state, State::Ready { .. });
        println!("  {}", describe(&need));
    }
    if resolve_in_path("callwake").is_none() {
        is_complete = false;
        println!("  callwake itself is not on PATH, so clients cannot start it");
    }
    if is_complete {
        println!("Restart your clients to use callwake.");
    }
    Ok(())
}

/// Returns the current directory. If that has everything of the user or of a disk, it is no place to
/// look for projects or to trust, so they are asked for one, which they can leave out.
fn project_dir(may_ask: bool) -> Result<Option<PathBuf>> {
    let dir = fs::canonicalize(env::current_dir()?)?;
    let home = resolve_home_dir(None).and_then(|home| Ok(fs::canonicalize(home)?));
    if dir.parent().is_some() && !home.is_ok_and(|home| home.starts_with(&dir)) {
        return Ok(Some(dir));
    }
    if !may_ask {
        return Ok(None);
    }
    let answer = ask("Where are your projects? (a directory, or Enter to leave them out)")?;
    // Windows puts quotes around paths that are copied or dropped.
    match answer.trim_matches(['"', '\'', ' ']) {
        "" => Ok(None),
        answer => Ok(Some(fs::canonicalize(dir.join(answer))?)),
    }
}

/// Finds out which languages there are in `dir`, and whether each has a server.
fn find_needs(dir: &Path, global: &GlobalConfig) -> Vec<Need> {
    let needs = languages_in(dir)
        .into_iter()
        .map(|(language, files, file)| {
            let root = resolve_workspace(&file)
                .map_or_else(|_| dir.to_path_buf(), |found| found.manifest_root);
            let state = match search_server(language, &root, global) {
                Err(err) => State::Broken(err.user_message()),
                Ok(ServerSearch::Missing(preset)) => {
                    let part = missing_part(language, &root, global, Path::new(""));
                    // The command for what Vue needs installs the server as well.
                    let is_included = language == Language::Vue && part.is_some();
                    let server = (!is_included).then(|| Missing {
                        name: preset.id,
                        source: source_of(preset),
                    });
                    State::Missing(server.into_iter().chain(part).collect())
                }
                // Commands are only run if they are known to this program.
                Ok(ServerSearch::MissingCustom(custom)) => State::Missing(vec![Missing {
                    name: custom.program_name(),
                    source: Source::Manual(format!("install {}", custom.install_hint)),
                }]),
                Ok(ServerSearch::Found(server)) => match java::missing_java(&server) {
                    Some(problem) => State::Broken(format!("{} {problem}", server.preset_id)),
                    None if check_trust(&server).is_err() => State::Untrusted,
                    None => match missing_part(language, &root, global, &server.executable) {
                        Some(part) => State::Missing(vec![part]),
                        None if language == Language::Vue && !components::are_allowed(&server) => {
                            State::Untrusted
                        }
                        None => State::Ready {
                            server: server.preset_id,
                            path: server.executable,
                        },
                    },
                },
            };
            Need {
                language,
                files,
                root,
                state,
            }
        });
    needs.collect()
}

/// Returns what the files in `language` need besides their `server`, if that is missing.
fn missing_part(
    language: Language,
    root: &Path,
    global: &GlobalConfig,
    server: &Path,
) -> Option<Missing> {
    let lacks = |program: &str| !has_tool(language, root, global, program);
    let (name, hint) = match language {
        Language::Bash if lacks(bash::CHECKER) => (bash::CHECKER, "callwake setup"),
        Language::Luau if lua::lacks_roblox_types(root, server) => {
            (lua::ROBLOX_PACKAGE, "callwake setup")
        }
        Language::Vue if lacks(VUE.launcher) => (VUE.launcher, VUE.install_hint),
        _ => return None,
    };
    Some(Missing {
        name,
        source: source(name, name, hint),
    })
}

fn source_of(preset: &ServerPreset) -> Source {
    source(preset.id, preset.binary_name, preset.install_hint)
}

/// Returns how to get `program` of the package `id`, for which there may be a command in `line`.
fn source(id: &str, program: &str, line: &str) -> Source {
    if let Some(archive) = archive(id, env::consts::OS, env::consts::ARCH) {
        return Source::Archive(archive);
    }
    if line.starts_with("https://") {
        return Source::Manual(format!("install {program} from {line}"));
    }
    let Some(name) = line.split(' ').next().filter(|name| *name != "callwake") else {
        return Source::Manual(format!(
            "install {program} with the package manager of your system"
        ));
    };
    match resolve_in_path(name) {
        Some(program) => Source::Command {
            program,
            line: line.to_string(),
        },
        None => Source::Manual(format!("install {name} first, then run: {line}")),
    }
}

fn describe(need: &Need) -> String {
    let noun = if need.files == 1 { "file" } else { "files" };
    let state = match &need.state {
        State::Ready { server, path } => format!("{server} -> {}", display_path(path)),
        State::Missing(missing) => {
            let names: Vec<&str> = missing.iter().map(|missing| missing.name).collect();
            let verb = if names.len() == 1 { "is" } else { "are" };
            format!("{} {verb} missing", names.join(" and "))
        }
        State::Untrusted => {
            "installed, but not used for projects that are not in trusted_workspaces".to_string()
        }
        State::Broken(problem) => format!("{problem} (in {})", display_path(&need.root)),
    };
    format!(
        "{:<11} {:>6} {noun}: {state}",
        need.language.display_name(),
        need.files
    )
}

/// Lists what is going to happen, and what the user has to do.
fn steps(needs: &[Need], changes: &[String]) -> Vec<String> {
    let installations = needs.iter().flat_map(Need::missing).map(|missing| {
        let Missing { name, source } = missing;
        match source {
            Source::Archive(archive) => format!(
                "download {} {} ({} MB) to {}\n    from {}",
                archive.id,
                archive.version,
                archive.megabytes,
                tools_dir().map_or_else(String::new, |dir| display_path(&dir.join(archive.id))),
                archive.url
            ),
            Source::Command { line, .. } => format!("run: {line}"),
            Source::Manual(what) => format!("{name} is up to you: {what}"),
        }
    });
    let mut steps: Vec<String> = Vec::new();
    for step in installations.chain(changes.iter().cloned()) {
        if !steps.contains(&step) {
            steps.push(step);
        }
    }
    steps
}

async fn install_missing(needs: &[Need]) {
    let mut done = Vec::new();
    for Missing { name, source } in needs.iter().flat_map(Need::missing) {
        if done.contains(&source) {
            continue;
        }
        done.push(source);
        let result = match source {
            Source::Archive(archive) => install_archive(archive).await,
            Source::Command { program, line } => run_installer(program, line).await,
            Source::Manual(_) => continue,
        };
        // The others can still be installed.
        if let Err(err) = result {
            eprintln!("error: {name} was not installed: {}", err.user_message());
        }
    }
}

async fn run_installer(program: &Path, line: &str) -> Result<()> {
    println!("\n$ {line}");
    let mut cmd = Command::new(program);
    cmd.args(line.split(' ').skip(1));
    // Projects contain settings for these programs, such as another registry to install from.
    cmd.current_dir(resolve_home_dir(None)?);
    let status = cmd.status().await?;
    if !status.success() {
        return Err(CallwakeError::Update(format!("{line} failed: {status}")));
    }
    Ok(())
}

async fn install_archive(archive: &Archive) -> Result<()> {
    let failed = |problem: String| CallwakeError::Update(problem);
    let tools = tools_dir().ok_or_else(|| failed("there is no home directory".to_string()))?;
    fs::create_dir_all(&tools)?;
    // On the same drive, so that the result can be moved to its place.
    let work = TempWorkspace::create_in(&tools)?;
    let name = archive.url.rsplit('/').next().unwrap_or(archive.id);
    let is_expected = || failed(format!("{name} does not contain what was expected"));
    let file = work.path().join(name);
    println!(
        "\nDownloading {} {} ({} MB)...",
        archive.id, archive.version, archive.megabytes
    );
    let mut cmd = curl_command(DOWNLOAD_TIMEOUT);
    cmd.arg("-o").arg(&file).arg(&archive.url);
    run_tool(cmd, "the download", DOWNLOAD_TIMEOUT)
        .await
        .map_err(|err| failed(format!("could not download {name} ({err})")))?;
    let digest = verify(archive, &fs::read(&file)?)?;
    println!("Verified SHA-256 checksum ({digest}).");

    let extracted = work.path().join("extract");
    fs::create_dir(&extracted)?;
    if !matches!(archive.layout, Layout::File(_)) {
        extract_archive(&file, &extracted).await?;
    }
    let new = match archive.layout {
        Layout::Bin => server_dir(&extracted, "bin"),
        Layout::Tree(dir) => server_dir(&extracted, dir),
        Layout::Program(program) => {
            let program = format!("{program}{}", env::consts::EXE_SUFFIX);
            let found = find_program(&extracted, &program).ok_or_else(is_expected)?;
            Some(place(
                &found,
                &work.path().join("new"),
                &format!("bin/{program}"),
            )?)
        }
        Layout::File(path) => {
            let is_program = archive.layout.program_dir().is_some();
            let suffix = if is_program {
                env::consts::EXE_SUFFIX
            } else {
                ""
            };
            Some(place(&file, &extracted, &format!("{path}{suffix}"))?)
        }
    };
    let new = new.ok_or_else(is_expected)?;
    if let Some(program) = program_to_try(archive) {
        let mut cmd = Command::new(new.join("bin").join(program));
        cmd.arg("--version");
        run_tool(cmd, program, START_TIMEOUT)
            .await
            .map_err(|err| failed(format!("it does not run on this system ({err})")))?;
    }
    fs::write(new.join(VERSION_FILE), archive.version)?;

    let target = tools.join(archive.id);
    if target.exists() {
        // Programs in use cannot be replaced on Windows.
        stop_daemon_and_wait().await;
        move_dir(&target, &work.path().join("old")).await?;
    }
    move_dir(&new, &target).await?;
    println!("Installed {} to {}.", archive.id, display_path(&target));
    Ok(())
}

/// Moves a directory with programs. Windows refuses that for a moment after one of them has run, and
/// while a virus scanner looks at them.
async fn move_dir(from: &Path, to: &Path) -> Result<()> {
    let deadline = Instant::now() + MOVE_TIMEOUT;
    loop {
        match fs::rename(from, to) {
            Err(err) if cfg!(windows) && err.kind() == io::ErrorKind::PermissionDenied => {
                if Instant::now() > deadline {
                    return Err(CallwakeError::file_access(from, err));
                }
                tokio::time::sleep(Duration::from_millis(250)).await;
            }
            result => return Ok(result?),
        }
    }
}

/// Makes sure that `data` is `archive` as it was when this version of Callwake was made.
fn verify(archive: &Archive, data: &[u8]) -> Result<String> {
    let digest = sha256_hex(data);
    if digest == archive.sha256 {
        return Ok(digest);
    }
    Err(CallwakeError::Update(format!(
        "SHA-256 mismatch for {}: expected {}, got {digest}; nothing was installed",
        archive.url, archive.sha256
    )))
}

/// Returns the program that has to run on this system if the installation is to be of any use.
fn program_to_try(archive: &Archive) -> Option<&'static str> {
    match archive.layout {
        // Starts with a script for Python, which takes another way here.
        Layout::Bin => Some(archive.id).filter(|id| *id != "jdtls"),
        Layout::Program(program) => Some(program),
        Layout::File(path) => path.strip_prefix("bin/"),
        Layout::Tree(_) => None,
    }
}

/// Moves `file` to `path` in the new directory `dir`, which is returned, as something that can be
/// run.
fn place(file: &Path, dir: &Path, path: &str) -> Result<PathBuf> {
    let target = dir.join(path);
    fs::create_dir_all(target.parent().unwrap_or(dir))?;
    fs::rename(file, &target)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&target, fs::Permissions::from_mode(0o755))?;
    }
    Ok(dir.to_path_buf())
}

/// Returns the directory that contains one called `name`: `dir`, or the only one in it.
fn server_dir(dir: &Path, name: &str) -> Option<PathBuf> {
    let has_programs = |dir: &PathBuf| dir.join(name).is_dir();
    if let Some(dir) = Some(dir.to_path_buf()).filter(has_programs) {
        return Some(dir);
    }
    let mut entries = fs::read_dir(dir).ok()?.flatten();
    let only = entries.next()?.path();
    (entries.next().is_none() && has_programs(&only)).then_some(only)
}

/// Returns the file `name` in `dir`, or in the only directory in it.
fn find_program(dir: &Path, name: &str) -> Option<PathBuf> {
    let program = dir.join(name);
    if program.is_file() {
        return Some(program);
    }
    let mut entries = fs::read_dir(dir).ok()?.flatten();
    let program = entries.next()?.path().join(name);
    (entries.next().is_none() && program.is_file()).then_some(program)
}

fn client_options(home: Option<&Path>) -> Result<InstallOptions> {
    let home_dir = resolve_home_dir(home)?;
    let mut targets = detect_installed_clients(&home_dir);
    targets.retain(|&client| {
        let preview = InstallOptions {
            targets: vec![client],
            dry_run: true,
            uninstall: false,
            with_rules: true,
            with_hook: false,
            no_shortcut: true,
            home_dir: Some(home_dir.clone()),
        };
        // One that cannot be set up must not keep the others from it.
        let problem = run_install_full(&preview).err();
        if let Some(problem) = &problem {
            println!("\nLeaves out {}: {}", client.id(), problem.user_message());
        }
        problem.is_none()
    });
    let mut hooks = targets
        .iter()
        .filter_map(|client| client.hook_path(&home_dir));
    Ok(InstallOptions {
        with_hook: hooks.next().is_some(),
        targets,
        dry_run: false,
        uninstall: false,
        with_rules: true,
        no_shortcut: true,
        home_dir: home.map(Path::to_path_buf),
    })
}

/// Lists the files of clients that would be changed.
fn client_changes(clients: &InstallOptions) -> Result<Vec<String>> {
    let preview = InstallOptions {
        dry_run: true,
        ..clients.clone()
    };
    Ok(changed_files(&run_install_full(&preview)?)
        .into_iter()
        .map(|(what, path)| format!("add {what} to {}", display_path(&path)))
        .collect())
}

fn changed_files(report: &InstallRunReport) -> Vec<(&'static str, PathBuf)> {
    use crate::install::adapters::ConfigAction::Unchanged;
    let mut files = Vec::new();
    for client in &report.clients {
        if client.config_action != Unchanged {
            files.push(("the MCP server", client.config_path.clone()));
        }
        let rules = client.rules_action.as_ref();
        if let (Some(path), Some(action)) = (&client.rules_path, rules) {
            let change = ("a few lines on when to use it", path.clone());
            // Two clients may share the file.
            if *action != Unchanged && !files.contains(&change) {
                files.push(change);
            }
        }
        if let Some((path, update)) = &client.hook {
            if update.action != Unchanged {
                files.push(("the hooks", path.clone()));
            }
        }
    }
    files
}

fn trust_hint(languages: &[&str], dir: &str) -> String {
    format!(
        "Projects in {} are only loaded in directories that you trust, because that runs code\nof \
         theirs, such as their build. Trust all projects in {dir}\nonly if you would also build \
         them. Callwake then also uses the language servers and tests that come\nwith them. To do \
         so later: callwake setup --trust",
        languages.join(", ")
    )
}

/// Adds `dir` to the trusted directories of the user.
fn trust(dir: &str) -> Result<()> {
    let path = default_global_config_path()
        .ok_or_else(|| CallwakeError::Config("this user has no home directory".to_string()))?;
    let current = match fs::read_to_string(&path) {
        Ok(text) => text,
        Err(err) if err.kind() == io::ErrorKind::NotFound => String::new(),
        Err(err) => return Err(err.into()),
    };
    let updated = add_trusted_workspace(&current, dir)?;
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(&path, updated)?;
    println!(
        "Added {dir} to trusted_workspaces in {}.",
        display_path(&path)
    );
    Ok(())
}

/// Asks the user a question. Without one to ask, the answer is no.
fn confirm(question: &str) -> Result<bool> {
    let answer = ask(&format!("{question} [y/N]"))?;
    Ok(matches!(answer.to_ascii_lowercase().as_str(), "y" | "yes"))
}

/// Returns the answer of the user, which is empty if nobody can give one.
fn ask(question: &str) -> Result<String> {
    let mut answer = String::new();
    if io::stdin().is_terminal() {
        print!("{question} ");
        io::stdout().flush()?;
        io::stdin().read_line(&mut answer)?;
    }
    Ok(answer.trim().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::registry::{parse_global_config, BUILTIN_PRESETS};

    #[test]
    fn archives_come_from_their_makers_with_a_checksum() {
        let makers = [
            ("clangd", "github.com/clangd/clangd/releases/download/"),
            ("jdtls", "download.eclipse.org/jdtls/"),
            (
                "phpantom",
                "github.com/PHPantom-dev/phpantom_lsp/releases/download/",
            ),
            (
                "lua-language-server",
                "github.com/LuaLS/lua-language-server/releases/download/",
            ),
            (
                "luau-lsp",
                "github.com/JohnnyMorganz/luau-lsp/releases/download/",
            ),
            (
                "roblox-types",
                "raw.githubusercontent.com/JohnnyMorganz/luau-lsp/",
            ),
            ("expert", "github.com/expert-lsp/expert/releases/download/"),
            (
                "powershell-editor-services",
                "github.com/PowerShell/PowerShellEditorServices/releases/download/",
            ),
            (
                "shellcheck",
                "github.com/koalaman/shellcheck/releases/download/",
            ),
        ];
        assert!(PACKAGES
            .iter()
            .map(|known| known.id)
            .eq(makers.map(|(id, _)| id)));
        let systems = [
            ("windows", "x86_64"),
            ("windows", "aarch64"),
            ("macos", "x86_64"),
            ("macos", "aarch64"),
            ("linux", "x86_64"),
            ("linux", "aarch64"),
        ];
        let mut digests = std::collections::BTreeMap::new();
        for (id, maker) in makers {
            for (os, arch) in systems {
                let Some(archive) = archive(id, os, arch) else {
                    assert_eq!((id, os, arch), ("clangd", "linux", "aarch64"));
                    continue;
                };
                assert_eq!(archive.id, id);
                let (url, sha256) = (&archive.url, archive.sha256);
                assert!(url.starts_with(&format!("https://{maker}")), "{url}");
                assert!(url.contains(archive.version), "{url}");
                assert!(!url.contains(' '), "{url}");
                let is_digest = |c: char| c.is_ascii_digit() || ('a'..='f').contains(&c);
                assert!(sha256.len() == 64 && sha256.chars().all(is_digest));
                // No two files have the same one, so none was copied by mistake.
                let known = digests.entry(sha256).or_insert_with(|| url.clone());
                assert_eq!(known, url);
                let other = ["windows", "macos", "linux"]
                    .into_iter()
                    .filter(|o| *o != os);
                let names = url.rsplit('/').next().unwrap();
                assert!(
                    other.into_iter().all(|other| !names.contains(other)),
                    "{url}"
                );
            }
        }
        assert_eq!(archive("gopls", "linux", "x86_64"), None);
    }

    #[test]
    fn other_archives_than_the_known_ones_are_refused() {
        let archive = Archive {
            // Of "foo".
            sha256: "2c26b46b68ffc68ff99b453c1d30413413422d706483bfa0f98a5e886266e7ae",
            ..archive("jdtls", "linux", "x86_64").unwrap()
        };
        assert_eq!(verify(&archive, b"foo").unwrap(), archive.sha256);
        let err = verify(&archive, b"bar").unwrap_err().to_string();
        assert!(err.contains("nothing was installed"), "{err}");
    }

    #[test]
    fn every_server_can_be_installed_or_is_explained() {
        for preset in BUILTIN_PRESETS {
            match source_of(preset) {
                Source::Archive(archive) => assert_eq!(archive.id, preset.id),
                Source::Command { line, .. } => assert_eq!(line, preset.install_hint),
                Source::Manual(what) => assert!(what.starts_with("install "), "{what}"),
            }
        }
    }

    #[test]
    fn servers_are_found_in_archives_with_and_without_a_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let inner = tmp.path().join("clangd_23.1.0");
        fs::create_dir_all(inner.join("bin")).unwrap();
        let found = |dir: &Path| server_dir(dir, "bin");
        assert_eq!(found(tmp.path()), Some(inner.clone()));
        assert_eq!(found(&inner), Some(inner.clone()));
        fs::write(inner.join("tool"), "a").unwrap();
        let program = find_program(tmp.path(), "tool").unwrap();
        assert_eq!(program, inner.join("tool"));
        assert_eq!(find_program(&inner, "tool"), Some(program.clone()));
        fs::write(tmp.path().join("other"), "").unwrap();
        assert_eq!(found(tmp.path()), None);
        assert_eq!(find_program(tmp.path(), "tool"), None);

        let new = tmp.path().join("new");
        assert_eq!(place(&program, &new, "bin/tool").unwrap(), new);
        assert_eq!(fs::read_to_string(new.join("bin/tool")).unwrap(), "a");
    }

    #[test]
    fn trusting_a_directory_keeps_the_rest_of_the_configuration() {
        let tmp = tempfile::tempdir().unwrap();
        let (a, b) = (tmp.path().join("a"), tmp.path().join("b's"));
        let (a, b) = (display_path(&a), display_path(&b));
        let first = add_trusted_workspace("", &a).unwrap();
        assert_eq!(
            parse_global_config(&first).unwrap().trusted_workspaces,
            [PathBuf::from(&a)]
        );
        let text = format!("# mine\n[presets]\npython = \"pyright\"\n\n{first}");
        let second = add_trusted_workspace(&text, &b).unwrap();
        assert!(second.starts_with("# mine\n[presets]\n"), "{second}");
        let config = parse_global_config(&second).unwrap();
        assert_eq!(
            config.trusted_workspaces,
            [PathBuf::from(a), PathBuf::from(&b)]
        );
        assert_eq!(config.preferred_presets["python"], "pyright");

        let inline = "security = { pass_env = [\"A\"] }\n";
        let config = parse_global_config(&add_trusted_workspace(inline, &b).unwrap()).unwrap();
        assert_eq!(config.trusted_workspaces, [PathBuf::from(&b)]);
        assert_eq!(config.pass_env, ["A"]);
        for broken in ["[security", "[security]\ntrusted_workspaces = 1\n"] {
            assert!(add_trusted_workspace(broken, &b).is_err());
        }
    }

    #[tokio::test]
    async fn directories_are_moved_as_soon_as_nobody_uses_them() {
        let tmp = tempfile::tempdir().unwrap();
        let [new, target] = ["new", "target"].map(|name| tmp.path().join(name));
        fs::create_dir(&new).unwrap();
        let file = new.join("server.exe");
        fs::write(&file, "x").unwrap();
        let in_use = fs::File::open(&file).unwrap();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(400)).await;
            drop(in_use);
        });
        move_dir(&new, &target).await.unwrap();
        assert!(target.join("server.exe").is_file() && !new.exists());
        assert!(move_dir(&new, &target).await.is_err());
    }

    #[test]
    fn everything_that_is_missing_is_listed_at_once() {
        let missing = |name| Missing {
            name,
            source: Source::Manual(format!("install {name}")),
        };
        let need = Need {
            language: Language::Luau,
            files: 2,
            root: PathBuf::new(),
            state: State::Missing(vec![missing("luau-lsp"), missing(lua::ROBLOX_PACKAGE)]),
        };
        assert!(describe(&need).ends_with(" 2 files: luau-lsp and roblox-types are missing"));
        let needs = [need];
        assert_eq!(
            steps(&needs, &[]),
            [
                "luau-lsp is up to you: install luau-lsp",
                "roblox-types is up to you: install roblox-types"
            ]
        );

        // A server that is not there yet says nothing about what it will need.
        let tmp = tempfile::tempdir().unwrap();
        let global = GlobalConfig::default();
        let part = |language| missing_part(language, tmp.path(), &global, Path::new(""));
        assert!(part(Language::Luau).is_none());
        fs::write(tmp.path().join("default.project.json"), "{}").unwrap();
        let part = part(Language::Luau);
        let is_installed = installed_file(lua::ROBLOX_PACKAGE, lua::ROBLOX_TYPES).is_some();
        assert_eq!(part.is_none(), is_installed);
    }

    #[test]
    fn needs_name_the_languages_of_all_projects() {
        let tmp = tempfile::tempdir().unwrap();
        for file in [
            "a/main.go",
            "b/x.js",
            "b/y.ts",
            "c/z.h",
            "c/z.c",
            "c/node_modules/q.py",
            "d/a.vue",
            "d/_build/b.ex",
            "d/mix.exs",
        ] {
            let path = tmp.path().join(file);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, "").unwrap();
        }
        let needs = find_needs(tmp.path(), &GlobalConfig::default());
        let mut found: Vec<_> = needs
            .iter()
            .map(|need| (need.language.display_name(), need.files))
            .collect();
        found.sort_unstable();
        let expected = [
            ("c++", 2),
            ("elixir", 1),
            ("go", 1),
            ("typescript", 2),
            ("vue", 1),
        ];
        assert_eq!(found, expected);
    }
}
