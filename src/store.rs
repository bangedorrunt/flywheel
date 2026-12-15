//! flywheel's own store, `<state>/flywheel.sqlite` (architecture proposal
//! step 2, rule 1: nobody opens another owner's database).
//!
//! The effect journal, the durable engine store, the scoped journals (cron,
//! doorbell, supervisor) and run-state checkpoints live here. toron's
//! `index.sqlite` belongs to `toron serve` alone. The tables come from
//! toron-core's schema, so the file carries the same migrations; the seat
//! record (`seat_record`) shares the file with its own table.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use anyhow::{Context, Result};
use sqlx::SqlitePool;

/// The store file under `state_dir`.
pub fn path(state_dir: &Path) -> PathBuf {
    state_dir.join("flywheel.sqlite")
}

/// The pool for this process's state dir, opened and migrated once per path.
pub fn pool() -> Result<SqlitePool> {
    pool_at(&path(&crate::config::state_dir()))
}

/// The pool for an explicit store file (tests and probes).
pub fn pool_at(db: &Path) -> Result<SqlitePool> {
    static POOLS: OnceLock<Mutex<HashMap<PathBuf, SqlitePool>>> = OnceLock::new();
    let pools = POOLS.get_or_init(Default::default);
    if let Some(p) = pools.lock().expect("store pools").get(db) {
        return Ok(p.clone());
    }
    if let Some(parent) = db.parent() {
        std::fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
    }
    let url = db
        .to_str()
        .with_context(|| format!("store path is not UTF-8: {}", db.display()))?
        .to_string();
    let pool = crate::effect_journal::submit_journal_wait(async move {
        let pool = toron_core::index::schema::connect(&url).await?;
        toron_core::index::schema::migrate(&pool).await?;
        Ok(pool)
    })
    .with_context(|| format!("open flywheel's store at {}", db.display()))?;
    Ok(pools
        .lock()
        .expect("store pools")
        .entry(db.to_path_buf())
        .or_insert(pool)
        .clone())
}
