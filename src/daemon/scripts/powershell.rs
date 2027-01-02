//! Checks PowerShell scripts with PSScriptAnalyzer, which comes with the language server.
//!
//! The server would do the same, but only for the script that it was told about last, and not before
//! it was left alone for most of a second. That takes minutes for a directory. Here, a process looks
//! at many scripts one after the other. It reads them and runs none of them.

use std::path::{Path, PathBuf};
use std::process::Command as StdCommand;

use serde::Deserialize;
use serde_json::json;

use super::{Answer, Job, Output, Problem, MAX_PROCESSES};
use crate::daemon::registry::ResolvedServer;
use crate::error::Result;
use crate::lsp::diagnostics::DiagnosticSeverity;
use crate::lsp::powershell::{bundled_modules, shell, SHELL_ARGS};
use crate::lsp::uri::display_path;

/// Scripts for which another process is worth its start.
const MIN_SHARE: usize = 16;

/// The rules that the server applies if a project does not choose its own.
const DEFAULT_RULES: [&str; 15] = [
    "PSAvoidAssignmentToAutomaticVariable",
    "PSUseToExportFieldsInManifest",
    "PSMisleadingBacktick",
    "PSAvoidUsingCmdletAliases",
    "PSUseApprovedVerbs",
    "PSAvoidUsingPlainTextForPassword",
    "PSReservedCmdletChar",
    "PSReservedParams",
    "PSShouldProcess",
    "PSMissingModuleManifestField",
    "PSAvoidDefaultValueSwitchParameter",
    "PSUseDeclaredVarsMoreThanAssignments",
    "PSPossibleIncorrectComparisonWithNull",
    "PSAvoidDefaultValueForMandatoryParameter",
    "PSPossibleIncorrectUsageOfRedirectionOperator",
];

/// Reads what to do from the standard input, and writes one line of JSON for each script. It has no
/// double quotes, which would have to be escaped. Scripts without a byte order mark are in UTF-8.
const ANALYZER: &str = r"
$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
$utf8 = New-Object Text.UTF8Encoding $false
$in = New-Object IO.StreamReader -ArgumentList ([Console]::OpenStandardInput()), $utf8
$out = New-Object IO.StreamWriter -ArgumentList ([Console]::OpenStandardOutput()), $utf8
$task = ConvertFrom-Json $in.ReadToEnd()
Import-Module $task.module
$rules = @{ Severity = @('Error', 'Warning', 'Information') }
if ($task.settings) { $rules.Settings = $task.settings } else { $rules.IncludeRule = $task.rules }
function Get-Problem($Level, $Code, $Message, $Extent) {
  @{
    level = [string]$Level; code = $Code; message = [string]$Message
    line = $Extent.StartLineNumber; column = $Extent.StartColumnNumber
    end_line = $Extent.EndLineNumber; end_column = $Extent.EndColumnNumber
  }
}
foreach ($file in $task.files) {
  $problems = @()
  $failure = $null
  try {
    $text = [IO.File]::ReadAllText($file, $utf8)
    $tokens = $null
    $mistakes = $null
    [void][Management.Automation.Language.Parser]::ParseInput($text, $file, [ref]$tokens, [ref]$mistakes)
    foreach ($mistake in $mistakes) {
      $problems += Get-Problem 'Error' $null $mistake.Message $mistake.Extent
    }
    if (-not [string]::IsNullOrWhiteSpace($text)) {
      $failures = @()
      $found = Invoke-ScriptAnalyzer -ScriptDefinition $text @rules -ErrorAction SilentlyContinue -ErrorVariable failures
      foreach ($record in $found) {
        $problems += Get-Problem $record.Severity ([string]$record.RuleName) $record.Message $record.Extent
      }
      if ($failures -and -not $mistakes) { $failure = [string]$failures[0] }
    }
  } catch {
    $failure = [string]$_.Exception.Message
  }
  $answer = @{ file = $file; problems = @($problems); failure = $failure }
  $out.WriteLine((ConvertTo-Json $answer -Compress -Depth 5))
}
$out.Flush()
";

/// What the analyzer says about one script.
#[derive(Debug, Deserialize)]
struct Line {
    file: String,
    #[serde(default)]
    problems: Vec<Found>,
    #[serde(default)]
    failure: Option<String>,
}

/// Lines and columns start at 1.
#[derive(Debug, Deserialize)]
struct Found {
    level: String,
    code: Option<String>,
    message: String,
    line: u32,
    column: u32,
    end_line: u32,
    end_column: u32,
}

impl From<Found> for Problem {
    fn from(found: Found) -> Self {
        Self {
            start: (found.line, found.column),
            end: (found.end_line, found.end_column),
            severity: match found.level.as_str() {
                "Warning" => DiagnosticSeverity::Warning,
                "Information" => DiagnosticSeverity::Information,
                _ => DiagnosticSeverity::Error,
            },
            source: match found.code {
                Some(_) => "PSScriptAnalyzer",
                None => "PowerShell",
            },
            code: found.code,
            message: found.message,
        }
    }
}

/// Shares `files` among processes. The analyzer searches all modules for each command that it does
/// not know, such as those that the scripts define themselves, so that several are faster.
pub(super) fn jobs(
    server: &ResolvedServer,
    rules: Option<&Path>,
    files: &[PathBuf],
) -> Result<Vec<Job>> {
    let shell = shell(server)?;
    let share = files.len().div_ceil(MAX_PROCESSES).max(MIN_SHARE);
    let jobs = files.chunks(share).map(|files| {
        let mut command = StdCommand::new(&shell);
        command
            .env_clear()
            .envs(server.environment.iter().cloned())
            .args(SHELL_ARGS)
            .arg(ANALYZER);
        if let Some(path) = &server.path_env {
            command.env("PATH", path);
        }
        let names = files.iter().map(|file| display_path(file));
        let task = json!({
            "module": display_path(&bundled_modules(server).join("PSScriptAnalyzer")),
            "settings": rules.map(display_path),
            "rules": DEFAULT_RULES,
            "files": names.collect::<Vec<_>>(),
        });
        Job {
            command,
            files: files.to_vec(),
            input: task.to_string(),
        }
    });
    Ok(jobs.collect())
}

/// Returns what the analyzer has found, and why it did not get to the end, if it did not.
pub(super) fn read(output: &Output) -> (Vec<Answer>, Option<String>) {
    let lines = output.text.split(|byte| *byte == b'\n');
    let answers = lines.filter_map(|line| {
        let line: Line = serde_json::from_slice(line).ok()?;
        Some(Answer {
            file: line.file,
            problems: line.problems.into_iter().map(Problem::from).collect(),
            failure: line.failure,
        })
    });
    let failure = (output.code != Some(0)).then(|| output.reason());
    (answers.collect(), failure)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn script_needs_no_escaping() {
        assert!(!ANALYZER.contains('"'));
        assert!(!ANALYZER.contains('\\'));
    }

    #[test]
    fn answers_are_read() {
        let text = r#"{"problems":[{"level":"Error","code":null,"message":"Missing '}'","line":3,"column":9,"end_line":3,"end_column":10},{"level":"Warning","code":"PSUseApprovedVerbs","message":"verb","line":1,"column":1,"end_line":1,"end_column":5}],"file":"C:\\a.ps1","failure":null}
{"problems":[],"file":"b.ps1","failure":"no"}
"#;
        let output = Output {
            text: text.as_bytes().to_vec(),
            code: Some(0),
            ..Output::default()
        };
        let (answers, failure) = read(&output);
        assert_eq!(failure, None);
        assert_eq!(answers.len(), 2);
        assert_eq!(answers[0].file, "C:\\a.ps1");
        let found: Vec<_> = answers[0].problems.iter().collect();
        assert_eq!(found[0].severity, DiagnosticSeverity::Error);
        assert_eq!((found[0].source, found[0].start), ("PowerShell", (3, 9)));
        assert_eq!(found[1].severity, DiagnosticSeverity::Warning);
        assert_eq!(found[1].code.as_deref(), Some("PSUseApprovedVerbs"));
        assert_eq!(answers[1].failure.as_deref(), Some("no"));
    }
}
