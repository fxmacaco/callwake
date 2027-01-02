use std::io::{self, Write};
use std::path::Path;
use std::time::{Duration, Instant};

use tokio::time::timeout;

use crate::daemon::logger::{default_log_dir, FileLogger};
use crate::error::Result;
use crate::lsp::diagnostics::DiagnosticsSummary;
use crate::lsp::verdict::{CheckStatus, Verdict};
use crate::stats::{detect_client, record_for_client};
use crate::tools::before::KnownErrors;
use crate::tools::check::{
    describe_errors_elsewhere, execute_check_on, failed_check, resolve_check_target_from,
    short_reason, single_line,
};
use crate::tools::{confine_to_workspace_of, format_path_display, ToolBackend};

/// What a hook has to say about an edited file.
pub(crate) struct HookReport {
    pub status: CheckStatus,
    /// Why the check is not complete.
    pub reason: Option<String>,
    /// See [`format_hook_report`].
    pub text: String,
}

/// Executes the post-edit hook `callwake hook --file <path>` and returns the status of the check.
///
/// Always prints a line starting with `[callwake]` that states whether the file was checked,
/// followed by its errors. A hook that says nothing cannot be told from one that did not work, so
/// it also says so if there is no answer within `max_wait`.
pub async fn execute_hook(file: &Path, max_wait: Duration) -> Result<CheckStatus> {
    let report = check_edited_file(
        &std::env::current_dir()?,
        file,
        max_wait,
        None,
        &KnownErrors::default(),
    )
    .await;
    let mut stdout = io::stdout().lock();
    stdout.write_all(report.text.as_bytes())?;
    stdout.flush()?;
    Ok(report.status)
}

/// Checks `file` with `dir` as the current directory, and records the call for `client`, which is
/// detected if it is not known. Errors that are `known` are only counted.
pub(crate) async fn check_edited_file(
    dir: &Path,
    file: &Path,
    max_wait: Duration,
    client: Option<&str>,
    known: &KnownErrors,
) -> HookReport {
    let logger = FileLogger::new(default_log_dir());
    let backend = ToolBackend::cli();
    let started = Instant::now();
    let check = async { execute_check_on(&backend, &resolve_check_target_from(dir, file)?).await };
    let mut summary = match timeout(max_wait, check).await {
        Ok(Ok(summary)) => summary,
        Err(_) => {
            let seconds = max_wait.as_secs();
            let mut summary = DiagnosticsSummary::default();
            summary.set_verdict(Verdict::partial(format!(
                "no answer within {seconds} s, run 'callwake check' on it later"
            )));
            summary
        }
        Ok(Err(err)) => {
            logger.warn(
                "hook",
                &format!("check failed for {}: {err}", file.display()),
            );
            failed_check(Some(file), &err)
        }
    };

    let canonical = confine_to_workspace_of(dir, file)
        .map_or_else(|_| file.to_path_buf(), |(canonical, _)| canonical);
    let old = known.take_from(&mut summary.diagnostics);
    let text = format_hook_report(&summary, old, &canonical, Some(dir));
    if summary.status != CheckStatus::Unavailable {
        record_for_client(
            "hook",
            Some(&canonical),
            started.elapsed(),
            text.len() as u64,
            &detect_client(client, "Unknown"),
        );
    }
    HookReport {
        status: summary.status,
        reason: short_reason(&summary),
        text,
    }
}

/// Formats the status of the check of `file`, followed by the errors that were found. There are `old`
/// ones more, which were there before the edit.
pub fn format_hook_report(
    summary: &DiagnosticsSummary,
    old: usize,
    file: &Path,
    cwd: Option<&Path>,
) -> String {
    let errors: Vec<_> = summary
        .diagnostics
        .iter()
        .filter(|d| d.is_failure())
        .collect();
    let display = format_path_display(file, cwd);
    let more = if summary.truncated_count > 0 && errors.len() == summary.diagnostics.len() {
        "at least "
    } else {
        ""
    };
    let new = if old > 0 { "new " } else { "" };
    let found = match errors.len() {
        0 if summary.is_complete() => format!("no {new}errors in {display}"),
        0 if summary.status == CheckStatus::Unavailable => format!("{display} was not checked"),
        0 => format!("no verdict on {display}"),
        1 => format!("{more}1 {new}error in {display}"),
        count => format!("{more}{count} {new}errors in {display}"),
    };
    let mut out = format!("[callwake] {}: {found}", summary.status.label());
    // Everything but `unavailable` covers the file, and nothing covers more than that.
    if summary.status != CheckStatus::Unavailable {
        let scope = summary.scope.as_ref();
        match scope.and_then(|scope| scope.package.as_ref()) {
            Some(package) => out.push_str(&format!(
                " (only this file, compiled with package {package})"
            )),
            None => out.push_str(" (only this file)"),
        }
    }
    if let Some(reason) = short_reason(summary) {
        out.push_str(": ");
        out.push_str(&reason);
    }
    let is_clean = summary.is_complete() && errors.is_empty();
    if let Some(limits) = summary.limits.as_ref().filter(|_| is_clean) {
        out.push_str(", and ");
        out.push_str(limits);
    }
    out.push('\n');
    for err in errors {
        let line = err.range.start.line + 1;
        let col = err.range.start.character + 1;
        let msg = single_line(&err.message);
        out.push_str(&format!("  L{line}:{col} {msg}\n"));
    }
    if old > 0 {
        out.push_str(&format!("  {old} more, there before your edits\n"));
    }
    if let Some(elsewhere) = describe_errors_elsewhere(summary, cwd) {
        out.push_str(&format!("  {elsewhere}\n"));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lsp::diagnostics::DiagnosticItem;
    use crate::lsp::diagnostics::DiagnosticSeverity;
    use crate::lsp::encoding::{Position, Range};
    use crate::lsp::verdict::{CheckScope, ScopeKind, Verdict};

    fn item(severity: DiagnosticSeverity, message: &str) -> DiagnosticItem {
        let position = |character| Position { line: 9, character };
        DiagnosticItem {
            uri: "file:///repo/src/lib.rs".to_string(),
            range: Range {
                start: position(4),
                end: position(12),
            },
            severity,
            code: Some("E0308".to_string()),
            source: Some("rustc".to_string()),
            message: message.to_string(),
        }
    }

    fn report(verdict: Verdict, diagnostics: Vec<DiagnosticItem>) -> String {
        let mut summary = DiagnosticsSummary {
            total_count: diagnostics.len(),
            diagnostics,
            ..DiagnosticsSummary::default()
        };
        summary.set_verdict(verdict);
        format_hook_report(
            &summary,
            0,
            Path::new("/repo/src/lib.rs"),
            Some(Path::new("/repo")),
        )
    }

    #[test]
    fn every_status_is_stated_and_only_complete_says_no_errors() {
        assert_eq!(
            report(
                Verdict::complete(),
                vec![item(DiagnosticSeverity::Warning, "unused variable")]
            ),
            "[callwake] complete: no errors in src/lib.rs (only this file)\n"
        );
        assert_eq!(
            report(Verdict::partial("still loading"), Vec::new()),
            "[callwake] partial: no verdict on src/lib.rs (only this file): still loading\n"
        );
        assert_eq!(
            report(Verdict::stale("old report"), Vec::new()),
            "[callwake] stale: no verdict on src/lib.rs (only this file): old report\n"
        );
        assert_eq!(
            report(Verdict::unavailable("no server"), Vec::new()),
            "[callwake] unavailable: src/lib.rs was not checked: no server\n"
        );
    }

    #[test]
    fn compiled_package_is_part_of_the_scope() {
        let mut summary = DiagnosticsSummary {
            scope: Some(CheckScope {
                kind: ScopeKind::File,
                path: "/repo/src/lib.rs".to_string(),
                files_checked: 1,
                files_total: 1,
                package: Some("shop".to_string()),
                files_excluded: 0,
            }),
            ..DiagnosticsSummary::default()
        };
        summary.set_verdict(Verdict::complete());
        assert_eq!(
            format_hook_report(&summary, 0, Path::new("a.rs"), None),
            "[callwake] complete: no errors in a.rs (only this file, compiled with package shop)\n"
        );
        assert_eq!(
            format_hook_report(&summary, 2, Path::new("a.rs"), None),
            "[callwake] complete: no new errors in a.rs (only this file, compiled with package \
             shop)\n  2 more, there before your edits\n"
        );
        summary.limits = Some("only the syntax is checked".to_string());
        let text = format_hook_report(&summary, 0, Path::new("a.rs"), None);
        assert!(
            text.ends_with("with package shop), and only the syntax is checked\n"),
            "{text}"
        );
        summary.diagnostics = vec![item(DiagnosticSeverity::Error, "mismatched")];
        let text = format_hook_report(&summary, 0, Path::new("a.rs"), None);
        assert!(!text.contains("syntax"), "{text}");
    }

    #[test]
    fn errors_are_listed_whatever_the_status() {
        let errors = || vec![item(DiagnosticSeverity::Error, "mismatched\ntypes")];
        assert_eq!(
            report(Verdict::complete(), errors()),
            "[callwake] complete: 1 error in src/lib.rs (only this file)\n  L10:5 mismatched types\n"
        );
        assert_eq!(
            report(Verdict::partial("still running"), errors()),
            "[callwake] partial: 1 error in src/lib.rs (only this file): still running\n  L10:5 mismatched types\n"
        );
    }

    #[test]
    fn errors_in_other_files_are_mentioned() {
        let mut summary = DiagnosticsSummary {
            errors_elsewhere: 1,
            first_error_elsewhere: Some(item(DiagnosticSeverity::Error, "wrong argument")),
            ..DiagnosticsSummary::default()
        };
        summary.set_verdict(Verdict::partial("callers are broken"));
        let text = format_hook_report(&summary, 0, Path::new("/repo/src/a.rs"), None);
        assert!(
            text.contains("1 error in other files, first [error]"),
            "{text}"
        );
        assert!(text.contains("wrong argument"), "{text}");
    }
}
