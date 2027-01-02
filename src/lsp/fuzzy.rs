use serde_json::Value;

use crate::daemon::root::Language;
use crate::lsp::encoding::{split_lines_crlf_safe, utf8_byte_col_to_utf16, Position};
use crate::lsp::masking::{is_script, mask_non_code};

/// Longest parameter list that is read to tell a method declaration from a call.
const MAX_SIGNATURE_LEN: usize = 8 * 1024;

/// Exact resolved location of an identifier within a text document.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SymbolMatch {
    /// Zero-based LSP line number.
    pub line: u32,
    /// Zero-based UTF-16 code-unit column.
    pub utf16_col: u32,
    /// Zero-based UTF-8 byte column within the line.
    pub byte_col: usize,
}

impl SymbolMatch {
    pub fn position(self) -> Position {
        Position {
            line: self.line,
            character: self.utf16_col,
        }
    }
}

/// Symbol found by [`resolve_symbol`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedSymbol {
    /// Name as written in the document, which may differ in case from the requested one.
    pub name: String,
    pub at: SymbolMatch,
}

/// One occurrence of an identifier in a document.
#[derive(Debug, Clone, Copy)]
struct Occurrence {
    at: SymbolMatch,
    /// Neither in a comment nor in a string.
    in_code: bool,
    is_declaration: bool,
}

/// Finds out which identifier of a document `symbol` stands for.
///
/// `document_symbols` is the response of the language server to
/// `textDocument/documentSymbol`, or null. In order of preference, this returns
///
/// 1. the occurrence in the line `line_hint` (zero-based), because it was asked for explicitly,
/// 2. a symbol of the server with exactly this name,
/// 3. a symbol of the server whose qualified name ends with it, such as `(*Router).Match`,
/// 4. any other occurrence in the code, see [`locate_symbol`],
/// 5. a symbol of the server that only differs in case.
///
/// Among several symbols of the server, the one nearest to `line_hint` wins, or else the
/// outermost one.
pub fn resolve_symbol(
    content: &str,
    symbol: &str,
    line_hint: Option<u32>,
    language: Language,
    document_symbols: &Value,
) -> Option<ResolvedSymbol> {
    if symbol.is_empty() {
        return None;
    }
    let source = Source::new(content, language);
    let occurrences = source.occurrences(symbol);
    let found = |at: SymbolMatch| {
        Some(ResolvedSymbol {
            name: symbol.to_string(),
            at,
        })
    };
    let mut declared = Vec::new();
    collect_declared(document_symbols, 0, &mut declared);

    let exact = nearest_declared(&declared, line_hint, |declared| {
        (declared.name == symbol).then_some(occurrences.as_slice())
    });
    if let Some(hint) = line_hint {
        let hinted = exact.filter(|at| at.line == hint).or_else(|| {
            let in_line = occurrences.iter().filter(|o| o.at.line == hint);
            best_occurrence(in_line, line_hint)
        });
        if let Some(at) = hinted {
            return found(at);
        }
    }
    if let Some(at) = exact {
        return found(at);
    }
    let qualified = nearest_declared(&declared, line_hint, |declared| {
        let start = declared.name.len().checked_sub(symbol.len())?;
        let is_suffix = declared.name.ends_with(symbol)
            && has_word_boundaries(declared.name, start, declared.name.len(), symbol, language);
        is_suffix.then_some(occurrences.as_slice())
    });
    if let Some(at) = qualified.or_else(|| best_occurrence(&occurrences, line_hint)) {
        return found(at);
    }

    let lowercase = symbol.to_lowercase();
    declared.retain(|declared| declared.name.to_lowercase() == lowercase);
    declared
        .iter()
        .filter_map(|symbol| {
            let occurrences = source.occurrences(symbol.name);
            let at = symbol.find_identifier(&occurrences)?;
            Some((symbol.rank(at, line_hint), symbol.name, at))
        })
        .min_by_key(|&(rank, ..)| rank)
        .map(|(_, name, at)| ResolvedSymbol {
            name: name.to_string(),
            at,
        })
}

/// Locates `symbol` inside the code of `content` using identifier word-boundary matching and
/// optional zero-based `line_hint` proximity ranking. Comments and strings are skipped.
///
/// - When `line_hint` is `Some(hint)`, selects the occurrence nearest to `hint`
///   (breaking ties by preferring declaration-like lines, then earliest position).
/// - When `line_hint` is `None`, prefers declaration-like lines first, then earliest occurrence.
pub fn locate_symbol(
    content: &str,
    symbol: &str,
    line_hint: Option<u32>,
    language: Language,
) -> Option<SymbolMatch> {
    let occurrences = Source::new(content, language).occurrences(symbol);
    best_occurrence(&occurrences, line_hint)
}

/// Returns whether `symbol` occurs anywhere in `content`, regardless of case and context.
/// If not, there is no need to ask a language server for it.
pub fn is_mentioned(content: &str, symbol: &str) -> bool {
    !symbol.is_empty()
        && (content.contains(symbol) || content.to_lowercase().contains(&symbol.to_lowercase()))
}

/// How a document mentions an identifier, in ascending order of how much it says.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Mention {
    /// Only in comments or strings.
    Text,
    /// It is used in the code.
    Use,
    /// It looks like the code defines it.
    Definition,
}

/// Returns how `content` mentions `symbol` at most, and the zero-based line of the first place that
/// does so. Unlike a server, this only looks at the words around it.
pub fn strongest_mention(
    content: &str,
    symbol: &str,
    language: Language,
) -> Option<(Mention, u32)> {
    if !content.contains(symbol) {
        return None;
    }
    let source = Source::new(content, language);
    let code: Vec<&str> = source.code.split('\n').collect();
    let mentions = source.occurrences(symbol).into_iter().map(|occurrence| {
        let at = occurrence.at;
        let line = code.get(at.line as usize).copied().unwrap_or_default();
        let is_function = || {
            let end = at.byte_col + symbol.len();
            looks_like_typed_function(line, at.byte_col, end, language)
        };
        let mention = if !occurrence.in_code {
            Mention::Text
        } else if occurrence.is_declaration || is_function() {
            Mention::Definition
        } else {
            Mention::Use
        };
        (mention, at.line)
    });
    mentions.min_by_key(|(mention, line)| (std::cmp::Reverse(*mention), *line))
}

/// Words that can stand where the heuristics expect a name.
const KEYWORDS: &[&str] = &[
    "abstract",
    "async",
    "await",
    "case",
    "catch",
    "class",
    "const",
    "constexpr",
    "def",
    "default",
    "do",
    "else",
    "enum",
    "export",
    "extends",
    "extern",
    "final",
    "fn",
    "for",
    "func",
    "function",
    "get",
    "if",
    "impl",
    "import",
    "inline",
    "interface",
    "let",
    "match",
    "mod",
    "mut",
    "new",
    "operator",
    "override",
    "private",
    "protected",
    "pub",
    "public",
    "readonly",
    "return",
    "set",
    "static",
    "struct",
    "super",
    "switch",
    "synchronized",
    "this",
    "throw",
    "throws",
    "trait",
    "try",
    "type",
    "typedef",
    "typename",
    "union",
    "unsafe",
    "using",
    "var",
    "virtual",
    "void",
    "volatile",
    "while",
    "with",
    "yield",
];

/// Returns the names that `content` seems to define, with their zero-based lines. Unlike a server,
/// this also works for a part of a file.
pub fn defined_names(content: &str, language: Language) -> Vec<(String, u32)> {
    let code = mask_non_code(content, language);
    let mut names = Vec::new();
    let mut line_start = 0;
    for (index, line) in (0u32..).zip(code.split('\n')) {
        for (start, name) in names_in(line, language) {
            let end = start + name.len();
            if name.starts_with(|c: char| c.is_ascii_digit()) || KEYWORDS.contains(&name) {
                continue;
            }
            if looks_defined(&code, line_start, line, start, end, language)
                || looks_like_typed_function(line, start, end, language)
            {
                names.push((name.to_string(), index));
            }
        }
        line_start += line.len() + 1;
    }
    names
}

/// Returns the names in `line`, as [`defined_names`] would spell them, with where they start.
pub fn names_in(line: &str, language: Language) -> impl Iterator<Item = (usize, &str)> {
    let mut rest = 0;
    std::iter::from_fn(move || {
        let start = line[rest..].find(|c| is_name_char(c, language))? + rest;
        let end = name_end(line, start, language);
        rest = end;
        Some((start, &line[start..end]))
    })
}

/// Returns true if the name at `start..end` of `line`, which starts at `line_start` of the masked
/// `code`, looks like it is defined there.
fn looks_defined(
    code: &str,
    line_start: usize,
    line: &str,
    start: usize,
    end: usize,
    language: Language,
) -> bool {
    if !uses_common_keywords(language) {
        return is_defined_at(line, start, end, language);
    }
    looks_like_declaration(line, start)
        || (is_script(language) && looks_like_member(code, line_start + start, line_start + end))
}

/// Returns true if [`looks_like_declaration`] is made for `language`.
fn uses_common_keywords(language: Language) -> bool {
    matches!(
        language,
        Language::TypeScript
            | Language::JavaScript
            | Language::Vue
            | Language::Svelte
            | Language::Python
            | Language::Rust
            | Language::Go
            | Language::Java
            | Language::Kotlin
            | Language::CSharp
            | Language::C
            | Language::Cpp
    )
}

/// Returns the end of the name that starts at `start` of `line`.
fn name_end(line: &str, start: usize, language: Language) -> usize {
    let rest = &line[start..];
    let mut end = rest
        .find(|c| !is_name_char(c, language))
        .unwrap_or(rest.len());
    match language {
        // `empty?` and `save!`, but not `a != b`.
        Language::Ruby | Language::Elixir => {
            let has_mark = rest[end..].starts_with(['?', '!']) && end > 0;
            let after = rest.get(end + 1..).unwrap_or_default();
            if has_mark && !after.starts_with(['=', '~', '?', '!']) {
                end += 1;
            }
        }
        // `Get-Cart`, but not `$a -b`.
        Language::PowerShell | Language::Bash => {
            while let Some(more) = rest[end..].strip_prefix('-') {
                let part = more.find(|c| !is_name_char(c, language));
                let part = part.unwrap_or(more.len());
                if part == 0 || end == 0 {
                    break;
                }
                end += 1 + part;
            }
        }
        _ => {}
    }
    start + end
}

/// Returns true if `c` can be a part of any name in `language`.
fn is_name_char(c: char, language: Language) -> bool {
    match language {
        // It comes before the name of a variable, or stands for something else.
        Language::Php
        | Language::PowerShell
        | Language::Bash
        | Language::Ruby
        | Language::Elixir
        | Language::Lua
        | Language::Luau
        | Language::Zig
        | Language::Swift => c.is_alphanumeric() || c == '_',
        _ => is_ident_char(c),
    }
}

/// Returns true if the name at `start..end` of `line` is defined there, as far as the words around
/// it tell. This is for languages that [`looks_like_declaration`] does not know.
fn is_defined_at(line: &str, start: usize, end: usize, language: Language) -> bool {
    let is_name = |c: char| is_name_char(c, language);
    let (before, name, after) = (&line[..start], &line[start..end], &line[end..]);
    let after = after.trim_start();
    let indented = before.trim_start();
    // `total` belongs to something in `function Cart.total()` and `def self.total`.
    let owner = before.trim_end_matches(|c| is_name(c) || ".:".contains(c));
    let has_owner = before.ends_with(['.', ':']);
    let prefix = if has_owner { owner } else { before };
    let prefix = prefix.trim_end();
    let word = prefix.rsplit(|c| !is_name(c)).next().unwrap_or_default();
    let is_after = |words: &[&str]| words.contains(&word);
    let is_assigned = after.starts_with('=') && !after.starts_with("==");
    match language {
        Language::Dart => {
            const MODIFIERS: &[&str] = &["final", "const", "late", "static", "external"];
            is_after(&[
                "class",
                "enum",
                "mixin",
                "extension",
                "typedef",
                "type",
                "get",
                "set",
                "var",
            ]) || (is_after(MODIFIERS) && !is_type_of_next(&line[start..]) && is_assigned)
                // The type may be in front of it.
                || (MODIFIERS.iter().any(|word| indented.starts_with(&format!("{word} ")))
                    && !before.contains(['=', '('])
                    && (is_assigned || after.starts_with(';')))
                || looks_like_typed_function(line, start, end, language)
        }
        Language::Php => {
            // A property, whose type may be in front of it.
            let modifier = indented.split_whitespace().next().unwrap_or_default();
            let is_property = before.ends_with('$')
                && [
                    "public",
                    "protected",
                    "private",
                    "var",
                    "static",
                    "readonly",
                ]
                .contains(&modifier)
                && !before.contains(['(', '=']);
            is_property
                || is_after(&["function", "class", "interface", "trait", "enum", "const"])
                || (word.is_empty() && prefix.ends_with("function &"))
        }
        Language::Lua | Language::Luau => {
            let is_function = after
                .strip_prefix('=')
                .is_some_and(|value| value.trim_start().starts_with("function"));
            is_after(&["function"])
                || (!has_owner && is_after(&["local", "type"]))
                || (is_assigned && (is_function || (before.is_empty() || owner.is_empty())))
        }
        Language::Elixir => {
            // Only the last part of `Shop.Cart` is new.
            let is_part = line[end..].starts_with('.');
            (!is_part
                && is_after(&[
                    "def",
                    "defp",
                    "defmacro",
                    "defmacrop",
                    "defguard",
                    "defguardp",
                    "defdelegate",
                    "defmodule",
                    "defprotocol",
                    "defexception",
                ]))
                || (!has_owner
                    && ["@type", "@typep", "@opaque", "@callback", "@macrocallback"]
                        .iter()
                        .any(|kind| indented.trim_end() == *kind))
        }
        Language::Swift => is_after(&[
            "func",
            "class",
            "struct",
            "enum",
            "protocol",
            "extension",
            "actor",
            "let",
            "var",
            "case",
            "typealias",
            "associatedtype",
            "macro",
        ]),
        Language::Zig => {
            // `*const Cart` and `[]const u8` are types.
            let is_type = prefix
                .strip_suffix("const")
                .is_some_and(|rest| rest.ends_with(['*', ']', ':']));
            is_after(&["fn", "const", "var"]) && !is_type
        }
        Language::Scala => is_after(&[
            "def", "class", "object", "trait", "enum", "val", "var", "type", "given",
        ]),
        Language::Ruby => {
            let first = indented.split([' ', '(']).next().unwrap_or_default();
            let is_symbol = before.ends_with(':') && !before.ends_with("::");
            let makes_methods = first.starts_with("attr_")
                || ["scope", "define_method", "alias_method", "delegate"].contains(&first);
            (is_symbol && makes_methods)
                || is_after(&["def", "class", "module"])
                || (indented.is_empty() && is_assigned && name.starts_with(char::is_uppercase))
        }
        Language::PowerShell => {
            let is_kind = |kind: &&str| word.eq_ignore_ascii_case(kind);
            let kinds = [
                "function",
                "filter",
                "workflow",
                "configuration",
                "class",
                "enum",
            ];
            let is_method = after.starts_with('(')
                && line.trim_end().ends_with('{')
                && (prefix.ends_with(']') || ["static", "hidden"].iter().any(&is_kind));
            kinds.iter().any(is_kind) || is_method || (is_assigned && matches!(owner, "$"))
        }
        Language::Bash => {
            let is_function = after
                .strip_prefix('(')
                .is_some_and(|rest| rest.trim_start().starts_with(')'));
            is_after(&[
                "function", "alias", "readonly", "export", "local", "declare",
            ]) || (indented.is_empty() && (is_function || line[end..].starts_with('=')))
        }
        Language::Custom(_) => {
            const KINDS: &[&str] = &[
                "def",
                "defn",
                "defun",
                "define",
                "defmacro",
                "fn",
                "fun",
                "func",
                "function",
                "sub",
                "subroutine",
                "proc",
                "procedure",
                "method",
                "class",
                "module",
                "package",
                "interface",
                "trait",
                "protocol",
                "type",
                "struct",
                "record",
                "data",
                "newtype",
                "enum",
                "object",
                "contract",
                "let",
                "var",
                "val",
                "const",
                "macro",
                "rule",
                "message",
                "service",
            ];
            let is_at_start = before.is_empty()
                && (after.starts_with(['(', ':']) || is_assigned || after.starts_with("<-"));
            is_after(KINDS) || is_at_start
        }
        _ => false,
    }
}

/// Returns true if the identifier at `start..end` of `line` comes after a type and before
/// parameters, like `total` in `static int total(Cart cart)`.
fn looks_like_typed_function(line: &str, start: usize, end: usize, language: Language) -> bool {
    /// They are followed by an expression and not by a name.
    const NO_TYPES: &[&str] = &[
        "return",
        "new",
        "else",
        "throw",
        "case",
        "do",
        "goto",
        "delete",
        "assert",
        "yield",
        "namespace",
        "is",
        "as",
        "in",
        "await",
        "when",
        "and",
        "or",
        "not",
        "using",
        "where",
        "const",
        "final",
        "static",
    ];
    let before = line[..start].trim_end();
    let after = line[end..].trim_start();
    if language == Language::Go {
        // `func (c *Cart) total(`
        return before.starts_with("func (") && before.ends_with(')');
    }
    if language == Language::Kotlin {
        // `fun Cart.total(`, `fun <T> total(` and `infix fun plus(`
        let head = before.trim_end_matches(['.', '?']).split("fun ").last();
        let is_receiver = |c: char| is_ident_char(c) || " <>,.?*:".contains(c);
        let is_function =
            before.contains("fun ") && head.is_some_and(|h| h.chars().all(is_receiver));
        return is_function && after.starts_with('(');
    }
    // The value of a short function, and not a generic type.
    if before.ends_with("=>") {
        return false;
    }
    let is_member = |after: &str| match language {
        // Properties and generic methods.
        Language::CSharp => after.starts_with(['(', '{', '<']) || after.starts_with("=>"),
        _ => after.starts_with('('),
    };
    if !matches!(
        language,
        Language::Java | Language::CSharp | Language::C | Language::Cpp | Language::Dart
    ) {
        return false;
    }
    // `Cart::total` belongs to a type as well.
    let before = before
        .strip_suffix("::")
        .map_or(before, |class| class.trim_end_matches(is_ident_char));
    let before = before.trim_end().trim_end_matches(['*', '&', ' ']);
    let word = before.rsplit(|c| !is_ident_char(c)).next();
    let is_type = before.ends_with(['>', ']'])
        || word.is_some_and(|word| !word.is_empty() && !NO_TYPES.contains(&word));
    is_type && is_member(after)
}

fn best_occurrence<'a>(
    occurrences: impl IntoIterator<Item = &'a Occurrence>,
    line_hint: Option<u32>,
) -> Option<SymbolMatch> {
    occurrences
        .into_iter()
        .filter(|occurrence| occurrence.in_code)
        .min_by_key(
            |Occurrence {
                 at, is_declaration, ..
             }| {
                let distance = line_hint.map_or(0, |hint| at.line.abs_diff(hint));
                (distance, !is_declaration, at.line, at.utf16_col)
            },
        )
        .map(|occurrence| occurrence.at)
}

/// Symbol reported by a language server.
struct DeclaredSymbol<'a> {
    name: &'a str,
    /// Nesting level.
    depth: usize,
    /// Range of the identifier, or of the whole declaration if the server tells no more.
    range: std::ops::Range<(u32, u32)>,
}

impl DeclaredSymbol<'_> {
    /// Returns the identifier among `occurrences`. There is none if the symbol only has a
    /// made-up name, like callbacks and default exports.
    fn find_identifier(&self, occurrences: &[Occurrence]) -> Option<SymbolMatch> {
        occurrences
            .iter()
            .filter(|o| self.range.contains(&(o.at.line, o.at.utf16_col)))
            .min_by_key(|o| (!o.in_code, !o.is_declaration, o.at.line, o.at.utf16_col))
            .map(|occurrence| occurrence.at)
    }

    fn rank(&self, at: SymbolMatch, line_hint: Option<u32>) -> (u32, usize, u32, u32) {
        let distance = line_hint.map_or(0, |hint| at.line.abs_diff(hint));
        (distance, self.depth, at.line, at.utf16_col)
    }
}

/// Returns the best position among the symbols for which `matching` returns occurrences.
fn nearest_declared<'a>(
    declared: &[DeclaredSymbol],
    line_hint: Option<u32>,
    matching: impl Fn(&DeclaredSymbol) -> Option<&'a [Occurrence]>,
) -> Option<SymbolMatch> {
    declared
        .iter()
        .filter_map(|symbol| {
            let at = symbol.find_identifier(matching(symbol)?)?;
            Some((symbol.rank(at, line_hint), at))
        })
        .min_by_key(|&(rank, _)| rank)
        .map(|(_, at)| at)
}

/// Flattens either hierarchical `DocumentSymbol[]` or flat `SymbolInformation[]`.
fn collect_declared<'a>(symbols: &'a Value, depth: usize, out: &mut Vec<DeclaredSymbol<'a>>) {
    let point = |range: &Value, end: &str| {
        let number = |name: &str| u32::try_from(range[end][name].as_u64()?).ok();
        Some((number("line")?, number("character")?))
    };
    for symbol in symbols.as_array().into_iter().flatten() {
        let range = ["/selectionRange", "/location/range", "/range"]
            .iter()
            .find_map(|path| symbol.pointer(path));
        if let (Some(name), Some(range)) = (symbol["name"].as_str(), range) {
            if let (Some(start), Some(end)) = (point(range, "start"), point(range, "end")) {
                out.push(DeclaredSymbol {
                    // Property names may be quoted.
                    name: name.trim_matches(['"', '\'', '`']),
                    depth,
                    range: start..end,
                });
            }
        }
        collect_declared(&symbol["children"], depth + 1, out);
    }
}

/// Document prepared for searching identifiers.
struct Source<'a> {
    lines: Vec<&'a str>,
    /// The document without comments and strings, with the same offsets.
    code: String,
    language: Language,
}

impl<'a> Source<'a> {
    fn new(content: &'a str, language: Language) -> Self {
        Self {
            lines: split_lines_crlf_safe(content),
            code: mask_non_code(content, language),
            language,
        }
    }

    /// Returns all occurrences of the identifier `symbol`, including those in comments.
    fn occurrences(&self, symbol: &str) -> Vec<Occurrence> {
        let mut found = Vec::new();
        if symbol.is_empty() {
            return found;
        }
        let mut line_start = 0;
        for ((idx, line), code_line) in self.lines.iter().enumerate().zip(self.code.split('\n')) {
            for (byte_col, _) in line.match_indices(symbol) {
                let end_col = byte_col + symbol.len();
                let in_code = code_line.get(byte_col..end_col) == Some(symbol);
                // In `"$name"`, what comes before the name is not a part of it.
                let around = if in_code { code_line } else { line };
                if !has_word_boundaries(around, byte_col, end_col, symbol, self.language) {
                    continue;
                }
                found.push(Occurrence {
                    at: SymbolMatch {
                        line: idx as u32,
                        utf16_col: utf8_byte_col_to_utf16(line, byte_col),
                        byte_col,
                    },
                    in_code,
                    is_declaration: in_code
                        && looks_defined(
                            &self.code,
                            line_start,
                            code_line,
                            byte_col,
                            end_col,
                            self.language,
                        ),
                });
            }
            line_start += code_line.len() + 1;
        }
        found
    }
}

fn has_word_boundaries(
    line: &str,
    start: usize,
    end: usize,
    symbol: &str,
    language: Language,
) -> bool {
    let is_name = |c: char| is_name_char(c, language);
    let (before, after) = (&line[..start], &line[end..]);
    // `Cart` is not a name in `Get-Cart`.
    let has_hyphens = matches!(language, Language::PowerShell | Language::Bash);
    if symbol.starts_with(is_name) {
        let is_part = before.ends_with(is_name)
            || (has_hyphens
                && before
                    .strip_suffix('-')
                    .is_some_and(|rest| rest.ends_with(is_name)));
        if is_part {
            return false;
        }
    }
    if symbol.ends_with(is_name) {
        let last = symbol.rfind(|c| !is_name(c)).map_or(0, |at| {
            at + symbol[at..].chars().next().map_or(0, char::len_utf8)
        });
        return !after.starts_with(is_name) && name_end(line, start + last, language) == end;
    }
    true
}

fn is_ident_char(ch: char) -> bool {
    ch.is_alphanumeric() || ch == '_' || ch == '$'
}

fn looks_like_declaration(line: &str, byte_col: usize) -> bool {
    // The `*` belongs to a generator function.
    let prefix = line[..byte_col].trim_end().trim_end_matches('*');
    const DECL_KEYWORDS: &[&str] = &[
        "fn",
        "struct",
        "enum",
        "trait",
        "type",
        "const",
        "static",
        "mod",
        "def",
        "class",
        "function",
        "interface",
        "let",
        "var",
        "func",
        "fun",
        "val",
        "object",
        "typealias",
        "record",
        "export",
        "async",
    ];

    let word = prefix
        .rsplit(|c: char| !c.is_alphanumeric() && c != '_')
        .next()
        .unwrap_or_default();
    // Not the lifetime in `&'static str`.
    if !DECL_KEYWORDS.contains(&word) || prefix.ends_with("'static") {
        return false;
    }
    // `static Cart total(` declares something else than `Cart`.
    !(matches!(word, "static" | "const" | "async") && is_type_of_next(&line[byte_col..]))
}

/// Returns true if `code` starts with a type and the name of what has it.
fn is_type_of_next(code: &str) -> bool {
    let mut rest = code.trim_start_matches(|c| is_ident_char(c) || c == '.');
    if rest.starts_with('<') {
        let mut depth = 0;
        let end = rest.find(|c| {
            depth += i32::from(c == '<') - i32::from(c == '>');
            depth == 0
        });
        rest = end.map_or("", |end| &rest[end + 1..]);
    }
    let name = rest.trim_start_matches(['[', ']', '?', '*', '&', ' ']);
    name.len() < rest.len() && name.starts_with(|c: char| c.is_alphabetic() || c == '_')
}

/// Returns true if the identifier at `start..end` of the masked TypeScript or JavaScript
/// `code` looks like a member declared by a class, interface or object literal:
///
/// - `match(path: string): Result` or `match(path) {`, where a call has neither a type nor a
///   body after its arguments,
/// - `async match(`, `get match(`, `readonly match:` and others with a modifier.
fn looks_like_member(code: &str, start: usize, end: usize) -> bool {
    const MODIFIERS: &[&str] = &[
        "public",
        "private",
        "protected",
        "static",
        "readonly",
        "abstract",
        "override",
        "accessor",
        "async",
        "get",
        "set",
    ];
    let before = &code[..start];
    let statement = before.rfind(['\n', '{', '}', ';']).map_or(0, |at| at + 1);
    // Generators and private names have a sigil in front of the name.
    let prefix = before[statement..].trim_end_matches(['*', '#', ' ', '\t']);
    if !prefix.split_whitespace().all(|w| MODIFIERS.contains(&w)) {
        return false;
    }
    let has_modifier = !prefix.trim().is_empty();

    let after = &code[end..];
    let after = after.strip_prefix(['?', '!']).unwrap_or(after);
    // Unlike a method, the condition of `match ? (a) : b` is followed by a space.
    if after.len() == code[end..].len() || !after.starts_with(char::is_whitespace) {
        let rest = after.trim_start();
        let rest = if rest.starts_with('<') {
            after_group(rest, b'<', b'>')
                .unwrap_or_default()
                .trim_start()
        } else {
            rest
        };
        if rest.starts_with('(') {
            return has_modifier
                || after_group(rest, b'(', b')')
                    .is_some_and(|rest| rest.trim_start().starts_with([':', '{']));
        }
    }
    has_modifier
        && after
            .trim_start_matches([' ', '\t'])
            .starts_with([':', '=', ';', '\r', '\n'])
}

/// Returns what follows the group that `text` starts with.
fn after_group(text: &str, open: u8, close: u8) -> Option<&str> {
    let bytes = text.as_bytes();
    let mut depth = 0usize;
    for (i, &byte) in bytes.iter().enumerate().take(MAX_SIGNATURE_LEN) {
        if byte == open {
            depth += 1;
        } else if byte == close && !(close == b'>' && bytes[i - 1] == b'=') {
            depth -= 1;
            if depth == 0 {
                return Some(&text[i + 1..]);
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// Shortened copy of an interface whose method name also occurs in its documentation.
    const ROUTER: &str = "\
/**
 * Decides which routes match a request.
 */
export interface Router<T> {
  name: string // match

  /**
   * Finds the handlers.
   *
   * @returns The result of the match.
   */
  match(method: string, path: string): Result<T>
}

const log = 'no match'
export const run = (router: Router<any>) => {
  router.match('GET', '/')
}
";

    #[test]
    fn names_of_csharp_and_kotlin_are_found() {
        let names = |text: &str, language| {
            let names = defined_names(text, language).into_iter();
            names.map(|(name, _)| name).collect::<Vec<_>>().join(" ")
        };
        let csharp = "namespace Shop;\npublic record Price(int Cents);\nclass Cart {\n  \
                      public int Total { get; set; }\n  public Cart(int a) { Total = a; }\n  \
                      public static T First<T>(List<T> a) => a[0];\n  async Task Run() {\n    \
                      await Send(1);\n    return Sum(2);\n  }\n}\n";
        assert_eq!(
            names(csharp, Language::CSharp),
            "Price Cart Total Cart First Run"
        );
        let kotlin = "package shop\ndata class Price(val cents: Int)\nobject Shop\n\
                      fun total(a: Int) = add(a)\nfun <T> List<T>.second(): T = get(1)\n\
                      typealias Prices = List<Price>\n";
        assert_eq!(
            names(kotlin, Language::Kotlin),
            "Price cents Shop total second Prices"
        );
    }

    #[test]
    fn names_of_the_other_languages_are_found() {
        use Language::{Bash, Dart, Elixir, Lua, Luau, Php, PowerShell, Ruby, Scala, Swift, Zig};
        for (language, text, expected) in [
            (
                Dart,
                "class Price {\n  final int net;\n  int total() => add(net);\n}\n",
                "Price net total",
            ),
            (
                Php,
                "<?php\nfinal class Price {\n  public function total(int $a): int { return add($a); }\n}\n",
                "Price total",
            ),
            (
                Lua,
                "local M = {}\nfunction M.total(a) return add(a) end\nlocal function tax() end\n",
                "M total tax",
            ),
            (
                Luau,
                "type Price = { net: number }\nlocal function tax(a: number) return add(a) end\n",
                "Price tax",
            ),
            (
                Elixir,
                "defmodule Shop.Price do\n  def total?(a), do: add(a)\n  defp tax!(a), do: a\nend\n",
                "total? tax!",
            ),
            (
                Zig,
                "const std = @import(\"std\");\npub fn total(a: i64) i64 {\n  return add(a);\n}\n",
                "std total",
            ),
            (
                Scala,
                "object Price:\n  def total(a: Int) = add(a)\nclass Cart\ntrait Tax\n",
                "Price total Cart Tax",
            ),
            (
                Ruby,
                "class Price\n  def total?\n    add(1)\n  end\nend\n",
                "Price total?",
            ),
            (
                PowerShell,
                "function Get-Total {\n  Get-Tax 1\n}\n",
                "Get-Total",
            ),
            (Bash, "total() {\n  add 1\n}\nfunction tax {\n  :\n}\n", "total tax"),
            (
                Swift,
                "struct Price {\n  let net: Int\n  func total() -> Int { add(net) }\n}\n",
                "Price net total",
            ),
        ] {
            let names = defined_names(text, language).into_iter();
            let names: Vec<String> = names.map(|(name, _)| name).collect();
            let wanted: Vec<&str> = expected.split(' ').collect();
            let missing: Vec<_> = wanted
                .iter()
                .filter(|name| !names.iter().any(|found| found == *name))
                .collect();
            assert!(missing.is_empty(), "{language:?}: {names:?}");
            assert!(
                !names.iter().any(|name| ["add", "Get-Tax"].contains(&name.as_str())),
                "{language:?}: {names:?}"
            );
        }
    }

    #[test]
    fn definitions_are_told_from_uses() {
        use Language::{Cpp, Go, Java, Python, TypeScript};
        let mention = |text: &str, language| strongest_mention(text, "total", language);
        for (text, language) in [
            ("  public static int total(Cart cart) {", Java),
            ("List<String> total() {", Java),
            ("char *total(void);", Cpp),
            ("int Cart::total() const {", Cpp),
            ("def total(cart):", Python),
            ("func (c *Cart) total() int {", Go),
            ("export const total = 1", TypeScript),
            ("class A {\n total(a: B): C {\n }\n}", TypeScript),
        ] {
            let found = mention(text, language).map(|(mention, _)| mention);
            assert_eq!(found, Some(Mention::Definition), "{text}");
        }
        for (text, language) in [
            ("  return total(cart);", Java),
            ("  int a = total(cart);", Java),
            ("  cart.total(cart);", Cpp),
            ("total(cart)", Python),
            ("cart.total()", TypeScript),
        ] {
            assert_eq!(mention(text, language), Some((Mention::Use, 0)), "{text}");
        }
        assert_eq!(mention("\n// total\n", Java), Some((Mention::Text, 1)));
        assert_eq!(mention("subtotal totals", Java), None);
    }

    #[test]
    fn names_that_a_part_of_a_file_defines_are_found() {
        use Language::{Java, Python, Rust, TypeScript};
        let names = |text: &str, language| {
            let names = defined_names(text, language).into_iter();
            names.map(|(name, _)| name).collect::<Vec<_>>()
        };
        assert_eq!(
            names("export default async function run(a) {", TypeScript),
            ["run"]
        );
        assert_eq!(
            names("  if (a) {\n  }\n  load(a) {\n", TypeScript),
            ["load"]
        );
        assert_eq!(names("pub(crate) fn a() {}\n// fn b\n", Rust), ["a"]);
        assert_eq!(names("@Override public int size() {", Java), ["size"]);
        assert_eq!(names("return new Box(1);\n if (a) {", Java), [""; 0]);
        let found = defined_names("\nclass A:\n    async def b(self):\n", Python);
        assert_eq!(found, [("A".to_string(), 1), ("b".to_string(), 2)]);
    }

    /// One-based line and column of the text fallback.
    fn locate(code: &str, symbol: &str, language: Language) -> Option<(u32, u32)> {
        let at = locate_symbol(code, symbol, None, language)?;
        Some((at.line + 1, at.utf16_col + 1))
    }

    /// One-based line and column found with the help of a server.
    fn resolve(code: &str, symbol: &str, hint: Option<u32>, symbols: &Value) -> (String, u32, u32) {
        let hint = hint.map(|line| line - 1);
        let found = resolve_symbol(code, symbol, hint, Language::TypeScript, symbols).unwrap();
        (found.name, found.at.line + 1, found.at.utf16_col + 1)
    }

    /// `DocumentSymbol` whose identifier is at the one-based `line` and `column`.
    fn declared(name: &str, line: u32, column: u32, children: Value) -> Value {
        let len = name.len() as u32;
        json!({
            "name": name,
            "kind": 6,
            "range": {
                "start": { "line": 0, "character": 0 },
                "end": { "line": 99, "character": 0 }
            },
            "selectionRange": {
                "start": { "line": line - 1, "character": column - 1 },
                "end": { "line": line - 1, "character": column - 1 + len }
            },
            "children": children
        })
    }

    #[test]
    fn word_boundary_ignores_substrings() {
        let code = "let render_all = 1;\nfn render() {}\nlet pre_render = 2;\n";
        let m = locate_symbol(code, "render", None, Language::TypeScript).unwrap();
        assert_eq!(m.line, 1);
        assert_eq!(m.utf16_col, 3);
    }

    #[test]
    fn off_by_n_line_hint_picks_nearest_occurrence() {
        let code = "\
fn compute(x: i32) -> i32 { x }
let a = compute(1);
let b = compute(2);
let c = compute(3);
let d = compute(4);
let e = compute(5);
";
        // Hint line 4 (0-based) is exact match for `let d = compute(4);`
        let exact = locate_symbol(code, "compute", Some(4), Language::TypeScript).unwrap();
        assert_eq!(exact.line, 4);
        assert_eq!(exact.utf16_col, 8);

        // Off-by-2 hint (line 8 -> nearest is line 5)
        let off_by = locate_symbol(code, "compute", Some(8), Language::TypeScript).unwrap();
        assert_eq!(off_by.line, 5);
    }

    #[test]
    fn no_hint_prefers_declaration_over_earlier_usage() {
        let code = "\
const first = greet();
function greet() { return 'hi'; }
";
        let m = locate_symbol(code, "greet", None, Language::TypeScript).unwrap();
        assert_eq!(m.line, 1);
        assert_eq!(m.utf16_col, 9);
    }

    #[test]
    fn utf16_column_with_emoji_before_symbol() {
        let code = "const label = \"🚀\"; const target = 1;\n";
        let m = locate_symbol(code, "target", None, Language::TypeScript).unwrap();
        assert_eq!(m.line, 0);
        // "const label = \"" (15) + "🚀" (2 UTF-16) + "\"; const " (9) = 26
        assert_eq!(m.utf16_col, 26);
    }

    #[test]
    fn multiple_occurrences_in_the_hinted_line() {
        let code = "let x = foo(foo(1));\nlet y = foo(2);\nlet z = foo(3);\n";
        let m = locate_symbol(code, "foo", Some(1), Language::Rust).unwrap();
        assert_eq!(m.line, 1);
        assert_eq!(m.utf16_col, 8);
    }

    #[test]
    fn documentation_is_not_a_declaration() {
        assert_eq!(locate(ROUTER, "match", Language::TypeScript), Some((12, 3)));
        // Not even when the hint is inside of it.
        let near = |hint| locate_symbol(ROUTER, "match", Some(hint), Language::TypeScript);
        assert_eq!(near(1).unwrap().line, 11);
        assert_eq!(near(9).unwrap().line, 11);
        assert_eq!(near(16).unwrap().line, 16);
    }

    #[test]
    fn comments_and_strings_are_skipped_in_all_languages() {
        for (language, code, expected) in [
            (Language::TypeScript, "// run\nrun()", Some((2, 1))),
            (Language::TypeScript, "/* run\n run */ run()", Some((2, 9))),
            (
                Language::JavaScript,
                "a('run', \"run\", `run`, run)",
                Some((1, 24)),
            ),
            (Language::JavaScript, "a(`run ${run}`)", Some((1, 10))),
            (Language::Rust, "/// fn run\n//! run\nrun();", Some((3, 1))),
            (Language::Rust, "a(\"fn run\");\nrun();", Some((2, 1))),
            (Language::Go, "// run does it.\nrun()", Some((2, 1))),
            (Language::Python, "# def run\nrun()", Some((2, 1))),
            (
                Language::Python,
                "\"\"\"\ndef run\n\"\"\"\nrun()",
                Some((4, 1)),
            ),
            // A symbol that is only written about cannot be located.
            (Language::TypeScript, "// run\n'run'", None),
        ] {
            assert_eq!(locate(code, "run", language), expected, "{code}");
        }
    }

    #[test]
    fn script_members_are_declarations() {
        for member in [
            "match(method: string, path: string): Result<T>",
            "match(\n    method: string,\n    path = f(1)\n  ): Result<T>",
            "match<T extends () => void>(a: T): T",
            "match?(a: string): void",
            "match(a) {",
            "match() { return 1 }",
            "async match(a)",
            "async *match(a)",
            "* match(a) {",
            "#match(a) {",
            "public static override match(a)",
            "readonly match: string",
            "private readonly match?: string",
            "static match = 1",
            "private match;",
            "get match()",
            "set match(value)",
        ] {
            let code = format!("a.match(1)\nmatch(2)\nclass A {{\n  {member}\n}}\n");
            let (line, _) = locate(&code, "match", Language::TypeScript).unwrap();
            assert_eq!(line, 4, "{member}");
        }
        let one_line = "match(1); class A { match(a) { } }";
        assert_eq!(
            locate(one_line, "match", Language::JavaScript),
            Some((1, 21))
        );
    }

    #[test]
    fn lifetimes_are_not_declarations() {
        let text = "static WORDS: Cell<&'static str> = f();\n";
        let names = defined_names(text, Language::Rust);
        assert_eq!(names, [("WORDS".to_string(), 0)]);
    }

    #[test]
    fn script_calls_are_not_declarations() {
        for call in [
            "x.match(a) {",
            "match(a, b)",
            "match(a);",
            "await match(a)",
            "return match(a)",
            "if (match(a)) {",
            "a ? match(a) : b",
            "match ? (a) : b",
            "match = 1",
            "match(",
            "a?.match(b)",
        ] {
            // Otherwise the declaration would not be preferred to the earlier line.
            let code = format!("{call}\nfunction match() {{}}\n");
            assert_eq!(
                locate(&code, "match", Language::TypeScript),
                Some((2, 10)),
                "{call}"
            );
        }
    }

    #[test]
    fn symbols_of_the_server_come_first() {
        let code = "\
function outer() { const find = 1 }
class Finder {
  // find
  find = () => 2
}
find()
";
        let symbols = json!([
            declared("outer", 1, 10, json!([declared("find", 1, 26, json!([]))])),
            declared("Finder", 2, 7, json!([declared("find", 4, 3, json!([]))])),
        ]);
        let at = |symbol, hint| resolve(code, symbol, hint, &symbols);
        assert_eq!(at("find", None), ("find".to_string(), 1, 26));
        // The hinted line itself wins, and otherwise the nearest symbol.
        assert_eq!(at("find", Some(6)), ("find".to_string(), 6, 1));
        assert_eq!(at("find", Some(4)), ("find".to_string(), 4, 3));
        assert_eq!(at("find", Some(3)), ("find".to_string(), 4, 3));
        assert_eq!(at("Finder", Some(1)), ("Finder".to_string(), 2, 7));
        assert_eq!(at("finder", None), ("Finder".to_string(), 2, 7));

        // The outermost symbol is the most likely one.
        let code = "class A { run() {} }\nfunction run() {}\n";
        let symbols = json!([
            declared("A", 1, 7, json!([declared("run", 1, 11, json!([]))])),
            declared("run", 2, 10, json!([])),
        ]);
        assert_eq!(resolve(code, "run", None, &symbols).1, 2);
    }

    #[test]
    fn exact_code_beats_symbols_that_differ_in_case() {
        let code = "import { request } from 'lib'\nclass Request {}\n";
        let symbols = json!([declared("Request", 2, 7, json!([]))]);
        assert_eq!(resolve(code, "request", None, &symbols).1, 1);
        assert_eq!(
            resolve(code, "REQUEST", None, &symbols),
            ("Request".to_string(), 2, 7)
        );
    }

    #[test]
    fn qualified_and_quoted_names_match() {
        let code = "x.Match()\nfunc (r *Router) Match() {}\n";
        let mut method = declared("(*Router).Match", 2, 18, json!([]));
        assert_eq!(resolve(code, "Match", None, &json!([method])).1, 2);
        method["name"] = json!("(*Router).ReMatch");
        assert_eq!(resolve(code, "Match", None, &json!([method])).1, 1);

        let code = "a.size\ninterface A { 'size': 1 }\n";
        let symbols = json!([declared("'size'", 2, 15, json!([]))]);
        assert_eq!(
            resolve(code, "size", None, &symbols),
            ("size".to_string(), 2, 16)
        );
    }

    #[test]
    fn flat_and_unusable_symbols_are_handled() {
        // `SymbolInformation` covers the whole declaration, including its documentation.
        let flat = json!([{
            "name": "match",
            "kind": 6,
            "location": {
                "uri": "file:///router.ts",
                "range": {
                    "start": { "line": 6, "character": 2 },
                    "end": { "line": 11, "character": 48 }
                }
            }
        }]);
        assert_eq!(resolve(ROUTER, "match", None, &flat).1, 12);
        // The range of a made-up name does not contain it, so only the text is left.
        let made_up = json!([declared("match", 4, 8, json!([])), { "name": "match" }, 1]);
        assert_eq!(resolve(ROUTER, "match", None, &made_up).1, 12);
        assert_eq!(resolve(ROUTER, "match", Some(17), &Value::Null).1, 17);
        for symbol in ["", "missing"] {
            assert_eq!(
                resolve_symbol(ROUTER, symbol, None, Language::TypeScript, &flat),
                None
            );
        }
        assert!(is_mentioned("fn Run() {}", "run") && !is_mentioned("fn", ""));
    }
}
