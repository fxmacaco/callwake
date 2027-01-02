//! How files use each other in languages where they are not just imported by their path.
//!
//! In most of these, a file can use what any other one defines. Like the rest of
//! [`dependents`](crate::tools::dependents), this only looks at the text.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};

use crate::daemon::files::read_text_within;
use crate::daemon::root::Language;
use crate::lsp::fuzzy::defined_names;
use crate::lsp::masking::{mask_comments, mask_non_code};
use crate::tools::changes::FileState;
use crate::tools::dependents::{normalize, Graph, Names, Past, Scan};

/// Longest path in a text that may be the one of a source file.
const MAX_PATH_BYTES: usize = 300;

/// Returns the language whose files can use each other's names together with those of `language`,
/// or `None` if they have to import them.
pub(super) fn name_group(language: Language) -> Option<Language> {
    match language {
        Language::Lua | Language::Luau => Some(Language::Lua),
        Language::Php
        | Language::Elixir
        | Language::Swift
        | Language::Scala
        | Language::Ruby
        | Language::PowerShell
        | Language::Bash
        | Language::Custom(_) => Some(language),
        _ => None,
    }
}

/// Returns true if a name that is gone is an error wherever it is still used.
fn reports_missing_names(group: Language) -> bool {
    !matches!(group, Language::PowerShell | Language::Bash)
}

/// Returns `name` as it is compared to others.
fn spelling(name: &str, group: Language) -> String {
    match group {
        Language::Php | Language::PowerShell => name.to_lowercase(),
        _ => name.to_string(),
    }
}

/// Reads what a file in `language` defines for others, and what it may use of them.
pub(super) fn scan_names(scan: &mut Scan, text: &str, language: Language) {
    let Some(group) = name_group(language) else {
        return;
    };
    scan.imports = named_files(text, language);
    if language == Language::Elixir {
        let modules = ElixirModules::read(&mask_non_code(text, language));
        scan.defines = modules.defines;
        scan.mentions = modules.mentions;
        return;
    }
    let names = visible_names(text, language).into_iter();
    scan.defines = names.map(|name| spelling(&name, group)).collect();
    // In the others, comments have types, and strings have the names of classes.
    let code = match language {
        Language::Swift | Language::Scala => mask_non_code(text, language),
        _ => text.to_string(),
    };
    let has_hyphens = matches!(language, Language::PowerShell | Language::Bash);
    let is_word = |c: char| c.is_alphanumeric() || c == '_' || (has_hyphens && c == '-');
    if matches!(language, Language::Custom(_)) {
        // `shop/core/money` is about one file, and not about `shop` as well.
        let words = code.split(|c| !is_word(c) && c != '/');
        let words = words.map(normalize);
        scan.mentions = words.filter(|word| !word.is_empty()).collect();
        return;
    }
    let words = code.split(|c| !is_word(c)).filter(|word| !word.is_empty());
    scan.mentions = words.map(|word| spelling(word, group)).collect();
    if has_hyphens {
        // Scripts give the same names to their variables, and mean their own.
        let defined = defined_names(text, language).into_iter();
        let code = mask_non_code(text, language);
        // Also those in functions.
        let assigned = code.match_indices('=').filter_map(|(at, _)| {
            let before = code[..at].trim_end_matches([' ', '+']);
            let start = before.rfind(|c| !is_word(c)).map_or(0, |at| at + 1);
            let name = &before[start..];
            let is_variable = group == Language::Bash || before[..start].ends_with('$');
            (is_variable && !name.is_empty()).then(|| name.to_string())
        });
        for name in defined.map(|(name, _)| name).chain(assigned) {
            scan.mentions.remove(&spelling(&name, group));
        }
    }
}

/// The modules of Elixir that a file is about, by their full names.
#[derive(Debug, Default)]
struct ElixirModules {
    defines: Vec<String>,
    mentions: HashSet<String>,
}

impl ElixirModules {
    /// Reads `code`, which has neither comments nor texts any more.
    fn read(code: &str) -> Self {
        let mut found = Self::default();
        // The modules around a line, each with its indentation.
        let mut around: Vec<(usize, String)> = Vec::new();
        // Short names, and what they stand for anywhere in the file.
        let mut aliases: HashMap<String, Vec<String>> = HashMap::new();
        let mut rest = code;
        while let Some(start) = rest.find(|c: char| c.is_ascii_uppercase() || c == '_') {
            let before = &code[..code.len() - rest.len() + start];
            rest = &rest[start..];
            let is_inside = before.ends_with(|c: char| c.is_alphanumeric() || "_:@.?".contains(c))
                && !before.ends_with("..")
                && !before.ends_with("::");
            let path = module_path(rest);
            if is_inside || path.is_empty() {
                let end = rest.find(|c: char| !c.is_alphanumeric() && c != '_');
                rest = &rest[end.unwrap_or(rest.len())..];
                continue;
            }
            rest = &rest[path.len()..];
            let line = before.rsplit('\n').next().unwrap_or(before);
            let indentation = line.len() - line.trim_start().len();
            let keyword = line.trim();
            let is_definition = ["defmodule", "defprotocol"].contains(&keyword);
            if is_definition {
                around.retain(|(indent, _)| *indent < indentation);
            }
            let outer = around.iter().rfind(|(indent, _)| *indent < indentation);
            let outer = outer.map(|(_, name)| name.as_str());
            let full = |path: &str, aliases: &HashMap<String, Vec<String>>| -> Vec<String> {
                if let Some(inner) = path.strip_prefix("__MODULE__") {
                    return outer
                        .map(|outer| format!("{outer}{inner}"))
                        .into_iter()
                        .collect();
                }
                let (first, last) = path.split_at(path.find('.').unwrap_or(path.len()));
                match aliases.get(first) {
                    Some(targets) => targets.iter().map(|all| format!("{all}{last}")).collect(),
                    None => vec![path.to_string()],
                }
            };
            if is_definition {
                let name = match outer {
                    Some(outer) => format!("{outer}.{path}"),
                    None => path.to_string(),
                };
                let (short, _) = path.split_at(path.find('.').unwrap_or(path.len()));
                if outer.is_some() {
                    let target = name[..name.len() - path.len() + short.len()].to_string();
                    aliases.entry(short.to_string()).or_default().push(target);
                }
                around.push((indentation, name.clone()));
                found.defines.push(name);
                continue;
            }
            // `alias Shop.{Cart, Price}`
            let mut named = Vec::new();
            if let Some(group) = rest.strip_prefix(".{") {
                let end = group.find('}').unwrap_or(group.len());
                for part in group[..end].split(',').map(str::trim) {
                    let part = module_path(part);
                    if !part.is_empty() {
                        named.extend(full(&format!("{path}.{part}"), &aliases));
                    }
                }
                rest = &group[end..];
            } else {
                named.extend(full(path, &aliases));
            }
            if keyword == "alias" {
                let line = rest.lines().next().unwrap_or_default();
                let chosen = line.split_once("as:").map(|(_, name)| name.trim());
                for name in &named {
                    let short = chosen.unwrap_or(name.rsplit('.').next().unwrap_or(name));
                    let targets = aliases.entry(short.to_string()).or_default();
                    targets.push(name.clone());
                }
            }
            found.mentions.extend(named);
        }
        found
    }
}

/// Returns the name of a module at the start of `text`, as far as its parts go.
fn module_path(text: &str) -> &str {
    let mut end = 0;
    loop {
        let rest = &text[end..];
        let rest = match end {
            0 => rest,
            _ => match rest.strip_prefix('.') {
                Some(rest) => rest,
                None => break,
            },
        };
        let length = rest.find(|c: char| !c.is_alphanumeric() && c != '_');
        let part = &rest[..length.unwrap_or(rest.len())];
        if !part.starts_with(|c: char| c.is_ascii_uppercase()) && (end > 0 || part != "__MODULE__")
        {
            break;
        }
        end = text.len() - rest.len() + part.len();
    }
    &text[..end]
}

/// Returns true if `name` ends with the whole parts of `last`.
fn ends_with_parts(name: &str, last: &str) -> bool {
    let rest = name.strip_suffix(last);
    rest.is_some_and(|rest| rest.is_empty() || rest.ends_with('.'))
}

/// Returns the lines in Ruby `code` with a module or class that only holds others. Every file of a
/// project opens it again, so that its name does not tell what belongs together.
fn ruby_namespaces(code: &str) -> HashSet<usize> {
    let lines: Vec<&str> = code.lines().collect();
    let is_type = |line: &str| line.starts_with("module ") || line.starts_with("class ");
    let indent = |line: &str| line.len() - line.trim_start().len();
    let is_namespace = |at: &usize| {
        let line = lines[*at];
        if !is_type(line.trim_start()) || line.contains(';') {
            return false;
        }
        let inside = lines[at + 1..]
            .iter()
            .filter(|line| !line.trim().is_empty());
        let inside: Vec<&&str> = inside
            .take_while(|inner| indent(inner) > indent(line))
            .collect();
        let Some(depth) = inside.iter().map(|inner| indent(inner)).min() else {
            return false;
        };
        let mut members = inside.iter().filter(|inner| indent(inner) == depth);
        members.all(|member| is_type(member.trim_start()) || member.trim() == "end")
    };
    (0..lines.len()).filter(is_namespace).collect()
}

/// Tells whether only the same file can use what `line` defines.
fn is_private(line: &str, language: Language) -> bool {
    let is_modifier = |word: &str| matches!(word, "private" | "fileprivate");
    language == Language::Swift && line.split_whitespace().take(3).any(is_modifier)
}

/// Returns the modules of the files of Swift packages by their number, as far as their places tell.
fn swift_modules(files: &[(usize, PathBuf)], scans: &[Scan]) -> HashMap<usize, String> {
    let mentions = |id: &usize, name: &str| scans[*id].mentions.contains(name);
    let is_manifest = |file: &PathBuf| file.file_name().is_some_and(|name| name == "Package.swift");
    let mut manifests = files
        .iter()
        .filter(|(_, file)| is_manifest(file))
        .peekable();
    // A manifest can give a module another directory, and a module can pass on what it imports.
    let is_unusual = manifests.peek().is_none()
        || manifests.any(|(id, _)| mentions(id, "path"))
        || files.iter().any(|(id, _)| mentions(id, "_exported"));
    if is_unusual {
        return HashMap::new();
    }
    let module_of = |file: &Path| {
        let dirs = file.parent()?.iter().filter_map(|dir| dir.to_str());
        let dirs: Vec<&str> = dirs.collect();
        let is_root = |dir: &&str| matches!(*dir, "Sources" | "Source" | "Tests" | "Plugins");
        let at = dirs.iter().rposition(is_root)?;
        dirs.get(at + 1).map(|dir| dir.replace('-', "_"))
    };
    let modules = files.iter();
    modules
        .filter_map(|(id, file)| Some((*id, module_of(file)?)))
        .collect()
}

/// Returns the names in `text` that other files can use without naming what they belong to.
fn visible_names(text: &str, language: Language) -> Vec<String> {
    let code = mask_non_code(text, language);
    let lines: Vec<&str> = code.lines().collect();
    let mut in_extension = false;
    let mut extends = Vec::with_capacity(lines.len());
    for line in &lines {
        let starts_block = !line.starts_with([' ', '\t', '}', ')']) && !line.trim().is_empty();
        if starts_block {
            let mut words = line.split(|c: char| !c.is_alphanumeric());
            in_extension = words.any(|word| ["extension", "implicit", "package"].contains(&word))
                && !is_private(line, language);
        }
        extends.push(in_extension);
    }
    let namespaces = match language {
        Language::Ruby => ruby_namespaces(&code),
        _ => HashSet::new(),
    };
    let is_visible = |line: usize| {
        if namespaces.contains(&line) {
            return false;
        }
        let Some(line_text) = lines.get(line) else {
            return false;
        };
        if is_private(line_text, language) {
            return false;
        }
        if !line_text.starts_with([' ', '\t']) {
            return !line_text.starts_with("local ");
        }
        let trimmed = line_text.trim_start();
        let has_word = |words: &[&str]| {
            let mut all = trimmed.split(|c: char| !c.is_alphanumeric() && c != '_');
            all.any(|word| words.iter().any(|w| word.eq_ignore_ascii_case(w)))
        };
        match language {
            Language::Php => {
                has_word(&["class", "interface", "trait", "enum"])
                    || trimmed.starts_with("function ")
            }
            Language::Swift => extends.get(line) == Some(&true),
            Language::Scala => {
                extends.get(line) == Some(&true)
                    || has_word(&["implicit", "given", "extension", "object", "class", "trait"])
            }
            Language::Ruby => trimmed.starts_with("class ") || trimmed.starts_with("module "),
            Language::PowerShell => has_word(&["function", "filter", "class", "enum"]),
            Language::Bash => trimmed.contains("()") || trimmed.starts_with("function "),
            _ => false,
        }
    };
    let names = defined_names(text, language).into_iter();
    let mut names: Vec<String> = names
        .filter(|(_, line)| is_visible(*line as usize))
        .map(|(name, _)| name)
        .collect();
    match language {
        Language::Lua | Language::Luau => {
            // Others get what belongs to those by `require`.
            let mut own = HashSet::new();
            let mut members = HashSet::new();
            for line in code.lines() {
                if let Some(rest) = line.strip_prefix("local ") {
                    let rest = rest.strip_prefix("function ").unwrap_or(rest);
                    let end = rest.find(['=', '(']).unwrap_or(rest.len());
                    let declared = rest[..end].split(',').map(|name| {
                        let name = name.trim();
                        name.split([' ', ':', '<']).next().unwrap_or(name)
                    });
                    own.extend(declared.map(str::to_string));
                    continue;
                }
                let line = line.strip_prefix("function ").unwrap_or(line);
                let end = line.find(|c: char| !c.is_alphanumeric() && c != '_');
                let (owner, rest) = line.split_at(end.unwrap_or(line.len()));
                if own.contains(owner) && rest.starts_with(['.', ':']) {
                    let name = rest[1..].split(|c: char| !c.is_alphanumeric() && c != '_');
                    members.extend(name.take(1).map(str::to_string));
                }
            }
            names.retain(|name| !own.contains(name) && !members.contains(name));
            for line in text.lines() {
                // `function Cart.total()` adds something to `Cart`.
                let owner = line.strip_prefix("function ").and_then(|rest| {
                    let end = rest.find(['.', ':'])?;
                    let owner = &rest[..end];
                    (!owner.contains('(') && !own.contains(owner)).then_some(owner)
                });
                let comment = line.trim_start().strip_prefix("---@");
                let annotated = comment.and_then(|annotation| {
                    let mut words = annotation.split_whitespace();
                    let kind = words.next()?;
                    let mut names = words.filter(|word| !word.starts_with('('));
                    let name = names.next()?.trim_end_matches(':');
                    ["class", "alias", "enum"].contains(&kind).then_some(name)
                });
                let name = owner.or(annotated).map(|name| name.split('<').next());
                names.extend(name.flatten().map(str::to_string));
            }
        }
        Language::Php => {
            let defined = text.match_indices("define(").filter_map(|(at, call)| {
                let rest = text[at + call.len()..].trim_start();
                let quote = rest.chars().next().filter(|c| matches!(c, '"' | '\''))?;
                Some(rest[1..].split(quote).next()?.to_string())
            });
            names.extend(defined);
        }
        _ => {}
    }
    names.sort();
    names.dedup();
    names
}

/// Returns the files that `text` names: by their path, or by the one of a module, with slashes.
fn named_files(text: &str, language: Language) -> Vec<String> {
    let mut found = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim_start();
        match language {
            Language::Ruby => {
                let calls = ["require_relative", "require", "load", "autoload"];
                if let Some(call) = calls.iter().find(|call| trimmed.starts_with(**call)) {
                    let is_relative = *call == "require_relative";
                    found.extend(quoted(trimmed).map(|name| match is_relative {
                        true => format!("./{name}"),
                        false => name.to_string(),
                    }));
                }
            }
            Language::Lua | Language::Luau => {
                for call in ["require", "dofile", "loadfile"] {
                    for (at, _) in trimmed.match_indices(call) {
                        let argument = &trimmed[at + call.len()..];
                        if argument.trim_start().starts_with(['(', '"', '\'', '[']) {
                            found.extend(lua_modules(argument));
                        }
                    }
                }
            }
            Language::PowerShell => {
                let lowercase = trimmed.to_lowercase();
                for call in ["import-module ", "using module "] {
                    if let Some(at) = lowercase.find(call) {
                        let module = lowercase[at + call.len()..].trim_start();
                        let module = module.trim_start_matches("-name ").trim_start();
                        let end = module.find([' ', ';', ')', '|']).unwrap_or(module.len());
                        let module = module[..end].trim_matches(['"', '\'']);
                        found.push(module.replace('\\', "/"));
                    }
                }
            }
            _ => {}
        }
    }
    // A path in a string, or after a command.
    let is_part = |c: char| c.is_alphanumeric() || "_-./\\$".contains(c);
    let paths = text.split(|c| !is_part(c)).filter(|word| {
        let path = Path::new(word);
        word.len() <= MAX_PATH_BYTES
            && word.contains('.')
            && Language::from_path(path).is_ok_and(|other| {
                name_group(other).is_some() && name_group(other) == name_group(language)
            })
    });
    found.extend(paths.map(|path| path.replace('\\', "/")));
    found.retain(|path| !path.is_empty() && path.len() <= MAX_PATH_BYTES);
    if language == Language::PowerShell {
        found
            .iter_mut()
            .for_each(|path| *path = path.to_lowercase());
    }
    found.sort();
    found.dedup();
    found
}

/// Returns the texts in quotes in `line`.
fn quoted(line: &str) -> impl Iterator<Item = &str> {
    let quote = if line.contains('"') { '"' } else { '\'' };
    line.split(quote).skip(1).step_by(2)
}

/// Returns the modules that the argument of `require` may lead to: a name with dots, a path, or
/// what a game has at some place in its tree.
fn lua_modules(argument: &str) -> Vec<String> {
    let has_quote = argument.contains(['"', '\'']);
    let end = argument.find(')').filter(|_| !has_quote);
    let argument = &argument[..end.unwrap_or(argument.len())];
    if has_quote {
        return quoted(argument)
            .map(|name| {
                let is_path = name.contains('/') || name.ends_with(".lua");
                let name = name.strip_suffix(".lua").unwrap_or(name);
                match is_path {
                    true => name.trim_start_matches('@').to_string(),
                    false => name.replace('.', "/"),
                }
            })
            .collect();
    }
    let mut words = argument.split(|c: char| !c.is_alphanumeric() && c != '_');
    let last = words.rfind(|word| !word.is_empty());
    last.into_iter().map(str::to_string).collect()
}

/// Returns what the directives of a file of Dart name.
pub(super) fn dart_imports(text: &str) -> Vec<String> {
    let code = mask_comments(text, Language::Dart);
    let mut found = Vec::new();
    for statement in code.split(';') {
        let statement = statement.trim_start();
        let is_directive = ["import", "export", "part", "augment"].iter().any(|word| {
            let rest = statement.strip_prefix(word);
            rest.is_some_and(|rest| rest.starts_with([' ', '\'', '"', '\n', '\r']))
        });
        if is_directive {
            // There may be one for each platform.
            found.extend(quoted(statement).map(str::to_string));
        } else if !statement.starts_with("library") && !statement.starts_with('@') {
            // Nothing can be imported after the first declaration.
            break;
        }
    }
    found
}

/// Returns the names of the components that the markup in `text` uses, as their files are called.
pub(super) fn used_components(text: &str) -> HashSet<String> {
    let mut found = HashSet::new();
    for tag in text.split('<').skip(1) {
        let end = tag.find(|c: char| !c.is_alphanumeric() && !"-_.".contains(c));
        let name = &tag[..end.unwrap_or(tag.len())];
        if name.starts_with(char::is_uppercase) {
            found.insert(name.to_string());
        } else if name.contains('-') {
            let mut pascal = String::new();
            for part in name.split('-') {
                let mut chars = part.chars();
                pascal.extend(chars.next().into_iter().flat_map(char::to_uppercase));
                pascal.push_str(chars.as_str());
            }
            found.insert(pascal);
        }
    }
    found
}

/// The files of a group of languages that share their names, by the key of one of them.
type NameGroups = BTreeMap<&'static str, (Language, Vec<(usize, PathBuf)>)>;

impl Graph {
    /// Returns the files of each group of languages that share their names.
    fn name_groups(&self) -> NameGroups {
        let mut groups = NameGroups::new();
        for (id, file) in self.files.iter().enumerate() {
            let group = Language::from_path(file).ok().and_then(name_group);
            if let Some(group) = group {
                let (_, files) = groups
                    .entry(group.config_key())
                    .or_insert_with(|| (group, Vec::new()));
                files.push((id, file.clone()));
            }
        }
        groups
    }

    /// Links files that mention what others define, or their names.
    pub(super) fn link_by_names(&mut self, scans: &[Scan]) {
        for (group, mut files) in self.name_groups().into_values() {
            let of_group: HashSet<usize> = files.iter().map(|(id, _)| *id).collect();
            if group == Language::Scala {
                // It uses classes of Java and Kotlin, and the other way around.
                files.extend(self.files_in(&[Language::Java, Language::Kotlin]));
            }
            let mut definers: HashMap<&str, Vec<usize>> = HashMap::new();
            let mut names = Names::default();
            for (id, file) in &files {
                for name in &scans[*id].defines {
                    definers.entry(name).or_default().push(*id);
                }
                if !of_group.contains(id) {
                    continue;
                }
                let path = self.relative(file);
                let path = match group {
                    Language::PowerShell => path.to_lowercase(),
                    _ => path,
                };
                names.add(&path, *id);
                let without_extension = path.rsplit_once('.').map(|(name, _)| name);
                if let Some(name) = without_extension {
                    names.add(name, *id);
                    if let Some(dir) = name.strip_suffix("/init") {
                        names.add(dir, *id);
                    }
                }
            }
            // Modules of Elixir by the last part of their names.
            let mut by_last: HashMap<&str, Vec<&str>> = HashMap::new();
            if group == Language::Elixir {
                for name in definers.keys() {
                    let last = name.rsplit('.').next().unwrap_or(name);
                    by_last.entry(last).or_default().push(name);
                }
            }
            let modules = match group {
                Language::Swift => swift_modules(&files, scans),
                _ => HashMap::new(),
            };
            let mut links = Vec::new();
            for (id, file) in &files {
                let scan = &scans[*id];
                let own: HashSet<&str> = scan.defines.iter().map(String::as_str).collect();
                let mut used: BTreeSet<usize> = BTreeSet::new();
                let mut mentions: Vec<&str> = scan.mentions.iter().map(String::as_str).collect();
                if matches!(group, Language::Custom(_)) {
                    // Nothing is known about how these files name each other.
                    mentions.retain(|name| {
                        let files = names.ending_with(name, 2);
                        used.extend(&files);
                        files.is_empty()
                    });
                    let parts = mentions.iter().flat_map(|name| name.split('/'));
                    mentions = parts.collect();
                    used.extend(mentions.iter().flat_map(|name| names.ending_with(name, 1)));
                }
                for name in mentions {
                    // What a file defines itself is meant first.
                    if own.contains(name) {
                        continue;
                    }
                    if let Some(files) = definers.get(name) {
                        used.extend(files);
                        continue;
                    }
                    // `use` may bring in a short name that is not explained in this file.
                    let last = name.rsplit('.').next().unwrap_or(name);
                    let similar = by_last.get(last).into_iter().flatten();
                    for full in similar.filter(|full| ends_with_parts(full, name)) {
                        used.extend(definers.get(*full).into_iter().flatten());
                    }
                }
                let dir = self.relative(file.parent().unwrap_or(file));
                for import in &scan.imports {
                    let beside = names.at(&normalize(&format!("{dir}/{import}")));
                    if beside.is_empty() {
                        used.extend(names.ending_with(&normalize(import), 1));
                    } else {
                        used.extend(beside);
                    }
                }
                let counts = |used: &usize| {
                    let is_imported = match (modules.get(id), modules.get(used)) {
                        (Some(own), Some(other)) => own == other || scan.mentions.contains(other),
                        _ => true,
                    };
                    is_imported && (of_group.contains(id) || of_group.contains(used))
                };
                links.extend(used.into_iter().filter(counts).map(|used| (*id, used)));
            }
            for (user, used) in links {
                self.link(user, used);
            }
        }
    }

    /// Links the files that may use names which the `changed` ones do not define any more.
    pub(super) fn link_past_names(&mut self, scans: &[Scan], changed: &[PathBuf], past: &Past) {
        let changed: HashSet<usize> = changed
            .iter()
            .filter_map(|file| self.ids.get(file).copied())
            .collect();
        let states: Option<HashMap<&PathBuf, FileState>> = past
            .0
            .map(|past| past.iter().map(|file| (&file.path, file.state)).collect());
        let mut links = Vec::new();
        for (group, files) in self.name_groups().into_values() {
            if !reports_missing_names(group) {
                continue;
            }
            let changed = files.iter().filter(|(id, _)| changed.contains(id));
            let changed: Vec<&(usize, PathBuf)> = changed.collect();
            // What was committed only uses names that were committed as well, see `link_past`.
            for (user, path) in &files {
                if states.as_ref().is_none_or(|all| all.contains_key(path)) {
                    links.extend(changed.iter().map(|(used, _)| (*user, *used)));
                }
            }
            for old in past.0.unwrap_or_default() {
                let language = Language::from_path(&old.path).ok();
                let Some(language) = language.filter(|l| name_group(*l) == Some(group)) else {
                    continue;
                };
                let gone: HashSet<String> = if group == Language::Elixir {
                    let code = mask_non_code(&old.removed, language);
                    ElixirModules::read(&code).defines.into_iter().collect()
                } else {
                    // Members count as well, as there is no telling what they belonged to.
                    let gone = defined_names(&old.removed, language).into_iter();
                    gone.map(|(name, _)| spelling(&name, group)).collect()
                };
                let mentions_gone = |mentions: &HashSet<String>| match group {
                    // The lines around a module inside of another one may still be there.
                    Language::Elixir => mentions
                        .iter()
                        .any(|name| gone.iter().any(|gone| ends_with_parts(name, gone))),
                    Language::Custom(_) => mentions
                        .iter()
                        .any(|name| name.split('/').any(|part| gone.contains(part))),
                    _ => gone.iter().any(|name| mentions.contains(name)),
                };
                let mut targets: Vec<usize> =
                    self.ids.get(&old.path).copied().into_iter().collect();
                if old.state == FileState::Deleted {
                    // It may have been moved, which looks like a deleted and a new file.
                    let took_over = changed.iter().filter(|(id, path)| {
                        let state = states.as_ref().and_then(|all| all.get(path));
                        let mut names = scans[*id].defines.iter();
                        state == Some(&FileState::Added)
                            && (path.file_name() == old.path.file_name()
                                || names.any(|name| gone.contains(name)))
                    });
                    targets.extend(took_over.map(|(id, _)| *id));
                }
                for (user, _) in &files {
                    if mentions_gone(&scans[*user].mentions) {
                        links.extend(targets.iter().map(|used| (*user, *used)));
                    }
                }
            }
        }
        for (user, used) in links {
            self.link(user, used);
        }
    }

    pub(super) fn link_dart(&mut self, scans: &[Scan]) {
        let files = self.files_in(&[Language::Dart]);
        let mut manifests = HashMap::new();
        let mut packages: HashMap<String, PathBuf> = HashMap::new();
        for (_, file) in &files {
            let package = self.closest(file, &mut manifests, |dir| {
                let manifest = read_text_within(&self.root, &dir.join("pubspec.yaml")).ok()?;
                let name = manifest
                    .lines()
                    .find_map(|line| line.strip_prefix("name:"))?;
                let name = name.split(" #").next()?.trim().trim_matches(['"', '\'']);
                Some((name.to_string(), dir.to_path_buf()))
            });
            packages.extend(package);
        }
        for (id, file) in &files {
            let dir = self.relative(file.parent().unwrap_or(file));
            for import in &scans[*id].imports {
                let path = match import.strip_prefix("package:") {
                    Some(name) => {
                        let Some((package, path)) = name.split_once('/') else {
                            continue;
                        };
                        let Some(dir) = packages.get(package) else {
                            continue;
                        };
                        format!("{}/lib/{path}", self.relative(dir))
                    }
                    None => format!("{dir}/{import}"),
                };
                let used = self.ids.get(&self.root.join(normalize(&path))).copied();
                if let Some(used) = used {
                    self.link(*id, used);
                }
            }
        }
    }

    pub(super) fn link_zig(&mut self, scans: &[Scan]) {
        let files = self.files_in(&[Language::Zig]);
        // Those that a build names are what others import by the name of a module.
        let mut modules: Vec<usize> = Vec::new();
        for (_, file) in &files {
            if file.file_name().is_none_or(|name| name != "build.zig") {
                continue;
            }
            let text = read_text_within(&self.root, file).unwrap_or_default();
            let code = mask_comments(&text, Language::Zig);
            let paths = code.lines().flat_map(quoted);
            let dir = file.parent().unwrap_or(file);
            let named = paths.filter(|path| path.ends_with(".zig"));
            let named = named.filter_map(|path| {
                let path = self.root.join(normalize(&self.relative(&dir.join(path))));
                self.ids.get(&path).copied()
            });
            modules.extend(named);
        }
        for (id, file) in &files {
            let dir = self.relative(file.parent().unwrap_or(file));
            for import in &scans[*id].imports {
                if import.ends_with(".zig") {
                    let path = self.root.join(normalize(&format!("{dir}/{import}")));
                    if let Some(used) = self.ids.get(&path).copied() {
                        self.link(*id, used);
                    }
                } else if !["std", "builtin"].contains(&import.as_str()) {
                    for used in modules.clone() {
                        self.link(*id, used);
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(text: &str, language: Language) -> Vec<String> {
        let mut names = visible_names(text, language);
        names.sort();
        names
    }

    #[test]
    fn visible_names_of_each_language() {
        for (language, text, expected) in [
            (
                Language::Php,
                "<?php\nnamespace A {\n  final class Cart {\n    public int $sum;\n    \
                 public function total() {}\n  }\n  function helper() {}\n}\ndefine('TAX', 1);\n",
                vec!["Cart", "TAX", "helper"],
            ),
            (
                Language::Lua,
                "---@class shop.Cart: Base\n---@class (exact) Item\nlocal M, sum = {}, 0\nfunction \
                 M.total() end\nfunction global() end\nTAX = 1\nlocal function own() end\nsum = \
                 own()\nfunction Shop.Cart:add() end\nM.tax = function() end\n",
                vec!["Cart", "Item", "Shop", "TAX", "add", "global", "shop.Cart"],
            ),
            (
                Language::Swift,
                "struct Cart {\n  func total() {}\n}\nextension Cart {\n  func tax() {}\n  \
                 private func own() {}\n}\nfunc free() {}\nprivate func hidden() {}\n\
                 fileprivate extension Cart {\n  func also() {}\n}\n",
                vec!["Cart", "free", "tax"],
            ),
            (
                Language::Scala,
                "package shop\nclass Cart:\n  def total = 1\nobject Cart\nextension (c: Cart)\n  \
                 def tax = 2\ndef free = 3\n",
                vec!["Cart", "free", "tax"],
            ),
            (
                Language::Ruby,
                "module Shop\n  class Cart\n    def total; end\n  end\nend\nTAX = 1\ndef free; \
                 end\n",
                vec!["Cart", "TAX", "free"],
            ),
            (
                Language::Ruby,
                "module Shop\n  VERSION = 1\n  class Cart\n  end\nend\nmodule Empty\nend\n",
                vec!["Cart", "Empty", "Shop"],
            ),
            (
                Language::PowerShell,
                "function Get-Cart {\n  $a = 1\n}\nif (1) {\n  Function New-Cart { }\n}\n",
                vec!["Get-Cart", "New-Cart"],
            ),
            (
                Language::Bash,
                "TAX=1\ntotal() {\n  local sum=1\n}\nif true; then\n  function tax {\n    :\n  }\nfi\n",
                vec!["TAX", "tax", "total"],
            ),
        ] {
            assert_eq!(names(text, language), expected, "{language:?}");
        }
    }

    #[test]
    fn scripts_mean_their_own_variables() {
        for (language, text) in [
            (
                Language::Bash,
                "HERE=1\nsum() {\n  local all=1\n  echo $HERE $all $TAX\n}\n",
            ),
            (
                Language::PowerShell,
                "$Here = 1\nfunction sum {\n  $all = 1\n  echo $here $ALL $TAX\n}\n",
            ),
        ] {
            let mut scan = Scan::default();
            scan_names(&mut scan, text, language);
            let mut mentions = scan.mentions.iter().map(|name| name.to_lowercase());
            assert!(mentions.any(|name| name == "tax"), "{language:?}");
            for own in ["here", "HERE", "all", "sum"] {
                assert!(!scan.mentions.contains(own), "{language:?}: {own}");
            }
        }
    }

    #[test]
    fn modules_of_elixir_go_by_their_full_names() {
        let code = "defmodule Shop.Cart do
  alias Shop.{Price, Core.Money}
  alias Shop.Core, as: C
  alias C.Tax
  use Shop.Web, :controller

  defmodule Item do
    defstruct [:name]
    def new, do: %__MODULE__{name: %Money{}}
  end

  @type t :: %Item{price: Money.Currency.t()}
  def total(x), do: Price.total(x) |> Tax.add() |> Repo.one() == :Nope
  def other, do: __MODULE__.Item.new()
  def map, do: &Enum.map(&1, fn _ -> !C.X.y() end)
end

defimpl Shop.Priced, for: Shop.Cart do
end
";
        let modules = ElixirModules::read(code);
        assert_eq!(modules.defines, ["Shop.Cart", "Shop.Cart.Item"]);
        let mut mentions: Vec<&str> = modules.mentions.iter().map(String::as_str).collect();
        mentions.sort_unstable();
        let expected = [
            "Enum",
            "Repo",
            "Shop.Cart",
            "Shop.Cart.Item",
            "Shop.Core",
            "Shop.Core.Money",
            "Shop.Core.Money.Currency",
            "Shop.Core.Tax",
            "Shop.Core.X",
            "Shop.Price",
            "Shop.Priced",
            "Shop.Web",
        ];
        assert_eq!(mentions, expected);
        assert!(ends_with_parts("Shop.Core.Money", "Money"));
        assert!(!ends_with_parts("Shop.MyMoney", "Money"));
    }

    #[test]
    fn named_files_of_each_language() {
        for (language, text, expected) in [
            (
                Language::Ruby,
                "require 'json'\nrequire_relative \"../cart\"\nload 'tasks/a.rb'\n",
                vec!["./../cart", "json", "tasks/a.rb"],
            ),
            (
                Language::Lua,
                "local a = require(\"shop.cart\")\nlocal b = require 'x'\ndofile('lib/c.lua')\n",
                vec!["lib/c", "lib/c.lua", "shop/cart", "x"],
            ),
            (
                Language::Luau,
                "local A = require(script.Parent.Cart)\nlocal b = require(\"@self/b\")\n",
                vec!["Cart", "self/b"],
            ),
            (
                Language::PowerShell,
                ". \"$PSScriptRoot\\Cart.ps1\"\nImport-Module Shop -Force\nusing module \
                 ./Lib.psm1\n",
                vec!["$psscriptroot/cart.ps1", "./lib.psm1", "shop"],
            ),
            (
                Language::Bash,
                "source \"$DIR/common.sh\"\n. ./lib/a.bash # b.txt\n",
                vec!["$DIR/common.sh", "./lib/a.bash"],
            ),
            (
                Language::Php,
                "<?php require __DIR__ . '/cart.php'; include \"a/b.php\";",
                vec!["/cart.php", "a/b.php"],
            ),
        ] {
            assert_eq!(named_files(text, language), expected, "{language:?}");
        }
    }

    #[test]
    fn directives_of_dart_and_zig() {
        let dart = "// import 'no.dart';\nlibrary shop;\nimport 'dart:io';\nimport 'a.dart'\n    \
                    if (dart.library.io) 'b.dart' show B;\nexport \"c.dart\";\npart 'd.g.dart';\n\
                    final x = 'e.dart';\nimport 'f.dart';\n";
        let expected = ["dart:io", "a.dart", "b.dart", "c.dart", "d.g.dart"];
        assert_eq!(dart_imports(dart), expected);

        let zig = "const std = @import(\"std\");\n// @import(\"no.zig\")\nconst a = @import( \
                   \"a/b.zig\").C;\n";
        assert_eq!(crate::lsp::zig::imports(zig), ["std", "a/b.zig"]);
    }

    #[test]
    fn components_in_markup() {
        let found = used_components("<div><cart-item :a='1'/><Price>a < b</Price><base-x/>");
        let mut found: Vec<String> = found.into_iter().collect();
        found.sort();
        assert_eq!(found, ["BaseX", "CartItem", "Price"]);
    }
}
