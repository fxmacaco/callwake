//! Blanks out comments and string literals, so that text searches only find code.
//!
//! This is a tolerant scanner and not a parser: it only knows how comments and literals of
//! the supported languages start and end, and it accepts incomplete code.

use crate::daemon::root::Language;

/// Words after which a `/` starts a regular expression instead of a division.
const REGEX_KEYWORDS: &[&str] = &[
    "return",
    "typeof",
    "case",
    "in",
    "of",
    "delete",
    "void",
    "instanceof",
    "do",
    "else",
    "yield",
    "await",
    "throw",
];

/// The same for Ruby.
const RUBY_REGEX_KEYWORDS: &[&str] = &[
    "return", "if", "elsif", "unless", "while", "until", "when", "in", "and", "or", "not", "then",
    "do", "else", "yield",
];

/// How code is embedded in a string literal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Interpolation {
    None,
    /// `${code}`
    Dollar,
    /// `${code}` or `$name`
    DollarOrName,
    /// `{code}`, where `{{` is an ordinary character.
    Braces,
    /// `#{code}`
    Hash,
    /// `\(code)`, with as many `#` in between as after the closing quote.
    Backslash,
    /// `{$code}`, `${code}` or `$name`
    Php,
    /// `$(code)`, `${code}` or `$name`
    PowerShell,
    /// The same, or code in backticks.
    Bash,
}

/// What ends a literal.
#[derive(Debug, Clone, PartialEq, Eq)]
enum End {
    /// As many of these quotes, followed by as many `#`.
    Quotes {
        quote: u8,
        repeat: usize,
        hashes: usize,
    },
    /// The second of two brackets. There may be pairs of them in the text.
    Bracket(u8, u8),
    /// Two `]` with as many `=` in between.
    LongBracket(usize),
    /// A line that starts with this word, or that consists of nothing else.
    Line {
        mark: Vec<u8>,
        may_be_indented: bool,
        is_whole: bool,
    },
    /// The end of the line, which is not a part of the literal.
    LineBreak,
}

#[derive(Debug, Clone)]
struct Literal {
    end: End,
    multiline: bool,
    /// The character that takes away the meaning of the next one.
    escape: Option<u8>,
    /// Two quotes stand for one in the text.
    doubles: bool,
    interpolation: Interpolation,
    /// Without an end, this is not the start of a literal, but most likely an apostrophe.
    must_end: bool,
}

/// Offset of what follows the text of a literal.
enum TextEnd {
    /// What ends it, and what comes after that.
    Closed(usize, usize),
    /// The bracket at the start of embedded code.
    Code(usize),
    /// A name that is embedded without brackets, from the first offset to the second.
    Name(usize, usize),
    Unterminated(usize),
}

/// What starts at some place in code.
enum Token {
    /// A literal. The offsets are those of its prefix, and of its text.
    Literal(Literal, usize, usize),
    /// The same, but the text starts on the next line. It is announced between the offsets, and
    /// what follows on this line is still code.
    NextLine(Literal, usize, usize),
    /// Text between these offsets, followed by code that starts at the last one.
    Text(usize, usize, usize),
    /// Something that is code up to this offset, whatever characters it has.
    Code(usize),
}

/// A literal around the current position, which is in code that is embedded in it.
struct Enclosing {
    literal: Literal,
    /// The bracket at the start of the code.
    bracket: u8,
    /// Number of brackets of the same kind that were opened since.
    depth: usize,
}

impl Literal {
    fn new(quote: u8) -> Self {
        Self::quoted(quote, 1, 0)
    }

    fn quoted(quote: u8, repeat: usize, hashes: usize) -> Self {
        Self {
            end: End::Quotes {
                quote,
                repeat,
                hashes,
            },
            multiline: false,
            escape: Some(b'\\'),
            doubles: false,
            interpolation: Interpolation::None,
            must_end: true,
        }
    }

    /// Creates a literal that is meant to have several lines, and has no escapes.
    fn block(end: End) -> Self {
        Self {
            end,
            multiline: true,
            escape: None,
            doubles: false,
            interpolation: Interpolation::None,
            must_end: false,
        }
    }

    fn with(mut self, interpolation: Interpolation) -> Self {
        self.interpolation = interpolation;
        self
    }

    fn escaped_by(mut self, escape: Option<u8>) -> Self {
        self.escape = escape;
        self
    }

    /// Allows several lines. If the end is missing, this was not a literal.
    fn over_lines(mut self) -> Self {
        self.multiline = true;
        self
    }

    /// Returns the length of what ends this literal if that is at `at`.
    fn closing_len(&self, src: &[u8], at: usize) -> Option<usize> {
        let rest = &src[at..];
        match &self.end {
            End::Quotes {
                quote,
                repeat,
                hashes,
            } => {
                let len = repeat + hashes;
                let closes = rest.len() >= len
                    && rest[..*repeat].iter().all(|b| b == quote)
                    && rest[*repeat..len].iter().all(|&b| b == b'#');
                closes.then_some(len)
            }
            End::Bracket(_, close) => (rest[0] == *close).then_some(1),
            End::LongBracket(level) => {
                let len = level + 2;
                let closes = rest.len() >= len
                    && rest[0] == b']'
                    && rest[len - 1] == b']'
                    && rest[1..len - 1].iter().all(|&b| b == b'=');
                closes.then_some(len)
            }
            End::Line {
                mark,
                may_be_indented,
                is_whole,
            } => {
                if at > 0 && src[at - 1] != b'\n' {
                    return None;
                }
                let is_space = |b: &&u8| matches!(b, b' ' | b'\t');
                let indent = if *may_be_indented {
                    rest.iter().take_while(is_space).count()
                } else {
                    0
                };
                let after = rest[indent..].strip_prefix(mark.as_slice())?;
                let is_end = if *is_whole {
                    matches!(after, [] | [b'\n', ..] | [b'\r', b'\n', ..])
                } else {
                    !after.first().is_some_and(is_word)
                };
                is_end.then_some(indent + mark.len())
            }
            End::LineBreak => (rest[0] == b'\n').then_some(0),
        }
    }

    /// Finds out where the text of this literal ends, starting inside of it at `from`.
    fn scan(&self, src: &[u8], from: usize) -> TextEnd {
        let is_quote = |byte| matches!(self.end, End::Quotes { quote, .. } if quote == byte);
        let brackets = match self.end {
            End::Bracket(open, close) if open != close => Some((open, close)),
            _ => None,
        };
        let mut depth = 0;
        let mut i = from;
        while i < src.len() {
            let rest = &src[i..];
            if self.end == End::LineBreak && rest[0] == b'\n' {
                return TextEnd::Closed(i, i);
            }
            match rest[0] {
                b'\n' if !self.multiline => return TextEnd::Unterminated(i),
                byte if self.escape == Some(byte) => {
                    if let Some(code) = self.code_after_backslash(rest) {
                        return TextEnd::Code(i + code);
                    }
                    // An escaped line break continues the literal.
                    i += if rest[1..].starts_with(b"\r\n") { 3 } else { 2 };
                    continue;
                }
                byte if self.doubles && is_quote(byte) && rest[1..].starts_with(&[byte]) => i += 1,
                byte if brackets.is_some_and(|(open, _)| open == byte) => depth += 1,
                byte if depth > 0 && brackets.is_some_and(|(_, close)| close == byte) => depth -= 1,
                _ => {
                    if let Some(len) = self.closing_len(src, i) {
                        return TextEnd::Closed(i, i + len);
                    }
                    if let Some(embedded) = self.embedded_at(src, i) {
                        return embedded;
                    }
                    if self.interpolation == Interpolation::Braces && rest.starts_with(b"{{") {
                        i += 1;
                    }
                }
            }
            i += 1;
        }
        TextEnd::Unterminated(src.len())
    }

    /// Returns where the bracket of embedded code is after the backslash at the start of `rest`.
    fn code_after_backslash(&self, rest: &[u8]) -> Option<usize> {
        let End::Quotes { hashes, .. } = self.end else {
            return None;
        };
        let is_code = self.interpolation == Interpolation::Backslash
            && rest.get(1..=hashes)?.iter().all(|&b| b == b'#')
            && rest.get(1 + hashes) == Some(&b'(');
        is_code.then_some(1 + hashes)
    }

    /// Returns the code that is embedded at `at`.
    fn embedded_at(&self, src: &[u8], at: usize) -> Option<TextEnd> {
        use Interpolation as Kind;

        let kind = self.interpolation;
        let next = src.get(at + 1).copied().unwrap_or_default();
        let has_names = matches!(
            kind,
            Kind::DollarOrName | Kind::Php | Kind::PowerShell | Kind::Bash
        );
        match src[at] {
            b'$' if next == b'{' && (has_names || kind == Kind::Dollar) => {
                Some(TextEnd::Code(at + 1))
            }
            b'$' if next == b'(' && matches!(kind, Kind::PowerShell | Kind::Bash) => {
                Some(TextEnd::Code(at + 1))
            }
            b'$' if has_names && is_word(&next) && !next.is_ascii_digit() => {
                let mut end = word_end(src, at + 1);
                let separator: &[u8] = match kind {
                    Kind::Php => b"->",
                    // The scope of a variable.
                    Kind::PowerShell => b":",
                    _ => return Some(TextEnd::Name(at + 1, end)),
                };
                while src[end..].starts_with(separator) {
                    let member = end + separator.len();
                    let member_end = word_end(src, member);
                    if member_end == member {
                        break;
                    }
                    end = member_end;
                }
                Some(TextEnd::Name(at + 1, end))
            }
            b'#' if next == b'{' && kind == Kind::Hash => Some(TextEnd::Code(at + 1)),
            b'{' if next != b'{' && kind == Kind::Braces => Some(TextEnd::Code(at)),
            b'{' if next == b'$' && kind == Kind::Php => Some(TextEnd::Code(at)),
            b'`' if kind == Kind::Bash => Some(TextEnd::Code(at)),
            _ => None,
        }
    }
}

/// Returns `content` with the text of comments, strings and regular expressions replaced by
/// spaces. Line breaks and all byte offsets stay the same, and quotes are kept.
pub fn mask_non_code(content: &str, language: Language) -> String {
    mask(content, language, true)
}

/// Like [`mask_non_code`], but keeps strings.
pub fn mask_comments(content: &str, language: Language) -> String {
    mask(content, language, false)
}

fn mask(content: &str, language: Language, with_literals: bool) -> String {
    if matches!(language, Language::Vue | Language::Svelte) {
        return mask_component(content, with_literals);
    }
    let src = content.as_bytes();
    let mut masked = src.to_vec();
    // From the outermost one to the innermost.
    let mut enclosing: Vec<Enclosing> = Vec::new();
    // Those whose text starts on the next line.
    let mut next_line: Vec<Literal> = Vec::new();
    let blank_literal = |masked: &mut [u8], from: usize, to: usize| {
        if with_literals {
            blank(masked, from, to);
        }
    };
    let mut i = 0;
    if content.starts_with("#!") && !content.starts_with("#![") {
        i = line_end(src, 0);
        blank(&mut masked, 0, i);
    }
    if language == Language::Php {
        i = php_start(src, i);
    }

    while i < src.len() {
        if let Some(end) = comment_end(src, i, language) {
            blank(&mut masked, i, end);
            i = end;
            continue;
        }
        if language == Language::Php && src[i..].starts_with(b"?>") {
            i = php_start(src, i + 2);
            continue;
        }
        // The literal whose text goes on at the given offset.
        let mut literal = None;
        if src[i] == b'\n' {
            // Code in a single-line literal that is still being written.
            enclosing.retain(|outer| outer.literal.multiline);
            if !next_line.is_empty() {
                literal = Some((next_line.remove(0), i + 1));
            }
        } else if let Some(outer) = enclosing.last_mut() {
            let counterpart = match outer.bracket {
                b'{' => b'}',
                b'(' => b')',
                other => other,
            };
            if src[i] == counterpart && outer.depth == 0 {
                literal = enclosing.pop().map(|outer| (outer.literal, i + 1));
            } else if src[i] == counterpart {
                outer.depth -= 1;
            } else if src[i] == outer.bracket {
                outer.depth += 1;
            }
        }
        if literal.is_none() {
            match token_at(content, &masked, i, language) {
                Some(Token::Literal(opened, from, text)) => {
                    let has_end = !matches!(opened.scan(src, text), TextEnd::Unterminated(_));
                    if has_end || !opened.must_end {
                        blank_literal(&mut masked, from, i);
                        // The letters that tell its kind.
                        let letters = (i..text).filter(|at| is_word(&src[*at]));
                        for at in letters {
                            blank_literal(&mut masked, at, at + 1);
                        }
                        literal = Some((opened, text));
                    }
                }
                Some(Token::NextLine(opened, from, to)) => {
                    blank_literal(&mut masked, from, to);
                    next_line.push(opened);
                    i = to;
                    continue;
                }
                Some(Token::Text(from, to, next)) => {
                    blank_literal(&mut masked, from, to);
                    i = next;
                    continue;
                }
                Some(Token::Code(end)) => {
                    i = end;
                    continue;
                }
                None => {}
            }
        }

        let Some((literal, mut text)) = literal else {
            i += 1;
            continue;
        };
        i = loop {
            match literal.scan(src, text) {
                TextEnd::Closed(end, after) => {
                    blank_literal(&mut masked, text, end);
                    if matches!(literal.end, End::Line { .. }) {
                        blank_literal(&mut masked, end, after);
                    }
                    break after;
                }
                TextEnd::Code(bracket) => {
                    blank_literal(&mut masked, text, bracket);
                    enclosing.push(Enclosing {
                        literal,
                        bracket: src[bracket],
                        depth: 0,
                    });
                    break bracket + 1;
                }
                TextEnd::Name(start, end) => {
                    blank_literal(&mut masked, text, start);
                    text = end;
                }
                TextEnd::Unterminated(end) => {
                    blank_literal(&mut masked, text, end);
                    break end;
                }
            }
        };
    }
    // Only whole characters are replaced, because all delimiters are ASCII.
    String::from_utf8(masked).unwrap_or_else(|_| content.to_string())
}

/// Masks the scripts of a component. Any attribute of the markup around them may contain code, so
/// that only comments are blanked there.
fn mask_component(content: &str, with_literals: bool) -> String {
    let mut masked = String::with_capacity(content.len());
    let mut rest = content;
    while let Some(tag) = rest.find('<') {
        let (before, from_tag) = rest.split_at(tag);
        masked.push_str(before);
        if from_tag.starts_with("<!--") {
            let end = from_tag.find("-->").map_or(from_tag.len(), |end| end + 3);
            let mut comment = from_tag.as_bytes()[..end].to_vec();
            blank(&mut comment, 0, end);
            // Every byte is a space now, except for line breaks.
            masked.push_str(&String::from_utf8_lossy(&comment));
            rest = &from_tag[end..];
            continue;
        }
        let Some(start) = script_start(from_tag) else {
            masked.push('<');
            rest = &from_tag[1..];
            continue;
        };
        let script = &from_tag[start..];
        let end = script.find("</script").unwrap_or(script.len());
        masked.push_str(&from_tag[..start]);
        masked.push_str(&mask(&script[..end], Language::TypeScript, with_literals));
        rest = &script[end..];
    }
    masked + rest
}

/// Returns the scripts of the component in `content`, each at the same line and column, and the name
/// that the protocol has for their language.
pub(crate) fn only_scripts(content: &str) -> (String, &'static str) {
    let mut scripts = String::with_capacity(content.len());
    let mut language = "javascript";
    let skip = |scripts: &mut String, markup: &str| {
        for c in markup.chars() {
            match c {
                '\n' | '\r' => scripts.push(c),
                _ => scripts.extend(std::iter::repeat_n(' ', c.len_utf16())),
            }
        }
    };
    let mut rest = content;
    while let Some(tag) = rest.find('<') {
        let from_tag = &rest[tag..];
        let comment = from_tag.strip_prefix("<!--").map(|comment| {
            let end = comment.find("-->");
            end.map_or(from_tag.len(), |end| "<!--".len() + end)
        });
        let Some(start) = script_start(from_tag) else {
            let (markup, next) = rest.split_at(tag + comment.unwrap_or(1));
            skip(&mut scripts, markup);
            rest = next;
            continue;
        };
        for (name, id) in [
            ("tsx", "typescriptreact"),
            ("ts", "typescript"),
            ("jsx", "javascriptreact"),
        ] {
            let is_named =
                |quote: char| from_tag[..start].contains(&format!("lang={quote}{name}{quote}"));
            if is_named('"') || is_named('\'') {
                language = id;
            }
        }
        let (markup, script) = rest.split_at(tag + start);
        skip(&mut scripts, markup);
        let (script, next) = script.split_at(script.find("</script").unwrap_or(script.len()));
        scripts.push_str(script);
        rest = next;
    }
    (scripts, language)
}

/// Returns the offset after the tag at the start of `markup` if it is one of a script.
pub(crate) fn script_start(markup: &str) -> Option<usize> {
    let attributes = markup.strip_prefix("<script")?;
    if !attributes.starts_with(|c: char| c.is_whitespace() || c == '>') {
        return None;
    }
    let mut quote = None;
    for (i, c) in attributes.char_indices() {
        match quote {
            Some(open) if c == open => quote = None,
            Some(_) => {}
            None if c == '"' || c == '\'' => quote = Some(c),
            None if c == '>' => return Some(markup.len() - attributes.len() + i + 1),
            None => {}
        }
    }
    None
}

/// Returns where PHP code starts at or after `from`. What is before that is most likely HTML.
fn php_start(src: &[u8], from: usize) -> usize {
    find(src, from, b"<?").map_or(src.len(), |tag| tag + 2)
}

pub(super) fn is_script(language: Language) -> bool {
    language.is_script()
}

fn blank(masked: &mut [u8], from: usize, to: usize) {
    let to = to.min(masked.len());
    for byte in &mut masked[from.min(to)..to] {
        if !matches!(byte, b'\n' | b'\r') {
            *byte = b' ';
        }
    }
}

fn line_end(src: &[u8], from: usize) -> usize {
    let len = src[from..].iter().position(|&b| b == b'\n');
    len.map_or(src.len(), |len| from + len)
}

/// Returns the offset of `wanted` in `src` at or after `from`.
fn find(src: &[u8], from: usize, wanted: &[u8]) -> Option<usize> {
    let rest = src.get(from..)?;
    let found = rest.windows(wanted.len()).position(|part| part == wanted);
    found.map(|at| from + at)
}

/// Returns the end of the comment starting at `at`, if there is one.
fn comment_end(src: &[u8], at: usize, language: Language) -> Option<usize> {
    let rest = &src[at..];
    let is_line_start = at == 0 || src[at - 1] == b'\n';
    match language {
        Language::Python | Language::Elixir => {
            return rest.starts_with(b"#").then(|| line_end(src, at));
        }
        Language::Ruby => {
            if is_line_start && rest.starts_with(b"=begin") {
                let end = find(src, at, b"\n=end").map(|end| line_end(src, end + 1));
                return Some(end.unwrap_or(src.len()));
            }
            // The rest of the file is data.
            if is_line_start && rest.starts_with(b"__END__") {
                return Some(src.len());
            }
            return rest.starts_with(b"#").then(|| line_end(src, at));
        }
        Language::Bash | Language::PowerShell => {
            let is_powershell = language == Language::PowerShell;
            if is_powershell && rest.starts_with(b"<#") {
                return Some(find(src, at + 2, b"#>").map_or(src.len(), |end| end + 2));
            }
            // Within a word, it is a character like any other.
            let is_word_start = at == 0 || {
                let before = src[at - 1];
                before.is_ascii_whitespace()
                    || b";()&|".contains(&before)
                    || (is_powershell && b"{},=[]".contains(&before))
            };
            return (rest[0] == b'#' && is_word_start).then(|| line_end(src, at));
        }
        Language::Lua | Language::Luau => {
            if !rest.starts_with(b"--") {
                return None;
            }
            let Some((level, text)) = long_bracket(src, at + 2) else {
                return Some(line_end(src, at));
            };
            return Some(
                match Literal::block(End::LongBracket(level)).scan(src, text) {
                    TextEnd::Closed(_, after) => after,
                    _ => src.len(),
                },
            );
        }
        Language::Php => {
            // `#[` starts an attribute.
            let is_line =
                rest.starts_with(b"//") || (rest.starts_with(b"#") && !rest.starts_with(b"#["));
            if is_line {
                let end = line_end(src, at);
                // The code may end before the line does.
                return Some(find(&src[..end], at, b"?>").unwrap_or(end));
            }
        }
        Language::Zig => return rest.starts_with(b"//").then(|| line_end(src, at)),
        Language::Custom(language) => {
            if let Some((open, close)) = &language.block_comment {
                if rest.starts_with(open.as_bytes()) {
                    let end = find(src, at + open.len(), close.as_bytes());
                    return Some(end.map_or(src.len(), |end| end + close.len()));
                }
            }
            let mut starts = language.line_comments.iter();
            let is_line = starts.any(|start| rest.starts_with(start.as_bytes()));
            return is_line.then(|| line_end(src, at));
        }
        _ => {}
    }
    if rest.starts_with(b"//") {
        return Some(line_end(src, at));
    }
    if !rest.starts_with(b"/*") {
        return None;
    }
    let is_nested = matches!(
        language,
        Language::Rust | Language::Kotlin | Language::Swift | Language::Scala | Language::Dart
    );
    let mut depth = 1;
    let mut i = at + 2;
    while i < src.len() {
        if src[i..].starts_with(b"*/") {
            depth -= 1;
            i += 2;
            if depth == 0 {
                return Some(i);
            }
        } else if is_nested && src[i..].starts_with(b"/*") {
            depth += 1;
            i += 2;
        } else {
            i += 1;
        }
    }
    Some(src.len())
}

/// Returns what starts at `at`, unless it is just code. `masked` is the code before that.
fn token_at(content: &str, masked: &[u8], at: usize, language: Language) -> Option<Token> {
    let src = content.as_bytes();
    let byte = src[at];
    let is_quote = matches!(byte, b'"' | b'\'' | b'`');
    match language {
        Language::Rust if byte == b'\'' => return character(content, at),
        Language::Scala | Language::Swift if matches!(byte, b'\'' | b'`') => {
            return character(content, at).or(Some(Token::Code(at + 1)));
        }
        Language::TypeScript | Language::JavaScript if byte == b'/' => {
            let end = regex_end(src, masked, at, REGEX_KEYWORDS)?;
            return Some(Token::Text(at + 1, end, end));
        }
        Language::Lua | Language::Luau if byte == b'[' => {
            let (level, text) = long_bracket(src, at)?;
            let literal = Literal::block(End::LongBracket(level));
            return Some(Token::Literal(literal, at, text));
        }
        Language::Zig if src[at..].starts_with(b"\\\\") => {
            let literal = Literal::block(End::LineBreak);
            return Some(Token::Literal(literal, at, at + 2));
        }
        Language::Php if byte == b'<' => return php_heredoc(src, at),
        Language::Elixir if !is_quote => return elixir_token(src, at),
        Language::Ruby if !is_quote => return ruby_token(src, masked, at),
        Language::Bash if !is_quote => return bash_token(src, at),
        // There, a backtick outside of a string starts code of its own.
        Language::Bash if byte == b'`' => return None,
        Language::PowerShell if byte == b'`' => return Some(Token::Code(at + 2)),
        Language::PowerShell if byte == b'@' => return here_string(src, at),
        // What these mean is not known.
        Language::Custom(_) if byte != b'"' => return None,
        _ => {}
    }
    if !is_quote {
        return None;
    }
    let (literal, prefix) = open_literal(src, at, language);
    let opening = match literal.end {
        End::Quotes { repeat, .. } => repeat,
        _ => 1,
    };
    Some(Token::Literal(literal, at - prefix, at + opening))
}

/// Describes the literal whose opening quote is at `at`, and returns the length of the
/// prefix before that quote.
fn open_literal(src: &[u8], at: usize, language: Language) -> (Literal, usize) {
    let quote = src[at];
    let is_triple = src[at..].starts_with(&[quote; 3]);
    let triple = || {
        let mut literal = Literal::block(End::Quotes {
            quote,
            repeat: 3,
            hashes: 0,
        });
        literal.escape = Some(b'\\');
        literal
    };
    let single = Literal::new(quote);
    match language {
        Language::TypeScript | Language::JavaScript if quote == b'`' => {
            let literal = Literal::block(single.end).escaped_by(Some(b'\\'));
            (literal.with(Interpolation::Dollar), 0)
        }
        Language::Go if quote == b'`' => (Literal::block(single.end), 0),
        Language::Rust if quote == b'"' => {
            let hashes = src[..at].iter().rev().take_while(|&&b| b == b'#').count();
            let prefix = word_before(src, at - hashes);
            if matches!(prefix, b"r" | b"br" | b"cr") {
                let literal = Literal::quoted(quote, 1, hashes);
                return (Literal::block(literal.end), prefix.len() + hashes);
            }
            let is_prefixed = hashes == 0 && matches!(prefix, b"b" | b"c");
            let literal = Literal::block(single.end).escaped_by(Some(b'\\'));
            (literal, if is_prefixed { prefix.len() } else { 0 })
        }
        Language::Python => {
            let literal = if is_triple { triple() } else { single };
            let prefix = word_before(src, at).to_ascii_lowercase();
            if prefix.len() > 2 || !prefix.iter().all(|b| b"rbuft".contains(b)) {
                return (literal, 0);
            }
            let has_code = prefix.iter().any(|b| b"ft".contains(b));
            let interpolation = if has_code {
                Interpolation::Braces
            } else {
                Interpolation::None
            };
            (literal.with(interpolation), prefix.len())
        }
        Language::Java if is_triple && quote == b'"' => (triple(), 0),
        Language::Kotlin | Language::Scala => {
            let is_scala = language == Language::Scala;
            let prefix = if is_scala { word_before(src, at) } else { b"" };
            let literal = if is_triple && quote == b'"' {
                triple().escaped_by(None)
            } else {
                single
            };
            // In Scala, the name of a function says that there is code in the string.
            if is_scala && prefix.is_empty() {
                return (literal, 0);
            }
            (literal.with(Interpolation::DollarOrName), prefix.len())
        }
        Language::CSharp => {
            let marks = src[..at].iter().rev();
            let marks = marks.take_while(|b| matches!(b, b'$' | b'@')).count();
            let prefix = &src[at - marks..at];
            let quotes = src[at..].iter().take_while(|&&b| b == b'"').count();
            let mut literal = if quotes >= 3 {
                Literal::block(Literal::quoted(quote, quotes, 0).end)
            } else if prefix.contains(&b'@') {
                let mut literal = Literal::block(single.end);
                literal.doubles = true;
                literal
            } else {
                single
            };
            // With more of them, code is in as many braces, which is rare.
            if prefix.iter().filter(|&&b| b == b'$').count() == 1 {
                literal.interpolation = Interpolation::Braces;
            }
            (literal, marks)
        }
        Language::Dart => {
            let literal = if is_triple { triple() } else { single };
            if word_before(src, at) == b"r" {
                return (literal.escaped_by(None), 1);
            }
            (literal.with(Interpolation::DollarOrName), 0)
        }
        Language::Swift => {
            let hashes = src[..at].iter().rev().take_while(|&&b| b == b'#').count();
            let literal = Literal::quoted(quote, if is_triple { 3 } else { 1 }, hashes);
            let literal = if is_triple {
                Literal::block(literal.end).escaped_by(Some(b'\\'))
            } else {
                literal
            };
            (literal.with(Interpolation::Backslash), hashes)
        }
        Language::Php => {
            let interpolation = match quote {
                b'\'' => Interpolation::None,
                _ => Interpolation::Php,
            };
            (single.over_lines().with(interpolation), 0)
        }
        Language::Luau if quote == b'`' => (single.with(Interpolation::Braces), 0),
        Language::Elixir if is_triple => (triple().with(Interpolation::Hash), 0),
        Language::Elixir => (single.over_lines().with(Interpolation::Hash), 0),
        Language::Ruby => {
            let interpolation = match quote {
                b'\'' => Interpolation::None,
                _ => Interpolation::Hash,
            };
            (single.over_lines().with(interpolation), 0)
        }
        Language::Bash if quote == b'"' => (single.over_lines().with(Interpolation::Bash), 0),
        Language::Bash => {
            // `$'a'` has escapes.
            let is_special = at > 0 && src[at - 1] == b'$';
            let escape = is_special.then_some(b'\\');
            (single.over_lines().escaped_by(escape), 0)
        }
        Language::PowerShell => {
            let mut literal = single.over_lines();
            literal.doubles = true;
            if quote == b'"' {
                let literal = literal.escaped_by(Some(b'`'));
                return (literal.with(Interpolation::PowerShell), 0);
            }
            (literal.escaped_by(None), 0)
        }
        // Raw strings of C++ are rare, and end at their first quote here.
        _ => (single, 0),
    }
}

/// Returns the character in quotes at `at`. `None` if there is another meaning to the quote, such
/// as a lifetime of Rust.
fn character(content: &str, at: usize) -> Option<Token> {
    let src = content.as_bytes();
    let has_prefix = word_before(src, at) == b"b";
    let from = if has_prefix { at - 1 } else { at };
    if src[at + 1..].starts_with(b"\\") {
        return Some(Token::Literal(Literal::new(src[at]), from, at + 1));
    }
    let len = content[at + 1..].chars().next()?.len_utf8();
    let end = at + 1 + len;
    if src[at] != b'\'' || src.get(end) != Some(&b'\'') {
        return None;
    }
    Some(Token::Literal(Literal::new(b'\''), from, at + 1))
}

/// Returns the number of `=` in the long bracket of Lua at `at`, and where its text starts.
fn long_bracket(src: &[u8], at: usize) -> Option<(usize, usize)> {
    let rest = src.get(at..)?.strip_prefix(b"[")?;
    let level = rest.iter().take_while(|&&b| b == b'=').count();
    (rest.get(level) == Some(&b'[')).then_some((level, at + level + 2))
}

/// Returns the counterpart of a bracket, or the same character.
fn counterpart(open: u8) -> u8 {
    match open {
        b'(' => b')',
        b'[' => b']',
        b'{' => b'}',
        b'<' => b'>',
        other => other,
    }
}

/// Recognizes characters such as `?"` and sigils such as `~r/a/`.
fn elixir_token(src: &[u8], at: usize) -> Option<Token> {
    let rest = &src[at..];
    let follows_word = at > 0 && is_word(&src[at - 1]);
    if rest[0] == b'?' && !follows_word {
        return Some(Token::Code(match rest.get(1) {
            Some(b'\\') => at + 3,
            _ => at + 2,
        }));
    }
    if rest[0] != b'~' {
        return None;
    }
    let letters = rest[1..].iter().take_while(|b| b.is_ascii_alphabetic());
    let letters = letters.count();
    let open = at + 1 + letters;
    let quote = *src.get(open)?;
    if letters == 0 || !b"/|\"'([{<".contains(&quote) {
        return None;
    }
    let is_triple = matches!(quote, b'"' | b'\'') && src[open..].starts_with(&[quote; 3]);
    let mut literal = Literal::block(if is_triple {
        Literal::quoted(quote, 3, 0).end
    } else {
        End::Bracket(quote, counterpart(quote))
    });
    let text = open + if is_triple { 3 } else { 1 };
    // Those with capital letters have neither escapes nor code.
    if src[at + 1].is_ascii_lowercase() {
        literal = literal.escaped_by(Some(b'\\')).with(Interpolation::Hash);
    }
    if src[at + 1] == b'H' {
        // A template, which calls functions.
        let end = match literal.scan(src, text) {
            TextEnd::Closed(_, after) => after,
            _ => src.len(),
        };
        return Some(Token::Code(end));
    }
    Some(Token::Literal(literal, at, text))
}

/// Recognizes characters such as `?"`, variables such as `$'`, literals such as `%w[a b]` and
/// `/a/`, and texts that start on the next line.
fn ruby_token(src: &[u8], masked: &[u8], at: usize) -> Option<Token> {
    let rest = &src[at..];
    let next = rest.get(1).copied().unwrap_or_default();
    let before = if at > 0 { src[at - 1] } else { b'\n' };
    let follows_value = is_word(&before) || b")]}".contains(&before);
    match rest[0] {
        b'?' if !follows_value && next.is_ascii_graphic() => {
            let len = if next == b'\\' { 3 } else { 2 };
            let is_character = !rest.get(len).is_some_and(is_word);
            is_character.then_some(Token::Code(at + len))
        }
        b'$' if next.is_ascii_punctuation() => Some(Token::Code(at + 2)),
        b'%' => {
            let kind = if next.is_ascii_alphabetic() {
                next
            } else {
                b'Q'
            };
            let open = at + if next.is_ascii_alphabetic() { 2 } else { 1 };
            let quote = *src.get(open)?;
            // `puts %(a)` is a call, and `a % (b)` is the remainder of a division.
            let is_argument = || {
                let first = src.get(open + 1).copied().unwrap_or(b' ');
                before == b' ' && !first.is_ascii_whitespace()
            };
            let is_literal = b"qQwWiIrxs".contains(&kind)
                && quote.is_ascii_punctuation()
                && !follows_value
                && (next.is_ascii_alphabetic()
                    || (b"([{<|".contains(&quote)
                        && (is_argument() || is_operand_expected(masked, at, &[]))));
            let interpolation = if kind.is_ascii_uppercase() || b"rx".contains(&kind) {
                Interpolation::Hash
            } else {
                Interpolation::None
            };
            let literal = Literal::block(End::Bracket(quote, counterpart(quote)))
                .escaped_by(Some(b'\\'))
                .with(interpolation);
            is_literal.then_some(Token::Literal(literal, at, open + 1))
        }
        b'/' => {
            // `split /,/` is a call, and `a / b` is not.
            let is_argument = before == b' ' && !next.is_ascii_whitespace() && next != b'=';
            if !is_argument && !is_operand_expected(masked, at, RUBY_REGEX_KEYWORDS) {
                return None;
            }
            let literal = Literal::new(b'/').with(Interpolation::Hash);
            Some(Token::Literal(literal, at, at + 1))
        }
        b'<' if next == b'<' && !follows_value => heredoc(src, at, b"~-", Interpolation::Hash),
        _ => None,
    }
}

/// Recognizes what a backslash and a dollar sign mean in scripts, and texts that start on the next
/// line.
fn bash_token(src: &[u8], at: usize) -> Option<Token> {
    let rest = &src[at..];
    match (rest[0], rest.get(1)?) {
        (b'\\', _) | (b'$', b'#' | b'$' | b'!' | b'?' | b'*' | b'@' | b'-') => {
            Some(Token::Code(at + 2))
        }
        (b'<', b'<') if rest.get(2) == Some(&b'<') => Some(Token::Code(at + 3)),
        (b'<', b'<') => heredoc(src, at, b"-", Interpolation::Bash),
        _ => None,
    }
}

/// Returns the text that is announced by the `<<` at `at`, such as `<<~END`. One of the characters
/// in `indented` tells that its last line may be indented.
fn heredoc(src: &[u8], at: usize, indented: &[u8], interpolation: Interpolation) -> Option<Token> {
    let mut i = at + 2;
    let may_be_indented = src.get(i).is_some_and(|b| indented.contains(b));
    if may_be_indented {
        i += 1;
    }
    let is_shell = interpolation == Interpolation::Bash;
    if is_shell {
        i += src[i..].iter().take_while(|&&b| b == b' ').count();
    }
    let quote = src.get(i).copied().filter(|b| b"'\"`\\".contains(b));
    if quote.is_some() {
        i += 1;
    }
    let end = word_end(src, i);
    let mark = src[i..end].to_vec();
    // Otherwise, something may be shifted to the left.
    if mark.is_empty() || mark[0].is_ascii_digit() {
        return None;
    }
    let after = match quote {
        Some(b'\\') | None => end,
        Some(quote) if src.get(end) == Some(&quote) => end + 1,
        Some(_) => return None,
    };
    let mut literal = Literal::block(End::Line {
        mark,
        may_be_indented,
        is_whole: true,
    });
    let is_literal = if is_shell {
        quote.is_some()
    } else {
        quote == Some(b'\'')
    };
    if !is_literal {
        literal = literal.escaped_by(Some(b'\\')).with(interpolation);
    }
    let body = line_end(src, after) + 1;
    let has_end = || {
        let mut from = body;
        while from < src.len() {
            if literal.closing_len(src, from).is_some() {
                return true;
            }
            from = line_end(src, from) + 1;
        }
        false
    };
    if !has_end() {
        return None;
    }
    Some(Token::NextLine(literal, at + 2, after))
}

/// Returns the text that is announced by the `<<<` at `at`.
fn php_heredoc(src: &[u8], at: usize) -> Option<Token> {
    let rest = src[at..].strip_prefix(b"<<<")?;
    let spaces = rest.iter().take_while(|&&b| b == b' ').count();
    let mut start = at + 3 + spaces;
    let quote = src.get(start).copied().filter(|b| b"'\"".contains(b));
    if quote.is_some() {
        start += 1;
    }
    let end = word_end(src, start);
    if end == start {
        return None;
    }
    let mut literal = Literal::block(End::Line {
        mark: src[start..end].to_vec(),
        may_be_indented: true,
        is_whole: false,
    });
    if quote != Some(b'\'') {
        literal = literal.escaped_by(Some(b'\\')).with(Interpolation::Php);
    }
    let after = end + usize::from(quote.is_some());
    Some(Token::NextLine(literal, at + 3, after.min(src.len())))
}

/// Returns the text that is announced by the `@"` or `@'` at `at`.
fn here_string(src: &[u8], at: usize) -> Option<Token> {
    let quote = *src.get(at + 1)?;
    let is_end = |b: &u8| b.is_ascii_whitespace();
    let is_announced = b"\"'".contains(&quote) && src[at + 2..line_end(src, at)].iter().all(is_end);
    if !is_announced {
        return None;
    }
    let literal = Literal::block(End::Line {
        mark: vec![quote, b'@'],
        may_be_indented: false,
        is_whole: false,
    });
    let literal = match quote {
        b'"' => literal
            .escaped_by(Some(b'`'))
            .with(Interpolation::PowerShell),
        _ => literal,
    };
    Some(Token::NextLine(literal, at + 2, at + 2))
}

fn is_word(byte: &u8) -> bool {
    byte.is_ascii_alphanumeric() || *byte == b'_' || !byte.is_ascii()
}

/// Returns the identifier that ends right before `at`.
fn word_before(src: &[u8], at: usize) -> &[u8] {
    let len = src[..at].iter().rev().take_while(|b| is_word(b)).count();
    &src[at - len..at]
}

/// Returns the end of the identifier that starts at `at`.
fn word_end(src: &[u8], at: usize) -> usize {
    let rest = src.get(at..).unwrap_or_default();
    at + rest.iter().take_while(|b| is_word(b)).count()
}

/// Returns true if what comes before `at` is not complete without a value after it, such as an
/// operator or one of the `keywords`.
fn is_operand_expected(masked: &[u8], at: usize, keywords: &[&str]) -> bool {
    let before = masked[..at].iter().rposition(|b| !b.is_ascii_whitespace());
    let Some(last) = before else {
        return true;
    };
    let word = word_before(masked, last + 1);
    if word.is_empty() {
        b"(,=:[!&|?{;+-*%~^>".contains(&masked[last])
    } else {
        keywords.iter().any(|k| k.as_bytes() == word)
    }
}

/// Returns the end of the regular expression starting at `at`, including its flags, or
/// `None` if the `/` is an operator or part of a JSX tag.
fn regex_end(src: &[u8], masked: &[u8], at: usize, keywords: &[&str]) -> Option<usize> {
    if !is_operand_expected(masked, at, keywords) {
        return None;
    }
    let mut in_class = false;
    let mut i = at + 1;
    while i < src.len() {
        match src[i] {
            b'\n' => return None,
            b'\\' => i += 1,
            b'[' => in_class = true,
            b']' => in_class = false,
            b'/' if !in_class => {
                let flags = src[i + 1..].iter().take_while(|b| b.is_ascii_alphabetic());
                return Some(i + 1 + flags.count());
            }
            _ => {}
        }
        i += 1;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strings_can_be_kept() {
        let code = "a('b // c', `d ${e /* f */}`); // g\n/* h */ i";
        assert_eq!(
            mask_comments(code, Language::JavaScript),
            "a('b // c', `d ${e        }`);     \n        i"
        );
    }

    /// Returns the remaining words, which must be exactly those that are code.
    fn words(content: &str, language: Language) -> String {
        let masked = mask_non_code(content, language);
        assert_eq!(masked.len(), content.len());
        assert_eq!(masked.matches('\n').count(), content.matches('\n').count());
        masked
            .split(|c: char| !c.is_alphanumeric() && c != '_')
            .filter(|word| !word.is_empty())
            .collect::<Vec<_>>()
            .join(" ")
    }

    #[test]
    fn strings_of_csharp_and_kotlin() {
        for (content, expected) in [
            (r#"a = "b \" c"; d // e"#, "a d"),
            (r#"a = @"b \"; d"#, "a d"),
            (r#"a = @"b ""c"" d"; e"#, "a e"),
            (r#"a = $"b {c + 1} {{d}}"; e"#, "a c 1 e"),
            (r#"a = $@"b \{c}"; e"#, "a c e"),
            ("a = \"\"\"\n b \"c\" d\n \"\"\"; e", "a e"),
            ("a = $\"\"\"b \"c\" {d}\"\"\"; e", "a d e"),
            ("a = \"\"; b = 'c'; d", "a b d"),
        ] {
            assert_eq!(words(content, Language::CSharp), expected, "{content}");
        }
        for (content, expected) in [
            (r#"a = "b ${c.d} \" e"; f"#, "a c d f"),
            ("a = \"\"\"b \"c\" \\ ${d}\n e\"\"\"; f", "a d f"),
            ("a /* b /* c */ d */ e 'f'", "a e"),
        ] {
            assert_eq!(words(content, Language::Kotlin), expected, "{content}");
        }
    }

    #[test]
    fn script_comments_and_strings() {
        for (content, expected) in [
            ("a // b\nc", "a c"),
            ("a /* b\n * c */ d /** e **/ f", "a d f"),
            ("a 'b \\' c' d \"e // f\" g", "a d g"),
            ("a `b\n${c + `d ${e}` + { f: 1 }.f} g` h", "a c e f 1 f h"),
            ("a = \"/* b\"; c", "a c"),
            ("a /* b", "a"),
            ("a `b ünï", "a"),
            // Comment and quote characters in regular expressions.
            ("a = /['\"`/*]b\\/c/g; d", "a d"),
            ("return /`/.test(a)", "return test a"),
            ("a / b / c; '/'", "a b c"),
            ("(a) / b; `c` / d", "a b d"),
            // An apostrophe in JSX text.
            ("<b>Don't</b>\n<i a={c}/>", "b Don t b i a c"),
            ("#!/usr/bin/env node\na", "a"),
        ] {
            assert_eq!(words(content, Language::TypeScript), expected, "{content}");
        }
    }

    #[test]
    fn rust_comments_and_strings() {
        for (content, expected) in [
            ("/// a\n//! b\n#[c]\nfn d() {}", "c fn d"),
            ("a /* b /* c */ d */ e", "a e"),
            ("a<'b> 'c' d '\\'' e '\"' f", "a b d e f"),
            ("a \"b\nc \\\" d\" e", "a e"),
            ("a r#\"b \" c\\\"# d r\"\\\" e br\"f\" b'g' h", "a d e h"),
            ("r#type b\"c\" d", "r type d"),
        ] {
            assert_eq!(words(content, Language::Rust), expected, "{content}");
        }
    }

    #[test]
    fn python_comments_and_strings() {
        for (content, expected) in [
            ("a # b\nc // d", "a c d"),
            ("def a():\n    \"\"\"b \"c\"\n    d\"\"\"\n    e", "def a e"),
            ("a rb'b' f'{c} {{d}} {e[\"f\"]:>1}' g", "a c e 1 g"),
            ("f\"{a\nb 'c' d", "a b d"),
            ("a '# b' c", "a c"),
        ] {
            assert_eq!(words(content, Language::Python), expected, "{content}");
        }
    }

    #[test]
    fn go_comments_and_strings() {
        let content = "a // b\n/* c */ d `e\\` f '\"' g \"h\" i";
        assert_eq!(words(content, Language::Go), "a d f g i");
    }

    fn check_all(language: Language, cases: &[(&str, &str)]) {
        for (content, expected) in cases {
            assert_eq!(words(content, language), *expected, "{content}");
        }
    }

    #[test]
    fn names_in_strings_are_code() {
        check_all(
            Language::Kotlin,
            &[(r#"a = "b $c.d \$e"; f"#, "a c f"), ("`a b`", "")],
        );
        check_all(
            Language::Dart,
            &[
                (r"a = 'b $c ${d.e} \' \$f'; // g", "a c d e"),
                (r"a = r'b $c \'; d", "a d"),
                ("a = '''b 'c'\n$d'''; /* e /* f */ g */ h", "a d h"),
                ("a = \"b 'c\" 'd \"e'; f", "a f"),
            ],
        );
        check_all(
            Language::Scala,
            &[
                (r#"a = "b $c"; d"#, "a d"),
                (r#"a = s"b $c ${d + 1}"; e"#, "a c d 1 e"),
                ("a = f\"\"\"b \"c\" $d\n\"\"\"; e", "a d e"),
                ("'a' '\"' 'b '{ c } d `e f`", "b c d e f"),
            ],
        );
    }

    #[test]
    fn php_comments_and_strings() {
        check_all(
            Language::Php,
            &[
                (
                    "<h1>don't</h1> <?php a(); # b\nc(); // d ?> e <?= $f ?>",
                    "h1 don t h1 php a c e f",
                ),
                (
                    r#"<?php a("b $c->d->e {$f->g()} \$h ${i}", 'j $k'); l"#,
                    "php a c d e f g i l",
                ),
                (
                    "<?php a(<<<SQL\n  b 'c $d\n  SQLx {$e}\n  SQL, f); /* g */ h",
                    "php a d e f h",
                ),
                ("<?php a(<<<'X'\n b $c\nX); d(1 << 2); e", "php a d 1 2 e"),
                (
                    "<?php\n#[A(1)]\nfunction b() {} // it's\nc",
                    "php A 1 function b c",
                ),
            ],
        );
    }

    #[test]
    fn lua_comments_and_strings() {
        let cases = [
            ("a -- b\nc --[[ d\n ]] e --[==[ f ]] ]==] g", "a c e g"),
            ("a [[ b\n c ]] d [=[ e ]] ]=] f[g[1]]", "a d f g 1"),
            (r#"a "b -- \" c" 'd' e"#, "a e"),
        ];
        check_all(Language::Lua, &cases);
        check_all(Language::Luau, &cases);
        check_all(Language::Luau, &[(r"a `b {c.d} \{e` f", "a c d f")]);
    }

    #[test]
    fn elixir_comments_and_strings() {
        check_all(
            Language::Elixir,
            &[
                ("a # b\nc \"d #{e} \\\" f\" g", "a c e g"),
                ("@doc \"\"\"\nb \"c\" #{d}\n\"\"\"\ne", "doc d e"),
                ("a ?\" b ?\\\" c ?# d empty?(e) # f", "a b c d empty e"),
                ("a ~r/b \\/ \" #{c}/i d ~w(e f) g ~S[#{h}] i", "a c i d g i"),
                ("~H\"\"\"\n<.a b={@c}>\n\"\"\"\nd 'e'", "H a b c d"),
            ],
        );
    }

    #[test]
    fn ruby_comments_and_strings() {
        check_all(
            Language::Ruby,
            &[
                ("a # b\n=begin\nc\n=end\nd \"e #{f \"g\"} h\" i", "a d f i"),
                (
                    "a(<<~SQL, b)\n  c 'd #{e}\n  SQL x\nSQL\nf <<G\n'\nG\nh",
                    "a b e f h",
                ),
                ("a %w[b [c] d] e %(f) + %(g) h % (i) j", "a e h i j"),
                (
                    "a =~ /b\"#{c}\\//i; d / e / f; split /\"/, g",
                    "a c i d e f split g",
                ),
                ("a ? 'b' : ?\" + c; $' + d; e << F", "a c d e F"),
                ("a\n__END__\nb", "a"),
                ("class << self\n  a 'b'\nend", "class self a end"),
            ],
        );
    }

    #[test]
    fn bash_comments_and_strings() {
        check_all(
            Language::Bash,
            &[
                ("a # b\nc#d; $# e ${#f} # g", "a c d e f"),
                (
                    "a \"b $c ${d} $(e \"f $g\" 'h') `i \"j\"` k\" l",
                    "a c d e g i l",
                ),
                ("a 'b \\' c $'d \\' e' f \\\" g", "a c f g"),
                (
                    "a <<EOF | b\n c $d $(e)\n EOF\nEOF\nf <<-'X'\n$g\n\tX\nh <<< \"i\"",
                    "a b d e f h",
                ),
                ("echo $((1<<2)); a", "echo 1 2 a"),
            ],
        );
    }

    #[test]
    fn powershell_comments_and_strings() {
        check_all(
            Language::PowerShell,
            &[
                ("a # b\n<# c\n d #> e#f", "a e f"),
                (
                    "a \"b $c $($d.E('f')) `\" \"\"g\"\" $script:h\" i",
                    "a c d E script h i",
                ),
                ("a 'b `' c 'd ''e'' $f' g", "a c g"),
                ("a @\"\nb \"c\" $d\n\"@ -e @'\n$f '@\n'@; g", "a d e g"),
                ("Get-A `\n  -B c", "Get A B c"),
            ],
        );
    }

    #[test]
    fn swift_and_zig_comments_and_strings() {
        check_all(
            Language::Swift,
            &[
                (r#"a "b \(c("d")) \" e" f"#, "a c f"),
                (r##"a #"b " \(c) \#(d)"# e"##, "a d e"),
                ("a \"\"\"\nb \"c\" \\(d)\n\"\"\" /* e /* f */ */ g", "a d g"),
            ],
        );
        check_all(
            Language::Zig,
            &[
                ("a /// b\nc \"d \\\" e\" '\"' f", "a c f"),
                ("a =\n  \\\\ b \" c\n  \\\\ d\n; e", "a e"),
            ],
        );
    }

    #[test]
    fn scripts_of_components() {
        let content = "<!-- don't a -->\n<script setup lang=\"ts\" generic=\"T extends B<C>\">\n\
                       const d = 'e' // f\n</script>\n<p @click=\"g('h')\">{{ i }}</p>";
        for language in [Language::Vue, Language::Svelte] {
            assert_eq!(
                words(content, language),
                "script setup lang ts generic T extends B C const d script p click g h i p"
            );
        }
        assert_eq!(
            words("<scripts>a 'b'</scripts>", Language::Vue),
            "scripts a b scripts"
        );
    }

    #[test]
    fn scripts_are_taken_out_of_components() {
        let content = "<!-- <script>a</script> -->\n<script>\nlet b\n</script>\n\
                       <p>é😀</p><script setup lang=\"ts\">let c</script>\n<p/>";
        let (scripts, language) = only_scripts(content);
        assert_eq!(language, "typescript");
        let lines: Vec<&str> = scripts.split('\n').collect();
        let words: Vec<&str> = lines.iter().map(|line| line.trim()).collect();
        assert_eq!(words, ["", "", "let b", "", "let c", ""]);
        // In UTF-16, like the positions of the protocol.
        assert_eq!(
            lines[4].find("let c"),
            Some("<p>é__</p><script setup lang='ts'>".chars().count())
        );
        assert_eq!(only_scripts("<script>a</script>").1, "javascript");
        assert_eq!(only_scripts("<script lang='tsx'>a").1, "typescriptreact");
    }

    #[test]
    fn line_breaks_and_offsets_are_kept() {
        assert_eq!(
            mask_non_code("/* é\r\n */ a", Language::Go),
            "     \r\n    a"
        );
    }
}
