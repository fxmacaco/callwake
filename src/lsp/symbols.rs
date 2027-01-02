//! Brings what servers list as the symbols of a file into one form.
//!
//! The names are shown to people and compared with what they ask for, so that they have to be those in
//! the code. Some servers put whole lines into them, and some list every variable of every function.

use std::collections::HashSet;

use serde_json::{json, Value};

use crate::daemon::languages::Language;

/// Numbers that the protocol has for kinds of symbols.
mod kind {
    #[cfg(test)]
    pub const MODULE: u64 = 2;
    pub const PACKAGE: u64 = 4;
    pub const CLASS: u64 = 5;
    pub const METHOD: u64 = 6;
    pub const FIELD: u64 = 8;
    pub const CONSTRUCTOR: u64 = 9;
    pub const ENUM: u64 = 10;
    pub const INTERFACE: u64 = 11;
    pub const FUNCTION: u64 = 12;
    pub const STRUCT: u64 = 23;
}

/// Corrects the answer of a server to `textDocument/documentSymbol` for a file in `language`.
pub fn tidy(symbols: &mut Value, language: Language) {
    let Some(list) = symbols.as_array_mut() else {
        return;
    };
    match language {
        Language::Elixir | Language::PowerShell => split_heads(list, language),
        Language::Svelte => *list = without_markup(std::mem::take(list)),
        Language::Lua => mark_callbacks(list),
        _ => {}
    }
    let lists_locals = matches!(
        language,
        Language::Lua | Language::Luau | Language::Bash | Language::PowerShell | Language::Svelte
    );
    if lists_locals {
        *list = without_locals(std::mem::take(list), false);
    }
}

/// Returns the word by which other code knows what a server calls `name`: `match` for
/// `(*Router).match`, `Router::match`, `Router.match` and `match(String)`. `is_module` is true for
/// modules, packages and namespaces.
pub fn bare_name(name: &str, is_module: bool, language: Language) -> &str {
    let word = name.trim_matches(['"', '\'', '`']);
    if language == Language::Bash {
        // `log::info` and `log.info` are names like any other.
        return word;
    }
    let method = word
        .strip_prefix('(')
        .and_then(|rest| rest.split_once(")."));
    if let Some((_, method)) = method {
        return method;
    }
    let is_quoted = word.len() < name.len();
    let word = match word.find('(') {
        // What is passed to a function has a made-up name, such as `get('/') callback`.
        Some(at) if !word.ends_with("callback") => &word[..at],
        _ => word,
    };
    let word = word.rsplit("::").next().unwrap_or(word).trim();
    // The module of `Shop.Cart` is called `Cart` in Elixir. Elsewhere, such a name is a path.
    if is_quoted || word.ends_with("callback") || is_module && language != Language::Elixir {
        return word;
    }
    let word = word.rsplit(['.', ':']).next().unwrap_or(word);
    match language {
        // `@rate` and `@type price`
        Language::Elixir => word.rsplit([' ', '@']).next().unwrap_or(word),
        Language::Php | Language::PowerShell => word.trim_start_matches('$'),
        _ => word,
    }
}

/// Returns true if `word` is how things are called in `language`, and not a text about them.
pub fn is_name_in(word: &str, language: Language) -> bool {
    let word = match language {
        Language::Ruby | Language::Elixir => word.strip_suffix(['?', '!']).unwrap_or(word),
        _ => word,
    };
    let is_part = |c: char| {
        c.is_alphanumeric()
            || matches!(c, '_' | '$' | '~')
            || match language {
                Language::PowerShell => c == '-',
                Language::Bash => matches!(c, '-' | ':' | '.'),
                Language::Ruby => c == '@',
                _ => false,
            }
    };
    !word.is_empty() && word.chars().all(is_part)
}

fn kind_of(symbol: &Value) -> u64 {
    symbol["kind"].as_u64().unwrap_or_default()
}

fn is_function(symbol: &Value) -> bool {
    matches!(
        kind_of(symbol),
        kind::FUNCTION | kind::METHOD | kind::CONSTRUCTOR
    )
}

fn is_type(symbol: &Value) -> bool {
    matches!(
        kind_of(symbol),
        kind::CLASS | kind::ENUM | kind::INTERFACE | kind::STRUCT
    )
}

fn take_children(symbol: &mut Value) -> Vec<Value> {
    match symbol.get_mut("children").map(Value::take) {
        Some(Value::Array(children)) => children,
        _ => Vec::new(),
    }
}

/// Takes names like `def add(cart, item)` and `function Get-Total ($Net)` apart.
fn split_heads(symbols: &mut [Value], language: Language) {
    let keywords: &[&str] = match language {
        Language::Elixir => &[
            "def ",
            "defp ",
            "defdelegate ",
            "defmacro ",
            "defmacrop ",
            "defguard ",
            "defguardp ",
        ],
        _ => &[
            "function ",
            "filter ",
            "workflow ",
            "configuration ",
            "class ",
            "enum ",
        ],
    };
    for symbol in symbols {
        let name = symbol["name"].as_str().unwrap_or_default().trim();
        let head = keywords.iter().find_map(|word| name.strip_prefix(word));
        if let Some(head) = head.map(str::trim_start) {
            let end = head.find(['(', ' ', '{']).unwrap_or(head.len());
            let (word, rest) = (&head[..end], head[end..].trim());
            // `def left <> right` defines no `left`.
            let is_head = rest.is_empty() || rest.starts_with(['(', '{', ',']);
            if !word.is_empty() && (is_head || rest.starts_with("when ")) {
                let (word, rest) = (json!(word), json!(rest));
                let says_something = rest.as_str().is_some_and(|rest| rest.len() > "{ }".len());
                if says_something && symbol["detail"].as_str().is_none_or(str::is_empty) {
                    symbol["detail"] = rest;
                }
                symbol["name"] = word;
            }
        }
        if let Some(children) = symbol["children"].as_array_mut() {
            split_heads(children, language);
        }
    }
}

/// Gives a function that is passed to `pcall` a name that says so, and not `pcall`.
fn mark_callbacks(symbols: &mut [Value]) {
    for symbol in symbols {
        let name = symbol["name"].as_str().unwrap_or_default();
        let is_passed = symbol["detail"]
            .as_str()
            .is_some_and(|detail| detail.starts_with("->"));
        if is_function(symbol) && (is_passed || name == "return") {
            symbol["name"] = json!(format!("{name}() callback"));
        }
        if let Some(children) = symbol["children"].as_array_mut() {
            mark_callbacks(children);
        }
    }
}

/// Keeps of the elements of a page only what its scripts define, and the functions in others, which
/// are snippets.
fn without_markup(symbols: Vec<Value>) -> Vec<Value> {
    let mut kept = Vec::new();
    for mut symbol in symbols {
        if kind_of(&symbol) != kind::FIELD {
            kept.push(symbol);
            continue;
        }
        let children = take_children(&mut symbol);
        if symbol["name"] == "script" {
            kept.extend(children);
        } else {
            let inner = without_markup(children).into_iter();
            kept.extend(inner.filter(is_function));
        }
    }
    kept
}

/// Removes the variables and blocks of functions, and all but the first of several variables with the
/// same name, since others are only assignments. What blocks outside of functions have is moved out
/// of them.
fn without_locals(symbols: Vec<Value>, in_function: bool) -> Vec<Value> {
    // Some servers do not tell what is in what.
    let functions: Vec<(u64, u64)> = symbols
        .iter()
        .filter(|symbol| is_function(symbol))
        .filter_map(lines)
        .collect();
    let is_within = |symbol: &Value| {
        let is_in = |(start, end): (u64, u64)| {
            functions
                .iter()
                .any(|(first, last)| *first <= start && end <= *last && *first < *last)
        };
        symbol.get("location").is_some() && lines(symbol).is_some_and(is_in)
    };
    let mut known: HashSet<String> = HashSet::new();
    let mut kept = Vec::new();
    for mut symbol in symbols {
        let children = take_children(&mut symbol);
        if is_function(&symbol) {
            symbol["children"] = Value::Array(without_locals(children, true));
            kept.push(symbol);
        } else if is_type(&symbol) {
            symbol["children"] = Value::Array(children);
            kept.push(symbol);
        } else if in_function || kind_of(&symbol) == kind::PACKAGE {
            kept.extend(without_locals(children, in_function));
        } else if !is_within(&symbol)
            && known.insert(symbol["name"].as_str().unwrap_or_default().to_string())
        {
            symbol["children"] = Value::Array(without_locals(children, false));
            kept.push(symbol);
        }
    }
    kept
}

/// Returns the zero-based first and last line of `symbol`.
fn lines(symbol: &Value) -> Option<(u64, u64)> {
    let range = symbol
        .get("range")
        .or_else(|| symbol.pointer("/location/range"))?;
    let line = |end: &str| range[end]["line"].as_u64();
    Some((line("start")?, line("end")?))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn symbol(kind: u64, name: &str, lines: (u64, u64), children: Vec<Value>) -> Value {
        json!({
            "name": name,
            "kind": kind,
            "range": { "start": { "line": lines.0 }, "end": { "line": lines.1 } },
            "children": children
        })
    }

    /// Returns the names of all symbols, with those in them in brackets.
    fn names(symbols: &Value) -> String {
        let all = symbols.as_array().into_iter().flatten();
        let names: Vec<String> = all
            .map(|symbol| {
                let name = symbol["name"].as_str().unwrap();
                match names(&symbol["children"]) {
                    inner if inner.is_empty() => name.to_string(),
                    inner => format!("{name}[{inner}]"),
                }
            })
            .collect();
        names.join(" ")
    }

    fn tidied(symbols: Vec<Value>, language: Language) -> Value {
        let mut symbols = Value::Array(symbols);
        tidy(&mut symbols, language);
        symbols
    }

    #[test]
    fn heads_of_functions_become_names() {
        let module = symbol(
            kind::MODULE,
            "Shop.Cart",
            (0, 9),
            vec![
                symbol(kind::STRUCT, "%Shop.Cart{}", (1, 1), vec![]),
                symbol(kind::FUNCTION, "def new", (2, 2), vec![]),
                symbol(
                    kind::FUNCTION,
                    "defp add(%{a: a} = cart, item)",
                    (3, 4),
                    vec![],
                ),
                symbol(kind::FUNCTION, "def valid?(x) when x > 0", (5, 5), vec![]),
                symbol(kind::FUNCTION, "def left <> right", (6, 6), vec![]),
                symbol(kind::METHOD, "test \"adds up\"", (7, 8), vec![]),
            ],
        );
        let found = tidied(vec![module], Language::Elixir);
        assert_eq!(
            names(&found),
            "Shop.Cart[%Shop.Cart{} new add valid? def left <> right test \"adds up\"]"
        );
        assert_eq!(found[0]["children"][2]["detail"], "(%{a: a} = cart, item)");

        let found = tidied(
            vec![
                symbol(kind::FUNCTION, "function Get-Total ($Net)", (0, 2), vec![]),
                symbol(kind::FUNCTION, "function Get-Sum ()", (3, 5), vec![]),
                symbol(kind::CLASS, "class Cart { }", (6, 9), vec![]),
                symbol(kind::FUNCTION, "Describe \"Get-Sum\" {", (10, 12), vec![]),
            ],
            Language::PowerShell,
        );
        assert_eq!(
            names(&found),
            "Get-Total Get-Sum Cart Describe \"Get-Sum\" {"
        );
        assert_eq!(found[0]["detail"], "($Net)");
        assert!(found[1]["detail"].is_null());
    }

    #[test]
    fn variables_and_blocks_of_functions_are_left_out() {
        let variable = 13;
        let function = symbol(
            kind::FUNCTION,
            "M.run",
            (2, 9),
            vec![
                symbol(variable, "amount", (2, 2), vec![]),
                symbol(
                    kind::PACKAGE,
                    "for",
                    (3, 6),
                    vec![symbol(kind::FUNCTION, "inner", (4, 5), vec![])],
                ),
            ],
        );
        let mut passed = symbol(kind::FUNCTION, "pcall", (12, 14), vec![]);
        passed["detail"] = json!("-> function ()");
        let found = tidied(
            vec![
                symbol(variable, "M", (0, 0), vec![]),
                symbol(variable, "M", (1, 1), vec![]),
                function,
                symbol(
                    kind::PACKAGE,
                    "if",
                    (10, 12),
                    vec![symbol(kind::FUNCTION, "M.early", (11, 11), vec![])],
                ),
                passed,
            ],
            Language::Lua,
        );
        assert_eq!(names(&found), "M M.run[inner] M.early pcall() callback");

        // A server that does not tell what is in what.
        let flat = |kind: u64, name: &str, lines: (u64, u64)| {
            let range = json!({ "start": { "line": lines.0 }, "end": { "line": lines.1 } });
            json!({ "name": name, "kind": kind, "location": { "range": range } })
        };
        let found = tidied(
            vec![
                flat(variable, "rate", (0, 0)),
                flat(kind::FUNCTION, "total", (2, 6)),
                flat(variable, "all", (3, 3)),
                flat(variable, "rate", (8, 8)),
            ],
            Language::Bash,
        );
        assert_eq!(names(&found), "rate total");
    }

    #[test]
    fn a_component_consists_of_its_scripts_and_snippets() {
        let variable = 13;
        let found = tidied(
            vec![
                symbol(
                    kind::FIELD,
                    "script",
                    (0, 8),
                    vec![
                        symbol(variable, "items", (1, 1), vec![]),
                        symbol(
                            kind::CLASS,
                            "Row",
                            (2, 4),
                            vec![symbol(kind::FIELD, "net", (3, 3), vec![])],
                        ),
                    ],
                ),
                symbol(
                    kind::FIELD,
                    "ul",
                    (9, 15),
                    vec![
                        symbol(variable, "item", (10, 10), vec![]),
                        symbol(
                            kind::FIELD,
                            "li",
                            (11, 14),
                            vec![symbol(kind::FUNCTION, "row", (12, 13), vec![])],
                        ),
                    ],
                ),
            ],
            Language::Svelte,
        );
        assert_eq!(names(&found), "items Row[net] row");
        let mut nothing = Value::Null;
        tidy(&mut nothing, Language::Svelte);
        assert!(nothing.is_null());
    }

    #[test]
    fn bare_names_are_what_other_code_uses() {
        for (name, language, bare) in [
            ("match", Language::Rust, "match"),
            ("(*Router).Match", Language::Go, "Match"),
            ("Router::match", Language::Cpp, "match"),
            ("match(String, int)", Language::Java, "match"),
            ("\"content.type\"", Language::TypeScript, "content.type"),
            (
                "app.get('/') callback",
                Language::TypeScript,
                "app.get('/') callback",
            ),
            ("Cart.empty", Language::Dart, "empty"),
            ("add(_:to:)", Language::Swift, "add"),
            ("M.run", Language::Lua, "run"),
            ("Cart:total", Language::Lua, "total"),
            ("self.total", Language::Ruby, "total"),
            ("valid?", Language::Ruby, "valid?"),
            ("@rate", Language::Elixir, "rate"),
            ("@type price", Language::Elixir, "price"),
            ("$items", Language::Php, "items"),
            ("Get-Total", Language::PowerShell, "Get-Total"),
            ("log::info", Language::Bash, "log::info"),
        ] {
            assert_eq!(bare_name(name, false, language), bare, "{name}");
        }
        assert_eq!(bare_name("Shop.Cart", true, Language::Elixir), "Cart");
        assert_eq!(bare_name("Shop.Core", true, Language::CSharp), "Shop.Core");
    }

    #[test]
    fn names_differ_from_texts() {
        for (word, language) in [
            ("Get-Total", Language::PowerShell),
            ("log::info", Language::Bash),
            ("valid?", Language::Ruby),
            ("save!", Language::Elixir),
            ("$total_1", Language::TypeScript),
            ("~Cart", Language::Cpp),
        ] {
            assert!(is_name_in(word, language), "{word}");
        }
        for (word, language) in [
            ("", Language::Rust),
            ("get('/') callback", Language::TypeScript),
            ("content-type", Language::TypeScript),
            ("valid?", Language::Rust),
            ("test \"adds up\"", Language::Elixir),
            ("%Shop.Cart{}", Language::Elixir),
        ] {
            assert!(!is_name_in(word, language), "{word}");
        }
    }
}
