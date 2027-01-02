//! Finds where something is defined by its name alone, and shows its code.
//!
//! The text of all files tells which of them may define it, and the language servers which do. That
//! works the same for every language, and does not need a server that has read the whole project.

use std::cmp::Reverse;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::Serialize;
use tokio::task::spawn_blocking;
use tokio::time::Instant;

use crate::daemon::files::read_source_text;
use crate::daemon::root::Language;
use crate::error::{CallwakeError, Result};
use crate::lsp::fuzzy::{strongest_mention, Mention};
use crate::lsp::masking::mask_non_code;
use crate::tools::outline::{format_lines, render_symbol, symbols_of_all, OutlineSymbol, Word};
use crate::tools::path_filter::is_production_path;
use crate::tools::sources::read_source_files;
use crate::tools::{
    confine_to_current_workspace, finish_report, format_path_display, SourceLines, ToolBackend,
};

/// Files that are looked at with a language server, the most promising first.
const MAX_FILES: usize = 16;

/// Time after which no further files are looked at, so that the answer arrives within the minute
/// that MCP clients commonly allow for a call.
const TIME_LIMIT: Duration = Duration::from_secs(40);

/// Definitions listed in a report.
const MAX_LISTED: usize = 20;

/// Equally relevant definitions, such as overloads, whose code is shown.
const MAX_WITH_CODE: usize = 3;

/// Members listed of a type that is too long to be shown.
const MAX_MEMBERS: usize = 60;

/// Lines of code shown unless a request asks for another number.
pub const DEFAULT_LINES: usize = 80;

/// Other names suggested if there is none like the requested one.
const MAX_SIMILAR: usize = 10;

const MAX_LINE_CHARS: usize = 100;

/// A place that defines the requested name.
#[derive(Debug, Clone, Serialize)]
pub struct Definition {
    pub path: String,
    pub kind: String,
    /// The class or module that it is in.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub container: Option<String>,
    /// 1-based.
    pub start_line: u32,
    /// 1-based and included.
    pub end_line: u32,
    /// The line with the name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub signature: Option<String>,
    /// Only for the most relevant ones. A long type has a list of its members instead.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
    #[serde(skip)]
    rank: Rank,
    #[serde(skip)]
    file: PathBuf,
    /// What is defined in it.
    #[serde(skip)]
    members: Vec<OutlineSymbol>,
}

/// The lowest one is what somebody most likely wants to see.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct Rank {
    /// Within a function, so that nothing else can use it.
    is_local: bool,
    /// In a test or an example.
    is_secondary: bool,
    /// Neither a type nor a function with its code, but a constant, for example.
    is_minor: bool,
}

/// Result of `find`.
#[derive(Debug, Default, Serialize)]
pub struct FindSummary {
    pub name: String,
    /// The most relevant first.
    pub definitions: Vec<Definition>,
    /// Definitions that are not listed: variables within functions, or too many.
    pub omitted: usize,
    /// Files that mention the name in their code.
    pub files: usize,
    /// Names that contain the requested one, if there is no definition.
    pub similar: Vec<String>,
    /// Why there may be more.
    pub notes: Vec<String>,
    /// A server had not loaded its project yet.
    pub indexing: bool,
}

impl FindSummary {
    /// Returns the file with the most relevant definition.
    pub fn first_file(&self) -> Option<&Path> {
        Some(self.definitions.first()?.file.as_path())
    }
}

/// A file that mentions the name.
struct Candidate {
    file: PathBuf,
    mention: Mention,
    /// Zero-based.
    line: u32,
    is_secondary: bool,
}

/// Finds the definitions of `name` in the directory or file `path`, by default in the whole
/// workspace. Shows at most `lines` lines of code.
pub async fn execute_find(
    backend: &ToolBackend,
    name: &str,
    path: Option<&Path>,
    lines: usize,
) -> Result<FindSummary> {
    let (container, word) = split_name(name);
    if !is_name(word) {
        return Err(CallwakeError::Protocol(format!("'{name}' is not a name")));
    }
    let (current, root) = confine_to_current_workspace(path.unwrap_or(Path::new(".")))?;
    let scope = if path.is_some() {
        current
    } else {
        root.clone()
    };
    let candidates = {
        let (scope, root, word) = (scope.clone(), root.clone(), word.to_string());
        spawn_blocking(move || candidates(&scope, &root, &word))
    };
    let (candidates, truncated) = candidates.await.map_err(std::io::Error::from)?;
    let in_code = candidates
        .iter()
        .filter(|file| file.mention > Mention::Text);
    let mut search = Search {
        backend,
        root: &root,
        container,
        word,
        deadline: Instant::now() + TIME_LIMIT,
        source: SourceLines::new(&root),
        unconfirmed: Vec::new(),
        summary: FindSummary {
            name: name.to_string(),
            files: in_code.count(),
            ..FindSummary::default()
        },
    };
    // Where it only seems to be used, it is only worth a look if nothing else was found.
    for mention in [Mention::Definition, Mention::Use] {
        let files = candidates.iter().filter(|file| file.mention == mention);
        search.look_at(files.collect()).await;
        if !search.summary.definitions.is_empty() {
            break;
        }
    }
    let mut summary = search.finish(lines);
    if truncated {
        let note = "there are too many files to look at all of them, name a directory";
        summary.notes.push(note.to_string());
    }
    if summary.definitions.is_empty() {
        let word = word.to_lowercase();
        let similar = spawn_blocking(move || similar_names(&scope, &root, &word));
        summary.similar = similar.await.map_err(std::io::Error::from)?;
    }
    Ok(summary)
}

/// Returns true if `name` can be a name in some language: `total`, `valid?`, `Get-Total`.
fn is_name(name: &str) -> bool {
    let is_part = |c: char| c.is_alphanumeric() || matches!(c, '_' | '$' | '~' | '-' | '@');
    let name = name.strip_suffix(['?', '!']).unwrap_or(name);
    !name.is_empty() && name.chars().all(is_part)
}

/// Splits `Cart.total` and `Cart::total` into what the name is in and the name itself.
fn split_name(name: &str) -> (Option<&str>, &str) {
    let name = name.trim().trim_end_matches("()");
    let Some(at) = name.rfind(['.', ':', '#']) else {
        return (None, name);
    };
    let around = name[..at].trim_end_matches(':');
    let container = around.rsplit(['.', ':', '#']).next();
    (container.filter(|name| !name.is_empty()), &name[at + 1..])
}

/// Returns the files in `scope` that mention `word`, the most promising first, and whether there are
/// too many files to look at all of them.
fn candidates(scope: &Path, root: &Path, word: &str) -> (Vec<Candidate>, bool) {
    let look = |path: &Path, text: String| {
        let language = Language::from_path(path).ok()?;
        let (mention, line) = strongest_mention(&text, word, language)?;
        Some(Candidate {
            file: path.to_path_buf(),
            mention,
            line,
            is_secondary: !is_production_path(&format_path_display(path, Some(root))),
        })
    };
    if scope.is_file() {
        let text = read_source_text(scope).unwrap_or_default();
        return (look(scope, text).into_iter().collect(), false);
    }
    let (found, files) = read_source_files(scope, root, look);
    let mut files: Vec<Candidate> = files.into_iter().flatten().collect();
    // Stable, so that they stay ordered by their path.
    files.sort_by_key(|file| (Reverse(file.mention), file.is_secondary));
    (files, found.truncated)
}

/// Returns the most frequent names that contain `word` or nearly are it, except for the case.
fn similar_names(scope: &Path, root: &Path, word: &str) -> Vec<String> {
    let names = |path: &Path, text: String| {
        let mut names: HashMap<String, usize> = HashMap::new();
        if let Ok(language) = Language::from_path(path) {
            let code = mask_non_code(&text, language);
            let more = match language {
                Language::PowerShell | Language::Bash => "-",
                Language::Ruby | Language::Elixir => "?!",
                _ => "",
            };
            let is_part =
                |c: char| c.is_alphanumeric() || matches!(c, '_' | '$') || more.contains(c);
            for name in code.split(|c| !is_part(c)) {
                if is_similar(&name.to_lowercase(), word) {
                    *names.entry(name.to_string()).or_default() += 1;
                }
            }
        }
        names
    };
    let files = if scope.is_file() {
        vec![names(scope, read_source_text(scope).unwrap_or_default())]
    } else {
        read_source_files(scope, root, names).1
    };
    let mut total: HashMap<String, usize> = HashMap::new();
    for (name, count) in files.into_iter().flatten() {
        *total.entry(name).or_default() += count;
    }
    let mut names: Vec<(String, usize)> = total.into_iter().collect();
    names.sort_by(|(a, a_count), (b, b_count)| (b_count, a).cmp(&(a_count, b)));
    names.truncate(MAX_SIMILAR);
    names.into_iter().map(|(name, _)| name).collect()
}

/// Returns true if `name` contains `word`, or is `word` with a typing error. Both are in lower case.
fn is_similar(name: &str, word: &str) -> bool {
    let (name_chars, word_chars): (Vec<char>, Vec<char>) =
        (name.chars().collect(), word.chars().collect());
    let allowed = match word_chars.len() {
        0..=3 => 0,
        4..=7 => 1,
        _ => 2,
    };
    if name.is_empty() || name_chars.len().abs_diff(word_chars.len()) > allowed {
        return name_chars.len() > word_chars.len() && name.contains(word);
    }
    // The number of characters to add, remove or change.
    let mut row: Vec<usize> = (0..=word_chars.len()).collect();
    for (i, a) in name_chars.iter().enumerate() {
        let mut diagonal = row[0];
        row[0] = i + 1;
        for (j, b) in word_chars.iter().enumerate() {
            let changed = diagonal + usize::from(a != b);
            diagonal = row[j + 1];
            row[j + 1] = changed.min(diagonal + 1).min(row[j] + 1);
        }
    }
    row[word_chars.len()] <= allowed || name.contains(word)
}

/// A search for one name.
struct Search<'a> {
    backend: &'a ToolBackend,
    root: &'a Path,
    container: Option<&'a str>,
    word: &'a str,
    deadline: Instant,
    source: SourceLines,
    /// Places that look like definitions, in files that no server has confirmed them for.
    unconfirmed: Vec<Definition>,
    summary: FindSummary,
}

impl Search<'_> {
    async fn look_at(&mut self, files: Vec<&Candidate>) {
        let count = files.len().min(MAX_FILES);
        let paths: Vec<PathBuf> = files[..count].iter().map(|f| f.file.clone()).collect();
        let answers = symbols_of_all(self.backend, &paths, self.root, self.deadline).await;
        let mut unanswered = files.len() - count;
        for (candidate, answer) in files.iter().zip(answers) {
            match answer {
                Some(Ok((symbols, indexing))) => {
                    self.summary.indexing |= indexing;
                    self.add_symbols(candidate, &symbols);
                }
                Some(Err(err)) => {
                    let note = err.user_message();
                    if !self.summary.notes.contains(&note) {
                        self.summary.notes.push(note);
                    }
                }
                None => unanswered += 1,
            }
            if candidate.mention == Mention::Definition {
                let line = candidate.line + 1;
                let symbol = OutlineSymbol {
                    word: Word::default(),
                    name: self.word.to_string(),
                    kind: "text".to_string(),
                    detail: None,
                    start_line: line,
                    end_line: line,
                    name_line: line,
                    children: Vec::new(),
                };
                let definition = self.definition(candidate, &symbol, &[]);
                self.unconfirmed.push(definition);
            }
        }
        if unanswered > 0 {
            self.summary.notes.push(format!(
                "{unanswered} more files that mention it were not looked at, name a directory"
            ));
        }
    }

    fn add_symbols(&mut self, candidate: &Candidate, symbols: &[OutlineSymbol]) {
        for symbol in symbols {
            symbol.walk(&mut Vec::new(), &mut |symbol, around| {
                let is_in = |name: &str| around.iter().any(|symbol| symbol.bare_name() == name);
                // Methods of Rust and Go are not within their type.
                let is_part = |name: &str| {
                    let mut names = around.iter().chain([&symbol]).map(|symbol| &symbol.name);
                    names.any(|full| contains_word(full, name))
                };
                let container = self.container;
                // `log::info` is one name in scripts for Bash.
                if (symbol.bare_name() == self.word || symbol.bare_name() == self.summary.name)
                    && container.is_none_or(|name| is_in(name) || is_part(name))
                {
                    let definition = self.definition(candidate, symbol, around);
                    self.summary.definitions.push(definition);
                }
            });
        }
    }

    fn definition(
        &mut self,
        candidate: &Candidate,
        symbol: &OutlineSymbol,
        around: &[&OutlineSymbol],
    ) -> Definition {
        let cwd = std::env::current_dir().ok();
        let has_code = symbol.end_line > symbol.start_line;
        Definition {
            path: format_path_display(&candidate.file, cwd.as_deref()),
            kind: symbol.kind.clone(),
            container: around.last().map(|symbol| symbol.name.clone()),
            start_line: symbol.start_line,
            end_line: symbol.end_line,
            signature: self.source.read_line_snippet(
                &candidate.file,
                symbol.name_line - 1,
                MAX_LINE_CHARS,
            ),
            code: None,
            rank: Rank {
                is_local: around.iter().any(|symbol| symbol.is_function()),
                is_secondary: candidate.is_secondary,
                is_minor: symbol.kind == "ctor" || !(symbol.is_container() || has_code),
            },
            file: candidate.file.clone(),
            members: symbol.children.clone(),
        }
    }

    /// Orders what was found, and adds the code of the most relevant definitions.
    fn finish(mut self, lines: usize) -> FindSummary {
        let found = &mut self.summary.definitions;
        if found.is_empty() {
            // Servers do not list everything, for example no variables in functions of Java.
            found.append(&mut self.unconfirmed);
        }
        let total = found.len();
        if found.iter().any(|definition| !definition.rank.is_local) {
            found.retain(|definition| !definition.rank.is_local);
        }
        found.sort_by(|a, b| {
            let key = |d: &Definition| (d.rank, d.path.clone(), d.start_line);
            key(a).cmp(&key(b))
        });
        // Several servers may know the same file.
        found.dedup_by(|a, b| a.path == b.path && a.start_line == b.start_line);
        found.truncate(MAX_LISTED);
        self.summary.omitted = total - found.len();

        let best = found.first().map(|definition| definition.rank);
        let count = found.iter().filter(|d| Some(d.rank) == best).count();
        if count <= MAX_WITH_CODE {
            let mut left = lines;
            for definition in &mut found[..count] {
                definition.add_code(&mut self.source, &mut left);
            }
        }
        self.summary
    }
}

impl Definition {
    /// Adds the code, of which `left` lines may still be shown.
    fn add_code(&mut self, source: &mut SourceLines, left: &mut usize) {
        let (start, end) = (self.start_line as usize - 1, self.end_line as usize);
        let lines = source.lines(&self.file);
        let end = end.min(lines.len());
        if start >= end || *left == 0 {
            return;
        }
        if end - start > *left && !self.members.is_empty() {
            let mut members = Vec::new();
            for member in &self.members {
                render_symbol(member, 1, &mut members);
            }
            let hidden = members.len().saturating_sub(MAX_MEMBERS);
            members.truncate(MAX_MEMBERS);
            if hidden > 0 {
                members.push(format!("  ...and {hidden} more"));
            }
            *left = left.saturating_sub(members.len());
            self.code = Some(members.join("\n"));
            return;
        }
        let shown = (end - start).min(*left);
        *left -= shown;
        let mut code = lines[start..start + shown].join("\n");
        let hidden = end - start - shown;
        if hidden > 0 {
            code.push_str(&format!("\n...and {hidden} more lines"));
        }
        self.code = Some(code);
    }
}

/// Returns true if `text` contains `word` and not only a longer one.
fn contains_word(text: &str, word: &str) -> bool {
    let is_part = |c: char| c.is_alphanumeric() || matches!(c, '_' | '$');
    text.split(|c| !is_part(c)).any(|part| part == word)
}

/// Formats a compact report: the definitions, and the code of the best ones.
pub fn format_find_text(summary: &FindSummary) -> String {
    let mut lines = Vec::new();
    for definition in &summary.definitions {
        let what = match definition.kind.as_str() {
            "text" => "looks like a definition".to_string(),
            kind => kind.to_string(),
        };
        let container = definition.container.as_ref();
        let container = container.map(|name| format!(" in {name}"));
        let mut line = format!(
            "{}:{}  {what}{}",
            definition.path,
            format_lines(definition.start_line, definition.end_line),
            container.unwrap_or_default()
        );
        match (&definition.code, &definition.signature) {
            (Some(code), _) => {
                line.push('\n');
                line.push_str(code);
            }
            (None, Some(signature)) => {
                line.push_str("  ");
                line.push_str(signature);
            }
            (None, None) => {}
        }
        lines.push(line);
    }
    if summary.definitions.is_empty() {
        let used = match summary.files {
            0 => String::new(),
            1 => ", but 1 file uses it".to_string(),
            files => format!(", but {files} files use it"),
        };
        lines.push(format!("No definition of '{}' found{used}.", summary.name));
        if !summary.similar.is_empty() {
            lines.push(format!("Similar names: {}", summary.similar.join(", ")));
        }
    }
    if summary.omitted > 0 {
        lines.push(format!("...and {} less relevant", summary.omitted));
    }
    lines.extend(summary.notes.iter().map(|note| format!("Note: {note}")));
    finish_report(lines, summary.indexing)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn names_may_come_with_what_they_are_in() {
        for (name, expected) in [
            ("total", (None, "total")),
            ("total()", (None, "total")),
            ("Cart.total", (Some("Cart"), "total")),
            ("shop::Cart::total", (Some("Cart"), "total")),
            ("Cart#total", (Some("Cart"), "total")),
            (".total", (None, "total")),
            ("Get-Total", (None, "Get-Total")),
            ("Cart.valid?", (Some("Cart"), "valid?")),
        ] {
            assert_eq!(split_name(name), expected);
        }
        assert!(is_name("$_total1") && is_name("Get-Total") && is_name("valid?"));
        assert!(!is_name("") && !is_name("a b") && !is_name("a(b"));
    }

    #[test]
    fn typing_errors_are_similar() {
        for (name, word, expected) in [
            ("summarize", "sumarize", true),
            ("summarize_all", "summarize", true),
            ("sumarize", "summarize", true),
            ("get", "set", false),
            ("total", "totel", true),
            ("total", "tobel", false),
            ("", "a", false),
        ] {
            assert_eq!(is_similar(name, word), expected, "{name} {word}");
        }
    }

    #[test]
    fn files_that_define_a_name_come_first() {
        let tmp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        fs::create_dir(root.join("tests")).unwrap();
        for (name, text) in [
            ("a.py", "from c import total\ntotal()\n"),
            ("b.py", "# total\n"),
            ("c.py", "\ndef total():\n    pass\n"),
            ("d.py", "subtotal = 1\n"),
            ("tests/test_a.py", "def total():\n    pass\n"),
        ] {
            fs::write(root.join(name), text).unwrap();
        }
        let (found, truncated) = candidates(&root, &root, "total");
        assert!(!truncated);
        let found: Vec<(String, Mention, u32)> = found
            .into_iter()
            .map(|file| {
                let path = format_path_display(&file.file, Some(&root));
                (path, file.mention, file.line)
            })
            .collect();
        let expected = [
            ("c.py", Mention::Definition, 1),
            ("tests/test_a.py", Mention::Definition, 0),
            ("a.py", Mention::Use, 0),
            ("b.py", Mention::Text, 0),
        ];
        assert_eq!(
            found,
            expected.map(|(path, m, line)| (path.to_string(), m, line))
        );

        let one = candidates(&root.join("c.py"), &root, "total").0;
        assert_eq!(one.len(), 1);
        assert_eq!(similar_names(&root, &root, "totals"), ["total"]);
        assert_eq!(similar_names(&root, &root, "tota"), ["total", "subtotal"]);
    }
}
