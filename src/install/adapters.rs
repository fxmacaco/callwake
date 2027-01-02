use std::path::Path;

use serde_json::{json, Map, Value};
use toml_edit::{Array, DocumentMut, Item, Table, Value as TomlValue};

use crate::error::{CallwakeError, Result};
use crate::install::files::{apply_edit, FileEdit};
use crate::install::{ClientTarget, PrintConfigFormat};

pub use crate::install::files::{ConfigAction, ConfigUpdate};

/// Renders a ready-to-paste MCP server snippet in JSON or TOML format.
pub fn render_config_snippet(format: PrintConfigFormat) -> String {
    match format {
        PrintConfigFormat::Json => serde_json::to_string_pretty(&json!({
            "mcpServers": {
                "callwake": {
                    "command": "callwake",
                    "args": ["mcp"]
                }
            }
        }))
        .unwrap_or_default(),
        PrintConfigFormat::Toml => {
            "[mcp_servers.callwake]\ncommand = \"callwake\"\nargs = [\"mcp\"]\n".to_string()
        }
    }
}

/// Adds `callwake` to a client's config file, or removes it. See [`apply_edit`].
pub fn apply_client_config(
    client: ClientTarget,
    path: &Path,
    uninstall: bool,
    dry_run: bool,
) -> Result<ConfigUpdate> {
    let edit = match client {
        ClientTarget::Codex => FileEdit {
            add: upsert_codex_toml,
            remove: remove_codex_toml,
        },
        ClientTarget::Claude | ClientTarget::Antigravity | ClientTarget::Gemini => FileEdit {
            add: upsert_mcp_servers_json,
            remove: remove_mcp_servers_json,
        },
        ClientTarget::Cursor => FileEdit {
            add: |raw| upsert_mcp_server(raw, &json!({ "type": "stdio" }), &Value::Null),
            remove: remove_mcp_servers_json,
        },
        ClientTarget::VsCode => FileEdit {
            add: |raw| {
                upsert_mcp_server(raw, &json!({ "type": "stdio" }), &json!({ "tools": ["*"] }))
            },
            remove: remove_mcp_servers_json,
        },
    };
    apply_edit(path, &edit, uninstall, dry_run)
}

/// Adds the post-edit hook to the settings of Claude Code, or removes it. See [`apply_edit`].
pub fn apply_claude_hook(path: &Path, uninstall: bool, dry_run: bool) -> Result<ConfigUpdate> {
    let edit = FileEdit {
        add: upsert_claude_hook_json,
        remove: remove_claude_hook_json,
    };
    apply_edit(path, &edit, uninstall, dry_run)
}

/// Tells whether an existing entry already starts the MCP server. The user may have written it, for
/// example with the full path of the binary because the client does not have the same `PATH`.
fn starts_callwake<'a>(command: Option<&str>, mut args: impl Iterator<Item = &'a str>) -> bool {
    let is_callwake = command.map(Path::new).is_some_and(|command| {
        let is_name = command.components().count() == 1;
        command.file_stem().is_some_and(|stem| stem == "callwake") && (is_name || command.is_file())
    });
    is_callwake && args.next() == Some("mcp") && args.next().is_none()
}

/// Losslessly inserts or updates `[mcp_servers.callwake]` in a TOML document using
/// `toml_edit`, preserving all existing user comments, ordering, and formatting.
pub fn upsert_codex_toml(raw: &str) -> Result<(String, bool)> {
    let mut doc = if raw.trim().is_empty() {
        DocumentMut::new()
    } else {
        raw.parse::<DocumentMut>()
            .map_err(|e| CallwakeError::Config(format!("failed to parse TOML config: {e}")))?
    };

    if !doc.contains_key("mcp_servers") {
        let mut servers = Table::new();
        servers.set_implicit(true);
        doc["mcp_servers"] = Item::Table(servers);
    }

    let not_a_table =
        || CallwakeError::Config("expected [mcp_servers] to be a TOML table".to_string());
    let existing = doc["mcp_servers"]
        .as_table_like()
        .ok_or_else(not_a_table)?
        .get("callwake");
    if let Some(entry) = existing.and_then(Item::as_table_like) {
        let args = entry.get("args").and_then(Item::as_array);
        let args = args.into_iter().flatten().filter_map(TomlValue::as_str);
        if starts_callwake(entry.get("command").and_then(Item::as_str), args) {
            return Ok((raw.to_string(), false));
        }
    }
    let mut callwake_tbl = existing
        .and_then(|entry| entry.clone().into_table().ok())
        .unwrap_or_else(Table::new);

    // Only a table of its own can contain another one.
    if doc["mcp_servers"].is_inline_table() {
        let servers = std::mem::take(&mut doc["mcp_servers"]);
        doc["mcp_servers"] = Item::Table(servers.into_table().map_err(|_| not_a_table())?);
    }
    let servers_tbl = doc["mcp_servers"].as_table_mut().ok_or_else(not_a_table)?;

    let mut args = Array::new();
    args.push("mcp");

    callwake_tbl["command"] = toml_edit::value("callwake");
    callwake_tbl["args"] = toml_edit::value(TomlValue::Array(args));
    servers_tbl["callwake"] = Item::Table(callwake_tbl);

    let rendered = doc.to_string();
    let changed = rendered != raw;
    Ok((rendered, changed))
}

/// Losslessly removes `[mcp_servers.callwake]` from a TOML document while preserving
/// all other tables and user comments.
pub fn remove_codex_toml(raw: &str) -> Result<(String, bool)> {
    if raw.trim().is_empty() {
        return Ok((raw.to_string(), false));
    }
    let mut doc = raw
        .parse::<DocumentMut>()
        .map_err(|e| CallwakeError::Config(format!("failed to parse TOML config: {e}")))?;

    let mut removed = false;
    let mut servers_empty = false;
    if let Some(servers_tbl) = doc.get_mut("mcp_servers").and_then(Item::as_table_like_mut) {
        if servers_tbl.remove("callwake").is_some() {
            removed = true;
        }
        servers_empty = servers_tbl.is_empty();
    }

    if removed && servers_empty {
        doc.remove("mcp_servers");
    }

    if !removed {
        return Ok((raw.to_string(), false));
    }

    Ok((doc.to_string(), true))
}

/// Surgically merges `mcpServers.callwake` into a JSON object while preserving
/// every other top-level key and existing MCP server entry.
///
/// An entry that already starts the server stays as it is. Otherwise, only its command changes.
pub fn upsert_mcp_servers_json(raw: &str) -> Result<(String, bool)> {
    upsert_mcp_server(raw, &Value::Null, &Value::Null)
}

/// Like [`upsert_mcp_servers_json`], for a client that wants more in the entry: what is in `before`
/// and `after` the command, unless it is there already.
fn upsert_mcp_server(raw: &str, before: &Value, after: &Value) -> Result<(String, bool)> {
    let mut root = parse_json_object(raw)?;
    let servers = member(&mut root, "mcpServers", || Value::Object(Map::new()));
    let servers = servers.as_object_mut().ok_or_else(|| {
        CallwakeError::Config("expected 'mcpServers' to be a JSON object".to_string())
    })?;

    let entry = servers.entry("callwake").or_insert(Value::Null);
    let command = entry.get("command").and_then(Value::as_str);
    let args = entry.get("args").and_then(Value::as_array);
    let args = args.into_iter().flatten().filter_map(Value::as_str);
    if starts_callwake(command, args) {
        return Ok((raw.to_string(), false));
    }
    if command.is_none() {
        // Not a program, but for example the address of a server.
        *entry = Value::Object(Map::new());
    }
    add_missing(entry, before);
    entry["command"] = json!("callwake");
    entry["args"] = json!(["mcp"]);
    add_missing(entry, after);
    Ok((render_json(&root)?, true))
}

fn add_missing(entry: &mut Value, members: &Value) {
    for (name, value) in members.as_object().into_iter().flatten() {
        if entry.get(name).is_none() {
            entry[name.as_str()] = value.clone();
        }
    }
}

fn parse_json_object(raw: &str) -> Result<Map<String, Value>> {
    if raw.trim().is_empty() {
        return Ok(Map::new());
    }
    let root: Value = serde_json::from_str(raw)
        .map_err(|e| CallwakeError::Config(format!("failed to parse JSON config: {e}")))?;
    match root {
        Value::Object(root) => Ok(root),
        _ => Err(CallwakeError::Config(
            "expected a JSON object at the top level of the config".to_string(),
        )),
    }
}

/// Returns the member `name` of `object`, after adding it if it is missing.
fn member<'a>(
    object: &'a mut Map<String, Value>,
    name: &str,
    default: impl FnOnce() -> Value,
) -> &'a mut Value {
    object.entry(name.to_string()).or_insert_with(default)
}

fn render_json(root: &Map<String, Value>) -> Result<String> {
    let mut rendered = serde_json::to_string_pretty(root)?;
    rendered.push('\n');
    Ok(rendered)
}

/// Surgically removes `mcpServers.callwake` from a JSON config while preserving all
/// other keys and MCP server entries.
pub fn remove_mcp_servers_json(raw: &str) -> Result<(String, bool)> {
    if raw.trim().is_empty() {
        return Ok((raw.to_string(), false));
    }

    let mut root: Value = serde_json::from_str(raw)
        .map_err(|e| CallwakeError::Config(format!("failed to parse JSON config: {e}")))?;

    let Some(root_obj) = root.as_object_mut() else {
        return Ok((raw.to_string(), false));
    };

    let Some(servers_obj) = root_obj
        .get_mut("mcpServers")
        .and_then(Value::as_object_mut)
    else {
        return Ok((raw.to_string(), false));
    };

    if servers_obj.shift_remove("callwake").is_none() {
        return Ok((raw.to_string(), false));
    }

    let mut rendered = serde_json::to_string_pretty(&root)?;
    rendered.push('\n');
    Ok((rendered, true))
}

/// Tells whether `handler` is an entry of the hooks in which callwake answers Claude Code, however it
/// is started and with whatever further options.
fn is_claude_hook(handler: &Value) -> bool {
    let command = handler.get("command").and_then(Value::as_str);
    let args = handler.get("args").and_then(Value::as_array);
    let args = args.into_iter().flatten().filter_map(Value::as_str);
    let line: Vec<&str> = command.into_iter().chain(args).collect();
    let line = line.join(" ");
    let mut words = line.split_whitespace();
    line.contains("callwake") && words.any(|word| word == "hook") && words.any(|w| w == "--claude")
}

fn hooks_of(group: &Value) -> impl Iterator<Item = &Value> {
    let hooks = group.get("hooks").and_then(Value::as_array);
    hooks.into_iter().flatten()
}

/// A hook in the settings of Claude Code.
struct ClaudeHook {
    event: &'static str,
    /// The tools before or after which it runs, for events about tools.
    matcher: Option<&'static str>,
    args: &'static [&'static str],
    /// In seconds. Longer than the hook waits for a result.
    timeout: u32,
}

/// See `tools::claude_hook` for what they do.
const CLAUDE_HOOKS: [ClaudeHook; 4] = [
    ClaudeHook {
        event: "PreToolUse",
        matcher: Some("Read|Edit|Write"),
        args: &["hook", "--claude"],
        timeout: 10,
    },
    ClaudeHook {
        event: "PostToolUse",
        matcher: Some("Edit|Write"),
        args: &["hook", "--claude"],
        timeout: 60,
    },
    ClaudeHook {
        event: "UserPromptSubmit",
        matcher: None,
        args: &["hook", "--claude"],
        timeout: 10,
    },
    ClaudeHook {
        event: "Stop",
        matcher: None,
        args: &["hook", "--claude", "--max-wait", "90"],
        timeout: 120,
    },
];

/// Adds `callwake hook --claude` to what Claude Code runs on each of its events, unless it is there
/// already.
pub fn upsert_claude_hook_json(raw: &str) -> Result<(String, bool)> {
    let mut root = parse_json_object(raw)?;
    let hooks = member(&mut root, "hooks", || Value::Object(Map::new()));
    let hooks = hooks
        .as_object_mut()
        .ok_or_else(|| CallwakeError::Config("expected 'hooks' to be a JSON object".to_string()))?;
    let mut is_changed = false;
    for hook in &CLAUDE_HOOKS {
        let groups = member(hooks, hook.event, || Value::Array(Vec::new()));
        let groups = groups.as_array_mut().ok_or_else(|| {
            CallwakeError::Config(format!(
                "expected 'hooks.{}' to be a JSON array",
                hook.event
            ))
        })?;
        if groups.iter().flat_map(hooks_of).any(is_claude_hook) {
            continue;
        }
        let mut group = Map::new();
        if let Some(matcher) = hook.matcher {
            group.insert("matcher".to_string(), json!(matcher));
        }
        // With `args`, no shell is started for it.
        let handler = json!({
            "type": "command",
            "command": "callwake",
            "args": hook.args,
            "timeout": hook.timeout
        });
        group.insert("hooks".to_string(), json!([handler]));
        groups.push(Value::Object(group));
        is_changed = true;
    }
    if !is_changed {
        return Ok((raw.to_string(), false));
    }
    Ok((render_json(&root)?, true))
}

/// Removes what [`upsert_claude_hook_json`] has added, and the lists that are empty without it.
pub fn remove_claude_hook_json(raw: &str) -> Result<(String, bool)> {
    let mut root = parse_json_object(raw)?;
    let mut is_removed = false;
    if let Some(hooks) = root.get_mut("hooks").and_then(Value::as_object_mut) {
        for hook in &CLAUDE_HOOKS {
            let Some(groups) = hooks.get_mut(hook.event).and_then(Value::as_array_mut) else {
                continue;
            };
            let mut is_here = false;
            groups.retain_mut(|group| {
                if !hooks_of(group).any(is_claude_hook) {
                    return true;
                }
                is_here = true;
                let handlers = group.get_mut("hooks").and_then(Value::as_array_mut);
                handlers.is_some_and(|handlers| {
                    handlers.retain(|handler| !is_claude_hook(handler));
                    !handlers.is_empty()
                })
            });
            if is_here && groups.is_empty() {
                hooks.shift_remove(hook.event);
            }
            is_removed |= is_here;
        }
        if is_removed && hooks.is_empty() {
            root.shift_remove("hooks");
        }
    }
    if !is_removed {
        return Ok((raw.to_string(), false));
    }
    Ok((render_json(&root)?, true))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn toml_upsert_and_remove_preserves_user_comments() {
        let original = "\
# User personal settings
model = \"default\" # inline user comment

[profiles.fast]
# Keep profile comment
timeout = 30
";
        let (installed, changed) = upsert_codex_toml(original).unwrap();
        assert!(changed);
        assert!(installed.contains("# User personal settings"));
        assert!(installed.contains("# inline user comment"));
        assert!(installed.contains("# Keep profile comment"));
        assert!(installed.contains("[mcp_servers.callwake]"));
        assert!(installed.contains("command = \"callwake\""));

        let (removed, did_remove) = remove_codex_toml(&installed).unwrap();
        assert!(did_remove);
        assert!(removed.contains("# User personal settings"));
        assert!(removed.contains("# inline user comment"));
        assert!(removed.contains("# Keep profile comment"));
        assert!(!removed.contains("callwake"));
    }

    #[test]
    fn json_merge_and_remove_preserves_unrelated_keys() {
        let original = r#"{
  "theme": "dark",
  "mcpServers": {
    "other": {
      "command": "other-mcp",
      "args": []
    }
  },
  "autoUpdates": false
}
"#;
        let (installed, changed) = upsert_mcp_servers_json(original).unwrap();
        assert!(changed);
        let parsed: Value = serde_json::from_str(&installed).unwrap();
        assert_eq!(parsed["theme"], "dark");
        assert_eq!(parsed["mcpServers"]["other"]["command"], "other-mcp");
        assert_eq!(parsed["mcpServers"]["callwake"]["command"], "callwake");
        assert_eq!(parsed["mcpServers"]["callwake"]["args"], json!(["mcp"]));

        let (removed, did_remove) = remove_mcp_servers_json(&installed).unwrap();
        assert!(did_remove);
        let parsed_after: Value = serde_json::from_str(&removed).unwrap();
        assert_eq!(parsed_after["theme"], "dark");
        assert_eq!(parsed_after["mcpServers"]["other"]["command"], "other-mcp");
        assert!(parsed_after["mcpServers"].get("callwake").is_none());
        assert_eq!(removed, original);
    }

    #[test]
    fn entries_that_start_the_server_are_kept() {
        let dir = tempfile::tempdir().unwrap();
        let binary = dir.path().join("callwake.exe");
        std::fs::write(&binary, "").unwrap();
        let binary = binary.to_str().unwrap();
        let entry = |command: &str| {
            let entry = json!({
                "type": "stdio", "command": command, "args": ["mcp"], "env": { "A": "b" }
            });
            json!({ "mcpServers": { "callwake": entry } }).to_string()
        };
        for command in ["callwake", "callwake.exe", binary] {
            let raw = entry(command);
            assert_eq!(upsert_mcp_servers_json(&raw).unwrap(), (raw, false));
            let raw = format!("mcp_servers.callwake = {{ command = '{command}', args = ['mcp'] }}");
            assert_eq!(upsert_codex_toml(&raw).unwrap(), (raw, false));
        }

        // The binary is gone, or it is another program.
        let gone = dir.path().join("old").join("callwake");
        for command in [gone.to_str().unwrap(), "npx"] {
            let (updated, is_changed) = upsert_mcp_servers_json(&entry(command)).unwrap();
            assert!(is_changed);
            let updated: Value = serde_json::from_str(&updated).unwrap();
            let expected: Value = serde_json::from_str(&entry("callwake")).unwrap();
            assert_eq!(updated, expected, "only the command changes");
        }
        let remote = r#"{"mcpServers":{"callwake":{"type":"http","url":"http://a"}}}"#;
        let (updated, _) = upsert_mcp_servers_json(remote).unwrap();
        let updated: Value = serde_json::from_str(&updated).unwrap();
        let expected = json!({ "command": "callwake", "args": ["mcp"] });
        assert_eq!(updated["mcpServers"]["callwake"], expected);
    }

    #[test]
    fn inline_toml_tables_are_edited_like_others() {
        for raw in [
            "mcp_servers = { other = { command = 'x' }, callwake = { command = 'old', env = { A = 'b' } } }\n",
            "[mcp_servers]\nother = { command = 'x' }\ncallwake = { command = 'old', env = { A = 'b' } }\n",
        ] {
            let (updated, is_changed) = upsert_codex_toml(raw).unwrap();
            assert!(is_changed);
            let doc: DocumentMut = updated.parse().unwrap();
            let servers = &doc["mcp_servers"];
            assert_eq!(servers["other"]["command"].as_str(), Some("x"), "{updated}");
            let entry = &servers["callwake"];
            assert_eq!(entry["command"].as_str(), Some("callwake"), "{updated}");
            assert_eq!(entry["env"]["A"].as_str(), Some("b"), "{updated}");

            let (removed, is_changed) = remove_codex_toml(raw).unwrap();
            assert!(is_changed);
            assert!(!removed.contains("callwake"), "{removed}");
            assert!(removed.contains("other"), "{removed}");
        }
    }

    #[test]
    fn claude_hook_is_added_once_and_removed_without_a_trace() {
        let original = r#"{
  "model": "opus",
  "hooks": {
    "PostToolUse": [
      {
        "matcher": "Edit|Write",
        "hooks": [
          {
            "type": "command",
            "command": "prettier --write"
          }
        ]
      }
    ],
    "Stop": [
      {
        "hooks": [
          {
            "type": "command",
            "command": "notify done"
          }
        ]
      }
    ]
  }
}
"#;
        for raw in [original, "{}\n", "{\n  \"model\": \"opus\"\n}\n"] {
            let (installed, is_changed) = upsert_claude_hook_json(raw).unwrap();
            assert!(is_changed);
            let settings: Value = serde_json::from_str(&installed).unwrap();
            let groups = settings["hooks"]["PostToolUse"].as_array().unwrap();
            let own = groups.last().unwrap();
            assert_eq!(own["matcher"], "Edit|Write");
            assert_eq!(own["hooks"][0]["args"], json!(["hook", "--claude"]));
            for event in ["Stop", "UserPromptSubmit"] {
                let groups = settings["hooks"][event].as_array().unwrap();
                let own = groups.last().unwrap();
                assert_eq!(own.get("matcher"), None);
                assert_eq!(own["hooks"][0]["command"], "callwake");
            }
            let again = upsert_claude_hook_json(&installed).unwrap();
            assert_eq!(again, (installed.clone(), false));

            let (removed, is_changed) = remove_claude_hook_json(&installed).unwrap();
            assert!(is_changed);
            assert_eq!(removed, raw);
            assert_eq!(remove_claude_hook_json(raw).unwrap(), (raw.into(), false));
        }
    }

    #[test]
    fn claude_hooks_of_the_user_are_told_apart() {
        // Written by hand, next to another one in the same group.
        let own =
            json!({ "type": "command", "command": "/opt/callwake hook --max-wait 5 --claude" });
        let other = json!({ "type": "command", "command": "callwake hook --file a.ts" });
        let mut settings = json!({ "hooks": {
            "PostToolUse": [{ "matcher": "Edit", "hooks": [own, other] }]
        } });
        // What an earlier version has set up is kept, and the rest is added.
        let (raw, is_changed) = upsert_claude_hook_json(&settings.to_string()).unwrap();
        assert!(is_changed);
        let updated: Value = serde_json::from_str(&raw).unwrap();
        let edit = &updated["hooks"]["PostToolUse"];
        assert_eq!(*edit, settings["hooks"]["PostToolUse"].take());
        assert_eq!(updated["hooks"]["Stop"][0]["hooks"][0]["timeout"], 120);
        assert_eq!(upsert_claude_hook_json(&raw).unwrap(), (raw.clone(), false));
        let (removed, is_changed) = remove_claude_hook_json(&raw).unwrap();
        assert!(is_changed);
        let removed: Value = serde_json::from_str(&removed).unwrap();
        let left = removed["hooks"]["PostToolUse"][0]["hooks"].as_array();
        let left = left.unwrap();
        assert_eq!(left.len(), 1);
        assert_eq!(left[0]["command"], "callwake hook --file a.ts");
        assert_eq!(removed["hooks"].as_object().unwrap().len(), 1);

        for wrong in [r#"{"hooks":[]}"#, r#"{"hooks":{"PostToolUse":{}}}"#, "[]"] {
            assert!(upsert_claude_hook_json(wrong).is_err(), "{wrong}");
        }
    }
}
