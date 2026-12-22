//! The crews' read-only checkout of main: one worktree per configured repo
//! side by side under its folder (`<dir>/<repo>`), refreshed at each landing.
//! Crews read code here and never write: every file and folder but `.fw/`
//! (briefs and hook files, the conductor's) is made read-only.
//!
//! Permissions stop a crew's own tools only when the harness runs as a user
//! other than root: root ignores them. What truly stops writes is the
//! harness's edit tools being off (see fw-proc's `Launch::edits_off`); a shell
//! command can still write, so the brief sends every change through `fw try`.

use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use crate::slots::{Repo, ignore_brief_dir};
use crate::{Error, MAIN, Result, ensure_worktree, git};

/// The conductor's folder in each checkout, left writable.
pub const FW_DIR: &str = ".fw";

#[derive(Debug)]
pub struct Reader {
    dir: PathBuf,
    repos: Vec<Repo>,
}

impl Reader {
    /// Creates the checkouts at `main` or adopts them, then refreshes.
    pub fn open(dir: &Path, repos: Vec<Repo>) -> Result<Reader> {
        if repos.is_empty() {
            return Err(Error::Invalid("the reader needs a repo".into()));
        }
        std::fs::create_dir_all(dir)?;
        let reader = Reader {
            dir: dir.canonicalize()?,
            repos,
        };
        for repo in &reader.repos {
            ignore_brief_dir(&repo.path)?;
            let wt = reader.dir.join(&repo.name);
            if wt.exists() {
                lock(&wt, true, true)?;
            }
            ensure_worktree(&repo.path, &wt, MAIN)?;
            std::fs::create_dir_all(wt.join(FW_DIR))?;
        }
        reader.refresh()?;
        Ok(reader)
    }

    /// The first repo's checkout: a crew's working folder.
    pub fn path(&self) -> PathBuf {
        self.dir.join(&self.repos[0].name)
    }

    /// Puts every checkout at its repo's `main`: stale files go, `.fw/`
    /// stays, and all else is read-only again.
    pub fn refresh(&self) -> Result<()> {
        for repo in &self.repos {
            let wt = self.dir.join(&repo.name);
            lock(&wt, true, true)?;
            git(&wt, &["checkout", "--force", "--quiet", "--detach", MAIN])?;
            git(&wt, &["clean", "-ffdxq", "-e", &format!("/{FW_DIR}/")])?;
            lock(&wt, false, true)?;
        }
        Ok(())
    }
}

/// Makes `dir` and all under it writable by its owner, or read-only for all;
/// at the top, `.git` and `.fw` are left alone. Symlinks are skipped.
fn lock(dir: &Path, write: bool, top: bool) -> io::Result<()> {
    if write {
        chmod(dir, write)?;
    }
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        if top && [".git", FW_DIR].iter().any(|n| entry.file_name() == *n) {
            continue;
        }
        let kind = entry.file_type()?;
        if kind.is_dir() {
            lock(&entry.path(), write, false)?;
        } else if kind.is_file() {
            chmod(&entry.path(), write)?;
        }
    }
    if !write {
        chmod(dir, write)?;
    }
    Ok(())
}

fn chmod(path: &Path, write: bool) -> io::Result<()> {
    let mode = std::fs::metadata(path)?.permissions().mode();
    let mode = if write { mode | 0o200 } else { mode & !0o222 };
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
}
