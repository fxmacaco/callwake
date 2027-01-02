//! Describes a project in about a page: what is where, where it starts, and which files the others
//! need most, with what these are for.

use std::cmp::Reverse;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::Serialize;
use serde_json::Value;
use tokio::task::spawn_blocking;
use tokio::time::Instant;
use toml_edit::DocumentMut;

use crate::daemon::files::read_text_within;
use crate::daemon::root::Language;
use crate::error::{CallwakeError, Result};
use crate::tools::dependents::{overview, Overview};
use crate::tools::outline::{symbols_of_all, OutlineSymbol};
use crate::tools::path_filter::is_production_path;
use crate::tools::sources::read_source_files;
use crate::tools::{confine_to_current_workspace, finish_report, format_path_display, ToolBackend};

/// Files that are described, the most used ones first.
const MAX_FILES: usize = 20;

/// How many more are looked at, since some only name other files.
const SPARE_FILES: usize = 6;

/// Files that nothing imports.
const MAX_ENTRIES: usize = 6;

const MAX_DIRS: usize = 12;

/// Names listed for a file.
const MAX_NAMES: usize = 6;

const MAX_ABOUT_CHARS: usize = 110;

/// Files without an answer by then are listed without their symbols.
const TIME_LIMIT: Duration = Duration::from_secs(12);

/// A file in the map.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct MappedFile {
    pub path: String,
    pub lines: usize,
    /// How many other files import it.
    pub used_by: usize,
    /// What it says about itself.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub about: Option<String>,
    /// What it defines, with what is used most first, such as `fn total`.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub symbols: Vec<String>,
    /// How many more there are.
    pub omitted_symbols: usize,
}

/// Result of `map`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct MapSummary {
    pub path: String,
    /// What the manifest says about the project.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub about: Option<String>,
    pub files: usize,
    pub lines: usize,
    /// How many of the files are tests, examples and the like, which are not described.
    pub secondary_files: usize,
    /// Files by language, the most frequent first.
    pub languages: Vec<(String, usize)>,
    /// Files by directory, the largest first.
    pub directories: Vec<(String, usize)>,
    pub omitted_directories: usize,
    /// Files that use others, but that none imports.
    pub entries: Vec<MappedFile>,
    pub most_used: Vec<MappedFile>,
    /// Why something may be missing.
    pub notes: Vec<String>,
    /// A server had not loaded its project yet.
    pub indexing: bool,
}

/// What a look at the text of a file tells.
struct Text {
    lines: usize,
    about: Option<String>,
}

/// Describes the project or part of one in `dir`.
pub async fn execute_map(backend: &ToolBackend, dir: &Path) -> Result<MapSummary> {
    let (dir, root) = confine_to_current_workspace(dir)?;
    if !dir.is_dir() {
        return Err(CallwakeError::Protocol(format!(
            "'{}' is not a directory",
            format_path_display(&dir, None)
        )));
    }
    let read = {
        let (dir, root) = (dir.clone(), root.clone());
        spawn_blocking(move || {
            overview(&dir, &root, |path, text| Text {
                lines: text.lines().count(),
                about: Language::from_path(path)
                    .ok()
                    .and_then(|language| describe_itself(text, language)),
            })
        })
    };
    let (found, texts) = read.await.map_err(std::io::Error::from)?;
    let cwd = std::env::current_dir().ok();
    let name = dir.file_name().map(|name| name.to_string_lossy());
    let is_current = cwd.as_ref().and_then(|cwd| cwd.canonicalize().ok()) == Some(dir.clone());
    let mut summary = MapSummary {
        path: match name.filter(|_| is_current) {
            Some(name) => name.into_owned(),
            None => format_path_display(&dir, cwd.as_deref()),
        },
        about: project_description(&dir, &root),
        files: found.files.len(),
        lines: texts.iter().map(|text| text.lines).sum(),
        ..MapSummary::default()
    };
    if found.files.is_empty() {
        return Ok(summary);
    }
    if found.truncated {
        let note = "there are too many files to look at all of them, name a directory";
        summary.notes.push(note.to_string());
    }
    let is_secondary: Vec<bool> = found
        .files
        .iter()
        .map(|file| !is_production_path(&format_path_display(file, Some(&dir))))
        .collect();
    summary.secondary_files = is_secondary.iter().filter(|is| **is).count();
    count_places(&mut summary, &found.files, &dir);

    let (most_used, entries) = choose(&found, &texts, &is_secondary);
    let describe = |index: usize| MappedFile {
        path: format_path_display(&found.files[index], cwd.as_deref()),
        lines: texts[index].lines,
        used_by: found.users[index],
        about: texts[index].about.clone(),
        ..MappedFile::default()
    };
    summary.entries = entries.iter().map(|index| describe(*index)).collect();
    summary.most_used = most_used.iter().map(|index| describe(*index)).collect();

    let files: Vec<PathBuf> = most_used.iter().map(|i| found.files[*i].clone()).collect();
    let deadline = Instant::now() + TIME_LIMIT;
    let answers = symbols_of_all(backend, &files, &root, deadline).await;
    let mut symbols = Vec::new();
    for answer in answers {
        symbols.push(match answer {
            Some(Ok((symbols, indexing))) => {
                summary.indexing |= indexing;
                symbols
            }
            Some(Err(err)) => {
                let note = err.user_message();
                if !summary.notes.contains(&note) {
                    summary.notes.push(note);
                }
                Vec::new()
            }
            None => Vec::new(),
        });
    }
    let names: HashSet<String> = symbols
        .iter()
        .flatten()
        .map(|symbol| symbol.bare_name().to_string())
        .collect();
    let counts = spawn_blocking(move || files_with(&dir, &root, &names));
    let counts = counts.await.map_err(std::io::Error::from)?;
    let mut described = Vec::new();
    for ((mut file, symbols), path) in summary.most_used.drain(..).zip(symbols).zip(&files) {
        let language = Language::from_path(path)?;
        (file.symbols, file.omitted_symbols) = main_symbols(&symbols, &counts, language);
        let only_names_files = file.symbols.is_empty() && !symbols.is_empty();
        if !only_names_files {
            described.push(file);
        }
    }
    described.truncate(MAX_FILES);
    summary.most_used = described;
    Ok(summary)
}

/// Counts the files by language and directory.
fn count_places(summary: &mut MapSummary, files: &[PathBuf], dir: &Path) {
    let mut languages: BTreeMap<&str, usize> = BTreeMap::new();
    let mut directories: BTreeMap<String, usize> = BTreeMap::new();
    for file in files {
        if let Ok(language) = Language::from_path(file) {
            *languages.entry(language.display_name()).or_default() += 1;
        }
        let within = file
            .parent()
            .and_then(|parent| parent.strip_prefix(dir).ok());
        let within = within.unwrap_or(Path::new(""));
        let name = within.to_string_lossy().replace('\\', "/");
        *directories.entry(name).or_default() += 1;
    }
    let largest = |counts: Vec<(String, usize)>| {
        let mut counts = counts;
        counts.sort_by_key(|(_, count)| Reverse(*count));
        counts
    };
    let named = languages.into_iter().map(|(name, n)| (name.to_string(), n));
    summary.languages = largest(named.collect());
    let named = directories.into_iter().map(|(name, count)| {
        let name = if name.is_empty() {
            ".".to_string()
        } else {
            name
        };
        (name, count)
    });
    summary.directories = largest(named.collect());
    summary.omitted_directories = summary.directories.len().saturating_sub(MAX_DIRS);
    summary.directories.truncate(MAX_DIRS);
}

/// Returns the files that most others use, and those where programs start.
fn choose(found: &Overview, texts: &[Text], is_secondary: &[bool]) -> (Vec<usize>, Vec<usize>) {
    let production = || (0..found.files.len()).filter(|index| !is_secondary[*index]);
    let mut most_used: Vec<usize> = production().collect();
    // In a project with a single file, there is nothing else to show.
    let is_used = |index: &usize| found.users[*index] > 0 && texts[*index].lines > 0;
    if most_used.iter().any(is_used) {
        // Nobody learns anything from an empty `__init__.py`.
        most_used.retain(is_used);
    }
    most_used.sort_by_key(|index| Reverse((found.users[*index], texts[*index].lines)));
    most_used.truncate(MAX_FILES + SPARE_FILES);
    let mut entries: Vec<usize> = production()
        .filter(|index| found.users[*index] == 0 && !most_used.contains(index))
        .filter(|index| found.uses[*index] > 0 || is_named_like_entry(&found.files[*index]))
        .collect();
    entries.sort_by_key(|index| {
        let is_named = is_named_like_entry(&found.files[*index]);
        Reverse((is_named, found.uses[*index], texts[*index].lines))
    });
    entries.truncate(MAX_ENTRIES);
    (most_used, entries)
}

fn is_named_like_entry(file: &Path) -> bool {
    let stem = file.file_stem().and_then(|stem| stem.to_str());
    let stem = stem.unwrap_or_default().to_ascii_lowercase();
    [
        "main", "__main__", "index", "app", "server", "cli", "manage",
    ]
    .contains(&stem.as_str())
}

/// Counts in how many files below `dir` each of `names` occurs.
fn files_with(dir: &Path, root: &Path, names: &HashSet<String>) -> HashMap<String, usize> {
    let look = |_: &Path, text: String| {
        let is_part = |c: char| c.is_alphanumeric() || matches!(c, '_' | '$');
        let words = text.split(|c| !is_part(c));
        // Shells allow hyphens in names, and Ruby and Elixir have such as `valid?`.
        let is_wider_part = |c: char| is_part(c) || matches!(c, '-' | '?' | '!');
        let wider_words = text.split(|c| !is_wider_part(c));
        let words = words.chain(wider_words);
        let found: HashSet<String> = words.filter_map(|word| names.get(word).cloned()).collect();
        found
    };
    let mut counts: HashMap<String, usize> = HashMap::new();
    for name in read_source_files(dir, root, look).1.into_iter().flatten() {
        *counts.entry(name).or_default() += 1;
    }
    counts
}

/// Returns the symbols of a file that most others mention, and how many more it has.
fn main_symbols(
    symbols: &[OutlineSymbol],
    counts: &HashMap<String, usize>,
    language: Language,
) -> (Vec<String>, usize) {
    // In these, a module is what everything in the file belongs to.
    let has_modules = matches!(
        language,
        Language::Ruby | Language::Elixir | Language::Scala | Language::Custom(_)
    );
    let mut found: Vec<&OutlineSymbol> = Vec::new();
    let mut open: Vec<&OutlineSymbol> = symbols.iter().rev().collect();
    while let Some(symbol) = open.pop() {
        // It is spread over many files, and everything in C# is in one.
        let is_opened = match symbol.kind.as_str() {
            "namespace" | "pkg" => true,
            "mod" => has_modules && !symbol.children.is_empty(),
            _ => false,
        };
        if is_opened {
            open.extend(symbol.children.iter().rev());
            continue;
        }
        // An implementation has no name of its own, and a module is another file or its tests.
        let name = symbol.bare_name();
        let is_known = || found.iter().any(|known| known.bare_name() == name);
        if symbol.has_name() && symbol.kind != "mod" && !is_known() {
            found.push(symbol);
        }
    }
    let count = |symbol: &OutlineSymbol| counts.get(symbol.bare_name()).copied();
    // Stable, so that they stay in the order of the file.
    found.sort_by_key(|symbol| Reverse(count(symbol)));
    let omitted = found.len().saturating_sub(MAX_NAMES);
    found.truncate(MAX_NAMES);
    let names = found
        .iter()
        .map(|symbol| format!("{} {}", kind_of(symbol), symbol.bare_name()));
    (names.collect(), omitted)
}

fn kind_of(symbol: &OutlineSymbol) -> &str {
    match symbol.kind.as_str() {
        // There is no other kind for the name of a type.
        "type_param" => "type",
        kind => kind,
    }
}

/// Returns the first sentence of the comment that a file begins with, unless it is a license.
fn describe_itself(text: &str, language: Language) -> Option<String> {
    let mut lines = text.trim_start_matches('\u{feff}').lines().map(str::trim);
    let mut said = String::new();
    let mut quote = None;
    let in_text = match language {
        Language::Elixir => text.split_once("@moduledoc ").map(|(_, rest)| {
            let is_long = rest.trim_start().starts_with("\"\"\"");
            let quote = if is_long { "\"\"\"" } else { "\"" };
            rest.split(quote).nth(1).unwrap_or_default()
        }),
        Language::PowerShell => text.split_once(".SYNOPSIS").map(|(_, rest)| rest),
        _ => None,
    };
    if let Some(rest) = in_text {
        let paragraph = rest.trim_start().lines().map(str::trim);
        paragraph
            .take_while(|line| !line.is_empty())
            .for_each(|line| push_words(&mut said, line));
        lines = "".lines().map(str::trim);
    }
    let own_markers: Vec<&str>;
    let markers: &[&str] = match language {
        Language::Python
        | Language::Ruby
        | Language::Elixir
        | Language::PowerShell
        | Language::Bash => &["#"],
        Language::Lua | Language::Luau => &["---", "--"],
        Language::Vue | Language::Svelte => &["<!--", "//", "/**", "/*", "*/", "*"],
        Language::Custom(custom) => {
            own_markers = custom.line_comments.iter().map(String::as_str).collect();
            &own_markers
        }
        _ => &["//!", "///", "//", "/**", "/*", "*/", "*"],
    };
    for line in lines.by_ref().take(40) {
        if let Some(end) = quote {
            let (part, is_last) = line
                .split_once(end)
                .map_or((line, false), |(a, _)| (a, true));
            push_words(&mut said, part);
            if is_last || (part.is_empty() && !said.is_empty()) {
                break;
            }
            continue;
        }
        let is_directive = line.starts_with("#!")
            || line.starts_with("# -*-")
            || line.starts_with("# frozen_string_literal")
            || line.starts_with("# shellcheck")
            || line.starts_with("--!")
            || line.starts_with("<?php")
            || line.starts_with("'use ")
            || line.starts_with("\"use ");
        if is_directive || (line.is_empty() && said.is_empty()) {
            continue;
        }
        if language == Language::Python {
            let quotes = ["\"\"\"", "'''"];
            if let Some(end) = quotes.iter().find(|end| line.starts_with(**end)) {
                let rest = &line[end.len()..];
                if let Some((part, _)) = rest.split_once(*end) {
                    push_words(&mut said, part);
                    break;
                }
                push_words(&mut said, rest);
                quote = Some(*end);
                continue;
            }
        }
        let comment = markers.iter().find_map(|marker| line.strip_prefix(*marker));
        let Some(comment) = comment else {
            break;
        };
        let comment = comment.trim_end_matches("*/").trim_end_matches("-->");
        let comment = comment.trim();
        if comment.is_empty() && !said.is_empty() {
            break;
        }
        if !comment.starts_with('@') {
            push_words(&mut said, comment);
        }
    }
    let is_said = |word: &str| said.to_ascii_lowercase().contains(word);
    let is_license = ["copyright", "license", "eslint", "ts-nocheck", "generated"];
    if said.is_empty() || is_license.iter().any(|word| is_said(word)) {
        return None;
    }
    let end = said.find(". ").map_or(said.len(), |at| at + 1);
    Some(shorten(said[..end].trim_end_matches('.')))
}

fn push_words(text: &mut String, part: &str) {
    for word in part.split_whitespace() {
        if !text.is_empty() {
            text.push(' ');
        }
        text.push_str(word);
    }
}

fn shorten(text: &str) -> String {
    if text.chars().count() <= MAX_ABOUT_CHARS {
        return text.to_string();
    }
    let cut: String = text.chars().take(MAX_ABOUT_CHARS - 3).collect();
    let cut = cut.rsplit_once(' ').map_or(cut.as_str(), |(cut, _)| cut);
    format!("{cut}...")
}

/// Returns the description in the manifest in `dir`.
fn project_description(dir: &Path, root: &Path) -> Option<String> {
    let read = |name: &str| read_text_within(root, &dir.join(name)).ok();
    let from_json = |name: &str| {
        let manifest: Value = serde_json::from_str(&read(name)?).ok()?;
        Some(manifest["description"].as_str()?.to_string())
    };
    let from_toml = |name: &str, table: &str| {
        let manifest = read(name)?.parse::<DocumentMut>().ok()?;
        let description = manifest.get(table)?.get("description")?;
        Some(description.as_str()?.to_string())
    };
    // `description: "What it does"`, in YAML or in the options of `mix`.
    let from_option = |name: &str| {
        let manifest = read(name)?;
        let mut lines = manifest.lines().map(str::trim);
        let value = lines.find_map(|line| line.strip_prefix("description:"))?;
        let value = value.trim().trim_end_matches(',').trim_matches(['"', '\'']);
        let is_text = !value.is_empty() && !value.starts_with(['>', '|']) && !value.ends_with("()");
        is_text.then(|| value.to_string())
    };
    let found = from_json("package.json")
        .or_else(|| from_toml("Cargo.toml", "package"))
        .or_else(|| from_toml("pyproject.toml", "project"))
        .or_else(|| from_json("composer.json"))
        .or_else(|| from_option("pubspec.yaml"))
        .or_else(|| from_option("mix.exs"))?;
    let mut text = String::new();
    push_words(&mut text, &found);
    (!text.is_empty()).then(|| shorten(&text))
}

/// Formats the result for people and models.
pub fn format_map_text(summary: &MapSummary) -> String {
    if summary.files == 0 {
        return format!("{}: no source files", summary.path);
    }
    let counted = |counts: &[(String, usize)]| {
        let parts = counts.iter().map(|(name, count)| format!("{name} {count}"));
        parts.collect::<Vec<_>>().join(", ")
    };
    let noun = if summary.files == 1 { "file" } else { "files" };
    let mut lines = vec![format!(
        "{}: {} source {noun}, {} lines ({})",
        summary.path,
        summary.files,
        summary.lines,
        counted(&summary.languages)
    )];
    if summary.secondary_files > 0 {
        lines[0].push_str(&format!(
            ", {} of them tests or examples",
            summary.secondary_files
        ));
    }
    lines.extend(summary.about.clone());
    let mut directories = counted(&summary.directories);
    if summary.omitted_directories > 0 {
        directories.push_str(&format!(", and {} more", summary.omitted_directories));
    }
    lines.push(format!("Files by directory: {directories}"));
    let describe = |file: &MappedFile| {
        let noun = if file.lines == 1 { "line" } else { "lines" };
        let mut line = format!("  {} ({} {noun}", file.path, file.lines);
        if file.used_by > 0 {
            line.push_str(&format!(", used by {}", file.used_by));
        }
        line.push(')');
        if let Some(about) = &file.about {
            line.push_str(&format!(" {about}"));
        }
        if !file.symbols.is_empty() {
            line.push_str(&format!("\n    {}", file.symbols.join(", ")));
        }
        if file.omitted_symbols > 0 {
            line.push_str(&format!(", +{}", file.omitted_symbols));
        }
        line
    };
    if !summary.entries.is_empty() {
        lines.push("Not imported by others, so it may start here:".to_string());
        lines.extend(summary.entries.iter().map(describe));
    }
    if !summary.most_used.is_empty() {
        lines.push("Most used files, with what others mention most:".to_string());
        lines.extend(summary.most_used.iter().map(describe));
    }
    lines.extend(summary.notes.iter().map(|note| format!("Note: {note}")));
    finish_report(lines, summary.indexing)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::outline::Word;

    #[test]
    fn files_describe_themselves() {
        let rust = "//! Finds things.\n//! More of it.\n\nuse a;\n";
        let about = |text, language| describe_itself(text, language);
        assert_eq!(about(rust, Language::Rust).unwrap(), "Finds things");
        let script =
            "#!/usr/bin/env node\n'use strict';\n/**\n * Prices of\n * a cart\n *\n * x\n */\n";
        assert_eq!(
            about(script, Language::TypeScript).unwrap(),
            "Prices of a cart"
        );
        let python = "# -*- coding: utf-8 -*-\n\"\"\"Reads a file.\n\nMore.\n\"\"\"\n";
        assert_eq!(about(python, Language::Python).unwrap(), "Reads a file");
        assert_eq!(
            about("'''One line'''\n", Language::Python).unwrap(),
            "One line"
        );
        for (text, language) in [
            (
                "defmodule A do\n  @moduledoc \"\"\"\n  Counts\n  things.\n\n  More.\n  \"\"\"\nend\n",
                Language::Elixir,
            ),
            (
                "defmodule A do\n  @moduledoc \"Counts things.\"\nend\n",
                Language::Elixir,
            ),
            ("<?php\n// Counts things.\nnamespace A;\n", Language::Php),
            (
                "--!strict\n--- Counts things.\nlocal M = {}\n",
                Language::Luau,
            ),
            (
                "<#\n.SYNOPSIS\n    Counts things.\n.NOTES\n#>\n",
                Language::PowerShell,
            ),
            (
                "#!/bin/sh\n# shellcheck shell=sh\n# Counts things.\n",
                Language::Bash,
            ),
            (
                "<!-- Counts things. -->\n<script></script>",
                Language::Vue,
            ),
        ] {
            let said = about(text, language).unwrap_or_default();
            assert!(said.starts_with("Counts things"), "{language:?}: {said}");
        }
        assert_eq!(about("// Copyright 2026 A\nx();\n", Language::Go), None);
        assert_eq!(about("import a;\n// later\n", Language::Java), None);
        let long = format!("// {}\n", "word ".repeat(60));
        let long = about(&long, Language::Go).unwrap();
        assert!(long.ends_with("word...") && long.len() <= MAX_ABOUT_CHARS);
    }

    #[test]
    fn empty_files_are_left_out() {
        let found = |users: &[usize]| Overview {
            files: vec!["shop/__init__.py".into(), "shop/cart.py".into()],
            users: users.to_vec(),
            uses: vec![0, 1],
            truncated: false,
        };
        let texts = [0, 30].map(|lines| Text { lines, about: None });
        let (most_used, _) = choose(&found(&[9, 1]), &texts, &[false, false]);
        assert_eq!(most_used, [1]);
        // Nothing is left out if nothing else would be there.
        let (most_used, _) = choose(&found(&[9, 0]), &texts, &[false, false]);
        assert!(most_used.contains(&0));
    }

    #[test]
    fn what_others_mention_most_comes_first() {
        let symbol = |name: &str, kind: &str| OutlineSymbol {
            word: Word::of(name, kind, Language::Rust),
            name: name.to_string(),
            kind: kind.to_string(),
            detail: None,
            start_line: 1,
            end_line: 1,
            name_line: 1,
            children: Vec::new(),
        };
        let symbols = [
            symbol("helper", "fn"),
            symbol("Cart", "struct"),
            symbol("impl Cart", "object"),
            symbol("tests", "mod"),
            symbol("total", "fn"),
        ];
        let counts = HashMap::from([("Cart".to_string(), 7), ("total".to_string(), 2)]);
        let (names, omitted) = main_symbols(&symbols, &counts, Language::Rust);
        assert_eq!(names, ["struct Cart", "fn total", "fn helper"]);
        assert_eq!(omitted, 0);
        let mut module = symbol("Shop.Cart", "mod");
        module.children = vec![symbol("new", "fn"), symbol("total", "fn")];
        let (names, _) = main_symbols(&[module], &counts, Language::Elixir);
        assert_eq!(names, ["fn total", "fn new"]);
    }
}
