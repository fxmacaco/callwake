//! Finds who calls a function, who calls those, and so on up to where the program starts.
//!
//! This only combines references and outlines, so that it works with every server, also with those
//! that have no call hierarchy.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::Serialize;
use serde_json::{json, Value};
use tokio::time::Instant;

use crate::daemon::root::confine_path_to_workspace;
use crate::error::Result;
use crate::lsp::uri::uri_to_path;
use crate::tools::edits::describe_lines;
use crate::tools::outline::{symbols_of_all, OutlineSymbol};
use crate::tools::path_filter::is_production_path;
use crate::tools::tsconfig::split_project_note;
use crate::tools::{
    ask_for_all, confine_symbol_query, finish_report, format_path_display, is_indexing, note_start,
    resolved_symbol, SourceLines, ToolBackend,
};

/// Levels of callers unless a request asks for another number.
pub const DEFAULT_DEPTH: usize = 3;

/// Even large programs rarely need more, and each level takes many requests.
pub const MAX_DEPTH: usize = 8;

/// Callers in a report. More would not be read.
const MAX_CALLERS: usize = 60;

/// Time after which no further callers are looked for, see [`crate::tools::find`].
const TIME_LIMIT: Duration = Duration::from_secs(40);

/// Lines that the list of names in an import may take.
const MAX_IMPORT_LINES: usize = 60;

/// Something that uses the function, and what uses that.
#[derive(Debug, Clone, Serialize)]
pub struct Caller {
    /// Empty for code that is not in a function or class.
    pub name: String,
    pub kind: String,
    pub path: String,
    /// 1-based lines with the uses.
    pub lines: Vec<u32>,
    pub callers: Vec<Caller>,
    /// Tests that use it, which are only counted.
    #[serde(skip_serializing_if = "is_zero")]
    pub tests: usize,
    /// Why `callers` is empty although there may be some.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unexplored: Option<Unexplored>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Unexplored {
    /// They are listed elsewhere in the report.
    Repeated,
    /// Too far from the function, or there were too many or not enough time.
    Limit,
}

#[expect(clippy::trivially_copy_pass_by_ref, reason = "serde requires this")]
fn is_zero(count: &usize) -> bool {
    *count == 0
}

/// Result of `callers`.
#[derive(Debug, Serialize)]
pub struct CallersSummary {
    /// The function itself, with its callers.
    pub root: Caller,
    /// Why there may be more.
    pub notes: Vec<String>,
    /// The server had not loaded the project yet.
    pub indexing: bool,
}

/// What references are attributed to.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
struct Place {
    file: PathBuf,
    /// 1-based line of the name, or 0 for code that is in nothing.
    line: u32,
}

/// A caller while the search goes on.
struct Node {
    name: String,
    kind: String,
    place: Place,
    lines: Vec<u32>,
    callers: Vec<usize>,
    tests: usize,
    unexplored: Option<Unexplored>,
    /// Whether it is a function that others can call.
    has_callers: bool,
}

/// A use of a function.
pub(crate) struct Use {
    pub(crate) file: PathBuf,
    /// 1-based.
    pub(crate) line: u32,
}

/// Finds the callers of `symbol` up to `depth` levels away.
pub async fn execute_callers(
    backend: &ToolBackend,
    file: &Path,
    symbol: &str,
    line_hint: Option<u32>,
    depth: usize,
) -> Result<CallersSummary> {
    let (file, root) = confine_symbol_query(file, symbol)?;
    let started = Instant::now();
    let first = uses_of(backend, &file, symbol, line_hint, &root, started).await?;
    let mut search = Search {
        backend,
        root: &root,
        started,
        deadline: started + TIME_LIMIT,
        with_tests: !is_production_path(&format_path_display(&file, Some(&root))),
        outlines: HashMap::new(),
        source: SourceLines::new(&root),
        nodes: vec![Node {
            name: first.name.clone(),
            kind: String::new(),
            place: Place {
                file: first.file.clone(),
                line: first.line,
            },
            lines: vec![first.line],
            callers: Vec::new(),
            tests: 0,
            unexplored: None,
            has_callers: true,
        }],
        indexing: first.indexing,
        gaps: first.gap.clone().into_iter().collect(),
        failed: 0,
    };
    let mut level = search.add_callers(vec![(0, first)]).await;
    for _ in 1..depth.clamp(1, MAX_DEPTH) {
        if level.is_empty() {
            break;
        }
        let found = search.ask(&level).await;
        level = search.add_callers(found).await;
    }
    for index in level {
        search.nodes[index].unexplored = Some(Unexplored::Limit);
    }

    let mut notes: Vec<String> = split_project_note(&file, &root).into_iter().collect();
    notes.extend(std::mem::take(&mut search.gaps));
    if search.failed > 0 {
        notes.push(format!(
            "the callers of {} more could not be determined in time",
            search.failed
        ));
    }
    if search.nodes.len() > MAX_CALLERS {
        notes.push(format!("stopped after {MAX_CALLERS} callers"));
    }
    let cwd = std::env::current_dir().ok();
    Ok(CallersSummary {
        root: search.tree(0, cwd.as_deref()),
        notes,
        indexing: search.indexing,
    })
}

/// The uses of a function according to its server.
pub(crate) struct Uses {
    pub(crate) name: String,
    /// Where the server found the name.
    file: PathBuf,
    /// 1-based.
    pub(crate) line: u32,
    /// Those in the workspace.
    pub(crate) uses: Vec<Use>,
    pub(crate) indexing: bool,
    /// Why there may be more uses.
    pub(crate) gap: Option<String>,
}

/// Returns the uses of `symbol` in `file`, both of which have to be in `root`. `line` is 1-based. For
/// `started`, see [`note_start`].
pub(crate) async fn uses_of(
    backend: &ToolBackend,
    file: &Path,
    symbol: &str,
    line: Option<u32>,
    root: &Path,
    started: Instant,
) -> Result<Uses> {
    let mut params = json!({
        "file": file.display().to_string(),
        "workspace_root": root.display().to_string(),
        "symbol": symbol,
        "line_hint": line
    });
    note_start(&mut params, started);
    let response = backend.request("lsp/impact", params, true).await?;
    let (name, position) = resolved_symbol(&response, symbol)?;
    // Servers spell the same path in different ways.
    let mut known: HashMap<&str, Option<PathBuf>> = HashMap::new();
    let mut uses = Vec::new();
    for location in response["references"].as_array().into_iter().flatten() {
        let line = location
            .pointer("/range/start/line")
            .and_then(Value::as_u64);
        let line = line.and_then(|line| u32::try_from(line).ok());
        let (Some(uri), Some(line)) = (location["uri"].as_str(), line) else {
            continue;
        };
        let file = known.entry(uri).or_insert_with(|| {
            let path = uri_to_path(uri).ok()?;
            confine_path_to_workspace(&path, root).ok()
        });
        if let Some(file) = file {
            uses.push(Use {
                file: file.clone(),
                line: line + 1,
            });
        }
    }
    Ok(Uses {
        name,
        file: file.to_path_buf(),
        line: position.line + 1,
        uses,
        indexing: is_indexing(&response),
        gap: response["gap"].as_str().map(str::to_string),
    })
}

struct Search<'a> {
    backend: &'a ToolBackend,
    root: &'a Path,
    started: Instant,
    deadline: Instant,
    /// Whether tests are listed like all others, because the function is part of one.
    with_tests: bool,
    outlines: HashMap<PathBuf, Vec<OutlineSymbol>>,
    source: SourceLines,
    /// The first one is the function itself.
    nodes: Vec<Node>,
    indexing: bool,
    /// Why there may be more uses.
    gaps: BTreeSet<String>,
    /// Callers whose own callers are unknown.
    failed: usize,
}

impl Search<'_> {
    /// Returns the uses of the nodes with these indexes, as far as there is an answer.
    async fn ask(&mut self, level: &[usize]) -> Vec<(usize, Uses)> {
        let answers = {
            let ask = |at: usize| {
                let node = &self.nodes[level[at]];
                let (file, line) = (&node.place.file, Some(node.place.line));
                uses_of(
                    self.backend,
                    file,
                    &node.name,
                    line,
                    self.root,
                    self.started,
                )
            };
            ask_for_all(level.len(), self.deadline, ask).await
        };
        let mut found = Vec::new();
        for (index, answer) in level.iter().zip(answers) {
            if let Some(Ok(uses)) = answer {
                self.indexing |= uses.indexing;
                self.gaps.extend(uses.gap.clone());
                found.push((*index, uses));
            } else {
                self.failed += 1;
                self.nodes[*index].unexplored = Some(Unexplored::Limit);
            }
        }
        found
    }

    /// Adds what contains the uses of each node, and returns the nodes that may have callers.
    async fn add_callers(&mut self, found: Vec<(usize, Uses)>) -> Vec<usize> {
        let mut files: Vec<PathBuf> = found
            .iter()
            .flat_map(|(_, uses)| uses.uses.iter().map(|found| found.file.clone()))
            .filter(|file| !self.outlines.contains_key(file))
            .collect();
        files.sort();
        files.dedup();
        let outlines = symbols_of_all(self.backend, &files, self.root, self.deadline).await;
        for (file, answer) in files.into_iter().zip(outlines) {
            // Without an outline, the file itself is the caller.
            let symbols = answer.and_then(Result::ok);
            let symbols = symbols.map_or_else(Vec::new, |(symbols, _)| symbols);
            self.outlines.insert(file, symbols);
        }

        let mut next = Vec::new();
        for (index, uses) in found {
            let mut callers: BTreeMap<Place, (Container, Vec<u32>)> = BTreeMap::new();
            for found in uses.uses {
                let Some(container) = self.container(&found, &uses.name) else {
                    continue;
                };
                let place = Place {
                    file: found.file,
                    line: container.line,
                };
                // It calls itself.
                if place == self.nodes[index].place {
                    continue;
                }
                let (_, lines) = callers.entry(place).or_insert((container, Vec::new()));
                if !lines.contains(&found.line) {
                    lines.push(found.line);
                }
            }
            for (place, (container, lines)) in callers {
                if container.is_test && !self.with_tests {
                    self.nodes[index].tests += 1;
                    continue;
                }
                if self.nodes.len() > MAX_CALLERS {
                    self.nodes[index].unexplored = Some(Unexplored::Limit);
                    break;
                }
                let is_known = place.line > 0 && self.nodes.iter().any(|node| node.place == place);
                let caller = self.nodes.len();
                self.nodes[index].callers.push(caller);
                if container.has_callers && !is_known {
                    next.push(caller);
                }
                self.nodes.push(Node {
                    name: container.name,
                    kind: container.kind,
                    place,
                    lines,
                    callers: Vec::new(),
                    tests: 0,
                    unexplored: is_known.then_some(Unexplored::Repeated),
                    has_callers: container.has_callers,
                });
            }
        }
        next
    }

    /// Returns what contains a use of `name`, or nothing if it is no use but a declaration or an
    /// import.
    fn container(&mut self, found: &Use, name: &str) -> Option<Container> {
        let symbols = self
            .outlines
            .get(&found.file)
            .map_or(&[][..], Vec::as_slice);
        let around = symbols_around(symbols, found.line);
        let is_declaration = around
            .iter()
            .any(|symbol| symbol.name_line == found.line && symbol.bare_name() == name);
        let index = found.line as usize - 1;
        if is_declaration || is_import(self.source.lines(&found.file), index) {
            return None;
        }
        let relative = format_path_display(&found.file, Some(self.root));
        let is_test = !is_production_path(&relative)
            || around.iter().any(|symbol| {
                matches!(symbol.kind.as_str(), "mod" | "namespace")
                    && matches!(symbol.name.as_str(), "test" | "tests")
            });
        Some(Container {
            is_test,
            ..Container::of(&around)
        })
    }

    /// Turns the node at `index` and all that belongs to it into a part of the report.
    fn tree(&self, index: usize, cwd: Option<&Path>) -> Caller {
        let node = &self.nodes[index];
        Caller {
            name: node.name.clone(),
            kind: node.kind.clone(),
            path: format_path_display(&node.place.file, cwd),
            lines: node.lines.clone(),
            callers: node.callers.iter().map(|at| self.tree(*at, cwd)).collect(),
            tests: node.tests,
            unexplored: node.unexplored.filter(|_| node.has_callers),
        }
    }
}

/// The function, or else the class, that a line of code belongs to.
#[derive(Debug, PartialEq, Eq)]
struct Container {
    name: String,
    kind: String,
    /// 1-based line of the name, or 0.
    line: u32,
    is_test: bool,
    has_callers: bool,
}

impl Container {
    /// Chooses among all symbols `around` a line, the outermost first.
    fn of(around: &[&OutlineSymbol]) -> Self {
        let is_module = |symbol: &OutlineSymbol| {
            matches!(symbol.kind.as_str(), "file" | "mod" | "namespace" | "pkg")
        };
        let mut best: Option<&OutlineSymbol> = None;
        for symbol in around {
            let is_in_function = best.is_some_and(|best| !best.is_container());
            // A variable in a function is a part of it. What is passed to another function has no
            // name of its own.
            let is_candidate = symbol.is_function() || symbol.is_container() || !is_in_function;
            if is_candidate && !is_module(symbol) && symbol.has_name()
                || symbol.is_container() && !is_module(symbol)
            {
                best = Some(symbol);
            }
        }
        best.map_or_else(
            || Self {
                name: String::new(),
                kind: String::new(),
                line: 0,
                is_test: false,
                has_callers: false,
            },
            |symbol| Self {
                name: if symbol.is_container() {
                    symbol.name.clone()
                } else {
                    symbol.bare_name().to_string()
                },
                kind: symbol.kind.clone(),
                line: symbol.name_line,
                is_test: false,
                has_callers: !symbol.is_container(),
            },
        )
    }
}

/// Returns the symbols that contain the 1-based `line`, the outermost first.
pub(crate) fn symbols_around(symbols: &[OutlineSymbol], line: u32) -> Vec<&OutlineSymbol> {
    let mut around = Vec::new();
    let mut level = symbols;
    // The smallest one, since a line may be part of several.
    while let Some(symbol) = level
        .iter()
        .filter(|symbol| (symbol.start_line..=symbol.end_line).contains(&line))
        .min_by_key(|symbol| symbol.end_line - symbol.start_line)
    {
        around.push(symbol);
        level = &symbol.children;
    }
    around
}

/// Returns true if the line at `index` belongs to a statement that imports or exports names.
pub(crate) fn is_import(lines: &[String], index: usize) -> bool {
    const STARTS: [&str; 9] = [
        "import ",
        "import{",
        "from ",
        "use ",
        "pub use ",
        "pub(crate) use ",
        "export {",
        "export *",
        "#include",
    ];
    let starts = |line: &str| {
        STARTS
            .iter()
            .any(|start| line.trim_start().starts_with(start))
    };
    let Some(line) = lines.get(index) else {
        return false;
    };
    if starts(line) {
        return true;
    }
    // One of many names between brackets.
    let is_list = |line: &str| !line.contains([';', '=', '(', ')', '"', '\'']);
    if !is_list(line.trim_end_matches([')', ';'])) {
        return false;
    }
    let first = index.saturating_sub(MAX_IMPORT_LINES);
    for line in lines[first..index].iter().rev() {
        if starts(line) {
            return line.trim_end().ends_with(['{', '(', ',']);
        }
        if !is_list(line) {
            return false;
        }
    }
    false
}

/// Formats the callers as a tree, in which each line is used by those indented below it.
pub fn format_callers_text(summary: &CallersSummary) -> String {
    let root = &summary.root;
    let line = root.lines.first().copied().unwrap_or_default();
    let mut lines = vec![format!(
        "Callers of '{}' ({}:{line}):",
        root.name, root.path
    )];
    if root.callers.is_empty() && root.tests == 0 {
        lines.push("  none".to_string());
    }
    push_callers(root, 1, &mut lines);
    if lines.iter().any(|line| line.ends_with(" ...")) {
        lines.push("Callers of lines that end with ... were not looked for.".to_string());
    }
    lines.extend(summary.notes.iter().map(|note| format!("Note: {note}")));
    if !summary.indexing && summary.notes.is_empty() {
        // Without this, agents search for the name to make sure, which costs far more.
        lines.push("[status: complete | every call that the language server knows]".to_string());
    }
    finish_report(lines, summary.indexing)
}

fn push_callers(of: &Caller, depth: usize, out: &mut Vec<String>) {
    let indent = "  ".repeat(depth);
    for caller in &of.callers {
        let name = match (caller.name.as_str(), caller.kind.as_str()) {
            ("", _) => "(top level)".to_string(),
            (name, "class" | "struct" | "enum" | "interface") => format!("{} {name}", caller.kind),
            (name, _) => name.to_string(),
        };
        let places = describe_lines(&caller.lines);
        let end = match caller.unexplored {
            None => "",
            Some(Unexplored::Repeated) => " (repeated)",
            Some(Unexplored::Limit) => " ...",
        };
        out.push(format!("{indent}{name}  {}:{places}{end}", caller.path));
        push_callers(caller, depth + 1, out);
    }
    match of.tests {
        0 => {}
        1 => out.push(format!("{indent}and 1 test")),
        tests => out.push(format!("{indent}and {tests} tests")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::languages::Language;
    use crate::tools::outline::Word;

    fn symbol(
        kind: &str,
        name: &str,
        lines: (u32, u32),
        children: &[OutlineSymbol],
    ) -> OutlineSymbol {
        OutlineSymbol {
            word: Word::of(name, kind, Language::Java),
            name: name.to_string(),
            kind: kind.to_string(),
            detail: None,
            start_line: lines.0,
            end_line: lines.1,
            name_line: lines.0,
            children: children.to_vec(),
        }
    }

    #[test]
    fn uses_belong_to_the_innermost_function_with_a_name() {
        let symbols = [
            symbol(
                "class",
                "Cart",
                (1, 20),
                &[
                    symbol("field", "size", (2, 2), &[]),
                    symbol(
                        "method",
                        "total(int)",
                        (4, 10),
                        &[
                            symbol("var", "sum", (5, 6), &[]),
                            symbol("fn", "each() callback", (7, 9), &[]),
                        ],
                    ),
                ],
            ),
            symbol(
                "var",
                "main",
                (22, 30),
                &[symbol("fn", "inner", (24, 26), &[])],
            ),
            symbol(
                "mod",
                "helpers",
                (32, 40),
                &[symbol("fn", "help", (33, 34), &[])],
            ),
        ];
        let of = |line| {
            let container = Container::of(&symbols_around(&symbols, line));
            (container.name, container.line, container.has_callers)
        };
        let named = |name: &str, line, has_callers| (name.to_string(), line, has_callers);
        assert_eq!(of(5), named("total", 4, true));
        assert_eq!(of(8), named("total", 4, true));
        assert_eq!(of(2), named("size", 2, true));
        assert_eq!(of(12), named("Cart", 1, false));
        assert_eq!(of(23), named("main", 22, true));
        assert_eq!(of(25), named("inner", 24, true));
        assert_eq!(of(33), named("help", 33, true));
        for line in [36, 50] {
            assert_eq!(of(line), named("", 0, false));
        }
    }

    #[test]
    fn imports_are_no_uses() {
        let lines: Vec<String> = "\
import { total } from './cart'
import {
  total,
  other as total2,
} from './cart'
from cart import (
    total,
)
use crate::cart::{
    a, total,
};
const total = 1
call(
  total,
)
const list = {
  total,
}
export { total }
#include \"total.h\""
            .lines()
            .map(ToString::to_string)
            .collect();
        let imports: Vec<usize> = (0..lines.len())
            .filter(|at| is_import(&lines, *at))
            .collect();
        assert_eq!(imports, [0, 1, 2, 3, 5, 6, 7, 8, 9, 10, 18, 19]);
        assert!(!is_import(&lines, 99));
    }

    #[test]
    fn the_report_is_a_tree() {
        let caller = |name: &str, lines: &[u32], callers: &[Caller]| Caller {
            name: name.to_string(),
            kind: "fn".to_string(),
            path: "a.ts".to_string(),
            lines: lines.to_vec(),
            callers: callers.to_vec(),
            tests: 0,
            unexplored: None,
        };
        let mut summary = CallersSummary {
            root: caller("total", &[3], &[]),
            notes: Vec::new(),
            indexing: false,
        };
        assert_eq!(
            format_callers_text(&summary),
            "Callers of 'total' (a.ts:3):\n  none\n\
             [status: complete | every call that the language server knows]"
        );
        let mut deep = caller("main", &[30], &[]);
        deep.unexplored = Some(Unexplored::Limit);
        let mut again = caller("show", &[20], &[]);
        again.unexplored = Some(Unexplored::Repeated);
        let mut pay = caller("pay", &[10, 12], &[deep, again]);
        pay.tests = 2;
        summary.root.callers = vec![pay, caller("", &[40], &[])];
        summary.root.tests = 1;
        assert_eq!(
            format_callers_text(&summary),
            "Callers of 'total' (a.ts:3):
  pay  a.ts:10,12
    main  a.ts:30 ...
    show  a.ts:20 (repeated)
    and 2 tests
  (top level)  a.ts:40
  and 1 test
Callers of lines that end with ... were not looked for.
[status: complete | every call that the language server knows]"
        );
    }
}
