//! What each language server expects from its client.
//!
//! All of them speak the same protocol, but not all in the same way: some only look at other files
//! again after a document was opened again, some know a file by one spelling of its address only,
//! and every one has another way to tell that it is done, see [`ReadinessSignal`].

use crate::daemon::registry::ResolvedServer;
use crate::lsp::readiness::ReadinessSignal;

/// What a server needs to take changes of other files into account for an open document.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Refresh {
    /// Nothing. It looks at them on its own, or was told about them in another way.
    Nothing,
    /// A new version of the document, even if it has the same content.
    #[default]
    NewVersion,
    /// A new version of any document, after which it looks at all files again.
    NewVersionOfAny,
    /// The document has to be closed and opened again.
    Reopen,
}

/// How a server wants to have the addresses of files on Windows spelled. Some take two spellings of
/// one address for two files. The usual one is `file:///C:/dir/file`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Addresses {
    /// As everywhere else in this program.
    #[default]
    Usual,
    /// `file:///c:/dir/file`.
    SmallDrive,
    /// `file:///C%3A/dir/file`.
    LargeDrive,
    /// `file:///c%3A/dir/file`, like VS Code.
    SmallDriveEscaped,
}

/// The peculiarities of one language server.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Profile {
    pub signal: ReadinessSignal,
    pub refresh: Refresh,
    pub addresses: Addresses,
    /// A change has to tell which part of the old text it replaces if the server has announced that
    /// it takes such changes. Some ignore others, and go on with the old text.
    pub needs_range: bool,
    /// The server answers the next request before it has read the last change, unless it is asked
    /// whether it got that far.
    pub answers_early: bool,
    /// The server watches files itself, and does not know the notification for that.
    pub watches_files: bool,
    /// What a report without errors leaves open, because the server does not look for it.
    pub limits: Option<&'static str>,
    /// How the tokens of progress begin that is about loading the project, if there is also some for
    /// single requests. `None` stands for all.
    pub loading: Option<&'static [&'static str]>,
}

/// For servers that load the project before they answer anything. Their progress only tells that they
/// work on an answer.
const NEVER: Option<&[&str]> = Some(&[]);

/// A server that finds errors in the syntax only.
const SYNTAX_ONLY: &str = "only syntax and style are checked, because Ruby has no types without \
                           Sorbet";

impl Profile {
    pub fn of(server: &ResolvedServer) -> Self {
        let mut profile = Self::for_preset(server.known_preset_id());
        if server.custom.is_some_and(|own| own.reports_before_answers) {
            // It has to look at all files again anyway to be able to say that.
            profile.refresh = Refresh::NewVersionOfAny;
        }
        profile
    }

    /// Returns the profile of the built-in server preset `id`. `None` stands for a server that
    /// nothing is known about.
    pub fn for_preset(id: Option<&str>) -> Self {
        let of = |signal| Self {
            signal,
            ..Self::default()
        };
        // Those that were added later are all told what is replaced, which is the usual way.
        let new = |signal, refresh| Self {
            signal,
            refresh,
            needs_range: true,
            ..Self::default()
        };
        match id {
            Some("rust-analyzer") => Self {
                refresh: Refresh::Nothing,
                ..of(ReadinessSignal::ServerStatus)
            },
            Some("pyright" | "basedpyright") => of(ReadinessSignal::SourceScan),
            Some("vtsls" | "typescript-language-server") => Self {
                refresh: Refresh::Nothing,
                ..of(ReadinessSignal::ProjectLoad)
            },
            Some("tsc") => Self {
                refresh: Refresh::Nothing,
                ..of(ReadinessSignal::OnDemand)
            },
            Some("jdtls") => of(ReadinessSignal::ServiceReady),
            Some("roslyn-language-server") => of(ReadinessSignal::ProjectsLoaded),
            Some("clangd") => of(ReadinessSignal::EveryVersion),
            Some("kotlin-lsp") => of(ReadinessSignal::WorkspaceImport),
            Some("gopls" | "csharp-ls") => of(ReadinessSignal::ProgressOnly),
            Some("dart") => Self {
                watches_files: true,
                loading: NEVER,
                ..new(ReadinessSignal::AnalysisRequest, Refresh::Nothing)
            },
            Some("phpantom") => Self {
                loading: Some(&[
                    "phpantom/indexing",
                    "phpantom/full-index",
                    "phpantom/rediscovery",
                ]),
                ..new(ReadinessSignal::FinalPulls, Refresh::Reopen)
            },
            Some("svelte-language-server") => new(ReadinessSignal::FinalPulls, Refresh::Nothing),
            Some("lua-language-server") => Self {
                watches_files: true,
                loading: NEVER,
                ..new(ReadinessSignal::FinalPulls, Refresh::Nothing)
            },
            Some("luau-lsp") => Self {
                addresses: Addresses::SmallDrive,
                ..new(ReadinessSignal::FinalPulls, Refresh::Nothing)
            },
            Some("ruby-lsp") => Self {
                addresses: Addresses::LargeDrive,
                answers_early: true,
                limits: Some(SYNTAX_ONLY),
                ..new(ReadinessSignal::FinalPulls, Refresh::Nothing)
            },
            Some("sorbet") => new(ReadinessSignal::Fence, Refresh::NewVersion),
            Some("sourcekit-lsp") => new(ReadinessSignal::IndexRequest, Refresh::NewVersion),
            // It reports on one file under its own spelling and under that of the client, and only
            // one of the two reports has the errors.
            Some("expert") => Self {
                addresses: Addresses::SmallDriveEscaped,
                ..new(ReadinessSignal::BuildOnSave, Refresh::NewVersion)
            },
            // It compiles whatever is affected. For any other file, a new version without a change
            // makes it mistrust what it knows until the file is compiled again.
            Some("metals") => new(ReadinessSignal::CompileRequest, Refresh::Nothing),
            Some("zls") => new(ReadinessSignal::ProgressOnly, Refresh::NewVersion),
            Some("powershell-editor-services") => new(ReadinessSignal::OnDemand, Refresh::Nothing),
            Some("bash-language-server") => new(ReadinessSignal::ScriptScan, Refresh::NewVersion),
            _ => new(ReadinessSignal::ProgressOnly, Refresh::NewVersion),
        }
    }
}

impl Addresses {
    /// Returns `uri`, which has the usual spelling, in this one.
    pub fn spell(self, uri: &str) -> Option<String> {
        if self == Self::Usual {
            return None;
        }
        let rest = uri.strip_prefix("file:///")?;
        let drive = rest.chars().next().filter(char::is_ascii_alphabetic)?;
        let rest = rest[1..]
            .strip_prefix("%3A")
            .or_else(|| rest[1..].strip_prefix("%3a"))
            .or_else(|| rest[1..].strip_prefix(':'))
            .filter(|rest| rest.is_empty() || rest.starts_with('/'))?;
        Some(match self {
            Self::LargeDrive => format!("file:///{}%3A{rest}", drive.to_ascii_uppercase()),
            Self::SmallDriveEscaped => format!("file:///{}%3A{rest}", drive.to_ascii_lowercase()),
            _ => format!("file:///{}:{rest}", drive.to_ascii_lowercase()),
        })
    }

    /// Spells all addresses of files in a message in this way. They are found by the names of the
    /// members, so that a text that looks like one stays as it is.
    pub fn respell(self, message: &mut serde_json::Value) {
        if self == Self::Usual || !cfg!(windows) {
            return;
        }
        match message {
            serde_json::Value::Object(members) => {
                for (name, value) in members.iter_mut() {
                    let is_address = name == "uri" || name.ends_with("Uri");
                    match value {
                        serde_json::Value::String(uri) if is_address => {
                            if let Some(spelled) = self.spell(uri) {
                                *uri = spelled;
                            }
                        }
                        _ => self.respell(value),
                    }
                }
            }
            serde_json::Value::Array(items) => {
                for item in items {
                    self.respell(item);
                }
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::registry::preset_by_id;

    #[test]
    fn addresses_are_spelled_as_the_server_wants_them() {
        for uri in [
            "file:///c%3A/dir/a%20b.luau",
            "file:///C:/dir/a%20b.luau",
            "file:///c:/dir/a%20b.luau",
        ] {
            assert_eq!(
                Addresses::SmallDrive.spell(uri).as_deref(),
                Some("file:///c:/dir/a%20b.luau")
            );
            assert_eq!(
                Addresses::LargeDrive.spell(uri).as_deref(),
                Some("file:///C%3A/dir/a%20b.luau")
            );
            assert_eq!(
                Addresses::SmallDriveEscaped.spell(uri).as_deref(),
                Some("file:///c%3A/dir/a%20b.luau")
            );
            assert_eq!(Addresses::Usual.spell(uri), None);
        }
        for uri in ["file:///home/a.luau", "file://server/share/a", "untitled:a"] {
            assert_eq!(Addresses::SmallDrive.spell(uri), None, "{uri}");
        }
    }

    #[cfg(windows)]
    #[test]
    fn only_addresses_in_a_message_are_respelled() {
        let mut message = serde_json::json!({
            "method": "textDocument/didOpen",
            "params": {
                "textDocument": { "uri": "file:///c%3A/a.rb", "text": "file:///c%3A/a.rb" },
                "files": [{ "oldUri": "file:///c%3A/a.rb", "newUri": "file:///c%3A/b.rb" }]
            }
        });
        Addresses::LargeDrive.respell(&mut message);
        let params = &message["params"];
        assert_eq!(params["textDocument"]["uri"], "file:///C%3A/a.rb");
        assert_eq!(params["textDocument"]["text"], "file:///c%3A/a.rb");
        assert_eq!(params["files"][0]["oldUri"], "file:///C%3A/a.rb");
        assert_eq!(params["files"][0]["newUri"], "file:///C%3A/b.rb");
    }

    #[test]
    fn profiles_belong_to_presets() {
        for id in [
            "dart",
            "phpantom",
            "svelte-language-server",
            "lua-language-server",
            "luau-lsp",
            "ruby-lsp",
            "sorbet",
            "sourcekit-lsp",
            "expert",
            "metals",
            "zls",
            "powershell-editor-services",
            "bash-language-server",
        ] {
            assert!(preset_by_id(id).is_some(), "{id}");
            assert!(Profile::for_preset(Some(id)).needs_range, "{id}");
        }
        // Nothing may be taken for granted about a server that the user has added.
        let unknown = Profile::for_preset(None);
        assert_eq!(unknown.signal, ReadinessSignal::ProgressOnly);
        assert_eq!(unknown.refresh, Refresh::NewVersion);
    }
}
