//! Checks shell scripts with ShellCheck.
//!
//! The language server would do the same, but with a process for each script, and not before it was
//! left alone for half a second. Here, a process looks at many scripts. It runs none of them.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::process::Command as StdCommand;

use serde::Deserialize;

use super::{again, Answer, Job, Output, Problem, MAX_PROCESSES};
use crate::daemon::files::read_source_text;
use crate::lsp::diagnostics::DiagnosticSeverity;
use crate::lsp::uri::display_path;

/// Scripts for which another process is worth its start.
const MIN_SHARE: usize = 4;

/// Most scripts of one process, and the most bytes that their names may have. Windows does not allow
/// more for all arguments together.
const MAX_SHARE: usize = 100;
const MAX_NAMES: usize = 24 * 1024;

/// What the program returns if it has found nothing or something.
const DONE: [Option<i32>; 2] = [Some(0), Some(1)];

#[derive(Debug, Deserialize)]
struct Report {
    comments: Vec<Comment>,
}

/// Lines and columns start at 1.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Comment {
    file: String,
    line: u32,
    end_line: u32,
    column: u32,
    end_column: u32,
    level: String,
    code: u32,
    message: String,
}

impl From<Comment> for Problem {
    fn from(comment: Comment) -> Self {
        Self {
            start: (comment.line, comment.column),
            end: (comment.end_line, comment.end_column),
            severity: match comment.level.as_str() {
                "error" => DiagnosticSeverity::Error,
                "warning" => DiagnosticSeverity::Warning,
                "info" => DiagnosticSeverity::Information,
                _ => DiagnosticSeverity::Hint,
            },
            source: "shellcheck",
            code: Some(format!("SC{}", comment.code)),
            message: comment.message,
        }
    }
}

/// Shares `files` of the project in `root` among processes of `program`.
pub(super) fn jobs(program: &StdCommand, root: &Path, files: &[PathBuf]) -> Vec<Job> {
    // Scripts that do not say which shell they are for are taken for some of Bash.
    let mut by_shell: BTreeMap<bool, Vec<&PathBuf>> = BTreeMap::new();
    for file in files {
        let names_shell = read_source_text(file).is_ok_and(|text| names_shell(&text));
        by_shell.entry(names_shell).or_default().push(file);
    }
    let share = files.len().div_ceil(MAX_PROCESSES);
    let share = share.clamp(MIN_SHARE, MAX_SHARE);
    let mut jobs = Vec::new();
    for (names_shell, files) in by_shell {
        for files in shares(files, share) {
            let mut command = again(program);
            command.args(["--format=json1", "--external-sources"]);
            command.arg(format!("--source-path={}", display_path(root)));
            command.arg("--source-path=SCRIPTDIR");
            if !names_shell {
                command.arg("--shell=bash");
            }
            command.arg("--");
            command.args(files.iter().map(|file| display_path(file)));
            jobs.push(Job {
                command,
                files,
                input: String::new(),
            });
        }
    }
    jobs
}

/// Splits `files` into parts with up to `count` of them.
fn shares(files: Vec<&PathBuf>, count: usize) -> Vec<Vec<PathBuf>> {
    let mut shares: Vec<Vec<PathBuf>> = Vec::new();
    let mut length = 0;
    for file in files {
        let own = display_path(file).len() + 3;
        length += own;
        match shares.last_mut() {
            Some(last) if last.len() < count && length <= MAX_NAMES => last.push(file.clone()),
            _ => {
                length = own;
                shares.push(vec![file.clone()]);
            }
        }
    }
    shares
}

/// Returns true if a script says which shell it is for, in its first line or for ShellCheck.
fn names_shell(text: &str) -> bool {
    let mut comments = text.lines().take_while(|line| {
        let line = line.trim();
        line.is_empty() || line.starts_with('#')
    });
    text.starts_with("#!")
        || comments.any(|line| {
            let words = line.trim_start_matches(['#', ' ', '\t']);
            words.starts_with("shellcheck ") && words.contains("shell=")
        })
}

/// Returns what was found in `files`, and why the program did not get to the end, if it did not.
pub(super) fn read(output: &Output, files: &[PathBuf]) -> (Vec<Answer>, Option<String>) {
    let Ok(report) = serde_json::from_slice::<Report>(&output.text) else {
        return (Vec::new(), Some(output.reason()));
    };
    let mut found: HashMap<String, Vec<Problem>> = HashMap::new();
    for comment in report.comments {
        let problems = found.entry(comment.file.clone()).or_default();
        problems.push(comment.into());
    }
    // It names those that it cannot read.
    let mut is_explained = DONE.contains(&output.code);
    let answers = files.iter().map(|file| {
        let name = display_path(file);
        let reason = output.log.lines().find_map(|line| {
            let reason = line.strip_prefix(name.as_str())?;
            reason
                .strip_prefix(':')
                .map(|reason| reason.trim().to_string())
        });
        let failure = reason.filter(|_| !DONE.contains(&output.code));
        is_explained |= failure.is_some();
        Answer {
            problems: found.remove(&name).unwrap_or_default(),
            file: name,
            failure,
        }
    });
    let answers = answers.collect();
    (answers, (!is_explained).then(|| output.reason()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shells_are_named_at_the_start() {
        for text in [
            "#!/bin/sh\n",
            "# A script.\n\n# shellcheck shell=dash\nx=1\n",
            "#shellcheck disable=SC1 shell=ksh\n",
        ] {
            assert!(names_shell(text), "{text}");
        }
        for text in [
            "",
            "x=1\n#!/bin/sh\n",
            "x=1\n# shellcheck shell=dash\n",
            "# shellcheck disable=SC2034\n",
            "# The shell=dash\n",
        ] {
            assert!(!names_shell(text), "{text}");
        }
    }

    #[test]
    fn arguments_stay_short() {
        let names = |count: usize, length: usize| vec![PathBuf::from("a".repeat(length)); count];
        let sizes = |files: Vec<PathBuf>, count| -> Vec<usize> {
            let shares = shares(files.iter().collect(), count);
            shares.iter().map(Vec::len).collect()
        };
        assert_eq!(sizes(names(5, 10), 2), [2, 2, 1]);
        assert_eq!(sizes(names(3, MAX_NAMES / 2), 100), [1, 1, 1]);
        assert_eq!(sizes(names(3, MAX_NAMES / 2 - 3), 100), [2, 1]);
        assert!(sizes(Vec::new(), 2).is_empty());
    }

    #[test]
    fn reports_are_read() {
        let (a, b) = (PathBuf::from("/p/a.sh"), PathBuf::from("/p/b.sh"));
        let text = r#"{"comments":[{"file":"/p/a.sh","line":2,"endLine":2,"column":1,"endColumn":4,"level":"style","code":2034,"message":"x appears unused.","fix":null}]}"#;
        let output = |code: i32, log: &str| Output {
            text: text.as_bytes().to_vec(),
            log: log.to_string(),
            code: Some(code),
        };
        let files = [a, b];
        let (answers, failure) = read(&output(1, ""), &files);
        assert_eq!(failure, None);
        let found = &answers[0].problems[0];
        assert_eq!(found.code.as_deref(), Some("SC2034"));
        assert_eq!(found.severity, DiagnosticSeverity::Hint);
        assert!(answers[1].problems.is_empty());

        let (answers, failure) = read(&output(2, "/p/b.sh: /p/b.sh: no such file\n"), &files);
        assert_eq!(failure, None);
        assert_eq!(answers[0].failure, None);
        assert!(answers[1].failure.is_some());
        let (_, failure) = read(&output(2, "out of memory\n"), &files);
        assert_eq!(failure.as_deref(), Some("out of memory"));
    }
}
