//! The one build tree: the only folder that builds and the only writer of
//! `main`. One worktree per configured repo side by side under its folder
//! (`<dir>/<repo>`), so `../<repo>` path deps resolve; programs apply to the
//! first repo, the others follow their `main`.
//!
//! A round: [`Tree::compose`] puts each crew's program on main as one commit,
//! [`Tree::gate`] checks the group once, [`Tree::blame`] names the crews an
//! error points at, [`Tree::advance`] moves main in one compare-and-swap whose
//! commit carries the group number, and [`Tree::probe`] reads it back after a
//! crash. Which crews leave a red group is the caller's decision.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::Command;

use regex_lite::Regex;

use crate::gate::{
    Cancel, Exec, RunSummary, TestCounter, changed_tests_by_file, dirty, infra, run_output,
    tests_removed,
};
use crate::program::{Edit, Fit, apply_with};
use crate::slots::Repo;
use crate::{
    Error, MAIN, Result, checked_out, ensure_worktree, git, is_ancestor, lines, rev, touch,
};

/// The trailer of a landing commit that names its group.
pub const GROUP_TRAILER: &str = "Fw-Group";

/// The commands a group is checked with, run in the tree with `exec`.
#[derive(Clone, Debug)]
pub struct Checks {
    /// Rewrites code into canonical form (`cargo fmt --all`). Run after each
    /// crew's program in compose, and in the gate, where any change is red.
    pub format: String,
    /// `cargo clippy --workspace --all-targets -- -D warnings`.
    pub lint: String,
    /// Takes libtest arguments after `--`: [`Tree::rerun_alone`] appends
    /// `-- --exact <test>`.
    pub test: String,
    pub tests: TestCounter,
    pub exec: Exec,
}

/// One crew's program, as compose takes it.
#[derive(Clone, Copy, Debug)]
pub struct Submission<'a> {
    pub crew: &'a str,
    /// Named in the crew's commit message.
    pub id: &'a str,
    pub edits: &'a [Edit],
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// Its commit, authored and committed by the crew.
    Committed(String),
    /// Some edits do not fit main itself: one [`Fit`] per edit, against main.
    Missed(Vec<Fit>),
    /// Fits main, but not on top of the crews before it: try the next round.
    Clashed,
    /// The format command failed (the code does not parse): its output.
    Unformatted(String),
}

/// A composed group: main, the tree's head, and each crew's outcome in order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Composed {
    pub base: String,
    pub head: String,
    pub outcomes: Vec<(String, Outcome)>,
}

impl Composed {
    /// (crew, commit) for each committed crew, in order.
    pub fn commits(&self) -> impl Iterator<Item = (&str, &str)> {
        self.outcomes.iter().filter_map(|(crew, o)| match o {
            Outcome::Committed(sha) => Some((crew.as_str(), sha.as_str())),
            _ => None,
        })
    }
}

/// A run's summary and its whole output.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Output {
    pub summary: RunSummary,
    pub text: String,
}

/// Why a group is red.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Red {
    /// Crews whose commit deletes test files or loses tests or asserts.
    TestsRemoved(Vec<(String, Vec<String>)>),
    /// Files the format command changed.
    Format(Vec<String>),
    Lint(Output),
    Tests(Output),
    ZeroTests(Output),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Advance {
    /// Main is now this landing commit.
    Landed(String),
    /// Main had moved to this commit; nothing changed.
    Moved(String),
}

#[derive(Debug)]
pub struct Tree {
    dir: PathBuf,
    repos: Vec<Repo>,
    checks: Checks,
}

impl Tree {
    /// Creates the tree's worktrees at `main` or adopts them (restart).
    pub fn open(dir: &Path, repos: Vec<Repo>, checks: Checks) -> Result<Tree> {
        if repos.is_empty() {
            return Err(Error::Invalid("the tree needs a repo".into()));
        }
        std::fs::create_dir_all(dir)?;
        let dir = dir.canonicalize()?;
        for repo in &repos {
            ensure_worktree(&repo.path, &dir.join(&repo.name), MAIN)?;
        }
        Ok(Tree { dir, repos, checks })
    }

    /// What cancels the commands of the job that runs next (a newer job
    /// makes it stale).
    pub fn set_cancel(&mut self, cancel: Option<Cancel>) {
        self.checks.exec.cancel = cancel;
    }

    /// The first repo's worktree, where programs apply and checks run.
    pub fn path(&self) -> PathBuf {
        self.dir.join(&self.repos[0].name)
    }

    /// Checks out `main` (a rev of the first repo) and each other repo's
    /// `main`, then puts each program on top as one commit, in order.
    pub fn compose(&self, main: &str, subs: &[Submission]) -> Result<Composed> {
        let wt = self.path();
        let base = rev(&wt, main)?;
        sync(&wt, &base)?;
        for repo in &self.repos[1..] {
            sync(&self.dir.join(&repo.name), MAIN)?;
        }
        let mut outcomes = Vec::new();
        for s in subs {
            let (files, fits) = apply_with(s.edits, |p| std::fs::read_to_string(wt.join(p)).ok());
            let outcome = if fits.iter().all(|f| *f == Fit::Fits) {
                self.commit(s, files)?
            } else {
                let (_, at_main) = apply_with(s.edits, |p| show(&wt, &base, p));
                if at_main.iter().all(|f| *f == Fit::Fits) {
                    Outcome::Clashed
                } else {
                    Outcome::Missed(at_main)
                }
            };
            outcomes.push((s.crew.to_owned(), outcome));
        }
        Ok(Composed {
            base,
            head: rev(&wt, "HEAD")?,
            outcomes,
        })
    }

    fn commit(
        &self,
        s: &Submission,
        files: std::collections::BTreeMap<String, String>,
    ) -> Result<Outcome> {
        let wt = self.path();
        for (path, text) in files {
            let p = wt.join(path);
            std::fs::create_dir_all(p.parent().expect("a file has a parent"))?;
            std::fs::write(p, text)?;
        }
        if !self.checks.format.is_empty() {
            let (run, text) = self.run(&self.checks.format, None).inspect_err(|_| {
                let _ = reset(&wt);
            })?;
            if !run.ok() {
                reset(&wt)?;
                return Ok(Outcome::Unformatted(text));
            }
        }
        git(&wt, &["add", "-A"])?;
        let (name, email) = (
            format!("user.name={}", s.crew),
            format!("user.email={}@fw", s.crew),
        );
        let msg = format!("{}\n\nFw-Crew: {}\nFw-Program: {}", s.id, s.crew, s.id);
        git(
            &wt,
            &[
                "-c",
                &name,
                "-c",
                &email,
                "-c",
                "commit.gpgsign=false",
                "commit",
                "--quiet",
                "--allow-empty",
                "--no-verify",
                "-m",
                &msg,
            ],
        )?;
        Ok(Outcome::Committed(rev(&wt, "HEAD")?))
    }

    /// Checks the composed group at the tree's head once: removed tests per
    /// crew, then format, lint, tests (zero tests is red). The tree is left
    /// at its head, clean.
    pub fn gate(&self, c: &Composed) -> Result<Option<Red>> {
        let (wt, ch) = (self.path(), &self.checks);
        let mut removed = Vec::new();
        for (crew, sha) in c.commits() {
            let files = tests_removed(&wt, &format!("{sha}^"), sha)?;
            if !files.is_empty() {
                removed.push((crew.to_owned(), files));
            }
        }
        if !removed.is_empty() {
            return Ok(Some(Red::TestsRemoved(removed)));
        }
        if !ch.format.is_empty() {
            self.run(&ch.format, None)?;
            let changed = dirty(&wt)?;
            if !changed.is_empty() {
                reset(&wt)?;
                return Ok(Some(Red::Format(changed)));
            }
        }
        let lint = self.run(&ch.lint, None);
        reset(&wt)?;
        let (summary, text) = lint?;
        if !summary.ok() {
            return Ok(Some(Red::Lint(Output { summary, text })));
        }
        let test = self.run(&ch.test, Some(&ch.tests));
        reset(&wt)?;
        let (summary, text) = test?;
        let zero = summary.tests == Some(0);
        let out = Output { summary, text };
        Ok(if !out.summary.ok() {
            Some(Red::Tests(out))
        } else if zero {
            Some(Red::ZeroTests(out))
        } else {
            None
        })
    }

    /// Runs one test by its full name (as a failure prints it) on the tree as
    /// it is; true when it passes and ran at least once.
    pub fn rerun_alone(&self, test: &str) -> Result<bool> {
        let ch = &self.checks;
        let script = format!("{} -- --exact {}", ch.test, quote(test));
        let run = self.run(&script, Some(&ch.tests));
        reset(&self.path())?;
        let (run, _) = run?;
        Ok(run.ok() && run.tests.unwrap_or(0) > 0)
    }

    /// Runs `script` in the first repo's worktree; a red run the machine
    /// failed ([`infra`]) is [`Error::Infra`], not a red of the work.
    fn run(&self, script: &str, tests: Option<&TestCounter>) -> Result<(RunSummary, String)> {
        let (run, text) = run_output(&self.path(), script, &self.checks.exec, tests)?;
        match infra(&run, &text) {
            Some(why) => Err(Error::Infra(why)),
            None => Ok((run, text)),
        }
    }

    /// Runs a task's verify on `main` (a rev of the first repo; the others
    /// at their `main`), once more when red, and puts the tree back. The
    /// last run counts.
    pub fn verify_at(&self, main: &str, script: &str) -> Result<RunSummary> {
        let wt = self.path();
        sync(&wt, &rev(&wt, main)?)?;
        for repo in &self.repos[1..] {
            sync(&self.dir.join(&repo.name), MAIN)?;
        }
        let tests = Some(&self.checks.tests);
        let mut last = None;
        for _ in 0..2 {
            let run = self.run(script, tests);
            reset(&wt)?;
            let (run, _) = run?;
            let green = run.ok() && run.tests != Some(0);
            last = Some(run);
            if green {
                break;
            }
        }
        Ok(last.expect("one run"))
    }

    /// The test functions `crew`'s commits between `base` and `main` add or
    /// change, by file: its commits carry its name in their `Fw-Crew`
    /// trailer.
    pub fn crew_tests(
        &self,
        base: &str,
        main: &str,
        crew: &str,
    ) -> Result<BTreeMap<String, BTreeSet<String>>> {
        let repo = &self.repos[0].path;
        let log = git(
            repo,
            &[
                "log",
                "--format=%H %(trailers:key=Fw-Crew,valueonly,separator=)",
                &format!("{base}..{main}"),
            ],
        )?;
        let mut out: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        for line in log.lines() {
            if let Some((sha, who)) = line.split_once(' ')
                && who.trim() == crew
            {
                for (file, names) in changed_tests_by_file(repo, &format!("{sha}^"), sha)? {
                    out.entry(file).or_default().extend(names);
                }
            }
        }
        Ok(out)
    }

    /// Runs `script` in the tree as it is (`fw run`), then puts it back.
    pub fn command(&self, script: &str) -> Result<Output> {
        let wt = self.path();
        let (summary, text) = run_output(&wt, script, &self.checks.exec, None)?;
        reset(&wt)?;
        Ok(Output { summary, text })
    }

    /// The crews whose commits wrote the lines `errors` points at (compiler
    /// and lint error locations, test panic locations), in group order; empty
    /// when every line predates the group.
    pub fn blame(&self, errors: &str, c: &Composed) -> Result<Vec<String>> {
        let wt = self.path();
        let mut out: Vec<String> = Vec::new();
        for (path, line) in locations(errors) {
            let rel = Path::new(&path)
                .strip_prefix(&wt)
                .map_or(path.clone(), |p| p.to_string_lossy().into_owned());
            let range = format!("{line},{line}");
            let Ok(b) = git(
                &wt,
                &["blame", "-l", "-s", "-L", &range, &c.head, "--", &rel],
            ) else {
                continue;
            };
            let sha = b
                .split_whitespace()
                .next()
                .unwrap_or("")
                .trim_start_matches('^');
            if let Some((crew, _)) = c.commits().find(|(_, s)| *s == sha)
                && !out.iter().any(|o| o == crew)
            {
                out.push(crew.to_owned());
            }
        }
        Ok(out)
    }

    /// Moves `main` from `base` to a landing commit with `head`'s tree
    /// (parents `base`, `head`) whose message names `group`, in one
    /// compare-and-swap. A worktree that has `main` checked out follows when
    /// its files allow.
    pub fn advance(&self, base: &str, head: &str, group: u64) -> Result<Advance> {
        let repo = &self.repos[0].path;
        let (old, head) = (rev(repo, base)?, rev(repo, head)?);
        if old == head || !is_ancestor(repo, &old, &head)? {
            return Err(Error::Invalid(format!("{head} is not ahead of {old}")));
        }
        let msg = format!("fw: land group {group}\n\n{GROUP_TRAILER}: {group}");
        let landing = git(
            repo,
            &[
                "-c",
                "user.name=fw",
                "-c",
                "user.email=fw@localhost",
                "commit-tree",
                &format!("{head}^{{tree}}"),
                "-p",
                &old,
                "-p",
                &head,
                "-m",
                &msg,
            ],
        )?;
        let main_ref = format!("refs/heads/{MAIN}");
        if let Err(e) = git(repo, &["update-ref", &main_ref, &landing, &old]) {
            let now = rev(repo, MAIN)?;
            return if now == old {
                Err(e)
            } else {
                Ok(Advance::Moved(now))
            };
        }
        if let Some(wt) = checked_out(repo, MAIN)? {
            // Best effort: the ref is the landing; a checkout with clashing
            // local changes keeps them and shows the difference.
            let _ = git(&wt, &["read-tree", "-m", "-u", &old, &landing]);
        }
        Ok(Advance::Landed(landing))
    }

    /// The group number the landing commit at `main` carries, if it is one.
    pub fn probe(&self, main: &str) -> Result<Option<u64>> {
        let fmt = format!("--format=%(trailers:key={GROUP_TRAILER},valueonly)");
        let out = git(&self.repos[0].path, &["log", "-1", &fmt, main])?;
        Ok(out.trim().parse().ok())
    }
}

/// Checks `dir` out at `at`, removes everything else, and stamps the files
/// that differ from what was there so cargo never serves a stale build.
fn sync(dir: &Path, at: &str) -> Result<()> {
    let old = rev(dir, "HEAD")?;
    let mut changed = lines(&git(
        dir,
        &["diff", "--name-only", "--no-renames", &old, at],
    )?);
    changed.extend(dirty(dir)?);
    git(dir, &["checkout", "--force", "--quiet", "--detach", at])?;
    git(dir, &["clean", "-ffdxq", "-e", "target"])?;
    touch(dir, &changed)
}

fn reset(dir: &Path) -> Result<()> {
    git(dir, &["reset", "--hard", "--quiet", "HEAD"])?;
    git(dir, &["clean", "-ffdxq", "-e", "target"]).map(drop)
}

/// The text of `path` at `rev`, unchanged (no trimming), if it exists.
fn show(dir: &Path, rev: &str, path: &str) -> Option<String> {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["show", &format!("{rev}:{path}")])
        .output()
        .ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

fn quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

/// (file, line) of each compiler or lint error (its first `-->`) and of each
/// test panic in `text`, in order.
pub fn locations(text: &str) -> Vec<(String, u32)> {
    let arrow = Regex::new(r"^\s*--> ([^\s:]+):(\d+):\d+").expect("valid regex");
    let panic = Regex::new(r"panicked at ([^\s:]+):(\d+):\d+").expect("valid regex");
    let mut out = Vec::new();
    let mut in_error = false;
    for line in text.lines() {
        if line.starts_with("error") {
            in_error = true;
        } else if line.starts_with("warning") {
            in_error = false;
        }
        let hit = match (in_error, arrow.captures(line)) {
            (true, Some(c)) => {
                in_error = false;
                Some(c)
            }
            _ => panic.captures(line),
        };
        if let Some(c) = hit
            && let Ok(n) = c[2].parse()
        {
            out.push((c[1].to_owned(), n));
        }
    }
    out
}

/// The full names of the tests a cargo test run reports failed.
pub fn failing_tests(text: &str) -> Vec<String> {
    let re = Regex::new(r"(?m)^---- (\S+) stdout ----$").expect("valid regex");
    let mut out: Vec<String> = Vec::new();
    for c in re.captures_iter(text) {
        if !out.iter().any(|t| t == &c[1]) {
            out.push(c[1].to_owned());
        }
    }
    out
}
