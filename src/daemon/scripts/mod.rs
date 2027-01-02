//! Checks scripts with the analyzers that the language servers would use, without the servers.
//!
//! They look at scripts one by one, and wait for a while before each of them in case it is still
//! being written. That is good for somebody who types, and takes minutes for a directory.

use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::process::{Command as StdCommand, Stdio};
use std::time::{Duration, Instant, SystemTime};

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;
use tokio::task::JoinSet;
use tokio::time::timeout;

use crate::daemon::cargo::{changed_since, EndOnDrop};
use crate::daemon::logger::FileLogger;
use crate::daemon::registry::ResolvedServer;
use crate::daemon::sync::ContentId;
use crate::error::{DaemonError, Result};
use crate::ipc::processes::ProcessTree;
use crate::ipc::MAX_IPC_FRAME_BYTES;
use crate::lsp::diagnostics::{DiagnosticItem, DiagnosticSeverity, DiagnosticsStore};
use crate::lsp::encoding::{Position, Range};
use crate::lsp::powershell::{rules_of, Rules};
use crate::lsp::uri::{display_path, path_to_uri};
use crate::lsp::verdict::Verdict;

mod powershell;
mod shellcheck;

/// What a check does not tell.
pub const LIMITS: &str = "whether the commands in a script exist is not checked";

/// Processes that share the scripts of one check.
const MAX_PROCESSES: usize = 4;

/// Time for one process.
const RUN_LIMIT: Duration = Duration::from_secs(300);

/// Longest text that is kept to tell why a run failed.
const MAX_LOG_BYTES: u64 = 64 * 1024;

/// What looks at the scripts.
pub enum Analyzer {
    /// PSScriptAnalyzer, which comes with this server.
    PowerShell(ResolvedServer),
    /// ShellCheck without arguments.
    ShellCheck(StdCommand),
}

/// Everything that one check needs to know.
pub struct ScriptRun {
    pub analyzer: Analyzer,
    /// The directory of the project.
    pub root: PathBuf,
    /// The scripts in question.
    pub files: Vec<PathBuf>,
}

/// Everything known after one check.
pub struct ScriptReport {
    pub started_at: Instant,
    started: SystemTime,
    /// Diagnostics by file.
    pub store: DiagnosticsStore,
    /// Whether the analyzer got to the end and everything it said is in `store`.
    pub verdict: Verdict,
    files: Vec<PathBuf>,
    /// Scripts that could not be analyzed, and why.
    failures: HashMap<PathBuf, String>,
    /// The file with the rules, if the project has one.
    rules: Option<PathBuf>,
}

/// What one process has to do.
struct Job {
    command: StdCommand,
    files: Vec<PathBuf>,
    /// What it reads from the standard input.
    input: String,
}

/// What a process has printed.
#[derive(Debug, Default)]
struct Output {
    text: Vec<u8>,
    log: String,
    /// What it has returned, unless it was ended.
    code: Option<i32>,
}

impl Output {
    /// Returns why it failed.
    fn reason(&self) -> String {
        let mut lines = self.log.lines().map(str::trim);
        let reason = lines.find(|line| !line.is_empty());
        reason.unwrap_or("it does not tell why").to_string()
    }
}

/// What is known about one script.
struct Answer {
    /// As it was given to the analyzer.
    file: String,
    problems: Vec<Problem>,
    failure: Option<String>,
}

/// A mistake in a script. Lines and columns start at 1.
struct Problem {
    start: (u32, u32),
    end: (u32, u32),
    severity: DiagnosticSeverity,
    source: &'static str,
    code: Option<String>,
    message: String,
}

impl Problem {
    fn diagnostic(self, uri: String) -> DiagnosticItem {
        let position = |(line, column): (u32, u32)| Position {
            line: line.saturating_sub(1),
            character: column.saturating_sub(1),
        };
        DiagnosticItem {
            uri,
            range: Range {
                start: position(self.start),
                end: position(self.end),
            },
            severity: self.severity,
            code: self.code,
            source: Some(self.source.to_string()),
            message: self.message,
        }
    }
}

/// Analyzes the scripts to the end, or until this is dropped.
pub async fn run_check(run: ScriptRun, logger: &FileLogger) -> Result<ScriptReport> {
    let (started_at, started) = (Instant::now(), SystemTime::now());
    let (name, rules) = match &run.analyzer {
        Analyzer::PowerShell(server) => ("PSScriptAnalyzer", rules_of(server, &run.root)),
        Analyzer::ShellCheck(_) => ("ShellCheck", Rules::default()),
    };
    let jobs = match &run.analyzer {
        Analyzer::PowerShell(server) => {
            powershell::jobs(server, rules.file.as_deref(), &run.files)?
        }
        Analyzer::ShellCheck(program) => shellcheck::jobs(program, &run.root, &run.files),
    };

    let mut waiting: VecDeque<Job> = jobs.into();
    let mut running = JoinSet::new();
    let mut answers: HashMap<String, Answer> = HashMap::new();
    let mut failure = None;
    loop {
        while running.len() < MAX_PROCESSES {
            let Some(mut job) = waiting.pop_front() else {
                break;
            };
            job.command.current_dir(&run.root);
            let logger = logger.clone();
            running.spawn(async move {
                let files = std::mem::take(&mut job.files);
                Result::Ok((files, run_to_end(job, &logger).await?))
            });
        }
        let Some(output) = running.join_next().await else {
            break;
        };
        let (files, output) = output.map_err(DaemonError::BackgroundTask)??;
        let (found, reason) = match &run.analyzer {
            Analyzer::PowerShell(_) => powershell::read(&output),
            Analyzer::ShellCheck(_) => shellcheck::read(&output, &files),
        };
        answers.extend(
            found
                .into_iter()
                .map(|answer| (answer.file.clone(), answer)),
        );
        failure = failure.or(reason);
    }

    let mut store = DiagnosticsStore::with_workspace_root(run.root.clone());
    let mut failures = HashMap::new();
    for file in &run.files {
        let Some(answer) = answers.remove(&display_path(file)) else {
            let reason = "the analysis ended before it was reached".to_string();
            failures.insert(file.clone(), reason);
            continue;
        };
        let uri = path_to_uri(file)?;
        let items = answer.problems.into_iter();
        let items = items.map(|problem| problem.diagnostic(uri.clone()));
        store.update_push(uri.clone(), None, items.collect());
        if let Some(reason) = answer.failure {
            let reason = reason.lines().next().unwrap_or_default();
            failures.insert(file.clone(), format!("{name} failed: {reason}"));
        }
    }
    let verdict = match (failure, rules.gap) {
        (Some(reason), _) => Verdict::partial(format!("{name} failed: {reason}")),
        (None, Some(gap)) => Verdict::partial(gap),
        (None, None) => Verdict::complete(),
    };
    Ok(ScriptReport {
        started_at,
        started,
        store,
        verdict,
        files: run.files,
        failures,
        rules: rules.file,
    })
}

impl ScriptReport {
    /// Returns true if it is about all of `files`.
    pub fn is_about(&self, files: &[PathBuf]) -> bool {
        files.iter().all(|file| self.files.contains(file))
    }

    /// Returns which of `files` could not be analyzed, and why.
    pub fn uncovered(&self, files: &[PathBuf]) -> Option<(Vec<PathBuf>, String)> {
        let failed = files
            .iter()
            .filter(|file| self.failures.contains_key(*file));
        let failed: Vec<PathBuf> = failed.cloned().collect();
        let reason = self.failures.get(failed.first()?)?.clone();
        Some((failed, reason))
    }

    /// Returns true if files that matter were edited since the run has started.
    pub fn is_outdated(&self, known: &mut HashMap<PathBuf, Option<ContentId>>) -> bool {
        changed_since(self.files.iter().chain(&self.rules), self.started, known)
    }
}

/// Returns the same program in the same environment.
fn again(command: &StdCommand) -> StdCommand {
    let mut new = StdCommand::new(command.get_program());
    new.env_clear();
    for (name, value) in command.get_envs() {
        if let Some(value) = value {
            new.env(name, value);
        }
    }
    new
}

async fn run_to_end(job: Job, logger: &FileLogger) -> Result<Output> {
    let mut command = Command::from(job.command);
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let (mut child, tree) = ProcessTree::spawn(command.kill_on_drop(true), logger)?;
    let mut tree = EndOnDrop(Some(tree));
    let (stdin, stdout, stderr) = (child.stdin.take(), child.stdout.take(), child.stderr.take());

    let tell = async {
        if let Some(mut stdin) = stdin {
            // It ends early if it cannot start at all, and then says why.
            let _ = stdin.write_all(job.input.as_bytes()).await;
            let _ = stdin.shutdown().await;
        }
        std::io::Result::Ok(())
    };
    let read = async {
        let mut text = Vec::new();
        if let Some(stdout) = stdout {
            let mut stdout = stdout.take(MAX_IPC_FRAME_BYTES as u64);
            stdout.read_to_end(&mut text).await?;
            if stdout.limit() == 0 {
                return Err(std::io::Error::other("it reports too much"));
            }
        }
        Ok(text)
    };
    let read_log = async {
        let mut log = Vec::new();
        if let Some(mut stderr) = stderr {
            (&mut stderr)
                .take(MAX_LOG_BYTES)
                .read_to_end(&mut log)
                .await?;
            // It would wait forever for somebody to read the rest.
            tokio::io::copy(&mut stderr, &mut tokio::io::sink()).await?;
        }
        std::io::Result::Ok(log)
    };
    let work = async {
        let ((), text, log) = tokio::try_join!(tell, read, read_log)?;
        let status = child.wait().await?;
        std::io::Result::Ok(Output {
            text,
            log: String::from_utf8_lossy(&log).into_owned(),
            code: status.code(),
        })
    };
    let failed = |reason: String| Output {
        log: reason,
        ..Output::default()
    };
    Ok(match timeout(RUN_LIMIT, work).await {
        Ok(Ok(output)) => {
            tree.0 = None;
            output
        }
        Ok(Err(err)) => failed(err.to_string()),
        Err(_) => failed(format!("it took more than {} seconds", RUN_LIMIT.as_secs())),
    })
}
