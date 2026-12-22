//! Merge-queue git operations. Rebases happen in a dedicated integration
//! worktree, batch proofs in a dedicated proof worktree; both stay detached so
//! `fw/next` and task branches are never checked out there. The proof folder
//! has a slot's layout: the other configured repos sit beside it, so
//! `../<repo>` path deps resolve. `fw/next` moves by compare-and-swap ref
//! updates; `main` only ever fast-forwards to a proven commit.

use std::path::{Path, PathBuf};

use crate::gate::{Exec, RunSummary, verify};
use crate::slots::Repo;
use crate::{
    Error, MAIN, NEXT, Result, branch_exists, ensure_worktree, git, is_ancestor, lines,
    next_or_main, rev,
};

#[derive(Debug)]
pub struct Queue {
    repo: PathBuf,
    integration: PathBuf,
    proof: PathBuf,
    /// The other repos (their main checkout, their proof worktree).
    siblings: Vec<(PathBuf, PathBuf)>,
    push: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Rebase {
    /// `head` is the task's commits replayed onto `onto` (the `fw/next` tip).
    Clean { onto: String, head: String },
    /// The rebase was aborted; these files conflicted.
    Conflict { files: Vec<String> },
}

/// A task merged into `fw/next`: `base` is the `fw/next` tip before its merge,
/// `head` the tip after, `verify` its light verify command.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Merged {
    pub task: String,
    pub base: String,
    pub head: String,
    pub verify: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Batch {
    /// `main` fast-forwarded to the proven commit.
    Green {
        main: String,
        proof: Vec<RunSummary>,
    },
    /// `main` kept. `fw/next` reset to `next`, the prefix before the culprit
    /// (to `main` when no prefix fails); `requeue` are the tasks merged after
    /// it, to rebase again with their `base..head`.
    Red {
        proof: Vec<RunSummary>,
        culprit: Option<(Merged, Vec<RunSummary>)>,
        requeue: Vec<Merged>,
        next: String,
    },
}

/// After a failed rebase in `wt`: the conflicting files, the rebase
/// aborted. A rebase that never started (git refused it, e.g. on a dirty
/// tree) is `failed` itself, and one stopped without conflicts is an error.
pub(crate) fn conflict(wt: &Path, failed: Error) -> Result<Rebase> {
    let state = |name: &str| -> Result<bool> {
        let path = PathBuf::from(git(wt, &["rev-parse", "--git-path", name])?);
        Ok(wt.join(path).exists())
    };
    if !state("rebase-merge")? && !state("rebase-apply")? {
        return Err(failed);
    }
    let files = lines(&git(wt, &["diff", "--name-only", "--diff-filter=U"])?);
    git(wt, &["rebase", "--abort"])?;
    if files.is_empty() {
        return Err(failed);
    }
    Ok(Rebase::Conflict { files })
}

impl Queue {
    /// Opens the queue for the first of `repos` (creating `fw/next` at `main`
    /// when missing) with its worktrees under `<state>/queue/<name>` and
    /// `<state>/proof/<name>`; every other repo gets a worktree beside the
    /// proof one, `<state>/proof/<other>`. `push` names a remote that `main`
    /// is pushed to after each green batch.
    pub fn open(repos: &[Repo], state: &Path, push: Option<String>) -> Result<Queue> {
        let (first, others) = repos
            .split_first()
            .ok_or_else(|| Error::Invalid("the queue needs a repo".into()))?;
        let repo = &first.path;
        if !branch_exists(repo, NEXT)? {
            git(repo, &["branch", NEXT, MAIN])?;
        }
        std::fs::create_dir_all(state)?;
        let state = state.canonicalize()?;
        let queue = Queue {
            repo: repo.clone(),
            integration: state.join("queue").join(&first.name),
            proof: state.join("proof").join(&first.name),
            siblings: others
                .iter()
                .map(|r| (r.path.clone(), state.join("proof").join(&r.name)))
                .collect(),
            push,
        };
        ensure_worktree(repo, &queue.integration, NEXT)?;
        ensure_worktree(repo, &queue.proof, NEXT)?;
        for (repo, wt) in &queue.siblings {
            ensure_worktree(repo, wt, MAIN)?;
        }
        Ok(queue)
    }

    pub fn next(&self) -> Result<String> {
        rev(&self.repo, NEXT)
    }

    pub fn main(&self) -> Result<String> {
        rev(&self.repo, MAIN)
    }

    /// Replays `base..head` onto the `fw/next` tip. Changes no branch.
    pub fn rebase(&self, base: &str, head: &str) -> Result<Rebase> {
        let wt = &self.integration;
        let onto = self.next()?;
        git(wt, &["checkout", "--force", "--detach", head])?;
        if let Err(e) = git(wt, &["rebase", "--onto", &onto, base]) {
            return conflict(wt, e);
        }
        Ok(Rebase::Clean {
            onto,
            head: rev(wt, "HEAD")?,
        })
    }

    /// Fast-forwards `fw/next` from `from` (which must still be its tip) to `to`.
    pub fn advance(&self, from: &str, to: &str) -> Result<()> {
        if !is_ancestor(&self.repo, from, to)? {
            return Err(Error::Invalid(format!(
                "{NEXT}: {to} does not fast-forward {from}"
            )));
        }
        git(
            &self.repo,
            &["update-ref", &format!("refs/heads/{NEXT}"), to, from],
        )
        .map(drop)
    }

    /// Points `fw/next` at `to`, whatever it held (the conductor rebuilt it).
    pub fn reset(&self, to: &str) -> Result<()> {
        let from = self.next()?;
        git(
            &self.repo,
            &["update-ref", &format!("refs/heads/{NEXT}"), to, &from],
        )
        .map(drop)
    }

    /// Runs the batch proof at the `fw/next` tip. `merged` are the tasks merged
    /// since `main`, in order. Green moves `main`; red finds the culprit as the
    /// first prefix whose task's light verify fails and resets `fw/next` to the
    /// prefix before it.
    pub fn prove(&self, proof: &str, exec: &Exec, merged: &[Merged]) -> Result<Batch> {
        let next = self.next()?;
        let main = self.main()?;
        let mut tip = main.clone();
        for m in merged {
            if m.base != tip {
                return Err(Error::Invalid(format!(
                    "merge of {} does not continue {tip}",
                    m.task
                )));
            }
            tip.clone_from(&m.head);
        }
        if tip != next {
            return Err(Error::Invalid(format!(
                "merged tasks end at {tip}, {NEXT} is {next}"
            )));
        }
        let runs = self.run_at(&next, proof, exec)?;
        if runs.last().is_some_and(RunSummary::ok) {
            self.fast_forward_main(&next)?;
            return Ok(Batch::Green {
                main: next,
                proof: runs,
            });
        }
        let mut culprit = None;
        for (i, m) in merged.iter().enumerate() {
            let light = self.run_at(&m.head, &m.verify, exec)?;
            if !light.last().is_some_and(RunSummary::ok) {
                culprit = Some((i, light));
                break;
            }
        }
        let (keep, culprit, requeue) = match culprit {
            Some((i, light)) => (
                merged[i].base.clone(),
                Some((merged[i].clone(), light)),
                merged[i + 1..].to_vec(),
            ),
            None => (main, None, merged.to_vec()),
        };
        git(
            &self.repo,
            &["update-ref", &format!("refs/heads/{NEXT}"), &keep, &next],
        )?;
        Ok(Batch::Red {
            proof: runs,
            culprit,
            requeue,
            next: keep,
        })
    }

    /// Checks out `commit` in the proof worktree, each other repo at its
    /// `fw/next` (else `main`) as a slot has them, and runs `script`.
    fn run_at(&self, commit: &str, script: &str, exec: &Exec) -> Result<Vec<RunSummary>> {
        git(&self.proof, &["checkout", "--force", "--detach", commit])?;
        git(&self.proof, &["clean", "-ffdx", "-e", "target"])?;
        for (repo, wt) in &self.siblings {
            git(
                wt,
                &["checkout", "--force", "--detach", next_or_main(repo)?],
            )?;
            git(wt, &["clean", "-ffdx", "-e", "target"])?;
        }
        verify(&self.proof, script, exec, None)
    }

    /// Fast-forwards local `main` to `to`: in the worktree that has it checked
    /// out, so its files follow, else by ref; then pushes when configured.
    fn fast_forward_main(&self, to: &str) -> Result<()> {
        let from = self.main()?;
        if !is_ancestor(&self.repo, &from, to)? {
            return Err(Error::Invalid(format!(
                "{MAIN}: {to} does not fast-forward {from}"
            )));
        }
        let list = git(&self.repo, &["worktree", "list", "--porcelain"])?;
        let checked_out = list.split("\n\n").find_map(|entry| {
            let path = entry.lines().find_map(|l| l.strip_prefix("worktree "))?;
            entry
                .lines()
                .any(|l| l == format!("branch refs/heads/{MAIN}"))
                .then(|| PathBuf::from(path))
        });
        match checked_out {
            Some(wt) => git(&wt, &["merge", "--ff-only", "--quiet", to])?,
            None => git(
                &self.repo,
                &["update-ref", &format!("refs/heads/{MAIN}"), to, &from],
            )?,
        };
        if let Some(remote) = &self.push {
            git(
                &self.repo,
                &[
                    "push",
                    "--quiet",
                    remote,
                    &format!("{to}:refs/heads/{MAIN}"),
                ],
            )?;
        }
        Ok(())
    }
}
