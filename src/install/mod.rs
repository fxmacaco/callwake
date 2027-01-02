pub mod adapters;
pub mod files;
pub mod rules;

use std::path::{Path, PathBuf};

use crate::error::{CallwakeError, Result};
use crate::install::adapters::{
    apply_claude_hook, apply_client_config, render_config_snippet, ConfigAction,
};
use crate::install::files::ConfigUpdate;
use crate::install::rules::{apply_rules_file, RulesAction};

pub use crate::install::files::backup_path;

/// MCP clients that `callwake install` sets up.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClientTarget {
    Codex,
    Claude,
    Antigravity,
    Gemini,
    Cursor,
    /// VS Code and the Copilot CLI, which share their configuration.
    VsCode,
}

impl ClientTarget {
    /// Returns all of them, always in the same order.
    pub const ALL: &'static [ClientTarget] = &[
        ClientTarget::Codex,
        ClientTarget::Claude,
        ClientTarget::Antigravity,
        ClientTarget::Gemini,
        ClientTarget::Cursor,
        ClientTarget::VsCode,
    ];

    /// Canonical CLI identifier for this client.
    pub fn id(self) -> &'static str {
        match self {
            Self::Codex => "codex",
            Self::Claude => "claude",
            Self::Antigravity => "antigravity",
            Self::Gemini => "gemini",
            Self::Cursor => "cursor",
            Self::VsCode => "vscode",
        }
    }

    /// Relative MCP configuration file path under the user's home directory.
    pub fn config_path(self, home: &Path) -> PathBuf {
        match self {
            Self::Codex => home.join(".codex").join("config.toml"),
            Self::Claude => home.join(".claude.json"),
            Self::Antigravity => home.join(".gemini").join("config").join("mcp_config.json"),
            Self::Gemini => home.join(".gemini").join("settings.json"),
            Self::Cursor => home.join(".cursor").join("mcp.json"),
            Self::VsCode => home.join(".copilot").join("mcp-config.json"),
        }
    }

    /// Relative behavioral rules file path under the user's home directory, if this client reads
    /// one for all projects. Two of them share theirs.
    pub fn rules_path(self, home: &Path) -> Option<PathBuf> {
        match self {
            Self::Codex => Some(home.join(".codex").join("AGENTS.md")),
            Self::Claude => Some(home.join(".claude").join("CLAUDE.md")),
            Self::Antigravity | Self::Gemini => Some(home.join(".gemini").join("GEMINI.md")),
            Self::Cursor => None,
            Self::VsCode => Some(home.join(".copilot").join("copilot-instructions.md")),
        }
    }

    /// File with the settings for the post-edit hook, if this client has one that can be set up.
    pub fn hook_path(self, home: &Path) -> Option<PathBuf> {
        match self {
            Self::Claude => Some(home.join(".claude").join("settings.json")),
            _ => None,
        }
    }

    /// Returns true if this client's configuration file or directory exists under `home`.
    pub fn is_detected(self, home: &Path) -> bool {
        let has_dir = |name: &str| home.join(name).is_dir();
        self.config_path(home).is_file()
            || match self {
                Self::Codex => has_dir(".codex"),
                Self::Claude => has_dir(".claude"),
                // Another client keeps its files in the same directory.
                Self::Antigravity => {
                    let own = ["config", "antigravity", "antigravity-cli"];
                    own.iter().any(|name| has_dir(&format!(".gemini/{name}")))
                }
                Self::Gemini => has_dir(".gemini") && !Self::Antigravity.is_detected(home),
                Self::Cursor => has_dir(".cursor"),
                Self::VsCode => [".copilot", ".vscode", ".vscode-insiders"]
                    .iter()
                    .any(|name| has_dir(name)),
            }
    }
}

/// Detects all supported MCP clients present under `home`.
pub fn detect_installed_clients(home: &Path) -> Vec<ClientTarget> {
    ClientTarget::ALL
        .iter()
        .copied()
        .filter(|client| client.is_detected(home))
        .collect()
}

/// Output format for `--print-config`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PrintConfigFormat {
    Json,
    Toml,
}

/// Options controlling `callwake install` execution.
#[derive(Debug, Clone)]
pub struct InstallOptions {
    pub targets: Vec<ClientTarget>,
    pub dry_run: bool,
    pub uninstall: bool,
    pub with_rules: bool,
    /// Also set up the post-edit hook of clients that have one.
    pub with_hook: bool,
    pub no_shortcut: bool,
    pub home_dir: Option<PathBuf>,
}

/// Outcome for a single client target operation.
#[derive(Debug, Clone)]
pub struct ClientOperationReport {
    pub client: ClientTarget,
    pub config_path: PathBuf,
    pub config_backup: Option<PathBuf>,
    pub config_action: ConfigAction,
    pub config_diff: Option<String>,
    pub rules_path: Option<PathBuf>,
    pub rules_backup: Option<PathBuf>,
    pub rules_action: Option<RulesAction>,
    pub rules_diff: Option<String>,
    /// The rules were asked for, but this client has no file for them.
    pub lacks_rules: bool,
    /// The file with the post-edit hook and what happened to it.
    pub hook: Option<(PathBuf, ConfigUpdate)>,
}

/// Action taken (or planned on dry-run) for the Windows Start Menu shortcut.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShortcutAction {
    Created,
    Updated,
    Removed,
    Unchanged,
}

/// Report describing the Windows Start Menu shortcut operation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShortcutReport {
    pub path: PathBuf,
    pub target: PathBuf,
    pub action: ShortcutAction,
}

/// Complete outcome of `callwake install`, including client configs and optional shortcut.
#[derive(Debug, Clone)]
pub struct InstallRunReport {
    pub clients: Vec<ClientOperationReport>,
    pub shortcut: Option<ShortcutReport>,
}

/// Resolves the user home directory from `override_dir` or platform environment variables.
pub fn resolve_home_dir(override_dir: Option<&Path>) -> Result<PathBuf> {
    if let Some(dir) = override_dir {
        return Ok(dir.to_path_buf());
    }

    #[cfg(windows)]
    {
        if let Ok(profile) = std::env::var("USERPROFILE") {
            if !profile.is_empty() {
                return Ok(PathBuf::from(profile));
            }
        }
        if let (Ok(drive), Ok(path)) = (std::env::var("HOMEDRIVE"), std::env::var("HOMEPATH")) {
            if !drive.is_empty() && !path.is_empty() {
                return Ok(PathBuf::from(format!("{drive}{path}")));
            }
        }
    }

    if let Ok(home) = std::env::var("HOME") {
        if !home.is_empty() {
            return Ok(PathBuf::from(home));
        }
    }

    Err(CallwakeError::Config(
        "unable to determine user home directory; pass --home <dir>".to_string(),
    ))
}

/// Computes the Windows Start Menu shortcut path (`callwake.lnk`).
///
/// Uses `%APPDATA%\Microsoft\Windows\Start Menu\Programs\callwake.lnk` when no
/// `--home` override is supplied; when `--home` is provided (e.g., isolated tests),
/// scopes the shortcut cleanly under `<home>\AppData\Roaming\...`.
pub fn windows_start_menu_shortcut_path(home_override: Option<&Path>) -> Option<PathBuf> {
    let appdata_base = if let Some(home) = home_override {
        home.join("AppData").join("Roaming")
    } else if let Ok(appdata) = std::env::var("APPDATA") {
        if !appdata.is_empty() {
            PathBuf::from(appdata)
        } else {
            resolve_home_dir(None).ok()?.join("AppData").join("Roaming")
        }
    } else {
        resolve_home_dir(None).ok()?.join("AppData").join("Roaming")
    };

    Some(
        appdata_base
            .join("Microsoft")
            .join("Windows")
            .join("Start Menu")
            .join("Programs")
            .join("callwake.lnk"),
    )
}

/// Renders a ready-to-paste MCP configuration snippet for `--print-config`.
pub fn print_config_snippet(format: PrintConfigFormat) -> String {
    render_config_snippet(format)
}

/// Executes install or uninstall across selected client targets and platform shortcuts.
pub fn run_install_full(opts: &InstallOptions) -> Result<InstallRunReport> {
    let home = resolve_home_dir(opts.home_dir.as_deref())?;
    let mut has_hook = opts.targets.iter().map(|client| client.hook_path(&home));
    if opts.with_hook && !has_hook.any(|path| path.is_some()) {
        return Err(CallwakeError::Config(
            "--with-hook sets up the post-edit hook of Claude Code; pass --client claude"
                .to_string(),
        ));
    }

    if !opts.dry_run {
        // A file that cannot be changed keeps the others from being changed as well.
        let preview = InstallOptions {
            dry_run: true,
            ..opts.clone()
        };
        change_clients(&preview, &home)?;
    }
    let clients = change_clients(opts, &home)?;
    let shortcut = apply_platform_shortcut(opts)?;
    Ok(InstallRunReport { clients, shortcut })
}

/// Returns true if a client that is not in `targets` has the server and reads the rules at `path`.
fn is_rules_file_in_use(path: &Path, targets: &[ClientTarget], home: &Path) -> bool {
    let others = ClientTarget::ALL.iter();
    let mut others = others.filter(|client| !targets.contains(client));
    others.any(|client| {
        let removal = || apply_client_config(*client, &client.config_path(home), true, true);
        client.rules_path(home).as_deref() == Some(path)
            && removal().is_ok_and(|update| update.action != ConfigAction::Unchanged)
    })
}

fn change_clients(opts: &InstallOptions, home: &Path) -> Result<Vec<ClientOperationReport>> {
    let mut reports = Vec::with_capacity(opts.targets.len());
    for &client in &opts.targets {
        let config_path = client.config_path(home);
        let at = |path: &Path, err: CallwakeError| {
            CallwakeError::Config(format!(
                "{} was not changed: {}. Nothing else was changed either. To leave it out, name \
                 the clients with --client, and add the server to it by hand, see 'callwake \
                 install --print-config json'",
                path.display(),
                err.user_message()
            ))
        };
        let cfg_res = apply_client_config(client, &config_path, opts.uninstall, opts.dry_run)
            .map_err(|err| at(&config_path, err))?;

        let rules_path = client.rules_path(home);
        let lacks_rules = rules_path.is_none() && opts.with_rules && !opts.uninstall;
        let rules_path = rules_path.filter(|path| {
            if opts.uninstall {
                path.is_file() && !is_rules_file_in_use(path, &opts.targets, home)
            } else {
                opts.with_rules
            }
        });
        let rules = match &rules_path {
            Some(path) => {
                let update = apply_rules_file(path, opts.uninstall, opts.dry_run);
                Some(update.map_err(|err| at(path, err))?)
            }
            None => None,
        };
        let rules_action = rules.as_ref().map(|update| update.action);
        let (rules_backup, rules_diff) =
            rules.map_or((None, None), |update| (update.backup, update.diff));

        // Without its program, a hook would fail after every edit. Settings that do not mention it are
        // none of our business, and may even be broken.
        let has_hook = |path: &Path| {
            std::fs::read_to_string(path).is_ok_and(|settings| settings.contains("--claude"))
        };
        let hook = client
            .hook_path(home)
            .filter(|path| opts.with_hook || (opts.uninstall && has_hook(path)));
        let hook = match hook {
            Some(path) => {
                let update = apply_claude_hook(&path, opts.uninstall, opts.dry_run)
                    .map_err(|err| at(&path, err))?;
                Some((path, update))
            }
            None => None,
        };

        reports.push(ClientOperationReport {
            client,
            config_path,
            config_backup: cfg_res.backup,
            config_action: cfg_res.action,
            config_diff: cfg_res.diff,
            rules_path,
            rules_backup,
            rules_action,
            rules_diff,
            lacks_rules,
            hook,
        });
    }
    Ok(reports)
}

fn apply_platform_shortcut(opts: &InstallOptions) -> Result<Option<ShortcutReport>> {
    if opts.no_shortcut {
        return Ok(None);
    }

    #[cfg(windows)]
    {
        let Some(lnk_path) = windows_start_menu_shortcut_path(opts.home_dir.as_deref()) else {
            return Ok(None);
        };
        let target = std::env::current_exe()?;
        let existed = lnk_path.exists();

        if opts.uninstall {
            if !existed {
                return Ok(Some(ShortcutReport {
                    path: lnk_path,
                    target,
                    action: ShortcutAction::Unchanged,
                }));
            }
            if !opts.dry_run {
                std::fs::remove_file(&lnk_path)?;
            }
            return Ok(Some(ShortcutReport {
                path: lnk_path,
                target,
                action: ShortcutAction::Removed,
            }));
        }

        let action = if existed {
            ShortcutAction::Updated
        } else {
            ShortcutAction::Created
        };

        if !opts.dry_run {
            create_windows_shortcut(&lnk_path, &target)?;
        }

        Ok(Some(ShortcutReport {
            path: lnk_path,
            target,
            action,
        }))
    }

    #[cfg(not(windows))]
    {
        let _ = opts;
        Ok(None)
    }
}

#[cfg(windows)]
fn create_windows_shortcut(lnk_path: &Path, target: &Path) -> Result<()> {
    use std::os::windows::process::CommandExt;
    use std::process::{Command, Stdio};

    if let Some(parent) = lnk_path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }

    let workdir = target
        .parent()
        .map(|p| p.to_path_buf())
        .unwrap_or_else(|| PathBuf::from("."));

    // Pass paths strictly via environment variables to avoid shell quoting issues.
    let ps_script = "\
$ws = New-Object -ComObject WScript.Shell; \
$sc = $ws.CreateShortcut($env:CALLWAKE_LNK_PATH); \
$sc.TargetPath = $env:CALLWAKE_LNK_TARGET; \
$sc.WorkingDirectory = $env:CALLWAKE_LNK_WORKDIR; \
$sc.Description = 'callwake local dashboard'; \
$sc.IconLocation = \"$($env:CALLWAKE_LNK_TARGET),0\"; \
$sc.Save()";

    let output = Command::new("powershell.exe")
        .creation_flags(windows_sys::Win32::System::Threading::CREATE_NO_WINDOW)
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-ExecutionPolicy",
            "Bypass",
            "-Command",
            ps_script,
        ])
        .env("CALLWAKE_LNK_PATH", lnk_path)
        .env("CALLWAKE_LNK_TARGET", target)
        .env("CALLWAKE_LNK_WORKDIR", &workdir)
        .stdin(Stdio::null())
        .output()?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(CallwakeError::Config(format!(
            "failed to create Windows Start Menu shortcut '{}': {}",
            lnk_path.display(),
            stderr.trim()
        )));
    }

    Ok(())
}

/// Renders a readable unified diff between `original` and `updated` for previewing
/// file modifications during `callwake install --dry-run`.
pub fn render_unified_diff(path: &Path, existed: bool, original: &str, updated: &str) -> String {
    let old_label = if existed {
        path.display().to_string()
    } else {
        "/dev/null".to_string()
    };
    let new_label = path.display().to_string();

    let old_lines: Vec<&str> = if existed {
        original.lines().collect()
    } else {
        Vec::new()
    };
    let new_lines: Vec<&str> = updated.lines().collect();

    let mut out = Vec::new();
    out.push(format!("--- {old_label}"));
    out.push(format!("+++ {new_label}"));

    if !existed {
        out.push(format!("@@ -0,0 +1,{} @@", new_lines.len()));
        for line in &new_lines {
            out.push(format!("+{line}"));
        }
        return out.join("\n");
    }

    let ops = diff_lines(&old_lines, &new_lines);
    let context = 2usize;

    // Identify indices of changed ops so we emit compact hunks with context.
    let changed_indices: Vec<usize> = ops
        .iter()
        .enumerate()
        .filter_map(|(i, op)| match op {
            DiffOp::Equal(_) => None,
            DiffOp::Delete(_) | DiffOp::Insert(_) => Some(i),
        })
        .collect();

    if changed_indices.is_empty() {
        return out.join("\n");
    }

    let mut hunks: Vec<(usize, usize)> = Vec::new();
    for idx in changed_indices {
        let start = idx.saturating_sub(context);
        let end = (idx + context + 1).min(ops.len());
        if let Some(last) = hunks.last_mut() {
            if start <= last.1 {
                last.1 = last.1.max(end);
                continue;
            }
        }
        hunks.push((start, end));
    }

    for (start, end) in hunks {
        let mut old_line_no = 1usize;
        let mut new_line_no = 1usize;
        for op in &ops[..start] {
            match op {
                DiffOp::Equal(_) => {
                    old_line_no += 1;
                    new_line_no += 1;
                }
                DiffOp::Delete(_) => old_line_no += 1,
                DiffOp::Insert(_) => new_line_no += 1,
            }
        }

        let mut old_count = 0usize;
        let mut new_count = 0usize;
        for op in &ops[start..end] {
            match op {
                DiffOp::Equal(_) => {
                    old_count += 1;
                    new_count += 1;
                }
                DiffOp::Delete(_) => old_count += 1,
                DiffOp::Insert(_) => new_count += 1,
            }
        }

        out.push(format!(
            "@@ -{old_line_no},{old_count} +{new_line_no},{new_count} @@"
        ));
        for op in &ops[start..end] {
            match op {
                DiffOp::Equal(line) => out.push(format!(" {line}")),
                DiffOp::Delete(line) => out.push(format!("-{line}")),
                DiffOp::Insert(line) => out.push(format!("+{line}")),
            }
        }
    }

    out.join("\n")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DiffOp<'a> {
    Equal(&'a str),
    Delete(&'a str),
    Insert(&'a str),
}

fn diff_lines<'a>(old: &[&'a str], new: &[&'a str]) -> Vec<DiffOp<'a>> {
    // Most of a long file is the same. What is left is small enough for the table below, which
    // matters because a whole configuration may hold secrets that nobody asked to see.
    let start = old.iter().zip(new).take_while(|(a, b)| a == b).count();
    let (old_rest, new_rest) = (&old[start..], &new[start..]);
    let pairs = old_rest.iter().rev().zip(new_rest.iter().rev());
    let end = pairs.take_while(|(a, b)| a == b).count();
    let (old_middle, old_end) = old_rest.split_at(old_rest.len() - end);
    let new_middle = &new_rest[..new_rest.len() - end];

    let mut ops: Vec<DiffOp<'a>> = old[..start].iter().map(|l| DiffOp::Equal(l)).collect();
    ops.extend(diff_middle(old_middle, new_middle));
    ops.extend(old_end.iter().map(|l| DiffOp::Equal(l)));
    ops
}

fn diff_middle<'a>(old: &[&'a str], new: &[&'a str]) -> Vec<DiffOp<'a>> {
    let m = old.len();
    let n = new.len();

    // Guard quadratic table memory on huge files by falling back to simple block diff.
    if m.saturating_mul(n) > 250_000 {
        let mut ops = Vec::with_capacity(m + n);
        for &l in old {
            ops.push(DiffOp::Delete(l));
        }
        for &l in new {
            ops.push(DiffOp::Insert(l));
        }
        return ops;
    }

    let mut dp = vec![vec![0usize; n + 1]; m + 1];
    for i in (0..m).rev() {
        for j in (0..n).rev() {
            dp[i][j] = if old[i] == new[j] {
                dp[i + 1][j + 1] + 1
            } else {
                dp[i + 1][j].max(dp[i][j + 1])
            };
        }
    }

    let mut ops = Vec::with_capacity(m + n);
    let mut i = 0;
    let mut j = 0;
    while i < m && j < n {
        if old[i] == new[j] {
            ops.push(DiffOp::Equal(old[i]));
            i += 1;
            j += 1;
        } else if dp[i + 1][j] >= dp[i][j + 1] {
            ops.push(DiffOp::Delete(old[i]));
            i += 1;
        } else {
            ops.push(DiffOp::Insert(new[j]));
            j += 1;
        }
    }
    while i < m {
        ops.push(DiffOp::Delete(old[i]));
        i += 1;
    }
    while j < n {
        ops.push(DiffOp::Insert(new[j]));
        j += 1;
    }
    ops
}

/// Formats human-readable summary and dry-run diff previews for `callwake install`.
pub fn format_install_run_report(run: &InstallRunReport, dry_run: bool) -> String {
    let prefix = if dry_run { "[dry-run] " } else { "" };
    let mut lines = Vec::new();

    if run.clients.is_empty() {
        let clients: Vec<&str> = ClientTarget::ALL.iter().map(|client| client.id()).collect();
        lines.push(format!(
            "{prefix}No supported MCP client configurations detected. Pass --client <{}|all> or --print-config <json|toml>.",
            clients.join("|")
        ));
    }

    for r in &run.clients {
        let mut report = |what: &str,
                          action: ConfigAction,
                          path: &Path,
                          backup: Option<&Path>,
                          diff: Option<&str>| {
            let backup = backup.map_or_else(String::new, |backup| {
                format!(" (backup: {})", backup.display())
            });
            lines.push(format!(
                "{prefix}[{}] {what:<6} {action:?}: {}{backup}",
                r.client.id(),
                path.display()
            ));
            if dry_run {
                let diff = diff.unwrap_or_default().lines();
                lines.extend(diff.map(|line| format!("    {line}")));
            }
        };
        report(
            "config",
            r.config_action,
            &r.config_path,
            r.config_backup.as_deref(),
            r.config_diff.as_deref(),
        );
        if let (Some(path), Some(action)) = (&r.rules_path, r.rules_action) {
            report(
                "rules",
                action,
                path,
                r.rules_backup.as_deref(),
                r.rules_diff.as_deref(),
            );
        }
        if let Some((path, update)) = &r.hook {
            report(
                "hook",
                update.action,
                path,
                update.backup.as_deref(),
                update.diff.as_deref(),
            );
        }
        if r.lacks_rules {
            lines.push(format!(
                "{prefix}[{}] rules  None: this client only takes rules for all projects in its \
                 settings window",
                r.client.id()
            ));
        }
    }

    if let Some(sc) = &run.shortcut {
        lines.push(format!(
            "{prefix}[shortcut] {:?}: {} -> {}",
            sc.action,
            sc.path.display(),
            sc.target.display()
        ));
    }

    if dry_run {
        lines.push("Dry run complete: no files or shortcuts were modified.".to_string());
    }

    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;
    use std::fs;

    #[test]
    fn dry_run_prints_unified_diff_and_never_modifies_files_or_shortcuts() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();

        let claude_cfg = home.join(".claude.json");
        let original = r#"{
  "theme": "dark",
  "mcpServers": {
    "existing": {
      "command": "existing-mcp",
      "args": ["--stdio"]
    }
  }
}
"#;
        fs::write(&claude_cfg, original).unwrap();

        let detected = detect_installed_clients(home);
        assert_eq!(detected, vec![ClientTarget::Claude]);

        let opts = InstallOptions {
            targets: detected,
            dry_run: true,
            uninstall: false,
            with_rules: false,
            with_hook: false,
            no_shortcut: false,
            home_dir: Some(home.to_path_buf()),
        };

        let report = run_install_full(&opts).unwrap();
        assert_eq!(report.clients.len(), 1);
        assert_eq!(report.clients[0].config_action, ConfigAction::Updated);
        assert_eq!(
            report.clients[0].config_backup,
            Some(backup_path(&claude_cfg))
        );
        let diff = report.clients[0].config_diff.as_deref().unwrap();
        assert!(diff.contains("+++ "));
        assert!(diff.contains("+\"callwake\"") || diff.contains("+    \"callwake\""));

        let rendered = format_install_run_report(&report, true);
        assert!(rendered.contains("[dry-run]"));
        assert!(rendered.contains("Dry run complete: no files or shortcuts were modified."));

        // Assert zero filesystem side effects: original file untouched, no backup, no shortcut.
        assert_eq!(fs::read_to_string(&claude_cfg).unwrap(), original);
        assert!(!backup_path(&claude_cfg).exists());
        if let Some(sc_path) = windows_start_menu_shortcut_path(Some(home)) {
            assert!(!sc_path.exists());
        }
        #[cfg(windows)]
        {
            let sc = report.shortcut.as_ref().unwrap();
            assert_eq!(sc.action, ShortcutAction::Created);
            assert!(rendered.contains("[dry-run] [shortcut] Created:"));
        }
    }

    #[test]
    fn install_creates_callwake_bak_and_preserves_existing_mcp_servers() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();

        let claude_cfg = home.join(".claude.json");
        let original_json = r#"{
  "theme": "dark",
  "telemetry": false,
  "mcpServers": {
    "filesystem": {
      "command": "npx",
      "args": ["-y", "mcp-fs"]
    }
  }
}
"#;
        fs::write(&claude_cfg, original_json).unwrap();

        let codex_dir = home.join(".codex");
        fs::create_dir_all(&codex_dir).unwrap();
        let codex_cfg = codex_dir.join("config.toml");
        let original_toml = "\
# Keep this comment
model = \"default\"

[mcp_servers.other]
command = \"other-server\"
args = [\"--serve\"]
";
        fs::write(&codex_cfg, original_toml).unwrap();

        let opts = InstallOptions {
            targets: vec![ClientTarget::Claude, ClientTarget::Codex],
            dry_run: false,
            uninstall: false,
            with_rules: false,
            with_hook: false,
            no_shortcut: true,
            home_dir: Some(home.to_path_buf()),
        };

        let report = run_install_full(&opts).unwrap();
        assert!(report.shortcut.is_none());

        // Reversible backups must match exact original contents byte-for-byte.
        assert_eq!(
            fs::read_to_string(backup_path(&claude_cfg)).unwrap(),
            original_json
        );
        assert_eq!(
            fs::read_to_string(backup_path(&codex_cfg)).unwrap(),
            original_toml
        );

        // JSON preserves existing keys & pre-existing MCP server alongside callwake.
        let updated_json: Value =
            serde_json::from_str(&fs::read_to_string(&claude_cfg).unwrap()).unwrap();
        assert_eq!(updated_json["theme"], "dark");
        assert_eq!(updated_json["telemetry"], false);
        assert_eq!(updated_json["mcpServers"]["filesystem"]["command"], "npx");
        assert_eq!(
            updated_json["mcpServers"]["callwake"]["command"],
            "callwake"
        );

        // TOML preserves comments and pre-existing MCP server alongside callwake.
        let updated_toml = fs::read_to_string(&codex_cfg).unwrap();
        assert!(updated_toml.contains("# Keep this comment"));
        assert!(updated_toml.contains("[mcp_servers.other]"));
        assert!(updated_toml.contains("command = \"other-server\""));
        assert!(updated_toml.contains("[mcp_servers.callwake]"));
        assert!(updated_toml.contains("command = \"callwake\""));
    }

    #[cfg(windows)]
    #[test]
    fn windows_install_creates_and_removes_start_menu_shortcut() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        let lnk = windows_start_menu_shortcut_path(Some(home)).unwrap();
        assert!(!lnk.exists());

        let install_opts = InstallOptions {
            targets: Vec::new(),
            dry_run: false,
            uninstall: false,
            with_rules: false,
            with_hook: false,
            no_shortcut: false,
            home_dir: Some(home.to_path_buf()),
        };
        let report = run_install_full(&install_opts).unwrap();
        let sc = report.shortcut.unwrap();
        assert_eq!(sc.path, lnk);
        assert_eq!(sc.action, ShortcutAction::Created);
        assert!(lnk.is_file(), "expected Start Menu shortcut to be created");

        let uninstall_opts = InstallOptions {
            uninstall: true,
            ..install_opts
        };
        let uninst_report = run_install_full(&uninstall_opts).unwrap();
        assert_eq!(
            uninst_report.shortcut.unwrap().action,
            ShortcutAction::Removed
        );
        assert!(!lnk.exists(), "expected Start Menu shortcut to be removed");
    }

    #[test]
    fn long_files_only_show_the_lines_that_change() {
        let lines: Vec<String> = (0..5_000).map(|n| format!("secret {n}")).collect();
        let before = lines.join("\n");
        let after = before.replace("secret 3999\n", "secret 3999\nadded\n");
        let diff = render_unified_diff(Path::new("a"), true, &before, &after);
        let expected = "--- a\n+++ a\n@@ -3999,4 +3999,5 @@\n secret 3998\n secret 3999\n+added\n \
                        secret 4000\n secret 4001";
        assert_eq!(diff, expected);
    }

    #[test]
    fn clients_are_detected_by_their_own_files() {
        let detected = |dirs: &[&str], files: &[&str]| {
            let home = tempfile::tempdir().unwrap();
            for dir in dirs {
                fs::create_dir_all(home.path().join(dir)).unwrap();
            }
            for file in files {
                let file = home.path().join(file);
                fs::create_dir_all(file.parent().unwrap()).unwrap();
                fs::write(file, "{}").unwrap();
            }
            let clients = detect_installed_clients(home.path()).into_iter();
            clients.map(ClientTarget::id).collect::<Vec<_>>()
        };
        assert!(detected(&[], &[]).is_empty());
        assert_eq!(detected(&[".gemini"], &[]), ["gemini"]);
        assert_eq!(detected(&[".gemini/antigravity"], &[]), ["antigravity"]);
        assert_eq!(detected(&[".gemini/config"], &[]), ["antigravity"]);
        let both = detected(&[".gemini/config"], &[".gemini/settings.json"]);
        assert_eq!(both, ["antigravity", "gemini"]);
        assert_eq!(detected(&[".cursor", ".vscode"], &[]), ["cursor", "vscode"]);
        assert_eq!(detected(&[], &[".copilot/mcp-config.json"]), ["vscode"]);
    }

    fn options(home: &Path, targets: &[ClientTarget]) -> InstallOptions {
        InstallOptions {
            targets: targets.to_vec(),
            dry_run: false,
            uninstall: false,
            with_rules: true,
            with_hook: false,
            no_shortcut: true,
            home_dir: Some(home.to_path_buf()),
        }
    }

    #[test]
    fn each_client_gets_the_entry_that_it_expects() {
        let home = tempfile::tempdir().unwrap();
        let home = home.path();
        let json = |path: &str| -> Value {
            serde_json::from_str(&fs::read_to_string(home.join(path)).unwrap()).unwrap()
        };
        let opts = options(home, ClientTarget::ALL);
        let report = run_install_full(&opts).unwrap();
        let text = format_install_run_report(&report, false);
        assert!(text.contains("[cursor] rules  None: "), "{text}");

        let entry = |path: &str| json(path)["mcpServers"]["callwake"].clone();
        let gemini = serde_json::json!({ "command": "callwake", "args": ["mcp"] });
        assert_eq!(entry(".gemini/settings.json"), gemini);
        let cursor = serde_json::json!({
            "type": "stdio", "command": "callwake", "args": ["mcp"]
        });
        assert_eq!(entry(".cursor/mcp.json"), cursor);
        let copilot = serde_json::json!({
            "type": "stdio", "command": "callwake", "args": ["mcp"], "tools": ["*"]
        });
        assert_eq!(entry(".copilot/mcp-config.json"), copilot);
        let rules = fs::read_to_string(home.join(".copilot/copilot-instructions.md")).unwrap();
        assert!(rules.contains("callwake:start"), "{rules}");

        // Everything that was created is gone again.
        let opts = InstallOptions {
            uninstall: true,
            ..opts
        };
        run_install_full(&opts).unwrap();
        for client in ClientTarget::ALL {
            assert!(!client.config_path(home).exists(), "{client:?}");
            let rules = client.rules_path(home);
            assert!(!rules.is_some_and(|path| path.exists()), "{client:?}");
        }
    }

    #[test]
    fn rules_stay_as_long_as_one_client_needs_them() {
        let home = tempfile::tempdir().unwrap();
        let home = home.path();
        let shared = [ClientTarget::Antigravity, ClientTarget::Gemini];
        run_install_full(&options(home, &shared)).unwrap();
        let rules = home.join(".gemini").join("GEMINI.md");
        let text = fs::read_to_string(&rules).unwrap();
        assert_eq!(text.matches("callwake:start").count(), 1, "{text}");

        for (client, is_kept) in [
            (ClientTarget::Gemini, true),
            (ClientTarget::Antigravity, false),
        ] {
            let opts = InstallOptions {
                uninstall: true,
                ..options(home, &[client])
            };
            run_install_full(&opts).unwrap();
            assert_eq!(rules.exists(), is_kept, "{client:?}");
        }
    }

    #[test]
    fn nothing_is_changed_if_one_file_cannot_be() {
        let home = tempfile::tempdir().unwrap();
        let settings = home.path().join(".gemini").join("settings.json");
        fs::create_dir_all(settings.parent().unwrap()).unwrap();
        let text = "{\n  // dark\n  \"theme\": \"x\"\n}\n";
        fs::write(&settings, text).unwrap();
        let opts = options(home.path(), ClientTarget::ALL);
        let error = run_install_full(&opts).unwrap_err().to_string();
        assert!(error.contains("settings.json was not changed"), "{error}");
        assert!(error.contains("--print-config json"), "{error}");
        assert_eq!(fs::read_to_string(&settings).unwrap(), text);
        assert!(!home.path().join(".claude.json").exists());
    }

    #[test]
    fn hook_is_set_up_and_removed_for_claude_only() {
        let home = tempfile::tempdir().unwrap();
        let settings = home.path().join(".claude").join("settings.json");
        std::fs::create_dir_all(settings.parent().unwrap()).unwrap();
        let original = "{\n    \"model\": \"opus\"\n}";
        std::fs::write(&settings, original).unwrap();
        let mut opts = InstallOptions {
            targets: ClientTarget::ALL.to_vec(),
            dry_run: false,
            uninstall: false,
            with_rules: false,
            with_hook: false,
            no_shortcut: true,
            home_dir: Some(home.path().to_path_buf()),
        };
        run_install_full(&opts).unwrap();
        assert_eq!(std::fs::read_to_string(&settings).unwrap(), original);

        opts.with_hook = true;
        let report = run_install_full(&opts).unwrap();
        let text = format_install_run_report(&report, false);
        assert!(text.contains("[claude] hook   Updated: "), "{text}");
        assert_eq!(text.matches(" hook ").count(), 1, "{text}");
        let installed = std::fs::read_to_string(&settings).unwrap();
        assert!(installed.contains("--claude"), "{installed}");

        // Uninstalling takes back everything, whatever the options say.
        (opts.with_hook, opts.uninstall) = (false, true);
        run_install_full(&opts).unwrap();
        assert_eq!(std::fs::read_to_string(&settings).unwrap(), original);

        std::fs::write(&settings, "// not JSON").unwrap();
        let report = run_install_full(&opts).unwrap();
        assert!(report.clients.iter().all(|client| client.hook.is_none()));

        opts.targets = vec![ClientTarget::Codex];
        (opts.with_hook, opts.uninstall) = (true, false);
        let error = run_install_full(&opts).unwrap_err().to_string();
        assert!(error.contains("--client claude"), "{error}");
    }
}
