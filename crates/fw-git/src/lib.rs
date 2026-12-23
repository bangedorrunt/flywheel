//! Git and process plumbing for the `fw` conductor: slot worktrees, the lean
//! gate build environment, the gate runner and the merge queue; for the one
//! tree, edit programs, the build tree and the crews' read-only checkout.
//!
//! Synchronous and reducer-agnostic: plain types in, plain results out. Every
//! git operation shells out to `git`.

use std::fmt;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::SystemTime;

pub mod env;
pub mod gate;
pub mod program;
pub mod queue;
pub mod reader;
pub mod slots;
pub mod tree;

/// The branch that only ever moves to a proven commit.
pub const MAIN: &str = "main";
/// The integration branch the merge queue fast-forwards.
pub const NEXT: &str = "fw/next";

#[derive(Debug)]
pub enum Error {
    Git {
        dir: PathBuf,
        args: String,
        stderr: String,
    },
    Io(io::Error),
    /// A reset would drop commits reachable from neither `fw/next` nor `main`.
    Unmerged {
        worktree: PathBuf,
        commits: Vec<String>,
    },
    Invalid(String),
    /// The machine failed the run, not the work in it ([`gate::infra`]).
    Infra(String),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Git { dir, args, stderr } => {
                write!(f, "git {args} in {}: {}", dir.display(), stderr.trim())
            }
            Error::Io(e) => write!(f, "io: {e}"),
            Error::Unmerged { worktree, commits } => write!(
                f,
                "{} holds {} unmerged commit(s): {}",
                worktree.display(),
                commits.len(),
                commits.join(" ")
            ),
            Error::Invalid(msg) => f.write_str(msg),
            Error::Infra(why) => write!(f, "the machine failed, not the work: {why}"),
        }
    }
}

impl std::error::Error for Error {}

impl From<io::Error> for Error {
    fn from(e: io::Error) -> Self {
        Error::Io(e)
    }
}

pub type Result<T> = std::result::Result<T, Error>;

/// Runs git in `dir`; returns trimmed stdout or the failure.
pub(crate) fn git(dir: &Path, args: &[&str]) -> Result<String> {
    let out = Command::new("git").arg("-C").arg(dir).args(args).output()?;
    if !out.status.success() {
        return Err(Error::Git {
            dir: dir.to_owned(),
            args: args.join(" "),
            stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
        });
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim_end().to_owned())
}

/// Runs git in `dir` for its exit status alone (`--is-ancestor`, `--quiet`).
pub(crate) fn git_ok(dir: &Path, args: &[&str]) -> Result<bool> {
    Ok(Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()?
        .status
        .success())
}

pub(crate) fn lines(out: &str) -> Vec<String> {
    out.lines()
        .filter(|l| !l.is_empty())
        .map(str::to_owned)
        .collect()
}

/// The commit sha `rev` names in the repo or worktree at `dir`.
pub fn rev(dir: &Path, rev: &str) -> Result<String> {
    git(
        dir,
        &["rev-parse", "--verify", &format!("{rev}^{{commit}}")],
    )
}

pub(crate) fn branch_exists(dir: &Path, branch: &str) -> Result<bool> {
    git_ok(
        dir,
        &[
            "show-ref",
            "--verify",
            "--quiet",
            &format!("refs/heads/{branch}"),
        ],
    )
}

/// `fw/next` when `repo` has it, else `main`: where an extra repo of a slot
/// or of the proof folder is checked out.
pub(crate) fn next_or_main(repo: &Path) -> Result<&'static str> {
    Ok(if branch_exists(repo, NEXT)? {
        NEXT
    } else {
        MAIN
    })
}

/// Adopts the worktree of `repo` at `path`, or adds one detached at `at`.
pub(crate) fn ensure_worktree(repo: &Path, path: &Path, at: &str) -> Result<()> {
    if path.exists() {
        let common = |d: &Path| {
            git(
                d,
                &["rev-parse", "--path-format=absolute", "--git-common-dir"],
            )
        };
        let top = git(path, &["rev-parse", "--show-toplevel"]).ok();
        let ours = top.is_some_and(|t| Path::new(&t) == path.canonicalize().unwrap_or_default())
            && common(path).ok() == Some(common(repo)?);
        return if ours {
            Ok(())
        } else {
            Err(Error::Invalid(format!(
                "{} exists and is not a worktree of {}",
                path.display(),
                repo.display()
            )))
        };
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    git(repo, &["worktree", "prune"])?;
    let path = path
        .to_str()
        .ok_or_else(|| Error::Invalid("non-utf8 path".into()))?;
    git(repo, &["worktree", "add", "--detach", path, at]).map(drop)
}

/// Commits reachable from `tip` whose changes are in none of `keep`
/// (reachability, then patch identity, so a rebased merge still counts).
pub(crate) fn unmerged(dir: &Path, tip: &str, keep: &[String]) -> Result<Vec<String>> {
    let mut left: Option<Vec<String>> = None;
    for k in keep {
        let only = lines(&git(
            dir,
            &[
                "rev-list",
                "--cherry-pick",
                "--right-only",
                "--no-merges",
                &format!("{k}...{tip}"),
            ],
        )?);
        left = Some(match left {
            None => only,
            Some(prev) => prev.into_iter().filter(|c| only.contains(c)).collect(),
        });
    }
    Ok(left.unwrap_or_default())
}

/// The commit that lands `base..head` on `base`: `head` itself when it is
/// one commit, else a merge of `head` into `base` with `head`'s tree, so
/// every commit on main's first-parent line is one a gate passed.
pub fn landing(dir: &Path, base: &str, head: &str) -> Result<String> {
    if git(dir, &["rev-list", "--count", &format!("{base}..{head}")])? == "1" {
        return Ok(head.to_owned());
    }
    let branch = git(dir, &["symbolic-ref", "--short", "HEAD"]).unwrap_or_else(|_| head.to_owned());
    git(
        dir,
        &[
            "-c",
            "user.name=fw",
            "-c",
            "user.email=fw@localhost",
            "commit-tree",
            &format!("{head}^{{tree}}"),
            "-p",
            base,
            "-p",
            head,
            "-m",
            &format!("Merge {branch}"),
        ],
    )
}

/// Whether `ancestor` is an ancestor of (or equal to) `descendant`.
pub(crate) fn is_ancestor(dir: &Path, ancestor: &str, descendant: &str) -> Result<bool> {
    git_ok(dir, &["merge-base", "--is-ancestor", ancestor, descendant])
}

/// The worktree of `repo` that has `branch` checked out, if any.
pub(crate) fn checked_out(repo: &Path, branch: &str) -> Result<Option<PathBuf>> {
    let list = git(repo, &["worktree", "list", "--porcelain"])?;
    Ok(list.split("\n\n").find_map(|entry| {
        let path = entry.lines().find_map(|l| l.strip_prefix("worktree "))?;
        entry
            .lines()
            .any(|l| l == format!("branch refs/heads/{branch}"))
            .then(|| PathBuf::from(path))
    }))
}

/// Cargo judges freshness by mtime: stamp `files` under `dir` with now.
pub(crate) fn touch<S: AsRef<str>>(dir: &Path, files: &[S]) -> Result<()> {
    let now = SystemTime::now();
    for file in files {
        if let Ok(f) = std::fs::File::open(dir.join(file.as_ref())) {
            f.set_modified(now)?;
        }
    }
    Ok(())
}
