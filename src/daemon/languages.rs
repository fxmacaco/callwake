//! The languages that callwake knows, and those that the user has added to the configuration.

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError, RwLock};
use std::time::{Duration, Instant, SystemTime};

use serde_json::{Map, Value};
use toml_edit::{Item, TableLike};

use crate::daemon::registry::{default_global_config_path, load_global_config, GlobalConfig};
use crate::error::{CallwakeError, Result};

/// A language whose files callwake can ask a server about.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Language {
    TypeScript,
    JavaScript,
    Python,
    Rust,
    Go,
    Java,
    Kotlin,
    CSharp,
    C,
    Cpp,
    Dart,
    Php,
    Vue,
    Svelte,
    Lua,
    Luau,
    Elixir,
    Swift,
    Zig,
    Scala,
    Ruby,
    PowerShell,
    Bash,
    /// One that the user has added.
    Custom(&'static CustomLanguage),
}

/// Files that describe a build of Java. Those of a part of a project come with one for the whole.
const JAVA_MANIFESTS: &[&str] = &[
    "settings.gradle",
    "settings.gradle.kts",
    "build.gradle",
    "build.gradle.kts",
    "pom.xml",
    ".classpath",
];

/// Those of Kotlin on the JVM, which the same tools build.
const KOTLIN_MANIFESTS: &[&str] = &[
    "settings.gradle",
    "settings.gradle.kts",
    "build.gradle",
    "build.gradle.kts",
    "pom.xml",
];

const SCALA_MANIFESTS: &[&str] = &[
    "build.sbt",
    "build.mill",
    "build.sc",
    "project.scala",
    "settings.gradle",
    "settings.gradle.kts",
    "build.gradle",
    "build.gradle.kts",
    "pom.xml",
];

impl Language {
    /// Those with a server of their own among the built-in ones.
    pub const WITH_SERVERS: &'static [Self] = &[
        Self::TypeScript,
        Self::Python,
        Self::Rust,
        Self::Go,
        Self::Java,
        Self::Kotlin,
        Self::CSharp,
        Self::Cpp,
        Self::Dart,
        Self::Php,
        Self::Svelte,
        Self::Lua,
        Self::Luau,
        Self::Elixir,
        Self::Swift,
        Self::Zig,
        Self::Scala,
        Self::Ruby,
        Self::PowerShell,
        Self::Bash,
    ];

    /// Infers the language from the extension of a path.
    pub fn from_path(path: &Path) -> Result<Self> {
        let unsupported = || CallwakeError::LanguageUnsupported(path.display().to_string());
        let extension = extension_of(path).ok_or_else(unsupported)?;
        if let Some(language) = Self::built_in(&extension) {
            return Ok(language);
        }
        custom_language(&extension)?
            .map(Self::Custom)
            .ok_or_else(unsupported)
    }

    /// Returns the language that callwake itself knows files with the `extension` to be in.
    fn built_in(extension: &str) -> Option<Self> {
        Some(match extension {
            "ts" | "tsx" | "mts" | "cts" => Self::TypeScript,
            "js" | "jsx" | "mjs" | "cjs" => Self::JavaScript,
            "py" | "pyi" => Self::Python,
            "rs" => Self::Rust,
            "go" => Self::Go,
            "java" => Self::Java,
            // Scripts such as `build.gradle.kts` belong to the build.
            "kt" => Self::Kotlin,
            "cs" => Self::CSharp,
            "c" => Self::C,
            // Headers may belong to either, and C++ understands nearly all of C.
            "h" | "hh" | "hpp" | "hxx" | "cc" | "cpp" | "cxx" | "inl" | "ipp" => Self::Cpp,
            "dart" => Self::Dart,
            "php" => Self::Php,
            "vue" => Self::Vue,
            "svelte" => Self::Svelte,
            "lua" => Self::Lua,
            "luau" => Self::Luau,
            "ex" | "exs" => Self::Elixir,
            "swift" => Self::Swift,
            "zig" => Self::Zig,
            // As with Kotlin, scripts and `.sbt` files belong to the build.
            "scala" => Self::Scala,
            "rb" | "rake" => Self::Ruby,
            "ps1" | "psm1" | "psd1" => Self::PowerShell,
            "sh" | "bash" => Self::Bash,
            _ => return None,
        })
    }

    /// Returns the LSP `languageId` sent in `textDocument/didOpen`.
    pub fn lsp_language_id(self, path: &Path) -> &'static str {
        let extension = extension_of(path);
        match self {
            Self::TypeScript => match extension.as_deref() {
                Some("tsx") => "typescriptreact",
                _ => "typescript",
            },
            Self::JavaScript => match extension.as_deref() {
                Some("jsx") => "javascriptreact",
                _ => "javascript",
            },
            Self::CSharp => "csharp",
            Self::Cpp => "cpp",
            Self::Bash => "shellscript",
            Self::Custom(language) => &language.id,
            other => other.display_name(),
        }
    }

    /// Returns the name of this language in configuration files. Languages with the same server
    /// share it.
    pub fn config_key(self) -> &'static str {
        match self {
            Self::JavaScript | Self::Vue => "typescript",
            Self::CSharp => "csharp",
            Self::C | Self::Cpp => "cpp",
            other => other.display_name(),
        }
    }

    /// Returns the name to show to users.
    pub fn display_name(self) -> &'static str {
        match self {
            Self::TypeScript => "typescript",
            Self::JavaScript => "javascript",
            Self::Python => "python",
            Self::Rust => "rust",
            Self::Go => "go",
            Self::Java => "java",
            Self::Kotlin => "kotlin",
            Self::CSharp => "c#",
            Self::C => "c",
            Self::Cpp => "c++",
            Self::Dart => "dart",
            Self::Php => "php",
            Self::Vue => "vue",
            Self::Svelte => "svelte",
            Self::Lua => "lua",
            Self::Luau => "luau",
            Self::Elixir => "elixir",
            Self::Swift => "swift",
            Self::Zig => "zig",
            Self::Scala => "scala",
            Self::Ruby => "ruby",
            Self::PowerShell => "powershell",
            Self::Bash => "bash",
            Self::Custom(language) => &language.name,
        }
    }

    /// Returns the language identifying the server session that handles this one.
    ///
    /// One TypeScript server process covers JavaScript and the components of Vue too, so they share
    /// a session. The same goes for C and C++.
    pub fn session_language(self) -> Self {
        match self {
            Self::JavaScript | Self::Vue => Self::TypeScript,
            Self::C => Self::Cpp,
            other => other,
        }
    }

    /// Returns the primary and fallback manifest filenames for this language. A `*` stands for any
    /// name with this end.
    pub fn manifests(self) -> (Vec<&'static str>, Vec<&'static str>) {
        let (primary, fallback): (&[&str], &[&str]) = match self {
            Self::TypeScript | Self::JavaScript | Self::Vue | Self::Svelte => {
                (&["tsconfig.json", "jsconfig.json"], &["package.json"])
            }
            Self::Python => (&["pyproject.toml", "pyrightconfig.json"], &[]),
            Self::Rust => (&["Cargo.toml"], &[]),
            Self::Go => (&["go.mod"], &[]),
            Self::Java => (JAVA_MANIFESTS, &[]),
            Self::Kotlin => (KOTLIN_MANIFESTS, &[]),
            Self::CSharp => (&["*.sln", "*.slnx"], &["*.csproj"]),
            Self::C | Self::Cpp => (
                &["compile_commands.json", "compile_flags.txt", ".clangd"],
                &["CMakeLists.txt", "Makefile", "meson.build"],
            ),
            Self::Dart => (&["pubspec.yaml"], &[]),
            Self::Php => (&["composer.json"], &[]),
            Self::Lua => (&[".luarc.json", ".luarc.jsonc"], &["*.rockspec"]),
            Self::Luau => (&["*.project.json"], &[".luaurc", "wally.toml"]),
            Self::Elixir => (&["mix.exs"], &[]),
            Self::Swift => (&["Package.swift", "buildServer.json"], &[]),
            Self::Zig => (&["build.zig"], &["build.zig.zon"]),
            Self::Scala => (SCALA_MANIFESTS, &[]),
            Self::Ruby => (&["Gemfile"], &["*.gemspec", "Rakefile"]),
            // Scripts are not built, and may use any other one of their repository.
            Self::PowerShell | Self::Bash => (&[], &[]),
            Self::Custom(language) => {
                let names = language.manifests.iter().map(String::as_str);
                return (names.collect(), Vec::new());
            }
        };
        (primary.to_vec(), fallback.to_vec())
    }

    /// Returns true if nothing complains when two things get the same name. The second one just
    /// takes the place of the first.
    pub fn may_define_twice(self) -> bool {
        matches!(
            self,
            Self::Bash | Self::PowerShell | Self::Ruby | Self::Custom(_)
        )
    }

    /// Returns true for a script or a component that the compiler of TypeScript understands, if
    /// need be with a plugin.
    pub fn is_script(self) -> bool {
        matches!(
            self,
            Self::TypeScript | Self::JavaScript | Self::Vue | Self::Svelte
        )
    }
}

fn extension_of(path: &Path) -> Option<String> {
    Some(path.extension()?.to_str()?.to_ascii_lowercase())
}

/// A language and its server as the user describes them in `[languages.<name>]` of the global
/// configuration.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct CustomLanguage {
    pub name: String,
    /// The LSP `languageId`.
    pub id: String,
    pub extensions: Vec<String>,
    /// Files in the root directory of a project, see [`Language::manifests`].
    pub manifests: Vec<String>,
    /// What comments start with that end with the line.
    pub line_comments: Vec<String>,
    /// The start and end of other comments.
    pub block_comment: Option<(String, String)>,
    pub program: String,
    pub args: Vec<String>,
    /// JSON for `initializationOptions`.
    pub options: String,
    /// JSON with the settings that the server may ask for.
    pub settings: String,
    /// What to tell users who do not have the server.
    pub install_hint: String,
    /// The server runs code of the project, or may do so.
    pub runs_project_code: bool,
    /// Whether the server has reported all problems that an edit causes by the time it answers the
    /// next request. Nothing else tells that a file has none if it only reports on those that do,
    /// see `LspClient::settle_silent`.
    pub reports_before_answers: bool,
}

const CUSTOM_KEYS: &[&str] = &[
    "extensions",
    "command",
    "manifests",
    "language_id",
    "line_comment",
    "block_comment",
    "initialization_options",
    "settings",
    "install_hint",
    "runs_project_code",
    "reports_before_answers",
];

impl CustomLanguage {
    /// Reads `[languages.<name>]`.
    fn parse(name: &str, table: &dyn TableLike) -> Result<Self> {
        let invalid = |problem: String| {
            CallwakeError::Config(format!("[languages.{name}] in global config: {problem}"))
        };
        let is_plain = |c: char| c.is_ascii_alphanumeric() || "+#-_.".contains(c);
        if name.is_empty() || !name.chars().all(is_plain) {
            return Err(invalid(
                "the name may only have letters, digits and '+#-_.'".to_string(),
            ));
        }
        let lowercase = name.to_ascii_lowercase();
        let is_known = |language: &Language| {
            [language.config_key(), language.display_name()].contains(&lowercase.as_str())
        };
        let others = [Language::JavaScript, Language::C, Language::Vue];
        if Language::WITH_SERVERS.iter().chain(&others).any(is_known) {
            return Err(invalid(
                "this language is built in; choose its server in [presets]".to_string(),
            ));
        }
        for (key, _) in table.iter() {
            if !CUSTOM_KEYS.contains(&key) {
                let known = CUSTOM_KEYS.join(", ");
                return Err(invalid(format!("unknown key '{key}', expected {known}")));
            }
        }
        // A single text counts as a list of one.
        let list = |key: &str| -> Result<Vec<String>> {
            let Some(item) = table.get(key) else {
                return Ok(Vec::new());
            };
            let texts = match (item.as_str(), item.as_array()) {
                (Some(text), _) => Some(vec![text.to_string()]),
                (None, Some(list)) => list
                    .iter()
                    .map(|entry| entry.as_str().map(str::to_string))
                    .collect(),
                (None, None) => None,
            };
            let texts = texts.filter(|texts: &Vec<_>| texts.iter().all(|text| !text.is_empty()));
            texts.ok_or_else(|| invalid(format!("{key} must be a list of strings")))
        };
        let text = |key: &str| -> Result<Option<String>> {
            let Some(item) = table.get(key) else {
                return Ok(None);
            };
            let text = item.as_str().filter(|text| !text.is_empty());
            let text = text.ok_or_else(|| invalid(format!("{key} must be a string")))?;
            Ok(Some(text.to_string()))
        };
        let json = |key: &str| -> Result<String> {
            let value = match table.get(key) {
                None => Value::Object(Map::new()),
                Some(item) if item.is_table_like() => to_json(item),
                Some(_) => return Err(invalid(format!("{key} must be a table"))),
            };
            Ok(value.to_string())
        };

        let mut extensions = Vec::new();
        for extension in list("extensions")? {
            let extension = extension.trim_start_matches(['*', '.']).to_lowercase();
            if extension.is_empty() || extension.contains(['.', '/', '\\', '*']) {
                let problem = "extensions must be the last parts of file names, such as \"hs\"";
                return Err(invalid(problem.to_string()));
            }
            if let Some(language) = Language::built_in(&extension) {
                let owner = language.display_name();
                return Err(invalid(format!(
                    "'.{extension}' files belong to {owner}, which is built in"
                )));
            }
            extensions.push(extension);
        }
        if extensions.is_empty() {
            return Err(invalid("extensions are missing".to_string()));
        }
        let mut command = list("command")?.into_iter();
        let Some(program) = command.next() else {
            return Err(invalid(
                "command is missing, such as [\"server\", \"--stdio\"]".to_string(),
            ));
        };
        let is_path = program.contains(['/', '\\']);
        if is_path && !Path::new(&program).is_absolute() {
            return Err(invalid(format!(
                "'{program}' must be an absolute path or a program in PATH"
            )));
        }
        let block_comment = match list("block_comment")?.as_slice() {
            [] => None,
            [start, end] => Some((start.clone(), end.clone())),
            _ => {
                return Err(invalid(
                    "block_comment must be a start and an end, such as [\"/*\", \"*/\"]"
                        .to_string(),
                ))
            }
        };
        let switch = |key: &str, default: bool| match table.get(key) {
            None => Ok(default),
            Some(item) => item
                .as_bool()
                .ok_or_else(|| invalid(format!("{key} must be true or false"))),
        };
        let install_hint = text("install_hint")?;
        Ok(Self {
            name: name.to_string(),
            id: text("language_id")?.unwrap_or(lowercase),
            extensions,
            manifests: list("manifests")?,
            line_comments: list("line_comment")?,
            block_comment,
            install_hint: install_hint
                .unwrap_or_else(|| format!("the package that provides '{program}'")),
            program,
            args: command.collect(),
            options: json("initialization_options")?,
            settings: json("settings")?,
            // Most servers do, if only to ask the build about the project.
            runs_project_code: switch("runs_project_code", true)?,
            reports_before_answers: switch("reports_before_answers", false)?,
        })
    }

    /// Returns the name of the program without its directory and the extension that it has on
    /// Windows.
    pub fn program_name(&self) -> &str {
        let name = self.program.rsplit(['/', '\\']).next();
        let name = name.unwrap_or(&self.program);
        let ends = [".exe", ".cmd", ".bat"];
        ends.iter()
            .find_map(|end| name.strip_suffix(end))
            .unwrap_or(name)
    }
}

/// Reads the `[languages]` of the global configuration.
pub fn parse_custom_languages(languages: Option<&Item>) -> Result<Vec<CustomLanguage>> {
    let Some(languages) = languages else {
        return Ok(Vec::new());
    };
    let languages = languages.as_table_like().ok_or_else(|| {
        CallwakeError::Config("[languages] in global config must be a table".to_string())
    })?;
    let mut found: Vec<CustomLanguage> = Vec::new();
    for (name, item) in languages.iter() {
        let table = item.as_table_like().ok_or_else(|| {
            CallwakeError::Config(format!(
                "[languages.{name}] in global config must be a table"
            ))
        })?;
        let language = CustomLanguage::parse(name, table)?;
        let extensions = &language.extensions;
        let same = |other: &&CustomLanguage| {
            let mut others = other.extensions.iter();
            others.any(|extension| extensions.contains(extension))
        };
        if let Some(other) = found.iter().find(same) {
            return Err(CallwakeError::Config(format!(
                "[languages.{name}] and [languages.{}] in global config have the same extension",
                other.name
            )));
        }
        found.push(language);
    }
    Ok(found)
}

fn to_json(item: &Item) -> Value {
    fn of_value(entry: &toml_edit::Value) -> Value {
        use toml_edit::Value as Toml;
        match entry {
            Toml::String(text) => Value::from(text.value().as_str()),
            Toml::Integer(number) => Value::from(*number.value()),
            Toml::Float(number) => Value::from(*number.value()),
            Toml::Boolean(is_true) => Value::from(*is_true.value()),
            Toml::Datetime(time) => Value::from(time.value().to_string()),
            Toml::Array(list) => list.iter().map(of_value).collect(),
            Toml::InlineTable(table) => table
                .iter()
                .map(|(key, entry)| (key.to_string(), of_value(entry)))
                .collect(),
        }
    }
    match item {
        Item::None => Value::Null,
        Item::Value(entry) => of_value(entry),
        Item::Table(table) => table
            .iter()
            .map(|(key, entry)| (key.to_string(), to_json(entry)))
            .collect(),
        Item::ArrayOfTables(tables) => tables
            .iter()
            .map(|table| {
                let entries = table.iter();
                entries
                    .map(|(key, entry)| (key.to_string(), to_json(entry)))
                    .collect::<Value>()
            })
            .collect(),
    }
}

/// How long the languages of the user are taken for granted before looking whether the
/// configuration was changed. Every file of an unknown kind is looked up.
const RECHECK_INTERVAL: Duration = Duration::from_millis(200);

/// The languages that the user has added, by the extensions of their files.
struct CustomLanguages {
    by_extension: HashMap<String, &'static CustomLanguage>,
    /// What is wrong with the configuration.
    problem: Option<String>,
    /// Time and size of the configuration that this is from.
    stamp: Option<(SystemTime, u64)>,
    checked_at: Instant,
}

static CUSTOM_LANGUAGES: RwLock<Option<CustomLanguages>> = RwLock::new(None);

/// Returns the language that the user has added for files with this extension.
fn custom_language(extension: &str) -> Result<Option<&'static CustomLanguage>> {
    with_custom_languages(|custom| match &custom.problem {
        Some(problem) => Err(CallwakeError::Config(problem.clone())),
        None => Ok(custom.by_extension.get(extension).copied()),
    })
}

/// Returns all languages that the user has added, by name.
pub fn custom_languages() -> Vec<Language> {
    with_custom_languages(|custom| {
        let all = custom.by_extension.values();
        let by_name: BTreeMap<&str, Language> = all
            .map(|language| (language.name.as_str(), Language::Custom(language)))
            .collect();
        by_name.into_values().collect()
    })
}

fn with_custom_languages<T>(look: impl Fn(&CustomLanguages) -> T) -> T {
    {
        let current = CUSTOM_LANGUAGES.read();
        let current = current.unwrap_or_else(PoisonError::into_inner);
        if let Some(custom) = current.as_ref() {
            if custom.checked_at.elapsed() < RECHECK_INTERVAL {
                return look(custom);
            }
        }
    }
    let path = config_path();
    let metadata = path.as_ref().and_then(|path| fs::metadata(path).ok());
    let stamp = metadata.and_then(|metadata| Some((metadata.modified().ok()?, metadata.len())));
    let mut current = CUSTOM_LANGUAGES
        .write()
        .unwrap_or_else(PoisonError::into_inner);
    let custom = match current.take() {
        Some(custom) if custom.stamp == stamp => CustomLanguages {
            checked_at: Instant::now(),
            ..custom
        },
        _ => {
            let config = path.filter(|_| stamp.is_some()).map_or_else(
                || Ok(GlobalConfig::default()),
                |path| load_global_config(&path),
            );
            let (languages, problem) = match config {
                Ok(config) => (config.languages, None),
                Err(CallwakeError::Config(problem)) => (Vec::new(), Some(problem)),
                Err(err) => (Vec::new(), Some(err.to_string())),
            };
            CustomLanguages {
                by_extension: by_extension(&languages),
                problem,
                stamp,
                checked_at: Instant::now(),
            }
        }
    };
    let answer = look(&custom);
    *current = Some(custom);
    answer
}

/// Tests must not depend on the configuration of whoever runs them.
fn config_path() -> Option<PathBuf> {
    if cfg!(test) {
        return None;
    }
    default_global_config_path()
}

fn by_extension(languages: &[CustomLanguage]) -> HashMap<String, &'static CustomLanguage> {
    let mut found = HashMap::new();
    for language in languages {
        let language = keep(language);
        let extensions = language.extensions.iter();
        found.extend(extensions.map(|extension| (extension.clone(), language)));
    }
    found
}

/// Returns the one copy of `language` that stays for as long as the process runs. There are only as
/// many as the user has written into the configuration in the meantime.
fn keep(language: &CustomLanguage) -> &'static CustomLanguage {
    static KEPT: Mutex<Vec<&'static CustomLanguage>> = Mutex::new(Vec::new());
    let mut kept = KEPT.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(known) = kept.iter().find(|known| **known == language) {
        return known;
    }
    let new: &'static CustomLanguage = Box::leak(Box::new(language.clone()));
    kept.push(new);
    new
}

/// Makes the language with this table known to all tests of this process.
#[cfg(test)]
pub(crate) fn add_text_for_tests(text: &str) -> Language {
    let doc = text.parse::<toml_edit::DocumentMut>().expect("TOML");
    let languages = parse_custom_languages(doc.get("languages")).expect("languages");
    add_for_tests(&languages[0])
}

/// Makes `language` known to all tests of this process.
#[cfg(test)]
pub(crate) fn add_for_tests(language: &CustomLanguage) -> Language {
    // Fills the table, which is not read again in tests.
    let _ = custom_languages();
    let mut current = CUSTOM_LANGUAGES
        .write()
        .unwrap_or_else(PoisonError::into_inner);
    let custom = current.as_mut().expect("filled above");
    custom
        .by_extension
        .extend(by_extension(std::slice::from_ref(language)));
    Language::Custom(keep(language))
}

#[cfg(test)]
mod tests {
    use super::*;
    use toml_edit::DocumentMut;

    fn parse(text: &str) -> Result<Vec<CustomLanguage>> {
        let doc = text.parse::<DocumentMut>().unwrap();
        parse_custom_languages(doc.get("languages"))
    }

    #[test]
    fn reads_a_language_with_everything_that_can_be_said_about_it() {
        let text = r##"
            [languages.Haskell]
            extensions = ["hs", ".LHS"]
            command = ["haskell-language-server-wrapper", "--lsp"]
            manifests = ["*.cabal", "stack.yaml"]
            language_id = "haskell"
            line_comment = "--"
            block_comment = ["{-", "-}"]
            install_hint = "ghcup install hls"
            runs_project_code = false
            reports_before_answers = true
            initialization_options = { a = 1 }
            [languages.Haskell.settings.haskell]
            plugin = { hlint = [true, 1.5, "x"] }
            [[languages.Haskell.settings.list]]
            b = 2
        "##;
        let found = parse(text).unwrap();
        let strings = |list: &[&str]| list.iter().map(ToString::to_string).collect::<Vec<_>>();
        assert_eq!(
            found,
            [CustomLanguage {
                name: "Haskell".to_string(),
                id: "haskell".to_string(),
                extensions: strings(&["hs", "lhs"]),
                manifests: strings(&["*.cabal", "stack.yaml"]),
                line_comments: strings(&["--"]),
                block_comment: Some(("{-".to_string(), "-}".to_string())),
                program: "haskell-language-server-wrapper".to_string(),
                args: strings(&["--lsp"]),
                options: r#"{"a":1}"#.to_string(),
                settings: r#"{"haskell":{"plugin":{"hlint":[true,1.5,"x"]}},"list":[{"b":2}]}"#
                    .to_string(),
                install_hint: "ghcup install hls".to_string(),
                runs_project_code: false,
                reports_before_answers: true,
            }]
        );
    }

    #[test]
    fn only_the_extension_and_the_command_are_required() {
        let found = parse("[languages.nix]\nextensions = 'nix'\ncommand = 'nil'").unwrap();
        let [nix] = found.as_slice() else {
            panic!("{found:?}");
        };
        assert_eq!((nix.id.as_str(), nix.program.as_str()), ("nix", "nil"));
        assert_eq!((&nix.options, &nix.settings), (&"{}".into(), &"{}".into()));
        // Nobody knows what the server does, so it has to be allowed.
        assert!(!nix.reports_before_answers);
        assert!(nix.runs_project_code && nix.args.is_empty() && nix.manifests.is_empty());
        assert_eq!(nix.install_hint, "the package that provides 'nil'");
        assert!(parse("other = 1").unwrap().is_empty());
    }

    #[test]
    fn mistakes_are_explained() {
        let cases = [
            ("[languages]\nx = 1", "must be a table"),
            ("[languages.x]\ncommand = 'a'", "extensions are missing"),
            ("[languages.x]\nextensions = ['y']", "command is missing"),
            (
                "[languages.x]\nextensions = [1]\ncommand = 'a'",
                "list of strings",
            ),
            (
                "[languages.x]\nextensions = ['']\ncommand = 'a'",
                "list of strings",
            ),
            (
                "[languages.x]\nextensions = ['a.b']\ncommand = 'a'",
                "last parts",
            ),
            (
                "[languages.x]\nextensions = ['rs']\ncommand = 'a'",
                "'.rs' files belong to rust, which is built in",
            ),
            (
                "[languages.Python]\nextensions = ['pyx']\ncommand = 'a'",
                "this language is built in",
            ),
            (
                "[languages.x]\nextensions = ['y']\ncommand = 'bin/server'",
                "must be an absolute path",
            ),
            (
                "[languages.x]\nextensions = ['y']\ncommand = 'a'\nargs = ['b']",
                "unknown key 'args'",
            ),
            (
                "[languages.x]\nextensions = ['y']\ncommand = 'a'\nblock_comment = ['/*']",
                "a start and an end",
            ),
            (
                "[languages.x]\nextensions = ['y']\ncommand = 'a'\nsettings = 1",
                "settings must be a table",
            ),
            (
                "[languages.x]\nextensions = ['y']\ncommand = 'a'\nruns_project_code = 1",
                "true or false",
            ),
            (
                "[languages.x]\nextensions = ['y']\ncommand = 'a'\n\
                 [languages.z]\nextensions = ['y']\ncommand = 'a'",
                "have the same extension",
            ),
            (
                "[languages.'x y']\nextensions = ['y']\ncommand = 'a'",
                "the name may only have",
            ),
        ];
        for (text, expected) in cases {
            let message = parse(text).unwrap_err().to_string();
            assert!(message.contains(expected), "{text}: {message}");
            assert!(message.contains("in global config"), "{message}");
        }
    }

    #[test]
    fn files_of_an_added_language_are_recognized() {
        let text = "[languages.fluff]\nextensions = ['fluff']\ncommand = 'fluffd'";
        assert!(Language::from_path(Path::new("a.fluff")).is_err());
        let fluff = add_for_tests(&parse(text).unwrap()[0]);
        assert_eq!(
            Language::from_path(Path::new("src/a.FLUFF")).unwrap(),
            fluff
        );
        assert_eq!(fluff.lsp_language_id(Path::new("a.fluff")), "fluff");
        assert_eq!(
            (fluff.config_key(), fluff.session_language()),
            ("fluff", fluff)
        );
        assert!(custom_languages().contains(&fluff));
        // Another definition is another language, so that it gets a server of its own.
        let changed = add_for_tests(&parse(&text.replace("fluffd", "other")).unwrap()[0]);
        assert_ne!(changed, fluff);
        add_for_tests(&parse(text).unwrap()[0]);
    }

    #[test]
    fn only_some_languages_let_a_name_be_taken_twice() {
        for language in [Language::Bash, Language::PowerShell, Language::Ruby] {
            assert!(language.may_define_twice());
        }
        for language in [Language::Rust, Language::Go, Language::Dart] {
            assert!(!language.may_define_twice());
        }
    }

    #[test]
    fn the_program_is_named_without_its_place() {
        let name = |command: &str| {
            let text = format!("[languages.x]\nextensions = 'x'\ncommand = '{command}'");
            parse(&text).unwrap()[0].program_name().to_string()
        };
        assert_eq!(name("nil"), "nil");
        let path = if cfg!(windows) {
            r"C:\bin\nil.exe"
        } else {
            "/bin/nil"
        };
        assert_eq!(name(path), "nil");
    }

    #[test]
    fn every_language_with_a_server_has_its_own_key() {
        let mut keys: Vec<&str> = Language::WITH_SERVERS
            .iter()
            .map(|language| language.config_key())
            .collect();
        let count = keys.len();
        keys.sort_unstable();
        keys.dedup();
        assert_eq!(keys.len(), count);
        for language in Language::WITH_SERVERS {
            assert_eq!(language.session_language(), *language);
        }
    }
}
