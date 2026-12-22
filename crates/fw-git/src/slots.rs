//! A fixed pool of slot folders, `<state>/slots/<n>/<repo>`, each holding one
//! worktree per configured repo side by side so `../<repo>` path deps resolve
//! inside a slot. Agents never touch these; the conductor checks out task
//! branches in them.

use std::collections::BTreeMap;
use std::fs::File;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use crate::queue::Rebase;
use crate::{Error, MAIN, NEXT, Result, branch_exists, ensure_worktree, git, lines, unmerged};

/// A target repo: its name in the slot folder and its main checkout.
#[derive(Clone, Debug)]
pub struct Repo {
    pub name: String,
    pub path: PathBuf,
}

#[derive(Debug)]
pub struct Pool {
    state: PathBuf,
    repos: Vec<Repo>,
    size: usize,
}

impl Pool {
    /// Creates the pool or adopts the slots already on disk (restart).
    pub fn open(state: &Path, repos: Vec<Repo>, size: usize) -> Result<Pool> {
        std::fs::create_dir_all(state)?;
        let pool = Pool {
            state: state.canonicalize()?,
            repos,
            size,
        };
        for repo in &pool.repos {
            ignore_brief_dir(&repo.path)?;
            for n in 0..size {
                ensure_worktree(&repo.path, &pool.worktree(n, &repo.name), MAIN)?;
            }
        }
        Ok(pool)
    }

    pub fn size(&self) -> usize {
        self.size
    }

    pub fn repos(&self) -> &[Repo] {
        &self.repos
    }

    pub fn slot_dir(&self, n: usize) -> PathBuf {
        self.state.join("slots").join(n.to_string())
    }

    pub fn worktree(&self, n: usize, repo: &str) -> PathBuf {
        self.slot_dir(n).join(repo)
    }

    /// The slot's own cargo target folder, so slots never share a binary.
    pub fn target_dir(&self, n: usize) -> PathBuf {
        self.slot_dir(n).join("target")
    }

    /// The cargo build folder all slots share.
    pub fn build_dir(&self) -> PathBuf {
        self.state.join("build")
    }

    /// The bases for preparing `task`: `first` for the first repo; in each
    /// other repo the task's own branch when it resumes there (`first` is
    /// `fw/<task>` and the branch exists), else that repo's `fw/next`, else
    /// its `main`, so every repo of a slot is checked out and in step.
    pub fn bases(&self, task: &str, first: &str) -> Result<BTreeMap<String, String>> {
        let branch = format!("fw/{task}");
        let mut out = BTreeMap::new();
        for (i, repo) in self.repos.iter().enumerate() {
            let at = if i == 0 {
                first.to_owned()
            } else if first == branch && branch_exists(&repo.path, &branch)? {
                branch.clone()
            } else if branch_exists(&repo.path, NEXT)? {
                NEXT.to_owned()
            } else {
                MAIN.to_owned()
            };
            out.insert(repo.name.clone(), at);
        }
        Ok(out)
    }

    /// Checks out `fw/<task>` at `bases[repo]` in every repo of slot `n`,
    /// cleans all but build output and touches the sources. A fresh base
    /// starts the task's own commits there (see [`Pool::rebase`]). Refuses,
    /// changing nothing, when a repo's HEAD or an existing `fw/<task>` holds
    /// commits that are in none of `fw/next`, `main` or the new base.
    pub fn prepare(&self, n: usize, task: &str, bases: &BTreeMap<String, String>) -> Result<()> {
        let branch = format!("fw/{task}");
        let mut plan = Vec::new();
        for repo in &self.repos {
            let wt = self.worktree(n, &repo.name);
            let base = bases
                .get(&repo.name)
                .ok_or_else(|| Error::Invalid(format!("no base for repo {}", repo.name)))?;
            let base = crate::rev(&wt, base)?;
            let mut tips = vec!["HEAD".to_owned()];
            let mut fresh = true;
            if branch_exists(&wt, &branch)? {
                fresh = crate::rev(&wt, &branch)? != base;
                tips.push(branch.clone());
            }
            let keep = keep_refs(&wt, Some(&base))?;
            for tip in &tips {
                refuse_unmerged(&wt, tip, &keep)?;
            }
            plan.push((wt, base, fresh));
        }
        for (wt, base, fresh) in plan {
            if fresh {
                git(&wt, &["update-ref", &base_ref(&branch), &base])?;
            }
            git(&wt, &["checkout", "--force", "-B", &branch, &base])?;
            git(&wt, &["clean", "-ffdx", "-e", "target"])?;
            touch_tracked(&wt)?;
        }
        Ok(())
    }

    /// Replays the task's own commits in `repo` of slot `n` onto `onto`,
    /// moving the checked-out branch: those after the commit its last clean
    /// rebase went onto (or its first base), so a merge that `onto` no longer
    /// holds (rolled back, or a contract owner's freeze that merged as one
    /// landing) is never carried along. Patch-identical commits drop out. A
    /// conflict aborts the rebase and changes nothing.
    pub fn rebase(&self, n: usize, repo: &str, onto: &str) -> Result<Rebase> {
        let wt = self.worktree(n, repo);
        let base = git(&wt, &["symbolic-ref", "--short", "HEAD"])
            .ok()
            .map(|branch| base_ref(&branch))
            .filter(|r| crate::rev(&wt, r).is_ok());
        let args = match &base {
            Some(r) => vec!["rebase", "--onto", onto, r.as_str()],
            None => vec!["rebase", onto],
        };
        if git(&wt, &args).is_ok() {
            if let Some(r) = &base {
                git(&wt, &["update-ref", r, onto])?;
            }
            return Ok(Rebase::Clean {
                onto: onto.to_owned(),
                head: crate::rev(&wt, "HEAD")?,
            });
        }
        let files = lines(&git(&wt, &["diff", "--name-only", "--diff-filter=U"])?);
        git(&wt, &["rebase", "--abort"])?;
        if files.is_empty() {
            return Err(Error::Invalid(format!(
                "rebase of slot {n} onto {onto} failed without conflicts"
            )));
        }
        Ok(Rebase::Conflict { files })
    }

    /// Frees slot `n`: detaches every repo at `main` so its task branch is no
    /// longer checked out. Refuses while a repo holds unmerged commits.
    pub fn release(&self, n: usize) -> Result<()> {
        for repo in &self.repos {
            let wt = self.worktree(n, &repo.name);
            refuse_unmerged(&wt, "HEAD", &keep_refs(&wt, None)?)?;
        }
        self.detach(n)
    }

    /// Frees slot `n` whatever it holds (the caller decided the work is
    /// dropped); returns the unmerged commits per repo it left behind. They
    /// stay on their task branch when HEAD was on one.
    pub fn discard(&self, n: usize) -> Result<BTreeMap<String, Vec<String>>> {
        let mut left = BTreeMap::new();
        for repo in &self.repos {
            left.insert(repo.name.clone(), self.unmerged(n, &repo.name)?);
        }
        self.detach(n)?;
        Ok(left)
    }

    /// Commits at the HEAD of `repo` in slot `n` that are in neither
    /// `fw/next` nor `main`.
    pub fn unmerged(&self, n: usize, repo: &str) -> Result<Vec<String>> {
        let wt = self.worktree(n, repo);
        unmerged(&wt, "HEAD", &keep_refs(&wt, None)?)
    }

    fn detach(&self, n: usize) -> Result<()> {
        for repo in &self.repos {
            git(
                &self.worktree(n, &repo.name),
                &["checkout", "--force", "--detach", MAIN],
            )?;
        }
        Ok(())
    }
}

/// Where branch `fw/<task>`'s own commits start: `refs/fw/base/<task>`.
fn base_ref(branch: &str) -> String {
    format!(
        "refs/fw/base/{}",
        branch.strip_prefix("fw/").unwrap_or(branch)
    )
}

fn keep_refs(wt: &Path, base: Option<&str>) -> Result<Vec<String>> {
    let mut keep = vec![MAIN.to_owned()];
    if branch_exists(wt, NEXT)? {
        keep.push(NEXT.to_owned());
    }
    keep.extend(base.map(str::to_owned));
    Ok(keep)
}

fn refuse_unmerged(wt: &Path, tip: &str, keep: &[String]) -> Result<()> {
    let commits = unmerged(wt, tip, keep)?;
    if commits.is_empty() {
        Ok(())
    } else {
        Err(Error::Unmerged {
            worktree: wt.to_owned(),
            commits,
        })
    }
}

/// The brief folder `.fw/` is the conductor's, never part of a diff.
fn ignore_brief_dir(repo: &Path) -> Result<()> {
    let common = git(
        repo,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    )?;
    let exclude = Path::new(&common).join("info").join("exclude");
    let text = std::fs::read_to_string(&exclude).unwrap_or_default();
    if !text.lines().any(|l| l == "/.fw/") {
        std::fs::create_dir_all(exclude.parent().expect("info dir"))?;
        std::fs::write(&exclude, format!("{text}/.fw/\n"))?;
    }
    Ok(())
}

/// Cargo judges freshness by mtime; a checkout keeps old times on files it
/// did not rewrite, so stamp every tracked file with now.
fn touch_tracked(wt: &Path) -> Result<()> {
    let now = SystemTime::now();
    for file in git(wt, &["ls-files", "-z"])?
        .split('\0')
        .filter(|f| !f.is_empty())
    {
        if let Ok(f) = File::open(wt.join(file)) {
            f.set_modified(now)?;
        }
    }
    Ok(())
}
