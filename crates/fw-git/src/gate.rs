//! The gate: the conductor, not the worker, runs the verify command in the
//! slot and refuses passes that prove nothing.

use std::collections::BTreeSet;
use std::io::{Read, Write};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use regex_lite::Regex;

use crate::{Error, Result, git, lines, rev};

/// Output lines kept in a run summary.
pub const TAIL_LINES: usize = 80;

/// How to run a command: its time limit, extra environment, the file each
/// run's full output is appended to, and what cancels it.
#[derive(Clone, Debug)]
pub struct Exec {
    pub timeout: Duration,
    pub env: Vec<(String, String)>,
    pub log: Option<PathBuf>,
    pub cancel: Option<Cancel>,
}

/// Cancels the runs of job `job` once `upto` reaches it: whoever hands out
/// jobs raises `upto` to drop the ones a newer job made stale. A cancelled
/// run ends like a timed-out one.
#[derive(Clone, Debug)]
pub struct Cancel {
    pub upto: Arc<AtomicU64>,
    pub job: u64,
}

impl Cancel {
    pub fn cancelled(&self) -> bool {
        self.upto.load(Ordering::SeqCst) >= self.job
    }
}

/// Counts the tests a run reports: the sum of capture group 1 over all lines.
#[derive(Clone, Debug)]
pub struct TestCounter(Regex);

impl TestCounter {
    /// cargo's `test result: ok. N passed` lines.
    pub fn cargo() -> Self {
        TestCounter(Regex::new(r"test result: \w+\. (\d+) passed").expect("valid regex"))
    }

    pub fn regex(pattern: &str) -> Result<Self> {
        Regex::new(pattern)
            .map(TestCounter)
            .map_err(|e| Error::Invalid(format!("test counter regex: {e}")))
    }

    fn count(&self, output: &str) -> u64 {
        self.0
            .captures_iter(output)
            .filter_map(|c| c.get(1)?.as_str().parse::<u64>().ok())
            .sum()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RunSummary {
    /// None when killed (timeout or signal).
    pub exit: Option<i32>,
    pub timed_out: bool,
    pub duration: Duration,
    pub tests: Option<u64>,
    pub tail: String,
}

impl RunSummary {
    pub fn ok(&self) -> bool {
        self.exit == Some(0)
    }
}

/// Why a gate is red.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Refusal {
    EmptyDiff,
    /// Uncommitted or untracked files (gitignored build output excepted).
    Dirty(Vec<String>),
    OutsideClaim(Vec<String>),
    /// Deleted test files, or files losing test functions or assert lines,
    /// with no `Test-Change:` trailer in the range.
    TestsRemoved(Vec<String>),
    ZeroTests,
    TimedOut,
    Failed(Option<i32>),
}

impl std::fmt::Display for Refusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let list = |files: &[String]| files.join(", ");
        match self {
            Refusal::EmptyDiff => f.write_str("no change against the base"),
            Refusal::Dirty(files) => write!(
                f,
                "uncommitted or untracked files: {} (commit or remove them)",
                list(files)
            ),
            Refusal::OutsideClaim(files) => {
                write!(f, "files outside the task's claim: {}", list(files))
            }
            Refusal::TestsRemoved(files) => write!(
                f,
                "tests removed with no `Test-Change:` trailer: {}",
                list(files)
            ),
            Refusal::ZeroTests => f.write_str("the verify ran zero tests"),
            Refusal::TimedOut => f.write_str("the verify timed out"),
            Refusal::Failed(Some(code)) => write!(f, "the verify failed (exit {code})"),
            Refusal::Failed(None) => f.write_str("the verify was killed"),
        }
    }
}

/// What a gate checks: the verify command and the task's path claim.
#[derive(Clone, Debug)]
pub struct Gate<'a> {
    pub verify: &'a str,
    pub exec: &'a Exec,
    pub claim: &'a BTreeSet<String>,
    pub tests: &'a TestCounter,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GateResult {
    pub head: String,
    pub base: String,
    pub reason: Option<Refusal>,
    /// One run, or two when the first was red; empty when a check refused
    /// before verify ran.
    pub runs: Vec<RunSummary>,
    /// Files the verify changed; the gate restored them to HEAD after it.
    pub changed: Vec<String>,
}

impl GateResult {
    pub fn pass(&self) -> bool {
        self.reason.is_none()
    }

    /// The run that counts (the last one).
    pub fn last_run(&self) -> Option<&RunSummary> {
        self.runs.last()
    }
}

/// Gates the HEAD of `worktree` against `base`. The tree is clean when
/// verify starts; whatever verify changed is reported and put back to HEAD
/// (gitignored build output stays), so the slot is left as it was found.
pub fn gate(worktree: &Path, base: &str, g: &Gate) -> Result<GateResult> {
    let head = rev(worktree, "HEAD")?;
    let base = rev(worktree, base)?;
    let mut result = GateResult {
        reason: checks(worktree, &base, g.claim)?,
        head,
        base,
        runs: Vec::new(),
        changed: Vec::new(),
    };
    if result.reason.is_some() {
        return Ok(result);
    }
    result.runs = verify(worktree, g.verify, g.exec, Some(g.tests))?;
    result.changed = dirty(worktree)?;
    if !result.changed.is_empty() {
        git(worktree, &["reset", "--hard", "--quiet", "HEAD"])?;
        git(worktree, &["clean", "-ffd", "--quiet"])?;
    }
    result.reason = red_reason(result.runs.last().expect("one run"), true)
        .or_else(|| (!result.changed.is_empty()).then(|| Refusal::Dirty(result.changed.clone())));
    Ok(result)
}

/// The checks that need no run, in order: dirty, empty diff, outside the
/// claim, tests removed. Usable alone for the other repos of a slot.
pub fn checks(worktree: &Path, base: &str, claim: &BTreeSet<String>) -> Result<Option<Refusal>> {
    let dirty = dirty(worktree)?;
    if !dirty.is_empty() {
        return Ok(Some(Refusal::Dirty(dirty)));
    }
    let range = [base, "HEAD"];
    let changed = lines(&git(
        worktree,
        &[&["diff", "--name-only", "--no-renames"][..], &range].concat(),
    )?);
    if changed.is_empty() {
        return Ok(Some(Refusal::EmptyDiff));
    }
    let outside: Vec<String> = changed.into_iter().filter(|f| !claim.contains(f)).collect();
    if !outside.is_empty() {
        return Ok(Some(Refusal::OutsideClaim(outside)));
    }
    let removed = tests_removed(worktree, base, "HEAD")?;
    if removed.is_empty() || has_test_change_trailer(worktree, base)? {
        return Ok(None);
    }
    Ok(Some(Refusal::TestsRemoved(removed)))
}

/// Expands path globs (git pathspec glob syntax: `*`, `**`, `?`, `[..]`)
/// against the tracked files of `repo`.
pub fn expand_globs(repo: &Path, globs: &[&str]) -> Result<BTreeSet<String>> {
    if globs.is_empty() {
        return Ok(BTreeSet::new());
    }
    let specs: Vec<String> = globs.iter().map(|g| format!(":(glob){g}")).collect();
    let mut args = vec!["ls-files", "--"];
    args.extend(specs.iter().map(String::as_str));
    Ok(lines(&git(repo, &args)?).into_iter().collect())
}

/// Runs `script`; a red run is run once more and both summaries returned.
pub fn verify(
    dir: &Path,
    script: &str,
    exec: &Exec,
    tests: Option<&TestCounter>,
) -> Result<Vec<RunSummary>> {
    let first = run(dir, script, exec, tests)?;
    if red_reason(&first, tests.is_some()).is_none() {
        return Ok(vec![first]);
    }
    Ok(vec![first, run(dir, script, exec, tests)?])
}

fn red_reason(run: &RunSummary, count_tests: bool) -> Option<Refusal> {
    if run.timed_out {
        Some(Refusal::TimedOut)
    } else if !run.ok() {
        Some(Refusal::Failed(run.exit))
    } else if count_tests && run.tests == Some(0) {
        Some(Refusal::ZeroTests)
    } else {
        None
    }
}

/// Runs `sh -c script` in its own process group with stderr merged into
/// stdout; on timeout, or once the shell exits, the whole group is killed.
pub fn run(
    dir: &Path,
    script: &str,
    exec: &Exec,
    tests: Option<&TestCounter>,
) -> Result<RunSummary> {
    run_output(dir, script, exec, tests).map(|(summary, _)| summary)
}

/// [`run`], also returning the whole output.
pub fn run_output(
    dir: &Path,
    script: &str,
    exec: &Exec,
    tests: Option<&TestCounter>,
) -> Result<(RunSummary, String)> {
    let start = Instant::now();
    let mut child = Command::new("sh")
        .arg("-c")
        .arg(format!("exec 2>&1\n{script}"))
        .current_dir(dir)
        .envs(exec.env.iter().map(|(k, v)| (k, v)))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .process_group(0)
        .spawn()?;
    let mut stdout = child.stdout.take().expect("piped stdout");
    let reader = thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stdout.read_to_end(&mut buf);
        buf
    });
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break Some(status);
        }
        if start.elapsed() >= exec.timeout || exec.cancel.as_ref().is_some_and(Cancel::cancelled) {
            break None;
        }
        thread::sleep(Duration::from_millis(10));
    };
    // The group outlives the shell when it left background processes.
    let pgid = libc::pid_t::try_from(child.id()).expect("pid fits pid_t");
    // SAFETY: killpg takes plain integers and touches no memory.
    unsafe { libc::killpg(pgid, libc::SIGKILL) };
    let status = match status {
        Some(s) => Some(s),
        None => {
            child.wait()?;
            None
        }
    };
    let output = String::from_utf8_lossy(&reader.join().unwrap_or_default()).into_owned();
    let all: Vec<&str> = output.lines().collect();
    let summary = RunSummary {
        exit: status.and_then(|s| s.code()),
        timed_out: status.is_none(),
        duration: start.elapsed(),
        tests: tests.map(|t| t.count(&output)),
        tail: all[all.len().saturating_sub(TAIL_LINES)..].join("\n"),
    };
    if let Some(log) = &exec.log {
        append_log(log, dir, script, &output, &summary)?;
    }
    Ok((summary, output))
}

/// Appends one run to `log`: the command and folder, its whole output, how it ended.
fn append_log(log: &Path, dir: &Path, script: &str, output: &str, run: &RunSummary) -> Result<()> {
    if let Some(parent) = log.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut f = std::fs::File::options()
        .create(true)
        .append(true)
        .open(log)?;
    let end = match (run.timed_out, run.exit) {
        (true, _) => "timed out".to_string(),
        (false, Some(code)) => format!("exit {code}"),
        (false, None) => "killed".to_string(),
    };
    write!(
        f,
        "$ {script}\n# in {}\n{output}{}# {end} after {:.1}s\n\n",
        dir.display(),
        if output.is_empty() || output.ends_with('\n') {
            ""
        } else {
            "\n"
        },
        run.duration.as_secs_f64()
    )?;
    Ok(())
}

/// Uncommitted or untracked files in `worktree` (gitignored ones excepted).
pub fn dirty(worktree: &Path) -> Result<Vec<String>> {
    let out = git(
        worktree,
        &["status", "--porcelain", "--untracked-files=all"],
    )?;
    Ok(out
        .lines()
        .map(|l| l.get(3..).unwrap_or(l).to_owned())
        .collect())
}

fn has_test_change_trailer(worktree: &Path, base: &str) -> Result<bool> {
    let out = git(
        worktree,
        &[
            "log",
            "--format=%(trailers:key=Test-Change,valueonly)",
            &format!("{base}..HEAD"),
        ],
    )?;
    Ok(!out.trim().is_empty())
}

fn is_test_path(path: &str) -> bool {
    let name = path.rsplit('/').next().unwrap_or(path);
    path.split('/').any(|c| c == "tests" || c == "test")
        || name.starts_with("test_")
        || ["_test.", "_tests.", ".test.", ".spec."]
            .iter()
            .any(|m| name.contains(m))
}

/// Deleted test files, then files whose diff `base..head` removes more test
/// markers or assert lines than it adds.
pub(crate) fn tests_removed(worktree: &Path, base: &str, head: &str) -> Result<Vec<String>> {
    let deleted = git(
        worktree,
        &[
            "diff",
            "--name-only",
            "--no-renames",
            "--diff-filter=D",
            base,
            head,
        ],
    )?;
    let mut flagged: Vec<String> = lines(&deleted)
        .into_iter()
        .filter(|p| is_test_path(p))
        .collect();
    let marker = Regex::new(r"#\[(\w+::)*test\b|\bfn test_|\bdef test_").expect("valid regex");
    let assert = Regex::new(r"\bassert").expect("valid regex");
    let diff = git(worktree, &["diff", "-U0", "--no-renames", base, head])?;
    // (file, net markers, net asserts) per file section
    let mut file: Option<(String, i64, i64)> = None;
    let mut in_header = false;
    for line in diff.lines() {
        if line.starts_with("diff --git ") {
            flush(file.take(), &mut flagged);
            in_header = true;
        } else if in_header {
            if let Some(path) = line.strip_prefix("--- a/") {
                file = Some((path.to_owned(), 0, 0));
            } else if let Some(path) = line.strip_prefix("+++ b/") {
                file = Some((path.to_owned(), 0, 0));
            } else if line.starts_with("@@") {
                in_header = false;
            }
        } else if let (Some((_, markers, asserts)), Some(sign)) =
            (file.as_mut(), line.chars().next())
        {
            let delta = match sign {
                '+' => 1,
                '-' => -1,
                _ => continue,
            };
            *markers += delta * i64::from(marker.is_match(&line[1..]));
            *asserts += delta * i64::from(assert.is_match(&line[1..]));
        }
    }
    flush(file, &mut flagged);
    Ok(flagged)
}

fn flush(file: Option<(String, i64, i64)>, flagged: &mut Vec<String>) {
    if let Some((path, markers, asserts)) = file
        && (markers < 0 || asserts < 0)
        && !flagged.contains(&path)
    {
        flagged.push(path);
    }
}
