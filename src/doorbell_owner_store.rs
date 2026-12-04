//! Durable store of the doorbell owner: the journal ops of the owner core,
//! executed on the engine journal in its own journal scope.
//!
//! Every incarnation of a workspace is one engine run, keyed
//! `door/<plane>/<ws>:g<generation>`. The core mints the generation;
//! the store never invents one. [`JournalOp::Start`] reaches the journal before the
//! [`Effect::SpawnChild`] it belongs to: [`OwnerStore::admit`] refuses a spawn whose start
//! did not land.
//!
//! The journal cannot list rows, so a small index file names the workspaces
//! this owner ever started. Boot reads the journal head of each.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::path::{Path, PathBuf};

use doorbell_core::owner_core::{
    Effect, JournalOp, JournalRow as BootRow, Plane, Policy, RowStatus, Settle, WsKey, step_label,
};
use serde::{Deserialize, Serialize};
use toron_core::index::durable_engine::ToronEngineStore;
use toron_core::index::workflow_effects::WorkflowEffectStore;
use toron_core::journal::{JournalDb, ToronJournal};
use toron_core::kernel::{
    DurableEngine, EffectState, EngineError, EngineStorage, JournalRow as Row, JournalStore,
    OurEngine, RunPhase, StartOptions, StartOutcome, step_key,
};

/// Journal scope of the owner; the cron journal keeps its own.
pub const JOURNAL_SCOPE: &str = "doorbell";

const JOURNAL_RETENTION: usize = 4096;
const PARK_CEILING_SECS: u64 = 3_600;

#[derive(Debug)]
pub enum StoreError {
    Engine(EngineError),
    Index(String),
    AlreadyStarted { step: String },
}

impl fmt::Display for StoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            StoreError::Engine(e) => write!(f, "journal: {e}"),
            StoreError::Index(e) => write!(f, "run index: {e}"),
            StoreError::AlreadyStarted { step } => write!(f, "step {step} already started"),
        }
    }
}

impl std::error::Error for StoreError {}

impl From<EngineError> for StoreError {
    fn from(e: EngineError) -> Self {
        StoreError::Engine(e)
    }
}

/// What one journal op did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Applied {
    Done,
    /// The op named a generation or row that no longer takes it: ignored.
    Stale,
}

/// What the host may do with one effect of a tick.
#[derive(Debug)]
pub enum Admission {
    NotJournal,
    Journaled(Applied),
    JournalFailed(StoreError),
    SpawnAllowed,
    /// No journaled start precedes this spawn: do not spawn.
    SpawnRefused,
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
struct IndexEntry {
    /// Bumped when the core restarts a generation count over a terminal row.
    epoch: u32,
    last: u64,
}

/// Run keys this owner started, with the newest generation of each.
#[derive(Debug, Default)]
pub struct RunIndex {
    path: Option<PathBuf>,
    entries: BTreeMap<String, IndexEntry>,
}

impl RunIndex {
    pub fn in_memory() -> Self {
        Self::default()
    }

    pub fn load(path: &Path) -> Result<Self, StoreError> {
        let entries = match std::fs::read(path) {
            Ok(bytes) => serde_json::from_slice(&bytes)
                .map_err(|e| StoreError::Index(format!("{}: {e}", path.display())))?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => BTreeMap::new(),
            Err(e) => return Err(StoreError::Index(format!("{}: {e}", path.display()))),
        };
        Ok(Self {
            path: Some(path.to_path_buf()),
            entries,
        })
    }

    fn put(&mut self, run_key: &str, entry: IndexEntry) -> Result<(), StoreError> {
        let before = self.entries.insert(run_key.to_string(), entry);
        match self.persist() {
            Ok(()) => Ok(()),
            Err(e) => {
                match before {
                    Some(old) => self.entries.insert(run_key.to_string(), old),
                    None => self.entries.remove(run_key),
                };
                Err(e)
            }
        }
    }

    fn persist(&self) -> Result<(), StoreError> {
        let Some(path) = &self.path else {
            return Ok(());
        };
        let fail = |e: &dyn fmt::Display| StoreError::Index(format!("{}: {e}", path.display()));
        let body = serde_json::to_vec(&self.entries).map_err(|e| fail(&e))?;
        let tmp = path.with_extension("tmp");
        std::fs::write(&tmp, body).map_err(|e| fail(&e))?;
        std::fs::rename(&tmp, path).map_err(|e| fail(&e))
    }
}

/// Parse `door/<plane>/<ws>` back into a key.
pub fn parse_run_key(run_key: &str) -> Option<WsKey> {
    let mut parts = run_key.splitn(3, '/');
    if parts.next()? != "door" {
        return None;
    }
    let plane = match parts.next()? {
        "rex" => Plane::Rex,
        "hc" => Plane::Hc,
        _ => return None,
    };
    let id = parts.next().filter(|id| !id.is_empty())?;
    Some(WsKey::new(plane, id))
}

fn step_in(run_key: &str, epoch: u32, generation: u64) -> String {
    let label = match epoch {
        0 => step_label(generation),
        n => format!("e{n}-{}", step_label(generation)),
    };
    step_key(run_key, &label)
}

pub struct OwnerStore<S: EngineStorage, J: JournalStore> {
    engine: OurEngine<S, J>,
    owner: String,
    lease_ms: u64,
    index: RunIndex,
    started: BTreeSet<(WsKey, u64)>,
}

impl OwnerStore<ToronEngineStore, ToronJournal> {
    /// Open the store on a toron pool, in the `doorbell` journal scope. Call
    /// the store from a plain thread or a blocking task, never from an async task.
    pub fn open(
        effects: &WorkflowEffectStore,
        handle: &tokio::runtime::Handle,
        owner: impl Into<String>,
        index_path: &Path,
    ) -> Result<Self, StoreError> {
        let pool = effects.pool().clone();
        let engine = OurEngine::with_journal(
            ToronEngineStore::spawn(pool.clone(), handle),
            ToronJournal::spawn(
                JournalDb::new(pool, JOURNAL_SCOPE, JOURNAL_RETENTION),
                handle,
            ),
        );
        Ok(Self::new(engine, owner, RunIndex::load(index_path)?))
    }
}

impl<S: EngineStorage, J: JournalStore> OwnerStore<S, J> {
    pub fn new(engine: OurEngine<S, J>, owner: impl Into<String>, index: RunIndex) -> Self {
        Self {
            engine,
            owner: owner.into(),
            lease_ms: Policy::default().lease_stale_ms,
            index,
            started: BTreeSet::new(),
        }
    }

    /// Journal head of every workspace this owner ever started, as boot rows.
    pub fn boot_rows(&mut self, now_ms: u64) -> Result<Vec<BootRow>, StoreError> {
        let mut rows = Vec::new();
        let runs: Vec<(String, IndexEntry)> = self
            .index
            .entries
            .iter()
            .map(|(k, v)| (k.clone(), *v))
            .collect();
        for (run_key, entry) in runs {
            let Some(key) = parse_run_key(&run_key) else {
                continue;
            };
            for generation in (1..=entry.last).rev() {
                let step = step_in(&run_key, entry.epoch, generation);
                let Some(row) = self.row(&step)? else {
                    continue;
                };
                let status = self.status_of(&step, &row, now_ms);
                rows.push(BootRow {
                    key,
                    generation,
                    attempts: row.attempts,
                    lease_expired: lease_expired(&row, now_ms),
                    status,
                });
                break;
            }
        }
        Ok(rows)
    }

    /// Run one effect of a tick against the journal gate.
    pub fn admit(&mut self, effect: &Effect, now_ms: u64) -> Admission {
        match effect {
            Effect::Journal(op) => match self.apply(op, now_ms) {
                Ok(applied) => Admission::Journaled(applied),
                Err(e) => Admission::JournalFailed(e),
            },
            Effect::SpawnChild(spec) => {
                if self.started.remove(&(spec.key.clone(), spec.generation)) {
                    Admission::SpawnAllowed
                } else {
                    Admission::SpawnRefused
                }
            }
            _ => Admission::NotJournal,
        }
    }

    pub fn apply(&mut self, op: &JournalOp, now_ms: u64) -> Result<Applied, StoreError> {
        match op {
            JournalOp::Start {
                key,
                generation,
                max_attempts,
                lease_ms,
            } => {
                let applied = self.open_step(
                    key,
                    *generation,
                    Opening {
                        max_attempts: Some(*max_attempts),
                        lease_ms: *lease_ms,
                        close_previous_as: EffectState::Failed,
                    },
                    now_ms,
                )?;
                self.started.insert((key.clone(), *generation));
                Ok(applied)
            }
            JournalOp::Adopt { key, generation } => self.open_step(
                key,
                *generation,
                Opening {
                    max_attempts: None,
                    lease_ms: self.lease_ms,
                    close_previous_as: EffectState::Settled,
                },
                now_ms,
            ),
            JournalOp::Heartbeat { key, generation } => {
                self.on_live_row(key, *generation, |s, step, row| {
                    let deadline =
                        i64::try_from(now_ms.saturating_add(s.lease_ms)).unwrap_or(i64::MAX);
                    let now = i64::try_from(now_ms).unwrap_or(i64::MAX);
                    let owner = s.owner.clone();
                    let claimed = s
                        .engine
                        .claim(step, &owner, deadline, now, row.generation)?;
                    Ok(applied(claimed.is_some()))
                })
            }
            JournalOp::RetryAfter {
                key,
                generation,
                attempts,
                until_ms,
            } => self.on_live_row(key, *generation, |s, step, row| {
                s.raise_attempts(step, *attempts)?;
                if matches!(row.state, EffectState::InFlight | EffectState::Accepted) {
                    s.engine
                        .park_until(step, *until_ms, 0, now_ms, Some(PARK_CEILING_SECS))?;
                }
                Ok(Applied::Done)
            }),
            JournalOp::DeadLetter {
                key, generation, ..
            } => self.on_live_row(key, *generation, |s, step, row| {
                s.raise_attempts(step, row.max_attempts)?;
                s.close(step, EffectState::Failed)
            }),
            JournalOp::ExpireLease { key, generation } => {
                self.on_live_row(key, *generation, |s, step, _| {
                    Ok(applied(s.engine.expire_lease(step, now_ms)?.is_some()))
                })
            }
            JournalOp::Cancel { key, generation } => {
                self.on_live_row(key, *generation, |s, step, _| {
                    s.close(step, EffectState::Cancelled)
                })
            }
            JournalOp::Settle {
                key,
                generation,
                outcome,
            } => self.on_live_row(key, *generation, |s, step, _| {
                let to = match outcome {
                    Settle::Succeeded => EffectState::Settled,
                    Settle::Cancelled => EffectState::Cancelled,
                };
                s.close(step, to)
            }),
        }
    }

    fn open_step(
        &mut self,
        key: &WsKey,
        generation: u64,
        opening: Opening,
        now_ms: u64,
    ) -> Result<Applied, StoreError> {
        let run_key = key.run_key();
        let mut entry = self
            .index
            .entries
            .get(&run_key)
            .copied()
            .unwrap_or_default();
        let mut step = step_in(&run_key, entry.epoch, generation);
        match self.row(&step)? {
            Some(row) if row.state == EffectState::Prepared => {}
            Some(row) if row.state.is_terminal() => {
                entry.epoch += 1;
                step = step_in(&run_key, entry.epoch, generation);
            }
            Some(_) => return Err(StoreError::AlreadyStarted { step }),
            None => {}
        }
        let previous = match generation.checked_sub(1).filter(|g| *g > 0) {
            Some(g) => {
                let step = step_in(&run_key, entry.epoch, g);
                self.row(&step)?.map(|row| (step, row))
            }
            None => None,
        };
        let max_attempts = opening
            .max_attempts
            .or_else(|| previous.as_ref().map(|(_, row)| row.max_attempts))
            .unwrap_or_else(|| Policy::default().max_attempts);
        entry.last = generation;
        self.index.put(&run_key, entry)?;
        let options = StartOptions {
            max_attempts,
            lease_ms: opening.lease_ms,
            owner: self.owner.clone(),
        };
        match self.engine.start_with(&step, now_ms, &options)? {
            StartOutcome::Started { .. } => {}
            StartOutcome::Already { .. } => return Err(StoreError::AlreadyStarted { step }),
        }
        if let Some((previous_step, previous)) = previous {
            self.raise_attempts(&step, carried_attempts(&previous))?;
            if !previous.state.is_terminal() {
                let _ = self.close(&previous_step, opening.close_previous_as);
            }
        }
        Ok(Applied::Done)
    }

    fn on_live_row(
        &mut self,
        key: &WsKey,
        generation: u64,
        act: impl FnOnce(&mut Self, &str, &Row) -> Result<Applied, StoreError>,
    ) -> Result<Applied, StoreError> {
        let run_key = key.run_key();
        let Some(entry) = self.index.entries.get(&run_key).copied() else {
            return Ok(Applied::Stale);
        };
        let step = step_in(&run_key, entry.epoch, generation);
        match self.row(&step)? {
            Some(row) if !row.state.is_terminal() => act(self, &step, &row),
            _ => Ok(Applied::Stale),
        }
    }

    fn close(&mut self, step: &str, to: EffectState) -> Result<Applied, StoreError> {
        let Some(row) = self.row(step)? else {
            return Ok(Applied::Stale);
        };
        let to = match (row.state, to) {
            (EffectState::Prepared, EffectState::Settled) => EffectState::Cancelled,
            (_, to) => to,
        };
        let closed = match row.state {
            EffectState::Unknown | EffectState::ReconcilePending => {
                self.engine.reconcile(step, row.generation, to)?
            }
            _ => self.engine.settle(step, row.generation, to)?,
        };
        Ok(applied(closed.is_some()))
    }

    fn raise_attempts(&mut self, step: &str, to: u32) -> Result<(), StoreError> {
        loop {
            let Some(row) = self.row(step)? else {
                return Ok(());
            };
            if row.attempts >= to.min(row.max_attempts) {
                return Ok(());
            }
            if self.engine.attempt(step, row.generation)?.is_none() {
                return Ok(());
            }
        }
    }

    fn row(&self, step: &str) -> Result<Option<Row>, StoreError> {
        Ok(self.engine.journal().get(step).map_err(EngineError::from)?)
    }

    fn status_of(&self, step: &str, row: &Row, now_ms: u64) -> RowStatus {
        match row.state {
            EffectState::Settled => RowStatus::Succeeded,
            EffectState::Cancelled => RowStatus::Cancelled,
            EffectState::Failed if row.attempts >= row.max_attempts => RowStatus::DeadLettered,
            EffectState::Failed => RowStatus::RetryParked { until_ms: now_ms },
            _ => match self.engine.query(step) {
                Ok(status) if status.phase == RunPhase::Parked => RowStatus::RetryParked {
                    until_ms: status.until_ms.unwrap_or(now_ms),
                },
                _ => RowStatus::InFlight,
            },
        }
    }
}

struct Opening {
    max_attempts: Option<u32>,
    lease_ms: u64,
    close_previous_as: EffectState,
}

fn applied(changed: bool) -> Applied {
    if changed {
        Applied::Done
    } else {
        Applied::Stale
    }
}

fn lease_expired(row: &Row, now_ms: u64) -> bool {
    matches!(row.state, EffectState::InFlight | EffectState::Accepted)
        && row
            .lease_deadline
            .is_some_and(|deadline| deadline <= i64::try_from(now_ms).unwrap_or(i64::MAX))
}

/// Attempts the next incarnation inherits: a clean exit or a retire resets
/// them, a dead letter restarts the count on a nudge.
fn carried_attempts(previous: &Row) -> u32 {
    match previous.state {
        EffectState::Settled | EffectState::Cancelled => 0,
        EffectState::Failed if previous.attempts >= previous.max_attempts => 0,
        _ => previous.attempts,
    }
}

#[cfg(test)]
mod owner_store_tests {
    use super::*;
    use doorbell_core::owner_core::{Boot, Model, Msg, MsgBody, SpawnSpec, tick};
    use toron_core::index::schema;

    const T: u64 = 1_000_000;

    struct Fixture {
        rt: tokio::runtime::Runtime,
        dir: tempfile::TempDir,
    }

    impl Fixture {
        fn new() -> Self {
            Self {
                rt: tokio::runtime::Runtime::new().expect("runtime"),
                dir: tempfile::tempdir().expect("tempdir"),
            }
        }

        fn open_as(&self, owner: &str) -> OwnerStore<ToronEngineStore, ToronJournal> {
            let db = self.dir.path().join("index.sqlite");
            let pool = self
                .rt
                .block_on(schema::connect(db.to_str().expect("utf8")))
                .expect("connect");
            self.rt.block_on(schema::migrate(&pool)).expect("migrate");
            OwnerStore::open(
                &WorkflowEffectStore::new(pool),
                self.rt.handle(),
                owner,
                &self.dir.path().join("runs.json"),
            )
            .expect("open")
        }

        fn open(&self) -> OwnerStore<ToronEngineStore, ToronJournal> {
            self.open_as("owner-1")
        }
    }

    fn ws(id: &str) -> WsKey {
        WsKey::new(Plane::Rex, id)
    }

    fn start(key: &WsKey, generation: u64) -> JournalOp {
        JournalOp::Start {
            key: key.clone(),
            generation,
            max_attempts: 8,
            lease_ms: 90_000,
        }
    }

    fn retry(key: &WsKey, generation: u64, attempts: u32, until_ms: u64) -> JournalOp {
        JournalOp::RetryAfter {
            key: key.clone(),
            generation,
            attempts,
            until_ms,
        }
    }

    fn settle(key: &WsKey, generation: u64, outcome: Settle) -> JournalOp {
        JournalOp::Settle {
            key: key.clone(),
            generation,
            outcome,
        }
    }

    fn spawn(key: &WsKey, generation: u64) -> Effect {
        Effect::SpawnChild(SpawnSpec {
            key: key.clone(),
            state_key: key.id.clone(),
            project: "p".into(),
            cwd: "/p".into(),
            generation,
            exe: "flywheel".into(),
        })
    }

    fn step_row(
        store: &OwnerStore<ToronEngineStore, ToronJournal>,
        key: &WsKey,
        generation: u64,
    ) -> Row {
        let entry = store.index.entries[&key.run_key()];
        let step = step_in(&key.run_key(), entry.epoch, generation);
        store.row(&step).expect("read").expect("row")
    }

    fn head(store: &mut OwnerStore<ToronEngineStore, ToronJournal>, now: u64) -> BootRow {
        let mut rows = store.boot_rows(now).expect("boot rows");
        assert_eq!(rows.len(), 1, "one workspace: {rows:?}");
        rows.remove(0)
    }

    fn done(store: &mut OwnerStore<ToronEngineStore, ToronJournal>, op: JournalOp, now: u64) {
        assert_eq!(
            store.apply(&op, now).expect("apply"),
            Applied::Done,
            "{op:?}"
        );
    }

    #[test]
    fn spawn_waits_for_its_journaled_start() {
        let fx = Fixture::new();
        let mut store = fx.open();
        let k = ws("session:a");
        assert!(matches!(
            store.admit(&spawn(&k, 1), T),
            Admission::SpawnRefused
        ));
        let admitted = store.admit(&Effect::Journal(start(&k, 1)), T);
        assert!(
            matches!(admitted, Admission::Journaled(Applied::Done)),
            "{admitted:?}"
        );
        let row = step_row(&store, &k, 1);
        assert_eq!(row.state, EffectState::InFlight);
        assert_eq!(row.owner.as_deref(), Some("owner-1"));
        assert_eq!(row.lease_deadline, Some(T as i64 + 90_000));
        assert!(matches!(
            store.admit(&spawn(&k, 1), T),
            Admission::SpawnAllowed
        ));
        assert!(matches!(
            store.admit(&spawn(&k, 1), T),
            Admission::SpawnRefused
        ));
    }

    #[test]
    fn failed_journal_write_forbids_the_spawn() {
        let fx = Fixture::new();
        let mut store = fx.open();
        std::fs::write(fx.dir.path().join("blocker"), b"x").expect("blocker");
        store.index.path = Some(fx.dir.path().join("blocker").join("runs.json"));
        let k = ws("session:a");
        let admitted = store.admit(&Effect::Journal(start(&k, 1)), T);
        assert!(
            matches!(admitted, Admission::JournalFailed(StoreError::Index(_))),
            "{admitted:?}"
        );
        assert!(matches!(
            store.admit(&spawn(&k, 1), T),
            Admission::SpawnRefused
        ));
        assert!(
            store.index.entries.is_empty(),
            "failed index write leaves no entry"
        );
    }

    #[test]
    fn a_generation_starts_once() {
        let fx = Fixture::new();
        let mut store = fx.open();
        let k = ws("session:a");
        done(&mut store, start(&k, 1), T);
        let again = store.apply(&start(&k, 1), T + 1);
        assert!(
            matches!(again, Err(StoreError::AlreadyStarted { .. })),
            "{again:?}"
        );
    }

    #[test]
    fn heartbeat_moves_the_lease_every_time() {
        let fx = Fixture::new();
        let mut store = fx.open();
        let k = ws("session:a");
        done(&mut store, start(&k, 1), T);
        for beat in [30_000u64, 60_000, 90_000] {
            done(
                &mut store,
                JournalOp::Heartbeat {
                    key: k.clone(),
                    generation: 1,
                },
                T + beat,
            );
            let row = step_row(&store, &k, 1);
            assert_eq!(row.state, EffectState::InFlight);
            assert_eq!(row.lease_deadline, Some((T + beat + 90_000) as i64));
        }
    }

    #[test]
    fn backoff_and_attempts_survive_a_restart() {
        let fx = Fixture::new();
        let k = ws("session:a");
        {
            let mut store = fx.open();
            done(&mut store, start(&k, 1), T);
            done(&mut store, retry(&k, 1, 1, T + 2_000), T);
        }
        let mut store = fx.open();
        let row = head(&mut store, T + 500);
        assert_eq!(
            (
                row.key.clone(),
                row.generation,
                row.attempts,
                row.status,
                row.lease_expired
            ),
            (
                k,
                1,
                1,
                RowStatus::RetryParked {
                    until_ms: T + 2_000
                },
                false
            )
        );
    }

    #[test]
    fn attempts_carry_into_the_next_incarnation() {
        let fx = Fixture::new();
        let k = ws("session:a");
        {
            let mut store = fx.open();
            done(&mut store, start(&k, 1), T);
            done(&mut store, retry(&k, 1, 1, T + 2_000), T);
            done(&mut store, start(&k, 2), T + 2_000);
            assert_eq!(step_row(&store, &k, 2).attempts, 1);
            assert_eq!(step_row(&store, &k, 1).state, EffectState::Failed);
            done(&mut store, retry(&k, 2, 2, T + 9_000), T + 3_000);
        }
        let mut store = fx.open();
        let row = head(&mut store, T + 4_000);
        assert_eq!(
            (row.generation, row.attempts, row.status),
            (
                2,
                2,
                RowStatus::RetryParked {
                    until_ms: T + 9_000
                }
            )
        );
    }

    #[test]
    fn a_clean_exit_resets_attempts_and_boots_as_succeeded() {
        let fx = Fixture::new();
        let k = ws("session:a");
        let mut store = fx.open();
        done(&mut store, start(&k, 1), T);
        done(&mut store, retry(&k, 1, 1, T + 2_000), T);
        done(&mut store, start(&k, 2), T + 2_000);
        done(&mut store, settle(&k, 2, Settle::Succeeded), T + 3_000);
        assert_eq!(head(&mut store, T + 4_000).status, RowStatus::Succeeded);
        done(&mut store, start(&k, 3), T + 5_000);
        assert_eq!(step_row(&store, &k, 3).attempts, 0);
    }

    #[test]
    fn a_core_that_restarts_its_count_over_a_terminal_row_still_starts() {
        let fx = Fixture::new();
        let k = ws("session:a");
        {
            let mut store = fx.open();
            done(&mut store, start(&k, 1), T);
            done(&mut store, settle(&k, 1, Settle::Succeeded), T + 1_000);
        }
        let mut store = fx.open();
        done(&mut store, start(&k, 1), T + 2_000);
        let row = head(&mut store, T + 3_000);
        assert_eq!((row.generation, row.status), (1, RowStatus::InFlight));
        done(&mut store, retry(&k, 1, 1, T + 9_000), T + 3_000);
        drop(store);
        let mut store = fx.open();
        assert_eq!(
            head(&mut store, T + 4_000).status,
            RowStatus::RetryParked {
                until_ms: T + 9_000
            }
        );
    }

    #[test]
    fn retire_cancels_and_the_later_settle_changes_nothing() {
        let fx = Fixture::new();
        let k = ws("session:a");
        let mut store = fx.open();
        done(&mut store, start(&k, 1), T);
        done(
            &mut store,
            JournalOp::Cancel {
                key: k.clone(),
                generation: 1,
            },
            T + 1,
        );
        assert_eq!(
            store
                .apply(&settle(&k, 1, Settle::Cancelled), T + 2)
                .expect("apply"),
            Applied::Stale
        );
        assert_eq!(step_row(&store, &k, 1).state, EffectState::Cancelled);
        assert_eq!(head(&mut store, T + 3).status, RowStatus::Cancelled);
    }

    #[test]
    fn dead_letter_boots_parked_and_a_nudge_starts_with_no_attempts() {
        let fx = Fixture::new();
        let k = ws("session:a");
        let mut store = fx.open();
        done(&mut store, start(&k, 1), T);
        done(
            &mut store,
            JournalOp::DeadLetter {
                key: k.clone(),
                generation: 1,
                attempts: 8,
            },
            T + 1,
        );
        let row = head(&mut store, T + 2);
        assert_eq!((row.status, row.attempts), (RowStatus::DeadLettered, 8));
        done(&mut store, start(&k, 2), T + 3);
        assert_eq!(step_row(&store, &k, 2).attempts, 0);
    }

    #[test]
    fn a_new_owner_adopts_a_live_child_after_the_lease_lapsed() {
        let fx = Fixture::new();
        let k = ws("session:a");
        {
            let mut store = fx.open();
            done(&mut store, start(&k, 1), T);
        }
        let mut store = fx.open_as("owner-2");
        let later = T + 100_000;
        let row = head(&mut store, later);
        assert_eq!((row.status, row.lease_expired), (RowStatus::InFlight, true));
        done(
            &mut store,
            JournalOp::ExpireLease {
                key: k.clone(),
                generation: 1,
            },
            later,
        );
        assert_eq!(step_row(&store, &k, 1).state, EffectState::Unknown);
        assert!(!head(&mut store, later).lease_expired);
        done(
            &mut store,
            JournalOp::Adopt {
                key: k.clone(),
                generation: 2,
            },
            later + 10,
        );
        let adopted = step_row(&store, &k, 2);
        assert_eq!(adopted.state, EffectState::InFlight);
        assert_eq!(adopted.owner.as_deref(), Some("owner-2"));
        assert_eq!(step_row(&store, &k, 1).state, EffectState::Settled);
        assert_eq!(head(&mut store, later + 20).generation, 2);
        assert!(matches!(
            store.admit(&spawn(&k, 2), later),
            Admission::SpawnRefused
        ));
    }

    #[test]
    fn a_crash_found_at_boot_counts_without_a_park() {
        let fx = Fixture::new();
        let k = ws("session:a");
        let mut store = fx.open();
        done(&mut store, start(&k, 1), T);
        let later = T + 100_000;
        done(
            &mut store,
            JournalOp::ExpireLease {
                key: k.clone(),
                generation: 1,
            },
            later,
        );
        done(&mut store, retry(&k, 1, 1, later + 2_000), later);
        let row = step_row(&store, &k, 1);
        assert_eq!((row.state, row.attempts), (EffectState::Unknown, 1));
        let boot = head(&mut store, later + 1);
        assert_eq!((boot.status, boot.attempts), (RowStatus::InFlight, 1));
    }

    #[test]
    fn an_older_generation_is_ignored() {
        let fx = Fixture::new();
        let k = ws("session:a");
        let mut store = fx.open();
        done(&mut store, start(&k, 1), T);
        done(&mut store, retry(&k, 1, 1, T + 2_000), T);
        done(&mut store, start(&k, 2), T + 2_000);
        for op in [
            JournalOp::Heartbeat {
                key: k.clone(),
                generation: 1,
            },
            retry(&k, 1, 5, T + 9_000),
            settle(&k, 1, Settle::Succeeded),
        ] {
            assert_eq!(
                store.apply(&op, T + 3_000).expect("apply"),
                Applied::Stale,
                "{op:?}"
            );
        }
        let row = step_row(&store, &k, 2);
        assert_eq!((row.state, row.attempts), (EffectState::InFlight, 1));
    }

    #[test]
    fn ops_for_an_unknown_workspace_are_stale() {
        let fx = Fixture::new();
        let mut store = fx.open();
        let k = ws("session:never");
        assert_eq!(
            store
                .apply(&settle(&k, 1, Settle::Succeeded), T)
                .expect("apply"),
            Applied::Stale
        );
    }

    #[test]
    fn run_keys_parse_back_whatever_the_workspace_id_holds() {
        for key in [
            WsKey::new(Plane::Rex, "session:abc"),
            WsKey::new(Plane::Hc, "ws:a/b"),
        ] {
            assert_eq!(parse_run_key(&key.run_key()), Some(key));
        }
        assert_eq!(parse_run_key("door/gone/x"), None);
        assert_eq!(parse_run_key("cron:x"), None);
    }

    #[test]
    fn rows_from_the_store_drive_the_core_boot() {
        let fx = Fixture::new();
        let k = WsKey::new(Plane::Hc, "ws-1");
        {
            let mut store = fx.open();
            done(&mut store, start(&k, 1), T);
        }
        let mut store = fx.open_as("owner-2");
        let later = T + 100_000;
        let rows = store.boot_rows(later).expect("rows");
        let boot = Boot {
            owner_id: "owner-2".into(),
            exe: "flywheel".into(),
            rows,
            temp_home: false,
            no_ensure: false,
        };
        let (_, effects) = tick(
            &Model::new(Policy::default()),
            &Msg::new(later, MsgBody::Boot(boot)),
        );
        let expire = effects
            .iter()
            .find(|e| matches!(e, Effect::Journal(JournalOp::ExpireLease { .. })))
            .expect("expire lease effect");
        assert!(matches!(
            store.admit(expire, later),
            Admission::Journaled(Applied::Done)
        ));
        assert_eq!(step_row(&store, &k, 1).state, EffectState::Unknown);
    }
}
