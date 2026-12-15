//! One seat record (architecture proposal step 1, rule 4).
//!
//! A seat is one row in flywheel's own store, `<state>/flywheel.sqlite`,
//! keyed by a stable seat id and unique on (project, pin). Spawn and respawn
//! both pass through [`ensure`], so a respawned seat keeps its id, and its
//! pane gets `FLYWHEEL_SEAT=<seat id>`. The row then follows the seat: the
//! pane it runs in, its harness, its incarnation, and when it was retired.
//!
//! This first cut writes the record alongside the older stores
//! (`agent-names.json`, the spawn registry, toron's `agent_bindings`); those
//! stay the readers' source until later steps move readers here. Every write
//! is best effort for the caller: a store that cannot open never blocks a
//! spawn, it costs the seat its `FLYWHEEL_SEAT` line and a warning.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::Serialize;
use sha2::{Digest, Sha256};
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode};
use sqlx::{ConnectOptions, Row, SqliteConnection};

/// The env name a seat's pane carries.
pub const SEAT_ENV: &str = "FLYWHEEL_SEAT";

/// flywheel's own store file under its state dir.
pub fn store_path(state_dir: &Path) -> PathBuf {
    state_dir.join("flywheel.sqlite")
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SeatRecord {
    pub seat_id: String,
    pub project: String,
    pub pin: String,
    pub harness: Option<String>,
    pub pane: Option<String>,
    pub incarnation: i64,
    pub created_ms: i64,
    pub updated_ms: i64,
    pub retired_ms: Option<i64>,
}

const SCHEMA: &str = "CREATE TABLE IF NOT EXISTS seats (
    seat_id TEXT PRIMARY KEY,
    project TEXT NOT NULL,
    pin TEXT NOT NULL,
    harness TEXT,
    pane TEXT,
    incarnation INTEGER NOT NULL DEFAULT 0,
    created_ms INTEGER NOT NULL,
    updated_ms INTEGER NOT NULL,
    retired_ms INTEGER,
    UNIQUE (project, pin)
)";

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

fn new_seat_id(project: &str, pin: &str, now_ms: i64) -> String {
    let mut h = Sha256::new();
    h.update(project.as_bytes());
    h.update([0]);
    h.update(pin.as_bytes());
    h.update(now_ms.to_le_bytes());
    h.update(std::process::id().to_le_bytes());
    h.update(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.subsec_nanos())
            .unwrap_or(0)
            .to_le_bytes(),
    );
    format!("seat_{}", &hex::encode(h.finalize())[..16])
}

/// Run one store operation to completion from sync code. A fresh thread
/// with its own current-thread runtime, so callers inside or outside a tokio
/// runtime both work.
fn run<T, F, Fut>(state_dir: &Path, f: F) -> Result<T>
where
    T: Send + 'static,
    F: FnOnce(SqliteConnection) -> Fut + Send + 'static,
    Fut: std::future::Future<Output = Result<T>>,
{
    let path = store_path(state_dir);
    std::thread::spawn(move || -> Result<T> {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        rt.block_on(async move {
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent)
                    .with_context(|| format!("create {}", parent.display()))?;
            }
            let mut conn = SqliteConnectOptions::new()
                .filename(&path)
                .create_if_missing(true)
                .journal_mode(SqliteJournalMode::Wal)
                .busy_timeout(std::time::Duration::from_secs(5))
                .connect()
                .await
                .with_context(|| format!("open {}", path.display()))?;
            sqlx::query(SCHEMA).execute(&mut conn).await?;
            f(conn).await
        })
    })
    .join()
    .map_err(|_| anyhow::anyhow!("seat record thread panicked"))?
}

fn row_to_record(row: &sqlx::sqlite::SqliteRow) -> Result<SeatRecord> {
    Ok(SeatRecord {
        seat_id: row.try_get("seat_id")?,
        project: row.try_get("project")?,
        pin: row.try_get("pin")?,
        harness: row.try_get("harness")?,
        pane: row.try_get("pane")?,
        incarnation: row.try_get("incarnation")?,
        created_ms: row.try_get("created_ms")?,
        updated_ms: row.try_get("updated_ms")?,
        retired_ms: row.try_get("retired_ms")?,
    })
}

const SELECT: &str = "SELECT seat_id, project, pin, harness, pane, incarnation, created_ms, updated_ms, retired_ms FROM seats";

/// Start (or restart) a seat: the first launch of (project, pin) mints its
/// seat id; every later launch keeps it, bumps the incarnation and clears a
/// retirement. Returns the seat id.
pub fn ensure(state_dir: &Path, project: &str, pin: &str, harness: Option<&str>) -> Result<String> {
    let (project, pin, harness) = (
        project.to_string(),
        pin.to_string(),
        harness.map(str::to_string),
    );
    run(state_dir, move |mut conn| async move {
        let now = now_ms();
        let fresh = new_seat_id(&project, &pin, now);
        sqlx::query(
            "INSERT INTO seats (seat_id, project, pin, harness, incarnation, created_ms, updated_ms)
             VALUES (?1, ?2, ?3, ?4, 1, ?5, ?5)
             ON CONFLICT (project, pin) DO UPDATE SET
               incarnation = incarnation + 1,
               harness = COALESCE(excluded.harness, harness),
               retired_ms = NULL,
               updated_ms = excluded.updated_ms",
        )
        .bind(&fresh)
        .bind(&project)
        .bind(&pin)
        .bind(&harness)
        .bind(now)
        .execute(&mut conn)
        .await?;
        let id: String =
            sqlx::query_scalar("SELECT seat_id FROM seats WHERE project = ?1 AND pin = ?2")
                .bind(&project)
                .bind(&pin)
                .fetch_one(&mut conn)
                .await?;
        Ok(id)
    })
}

/// Record the pane each registered seat now runs in. Rows that don't exist
/// yet are created (a seat registered by a path that never launched through
/// [`ensure`] still gets one row).
pub fn record_panes(
    state_dir: &Path,
    project: &str,
    seats: &[(String, String, Option<String>)],
) -> Result<()> {
    let project = project.to_string();
    let seats = seats.to_vec();
    run(state_dir, move |mut conn| async move {
        let now = now_ms();
        for (pin, pane, harness) in seats {
            if pin.trim().is_empty() {
                continue;
            }
            let fresh = new_seat_id(&project, &pin, now);
            sqlx::query(
                "INSERT INTO seats (seat_id, project, pin, pane, harness, incarnation, created_ms, updated_ms)
                 VALUES (?1, ?2, ?3, ?4, ?6, 1, ?5, ?5)
                 ON CONFLICT (project, pin) DO UPDATE SET
                   pane = excluded.pane,
                   harness = COALESCE(excluded.harness, harness),
                   updated_ms = excluded.updated_ms",
            )
            .bind(&fresh)
            .bind(&project)
            .bind(&pin)
            .bind((!pane.is_empty()).then_some(pane))
            .bind(now)
            .bind(harness)
            .execute(&mut conn)
            .await?;
        }
        Ok(())
    })
}

/// Mark seats retired. Their rows stay, so a seat id is never reused for a
/// different identity and a later launch of the same pin revives the row.
pub fn mark_retired(state_dir: &Path, project: &str, pins: &[String]) -> Result<()> {
    let project = project.to_string();
    let pins = pins.to_vec();
    run(state_dir, move |mut conn| async move {
        let now = now_ms();
        for pin in pins {
            sqlx::query(
                "UPDATE seats SET retired_ms = ?1, pane = NULL, updated_ms = ?1 WHERE project = ?2 AND pin = ?3",
            )
            .bind(now)
            .bind(&project)
            .bind(&pin)
            .execute(&mut conn)
            .await?;
        }
        Ok(())
    })
}

/// All seats, or one project's, live seats first, then by project and pin.
pub fn list(state_dir: &Path, project: Option<&str>) -> Result<Vec<SeatRecord>> {
    let project = project.map(str::to_string);
    run(state_dir, move |mut conn| async move {
        let rows = match &project {
            Some(p) => {
                sqlx::query(&format!(
                    "{SELECT} WHERE project = ?1 ORDER BY retired_ms IS NOT NULL, project, pin"
                ))
                .bind(p)
                .fetch_all(&mut conn)
                .await?
            }
            None => {
                sqlx::query(&format!(
                    "{SELECT} ORDER BY retired_ms IS NOT NULL, project, pin"
                ))
                .fetch_all(&mut conn)
                .await?
            }
        };
        rows.iter().map(row_to_record).collect()
    })
}

/// One seat by seat id, or by pin (optionally within a project). A pin that
/// names seats in two projects without a project is an error.
pub fn find(state_dir: &Path, key: &str, project: Option<&str>) -> Result<Option<SeatRecord>> {
    let all = list(state_dir, project)?;
    if let Some(r) = all.iter().find(|r| r.seat_id == key) {
        return Ok(Some(r.clone()));
    }
    let by_pin: Vec<&SeatRecord> = all.iter().filter(|r| r.pin == key).collect();
    match by_pin.as_slice() {
        [] => Ok(None),
        [one] => Ok(Some((*one).clone())),
        many => anyhow::bail!(
            "pin {key} names seats in {} projects ({}); pass --project",
            many.len(),
            many.iter()
                .map(|r| r.project.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        ),
    }
}

/// The launch edge: put the seat's id on its pane env. Best effort: a store
/// that can't open warns and leaves the seat without the line.
pub fn stamp_launch_env(
    state_dir: &Path,
    project: &str,
    pin: &str,
    harness: Option<&str>,
    pane_env: &mut std::collections::BTreeMap<String, String>,
) {
    if project.trim().is_empty() || pin.trim().is_empty() {
        return;
    }
    match ensure(state_dir, project, pin, harness) {
        Ok(id) => {
            pane_env.insert(SEAT_ENV.to_string(), id);
        }
        Err(e) => eprintln!("flywheel: warn: seat record for {pin} not written: {e:#}"),
    }
}

/// The registration edge: best-effort pane update for registered entries.
pub fn note_registered(project: &str, entries: &[crate::state::SpawnEntry]) {
    let seats: Vec<(String, String, Option<String>)> = entries
        .iter()
        .filter_map(|e| {
            let pin = e.mail_identity.as_deref()?.trim();
            (!pin.is_empty()).then(|| (pin.to_string(), e.pane_id.clone(), e.harness.clone()))
        })
        .collect();
    if seats.is_empty() {
        return;
    }
    if let Err(e) = record_panes(&crate::config::state_dir(), project, &seats) {
        eprintln!("flywheel: warn: seat record panes not written: {e:#}");
    }
}

/// `flywheel seat list`.
pub fn cmd_list(project: Option<&str>, json: bool) -> Result<()> {
    let state = crate::config::state_dir();
    {
        {
            let seats = list(&state, project)?;
            if json {
                println!("{}", serde_json::to_string_pretty(&seats)?);
                return Ok(());
            }
            if seats.is_empty() {
                println!("no seats recorded in {}", store_path(&state).display());
            }
            for s in seats {
                println!(
                    "{}  {}/{}  {}  pane {}  incarnation {}{}",
                    s.seat_id,
                    s.project,
                    s.pin,
                    s.harness.as_deref().unwrap_or("-"),
                    s.pane.as_deref().unwrap_or("-"),
                    s.incarnation,
                    if s.retired_ms.is_some() {
                        "  (retired)"
                    } else {
                        ""
                    }
                );
            }
            Ok(())
        }
    }
}

/// `flywheel seat show`.
pub fn cmd_show(key: &str, project: Option<&str>) -> Result<()> {
    let state = crate::config::state_dir();
    match find(&state, key, project)? {
        Some(s) => {
            println!("{}", serde_json::to_string_pretty(&s)?);
            Ok(())
        }
        None => anyhow::bail!("no seat {key} in {}", store_path(&state).display()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_respawned_seat_keeps_its_id_and_counts_incarnations() {
        let dir = tempfile::tempdir().unwrap();
        let a = ensure(dir.path(), "proj", "NobleLake", Some("opencode")).unwrap();
        let b = ensure(dir.path(), "proj", "NobleLake", None).unwrap();
        assert_eq!(a, b, "respawn keeps the seat id");
        assert!(a.starts_with("seat_") && a.len() == 21, "{a}");
        let other = ensure(dir.path(), "proj", "WindyRidge", Some("pi")).unwrap();
        assert_ne!(a, other);
        let rec = find(dir.path(), "NobleLake", None).unwrap().unwrap();
        assert_eq!(rec.incarnation, 2);
        assert_eq!(
            rec.harness.as_deref(),
            Some("opencode"),
            "a None harness keeps the old one"
        );
    }

    #[test]
    fn panes_follow_the_seat_and_retire_keeps_the_row() {
        let dir = tempfile::tempdir().unwrap();
        let id = ensure(dir.path(), "proj", "NobleLake", Some("opencode")).unwrap();
        record_panes(
            dir.path(),
            "proj",
            &[("NobleLake".into(), "block:1".into(), None)],
        )
        .unwrap();
        record_panes(
            dir.path(),
            "proj",
            &[("NobleLake".into(), "block:2".into(), Some("pi".into()))],
        )
        .unwrap();
        let rec = find(dir.path(), &id, None).unwrap().unwrap();
        assert_eq!(rec.pane.as_deref(), Some("block:2"));
        assert_eq!(rec.harness.as_deref(), Some("pi"));
        mark_retired(dir.path(), "proj", &["NobleLake".into()]).unwrap();
        let rec = find(dir.path(), "NobleLake", Some("proj"))
            .unwrap()
            .unwrap();
        assert!(rec.retired_ms.is_some() && rec.pane.is_none());
        assert_eq!(
            ensure(dir.path(), "proj", "NobleLake", None).unwrap(),
            id,
            "relaunch revives the same row"
        );
        assert!(
            find(dir.path(), &id, None)
                .unwrap()
                .unwrap()
                .retired_ms
                .is_none()
        );
    }

    #[test]
    fn a_registration_without_a_launch_still_gets_a_row() {
        let dir = tempfile::tempdir().unwrap();
        record_panes(
            dir.path(),
            "proj",
            &[
                ("CloudyForest".into(), "block:9".into(), None),
                ("".into(), "x".into(), None),
            ],
        )
        .unwrap();
        let all = list(dir.path(), Some("proj")).unwrap();
        assert_eq!(all.len(), 1);
        assert_eq!(all[0].pane.as_deref(), Some("block:9"));
    }

    #[test]
    fn a_pin_in_two_projects_needs_a_project() {
        let dir = tempfile::tempdir().unwrap();
        ensure(dir.path(), "a", "NobleGull", None).unwrap();
        ensure(dir.path(), "b", "NobleGull", None).unwrap();
        assert!(find(dir.path(), "NobleGull", None).is_err());
        assert_eq!(
            find(dir.path(), "NobleGull", Some("b"))
                .unwrap()
                .unwrap()
                .project,
            "b"
        );
    }

    #[test]
    fn a_store_that_cannot_open_leaves_the_env_alone() {
        let dir = tempfile::tempdir().unwrap();
        let blocker = dir.path().join("file");
        std::fs::write(&blocker, b"x").unwrap();
        let mut env = std::collections::BTreeMap::new();
        stamp_launch_env(&blocker, "proj", "NobleLake", None, &mut env);
        assert!(!env.contains_key(SEAT_ENV));
        stamp_launch_env(dir.path(), "proj", "NobleLake", None, &mut env);
        assert!(env[SEAT_ENV].starts_with("seat_"));
    }
}
