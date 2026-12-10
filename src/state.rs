// governed-by: ADR-0024
// governed-by: ADR-0025
// governed-by: ADR-0026
//! Local durable state: append-only JSONL event log + checkpoint snapshots.
//! Location: ~/.local/state/flywheel/<project>.jsonl and checkpoints/<project>/<ts>-<slug>.json
//!
//! # `loops.json` schema (bd-loop-state-schema-v3 — MailHealth)
//!
//! Registry of active durable loop runs at `~/.local/state/flywheel/loops.json`.
//!
//! **v1 (legacy):** flat object `{ "<project>": { id, params, created }, ... }`.
//! No `schema` field. New control fields are absent.
//!
//! **v2:** same flat project map **plus** a top-level `"schema": 2`
//! and optional per-loop control fields for crash-resume:
//! - `event_cursor: { max_seq, pane_ids }` — high-watermark for event subscribe
//!   (`bd-event-subscribe-reactor`); `null`/absent = start fresh.
//! - `escalation: { "<agent>": { first_blocked_ts, ping_count, last_tail } }` —
//!   tier continuity for blocked agents (`bd-blocked-escalation-protocol`).
//!   `first_blocked_ts` is the injected host time i64-µs (deterministic; never
//!   wall-clock `SystemTime`).
//! - `respawn: { "<agent>": { diagnose_count, respawn_count } }` — bounded
//!   self-heal budget (`bd-event-self-heal-unknown`).
//!
//! **v3 (current, ADR-0026 Spec 4):** v2 plus `mail_health: { consecutive_failures, last_ok_ts }`
//! and `mail_degraded: bool` for bounded mail-health escalation. `mail_health`
//! counts renew/lease/mail leaf failures; `mail_degraded` is true when
//! `consecutive_failures >= N` (default 3, 0 disables). Additive, same
//! back-compat as v2.
//!
//! **Back-compat (both directions):**
//! - v2/v3 binary reading v1 file: missing `schema` → treat as v1; new fields
//!   default via `#[serde(default)]` (`event_cursor=None`, empty maps, `mail_health` default, `mail_degraded` false). On
//!   first write, migrate in place: set `schema: 3`, log to stderr, preserve
//!   all v1 base fields (additive — no data loss).
//! - v1 binary reading v2/v3 file: serde ignores unknown fields (no
//!   `deny_unknown_fields`); base `id`/`params`/`created` still load.
//!
//! State file = resumable control state only. Telemetry (counts, latencies)
//! goes to the JSONL event log (`log_event`), not here.

use std::collections::BTreeMap;
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use crate::config::state_dir;
use crate::hc::AgentStatus;

/// Current `loops.json` schema version (bd-loop-state-schema-v3 — MailHealth).
pub const LOOPS_SCHEMA_VERSION: u32 = 3;

/// Reserved top-level key in `loops.json` (not a project path).
const LOOPS_SCHEMA_KEY: &str = "schema";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum EventKind {
    Spawn,
    Add,
    Send,
    Interrupt,
    State,
    Checkpoint,
    Workflow,
    Pipeline,
    Loop,
    Close,
    Resume,
    Respawn,
    SkippedDup,
    /// bd-a7j: a dispatched prompt expected a thread reply that never arrived
    /// (logged on each reminder / escalation handoff)
    ReplyMissing,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LogEntry {
    pub ts: String,
    pub kind: EventKind,
    pub project: String,
    /// free-form payload (agent, stage, message, state, ...)
    #[serde(default)]
    pub data: serde_json::Value,
}

/// High-watermark for event-subscribe resume (bd-event-subscribe-reactor).
/// Monotonic `max_seq` + the pane ids covered by that cursor.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct EventCursor {
    pub max_seq: u64,
    #[serde(default)]
    pub pane_ids: Vec<String>,
}

/// Per-agent blocked escalation tier state (bd-blocked-escalation-protocol).
/// `first_blocked_ts` is the injected host time i64-µs — stored, not recomputed.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct EscalationState {
    /// Deterministic timestamp (injected host time, µs). Never wall-clock.
    pub first_blocked_ts: i64,
    pub ping_count: u32,
    /// The tier whose ping was last SENT (cg6.3): a replay re-execution at the
    /// same tier must not re-mail — at most one ping per logical tier
    /// transition. `None` = no ping sent yet.
    #[serde(default)]
    pub last_ping_tier: Option<u32>,
    #[serde(default)]
    pub last_tail: String,
}

/// Per-agent self-heal budget (bd-event-self-heal-unknown).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct RespawnBudget {
    pub diagnose_count: u32,
    pub respawn_count: u32,
}

/// Mail-health for bounded escalation (ADR-0026 Spec 4 — 2026-08-08 soft-fail).
/// `consecutive_failures` counts renew/lease/mail leaf failures; any success resets.
/// At N (default 3, 0 disables) the loop stops dispatching new work and escalates.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct MailHealth {
    pub consecutive_failures: u32,
    #[serde(default)]
    pub last_ok_ts: i64,
}

impl MailHealth {
    pub fn should_escalate(&self, n: u32) -> bool {
        n != 0 && self.consecutive_failures >= n
    }
    pub fn record_success(&mut self, now: i64) {
        self.consecutive_failures = 0;
        self.last_ok_ts = now;
    }
    pub fn record_failure(&mut self, _now: i64) {
        self.consecutive_failures = self.consecutive_failures.saturating_add(1);
    }
}

/// Env knob for mail-health escalation threshold (0 disables).
pub fn mail_health_escalate_at() -> u32 {
    std::env::var("FLYWHEEL_MAIL_HEALTH_ESCALATE_AT")
        .ok()
        .and_then(|v| v.parse::<u32>().ok())
        .unwrap_or(3)
}

/// Heal state per agent (bd-gs8b #14) — moved onto ActiveLoop for crash-safe persistence.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct HealState {
    pub unknown_count: u32,
    pub diagnose_count: u32,
    pub respawn_count: u32,
    pub awaiting_clear: bool,
}

/// One active durable loop run: invocation id + params + v2/v3 control state.
///
/// New fields use `#[serde(default)]` so a v1-shaped JSON still deserializes
/// (fresh defaults). A v1 binary reading this struct's v2/v3 JSON ignores the
/// extra keys (serde default for structs without `deny_unknown_fields`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ActiveLoop {
    pub id: String,
    pub params: serde_json::Value,
    pub created: String,
    /// Event-subscribe high-watermark; `None` = start fresh (v1 / first run).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub event_cursor: Option<EventCursor>,
    /// Per-agent blocked escalation state (tier continuity across resume).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub escalation: BTreeMap<String, EscalationState>,
    /// Per-agent diagnose/respawn budget (must not reset on crash).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub respawn: BTreeMap<String, RespawnBudget>,
    /// Mail-health counter for bounded escalation (ADR-0026 Spec 4, v3 additive).
    #[serde(default)]
    pub mail_health: MailHealth,
    /// Whether the loop is in mail-degraded dispatch-hold (consecutive_failures >= N).
    #[serde(default)]
    pub mail_degraded: bool,
    /// Per-bead phase map persists across polls in model' (bd-5fbv, crash-safe via ActiveLoop file, was loop-local).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub per_bead_phase: std::collections::BTreeMap<String, String>,
    /// Double-dispatch guard persists across polls (bd-5fbv).
    #[serde(default, skip_serializing_if = "std::collections::HashSet::is_empty")]
    pub dispatch_pending: std::collections::HashSet<String>,
    /// Spec-5 wake table persists across polls AND crash-resume via the
    /// ActiveLoop file (bd-0cet; replaces the per-invocation seen-set that
    /// forgot paused batches on every restart and re-tripped).
    /// Daemon-side pin routing reads the same rows (wave-5 follow-up).
    #[serde(
        default,
        skip_serializing_if = "doorbell_core::wake_core::WakeModel::is_empty"
    )]
    pub wake: doorbell_core::wake_core::WakeModel,
    /// Heal state per agent persists across polls in model' (bd-gs8b #14, crash-safe via ActiveLoop file, was loop-local).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub heal_states: std::collections::BTreeMap<String, HealState>,
    /// Programmatic done-mail dedup persists across polls (bd-55nx.8,
    /// crash-safe via ActiveLoop file, was a per-poll Default wipe + loop-local).
    #[serde(default, skip_serializing_if = "std::collections::HashSet::is_empty")]
    pub done_mailed: std::collections::HashSet<String>,
    /// Graceful drain-stop asks persist across polls (bd-zfnx.10,
    /// crash-safe via ActiveLoop file). Name → bead id only; grace
    /// restarts fresh on resume — a crash must never force-kill
    /// immediately, and the drain prompt re-sends (send dedup protects).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub drain_pending: std::collections::BTreeMap<String, String>,
    /// Per-bead loop control (bd-loop-slots, additive v4 field).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub bead_slots: BTreeMap<String, crate::durable::BeadSlot>,
    /// Per-agent loop control (bd-loop-slots, additive v4 field).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub agent_slots: BTreeMap<String, crate::durable::AgentSlot>,
}
impl ActiveLoop {
    /// Construct a v3 entry with empty control fields (fresh loop start).
    pub fn new(
        id: impl Into<String>,
        params: serde_json::Value,
        created: impl Into<String>,
    ) -> Self {
        Self {
            id: id.into(),
            params,
            created: created.into(),
            event_cursor: None,
            escalation: BTreeMap::new(),
            respawn: BTreeMap::new(),
            mail_health: MailHealth::default(),
            mail_degraded: false,
            per_bead_phase: BTreeMap::new(),
            dispatch_pending: std::collections::HashSet::new(),
            heal_states: BTreeMap::new(),
            done_mailed: std::collections::HashSet::new(),
            drain_pending: BTreeMap::new(),
            bead_slots: BTreeMap::new(),
            agent_slots: BTreeMap::new(),
            wake: doorbell_core::wake_core::WakeModel::default(),
        }
    }
}

pub fn loops_file() -> PathBuf {
    state_dir().join("loops.json")
}

/// Directory of per-project active-loop sidecars (l4s.1): each project's
/// `ActiveLoop` v2 payload lives in `loops/<project>.json` so writers on
/// DIFFERENT projects never share a read-modify-write (the lost-update race
/// the legacy shared `loops.json` had). Projects are filesystem-safe slugs
/// (same ones used for `<project>.jsonl` logs).
pub fn loops_dir() -> PathBuf {
    state_dir().join("loops")
}

/// Filesystem-safe state key for a project. Relative project names are used
/// verbatim (all existing state files keep their names); ABSOLUTE paths
/// (mktemp-style scratch projects) would collapse every per-project sidecar
/// onto `<abs-path>.json` (PathBuf::join discards the base) — they get a
/// slug: base name + short hash of the full path (unique per project).
/// Single owner lives in doorbell-core (bd-z5ou); this keeps the name.
pub fn state_key(project: &str) -> String {
    doorbell_core::registry_key(project)
}

fn sidecar_file(project: &str) -> PathBuf {
    loops_dir().join(format!("{}.json", state_key(project)))
}

static REGISTRY_ROOT_OVERRIDE: std::sync::Mutex<Option<PathBuf>> = std::sync::Mutex::new(None);

pub(crate) fn effective_registry_root() -> PathBuf {
    if let Some(root) = REGISTRY_ROOT_OVERRIDE
        .lock()
        .ok()
        .and_then(|guard| guard.clone())
    {
        return root;
    }
    crate::config::Config::load()
        .map(|c| c.workspace_root())
        .unwrap_or_else(|_| {
            dirs::home_dir()
                .map(|h| h.join("workspace"))
                .unwrap_or_else(|| PathBuf::from("/"))
        })
}

/// Pure core of [`spawn_registry_key`]: `root` is the workspace root the
/// caller's relative names resolve against. Unit-testable without config.
pub fn spawn_registry_key_with(root: &Path, project: &str) -> String {
    let p = PathBuf::from(project);
    let resolved = if p.is_absolute() {
        p
    } else {
        root.join(project)
    };
    if resolved.is_dir() {
        state_key(&resolved.to_string_lossy())
    } else {
        state_key(project)
    }
}

/// Canonical spawn-registry key for a project argument (either spelling).
pub fn spawn_registry_key(project: &str) -> String {
    spawn_registry_key_with(&effective_registry_root(), project)
}

#[cfg(test)]
pub struct RegistryRootOverrideGuard;

#[cfg(test)]
impl Drop for RegistryRootOverrideGuard {
    fn drop(&mut self) {
        if let Ok(mut guard) = REGISTRY_ROOT_OVERRIDE.lock() {
            *guard = None;
        }
    }
}

#[cfg(test)]
pub fn set_registry_root_override(root: PathBuf) -> RegistryRootOverrideGuard {
    if let Ok(mut guard) = REGISTRY_ROOT_OVERRIDE.lock() {
        *guard = Some(root);
    }
    RegistryRootOverrideGuard
}

/// Directory of the per-project spawn registry (pane_id → agent name).
/// Written at spawn; used by `flywheel rebind` and the send auto-heal path
/// (bd-fw-name-binding-loss-7rc) to restore a name binding an agent lost
/// when its session restarted in the pane (hc shows name:null, and name
/// resolution silently misses).
pub fn agents_dir() -> PathBuf {
    state_dir().join("agents")
}

/// Find a registered seat by pin, name, or pane id across all projects.
/// Used by the harness trampoline, which is account-wide and has no project
/// argument. The pin is the identity: mail identity first, then the spawn
/// name, then the pane id (a restart drops the pane to a shell under a new
/// id while the registry still points at the old one — the seat is the row
/// whose pane matches, live or stale).
pub fn find_seat_by_pin(pin: &str) -> Option<(String, SpawnEntry)> {
    find_seat_by_token(Some(pin), Some(pin), Some(pin))
}

/// Find a registered seat by pin, name, or pane id, each optional.
/// Preference order is identity-first: mail identity, then name, then pane.
pub fn find_seat_by_token(
    pin: Option<&str>,
    name: Option<&str>,
    pane: Option<&str>,
) -> Option<(String, SpawnEntry)> {
    let dir = agents_dir();
    for entry in std::fs::read_dir(dir).ok()?.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        let Ok(raw) = std::fs::read_to_string(&path) else {
            continue;
        };
        let Ok(rows) = serde_json::from_str::<Vec<SpawnEntry>>(&raw) else {
            continue;
        };
        if let Some(seat) = rows.into_iter().find(|s| {
            pin.is_some_and(|p| s.mail_identity.as_deref() == Some(p))
                || name.is_some_and(|n| !n.is_empty() && s.name == n)
                || pane.is_some_and(|p| !p.is_empty() && s.pane_id == p)
        }) {
            let project = path.file_stem()?.to_string_lossy().to_string();
            return Some((project, seat));
        }
    }
    None
}

/// Record a harness session id (e.g. `agy:<conversation>`) on a seat row from
/// the seat's own hook report (bd-edva3). No spawner-env read.
pub fn record_harness_session(project: &str, pin: &str, session: &str) -> bool {
    let path = spawn_registry_file(project);
    let Ok(raw) = std::fs::read_to_string(&path) else {
        return false;
    };
    let Ok(mut rows) = serde_json::from_str::<Vec<SpawnEntry>>(&raw) else {
        return false;
    };
    let Some(seat) = rows
        .iter_mut()
        .find(|s| s.mail_identity.as_deref() == Some(pin))
    else {
        return false;
    };
    seat.harness_session = Some(session.to_string());
    save_spawn_registry(project, &rows).is_ok()
}

/// Seats whose pane died, kept so `seat resume` can bring them back. A
/// subdirectory, so the registry scans over `agents_dir` never read it.
pub fn resumable_file(project: &str) -> PathBuf {
    agents_dir()
        .join("resumable")
        .join(format!("{}.json", spawn_registry_key(project)))
}

pub fn load_resumable(project: &str) -> Vec<SpawnEntry> {
    std::fs::read_to_string(resumable_file(project))
        .ok()
        .and_then(|raw| serde_json::from_str(&raw).ok())
        .unwrap_or_default()
}

fn save_resumable(project: &str, rows: &[SpawnEntry]) -> Result<()> {
    let path = resumable_file(project);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    crate::project_state::write_atomic(&path, serde_json::to_string_pretty(rows)?.as_bytes())?;
    Ok(())
}

/// Add the pinned rows a prune dropped (in `before`, not in `after`); a pin
/// keeps only its newest row.
pub fn merge_resumable(
    mut archive: Vec<SpawnEntry>,
    before: &[SpawnEntry],
    after: &[SpawnEntry],
) -> Vec<SpawnEntry> {
    for row in before.iter().filter(|r| !after.contains(r)) {
        let Some(pin) = row.mail_identity.as_deref() else {
            continue;
        };
        archive.retain(|r| r.mail_identity.as_deref() != Some(pin));
        archive.push(row.clone());
    }
    archive
}

pub fn archive_dropped_rows(project: &str, before: &[SpawnEntry], after: &[SpawnEntry]) {
    let merged = merge_resumable(load_resumable(project), before, after);
    if let Err(e) = save_resumable(project, &merged) {
        eprintln!("flywheel: could not keep dropped seats for resume: {e:#}");
    }
}

#[cfg(test)]
mod resumable_tests {
    use super::*;

    fn seat(pin: Option<&str>, pane: &str) -> SpawnEntry {
        SpawnEntry {
            pane_id: pane.to_string(),
            name: format!("crew-{pane}"),
            profile: None,
            harness: Some("claude".to_string()),
            model: None,
            model_pin: None,
            effort: None,
            mode: None,
            skills_digest: None,
            mail_identity: pin.map(str::to_string),
            skills_injected: false,
            incarnation: 1,
            harness_session: Some("sid".to_string()),
        }
    }

    #[test]
    fn prune_keeps_dropped_pinned_rows_newest_per_pin() {
        let old = seat(Some("AmberOwl"), "block:1");
        let live = seat(Some("BlueFox"), "block:2");
        let unpinned = seat(None, "block:3");
        let newer = seat(Some("AmberOwl"), "block:4");
        let archive = merge_resumable(
            vec![old],
            &[live.clone(), unpinned, newer.clone()],
            std::slice::from_ref(&live),
        );
        assert_eq!(
            archive,
            [newer],
            "the live seat stays out; an unpinned row is not kept"
        );
    }

    #[test]
    fn a_pruned_seat_restores_into_the_live_registry_and_retire_forgets_it() {
        let _env = crate::config::lock_env();
        let project = "resumable-demo";
        let gone = seat(Some("AmberOwl"), "block:dead");
        let other = seat(Some("BlueFox"), "block:dead2");
        archive_dropped_rows(project, &[gone.clone(), other.clone()], &[]);
        assert!(
            find_seat_by_pin("AmberOwl").is_none(),
            "the registry scan never reads the resumable list"
        );
        let (key, found) = find_resumable_by_pin("AmberOwl").expect("kept for resume");
        assert_eq!(found, gone);
        assert_eq!(restore_resumable(&key, "AmberOwl").unwrap(), gone);
        assert_eq!(load_spawn_registry(&key), [gone]);
        assert_eq!(load_resumable(&key), [other]);
        forget_resumable(&key, &["BlueFox".to_string()]).unwrap();
        assert!(load_resumable(&key).is_empty());
    }
}

/// Retire ends a seat for good, so it leaves the resumable list too.
pub fn forget_resumable(project: &str, pins: &[String]) -> Result<()> {
    let mut rows = load_resumable(project);
    let before = rows.len();
    rows.retain(|r| {
        !pins
            .iter()
            .any(|p| r.mail_identity.as_deref() == Some(p.as_str()))
    });
    if rows.len() == before {
        return Ok(());
    }
    save_resumable(project, &rows)
}

pub fn find_resumable_by_pin(pin: &str) -> Option<(String, SpawnEntry)> {
    for entry in std::fs::read_dir(agents_dir().join("resumable"))
        .ok()?
        .flatten()
    {
        let path = entry.path();
        let Ok(raw) = std::fs::read_to_string(&path) else {
            continue;
        };
        let Ok(rows) = serde_json::from_str::<Vec<SpawnEntry>>(&raw) else {
            continue;
        };
        if let Some(seat) = rows
            .into_iter()
            .find(|s| s.mail_identity.as_deref() == Some(pin) || s.name == pin || s.pane_id == pin)
        {
            return Some((path.file_stem()?.to_string_lossy().to_string(), seat));
        }
    }
    None
}

/// Move a resumable seat back into the live registry (its old pane id stays
/// until `seat adopt` moves it).
pub fn restore_resumable(project: &str, pin: &str) -> Result<SpawnEntry> {
    let mut archive = load_resumable(project);
    let at = archive
        .iter()
        .position(|r| r.mail_identity.as_deref() == Some(pin))
        .ok_or_else(|| anyhow::anyhow!("no resumable seat for {pin} in {project}"))?;
    let row = archive.remove(at);
    let mut live = load_spawn_registry(project);
    live.retain(|r| r.mail_identity.as_deref() != Some(pin));
    live.push(row.clone());
    save_spawn_registry(project, &live)?;
    save_resumable(project, &archive)?;
    Ok(row)
}

pub fn spawn_registry_file(project: &str) -> PathBuf {
    agents_dir().join(format!("{}.json", spawn_registry_key(project)))
}

/// ADR-0022 D1 (bd-6setu.3): the swarm plan as a durable object — one record
/// per project, beside the spawn registry. `id` is minted at the first resolve
/// and never re-minted, so a replay names the plan the live swarm runs, and the
/// patch log rides the same record so the desired seats are the fold of the base
/// plan and its patches — never a rebuild from flags.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct PlanRecord {
    pub id: String,
    pub plan: crate::swarm_plan::Plan,
    /// The seats the plan was resolved from (a legacy swarm's live seats, or the
    /// resolved draft), so the fold has a base to replay the events onto.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base: Option<serde_json::Value>,
    /// `swarm apply` events, oldest first: `patch:<spec>` / `count:<spec>`.
    #[serde(default)]
    pub patches: Vec<String>,
}

pub fn plan_file(project: &str) -> PathBuf {
    agents_dir().join(format!("{}.plan.json", spawn_registry_key(project)))
}

pub fn load_plan(project: &str) -> Option<PlanRecord> {
    let body = std::fs::read_to_string(plan_file(project)).ok()?;
    serde_json::from_str(&body).ok()
}

pub fn save_plan(project: &str, record: &PlanRecord) -> anyhow::Result<()> {
    let path = plan_file(project);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let body = serde_json::to_string_pretty(record)?;
    crate::project_state::write_atomic(&path, body.as_bytes())
        .map_err(|e| anyhow::anyhow!("save plan {}: {e:?}", path.display()))
}

/// `plan-<nanos>-<pid>`: minted once per project record, so two mints can never
/// collide and no dependency is added for an id.
pub fn mint_plan_id() -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("plan-{nanos:x}-{:x}", std::process::id())
}

/// Record the resolved plan: mint an id the first time and keep it after, so a
/// re-resolve (a second spawn into the same swarm) joins the plan it belongs to
/// instead of forking a second identity. The patch log is never touched here.
pub fn record_plan(project: &str, plan: &crate::swarm_plan::Plan) -> anyhow::Result<PlanRecord> {
    let existing = load_plan(project);
    let record = PlanRecord {
        id: existing
            .as_ref()
            .map(|r| r.id.clone())
            .unwrap_or_else(mint_plan_id),
        plan: plan.clone(),
        base: existing.as_ref().and_then(|r| r.base.clone()),
        patches: existing.map(|r| r.patches).unwrap_or_default(),
    };
    save_plan(project, &record)?;
    Ok(record)
}

/// The record a live change patches: the plan's own if it has one, otherwise a
/// freshly minted one whose base is the seats the swarm runs right now — so the
/// fold is total even for a swarm spawned before plans had ids.
pub fn ensure_plan(project: &str, base: serde_json::Value) -> anyhow::Result<PlanRecord> {
    let mut record = match load_plan(project) {
        Some(record) => record,
        None => record_plan(project, &crate::swarm_plan::Plan::new("swarm"))?,
    };
    if record.base.is_none() {
        record.base = Some(base);
        save_plan(project, &record)?;
    }
    Ok(record)
}

/// Append a batch of plan events in ONE write (a multi-patch apply is one
/// advance, not N), and persist it. Called right before the seat effects run,
/// after every gate — a refused or suppressed apply leaves the record untouched.
pub fn append_plan_events(project: &str, events: &[String]) -> anyhow::Result<PlanRecord> {
    let mut record = load_plan(project)
        .ok_or_else(|| anyhow::anyhow!("append plan events: no plan record for {project}"))?;
    if events.is_empty() {
        return Ok(record);
    }
    record.patches.extend(events.iter().cloned());
    save_plan(project, &record)?;
    Ok(record)
}

/// Append one plan event and persist it.
pub fn append_plan_event(project: &str, event: &str) -> anyhow::Result<PlanRecord> {
    append_plan_events(project, &[event.to_string()])
}

/// One spawn-registry record: (pane_id, agent name, optional crew profile).
///
/// The `profile` column (P10.3, bd-ghcj.1) lets the pane runner resolve
/// `@role -> running pane`: a crew member spawned FOR a profile carries
/// `profile: Some(role)`; ordinary swarm spawns leave it `None`. Pre-P10.3
/// registry files (2-tuples) deserialize via the tolerant [`Deserialize`]
/// impl below; new writes use the struct shape.
///
/// The `mail_identity` column (bd-627z.4) pins the agent's registered
/// agent-mail identity (adjective+noun) to the pane/name AT SPAWN TIME.
/// `assign` resolves through this map, so a numbered agent (oc2/oc3/...) keeps
/// the SAME identity across calls and restarts — the deterministic binding
/// instead of re-hashing the (renumberable) terminal name.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SpawnEntry {
    /// the hc pane id the agent runs in
    pub pane_id: String,
    /// the agent (hc) name
    pub name: String,
    /// the crew profile this pane serves (`planner`, `coder`, ...); `None`
    /// for plain swarm spawns (legacy shape).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
    /// the harness this pane runs (bd-lvyi per-step override resolution:
    /// a step overriding harness dispatches to a pane of that harness if
    /// one exists). `None` for legacy entries — resolved from the profile
    /// via the catalog at dispatch time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub harness: Option<String>,
    /// GS-043: reserved live model override column. Today write-only —
    /// spawn/pane/headless do not read it; `binding-rebind --model` fails loud
    /// (never invent Settled). `None` = inherit profile catalog when wired.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// ADR-0013 P1-7: the Muse/slot pin the spawn's launch plan resolved —
    /// the concrete registry route (e.g. `opencode-go/muse-spark-1.3-contributor`),
    /// never the declared `@slot` alias. Same provenance as [`Self::profile`]:
    /// the PLANNED launch. A reroute hop that changes the route mid-spawn is
    /// its own evidence on the ADR-0026 reroute audit (`record_reroute_audit`),
    /// not a silent rewrite of this row. Distinct from [`Self::model`]
    /// (write-only, GS-043 D6). `None` for legacy / pre-profile rows and for a
    /// bare launch that declared no route to resolve.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_pin: Option<String>,
    /// ADR-0022 D7: the effort the seat launched with, so the plan tier can
    /// re-derive it (a second reconcile is Keep). `None` = harness default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    /// ADR-0022 D7: the harness mode the seat launched with (same contract
    /// as `effort`). `None` = harness default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<String>,
    /// ADR-0013 P1-8: bounded digest of the profile's attached skills
    /// (`profile::skills_digest`) — identity + count, never the list.
    /// `None` = the profile attaches no skills.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skills_digest: Option<String>,
    /// the registered agent-mail identity (adjective+noun) pinned at spawn
    /// (bd-627z.4). `None` for pre-bd-627z.4 entries — assign falls back to
    /// the deterministic hash mapping for those.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mail_identity: Option<String>,
    /// ADR-0019 D6: harness session id captured at register time (e.g.
    /// `GROK_SESSION_ID` for the grok harness). `None` when the harness
    /// exposed none — session_key then falls back to `block:<id>` / `pane:<id>`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub harness_session: Option<String>,
    /// bd-eign.10: whether the agent already received the profile's
    /// skill-load prefix on its first dispatch. Advisory — a lost update
    /// (concurrent __send subprocesses) at worst repeats the prefix once.
    #[serde(default)]
    pub skills_injected: bool,
    /// ADR-0010 D7: how many times crew-control relaunch recreated this
    /// pane. 0 = original spawn; the token rides the relaunch prime line.
    #[serde(default)]
    pub incarnation: u64,
}

/// bd-3v182: a rex pane id carries its session (`block:<session>-...`) and a
/// doorbell workspace names its session (`session:<session>-...`). The spawn
/// registry is per-project, so a test pin can resolve to a live pane from
/// another session; the prompt sink must refuse those. Unknown formats stay
/// routable (fail-open, matching `panes_in_session`): only a proven session
/// mismatch refuses.
pub fn pane_in_workspace(pane_id: &str, workspace: &str) -> bool {
    let pane = pane_id
        .strip_prefix("block:")
        .and_then(|s| s.split('-').next());
    let ws = workspace
        .strip_prefix("session:")
        .and_then(|s| s.split('-').next());
    match (pane, ws) {
        (Some(p), Some(w)) => p == w,
        _ => true,
    }
}

impl SpawnEntry {
    /// A legacy-format entry: pane + name, no profile.
    pub fn legacy(pane_id: impl Into<String>, name: impl Into<String>) -> Self {
        Self {
            pane_id: pane_id.into(),
            name: name.into(),
            profile: None,
            harness: None,
            model: None,
            model_pin: None,
            effort: None,
            mode: None,
            skills_digest: None,
            harness_session: None,
            mail_identity: None,
            skills_injected: false,
            incarnation: 0,
        }
    }

    /// Full entry: pane + name + the pinned mail identity (bd-627z.4).
    pub fn with_mail_identity(
        pane_id: impl Into<String>,
        name: impl Into<String>,
        mail_identity: impl Into<String>,
    ) -> Self {
        Self {
            pane_id: pane_id.into(),
            name: name.into(),
            profile: None,
            harness: None,
            model: None,
            model_pin: None,
            effort: None,
            mode: None,
            skills_digest: None,
            harness_session: None,
            mail_identity: Some(mail_identity.into()),
            skills_injected: false,
            incarnation: 0,
        }
    }

    /// Profile-driven entry (bd-eign.9/13): the pane serves `profile` under
    /// harness `harness`; `cmd_send`/`__send` condition prompts with the
    /// profile's behavior preamble + skill injection from these columns.
    pub fn profiled(
        pane_id: impl Into<String>,
        name: impl Into<String>,
        profile: impl Into<String>,
        harness: impl Into<String>,
        mail_identity: Option<String>,
    ) -> Self {
        Self {
            pane_id: pane_id.into(),
            name: name.into(),
            profile: Some(profile.into()),
            harness: Some(harness.into()),
            model: None,
            model_pin: None,
            effort: None,
            mode: None,
            skills_digest: None,
            mail_identity,
            harness_session: None,
            skills_injected: false,
            incarnation: 0,
        }
    }
}

/// Tolerant read of the spawn registry (bd-ghcj.1): pre-P10.3 files hold
/// 2-tuples `[pane_id, name]`; P10.3 files hold the struct with `profile`.
/// Both deserialize — an existing swarm's registry survives the upgrade.
impl<'de> Deserialize<'de> for SpawnEntry {
    fn deserialize<D>(d: D) -> std::result::Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        #[derive(Deserialize)]
        struct NewRaw {
            pane_id: String,
            name: String,
            #[serde(default)]
            profile: Option<String>,
            #[serde(default)]
            harness: Option<String>,
            #[serde(default)]
            model: Option<String>,
            #[serde(default)]
            model_pin: Option<String>,
            #[serde(default)]
            effort: Option<String>,
            #[serde(default)]
            mode: Option<String>,
            #[serde(default)]
            skills_digest: Option<String>,
            #[serde(default)]
            mail_identity: Option<String>,
            #[serde(default)]
            harness_session: Option<String>,
            #[serde(default)]
            skills_injected: bool,
            #[serde(default)]
            incarnation: u64,
        }

        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Raw {
            Legacy((String, String)),
            New(Box<NewRaw>),
        }
        match Raw::deserialize(d)? {
            Raw::Legacy((pane_id, name)) => Ok(Self {
                pane_id,
                name,
                profile: None,
                harness: None,
                model: None,
                model_pin: None,
                effort: None,
                mode: None,
                skills_digest: None,
                mail_identity: None,
                harness_session: None,
                skills_injected: false,
                incarnation: 0,
            }),
            Raw::New(new) => Ok(Self {
                pane_id: new.pane_id,
                name: new.name,
                profile: new.profile,
                harness: new.harness,
                model: new.model,
                model_pin: new.model_pin,
                effort: new.effort,
                mode: new.mode,
                skills_digest: new.skills_digest,
                mail_identity: new.mail_identity,
                harness_session: new.harness_session,
                skills_injected: new.skills_injected,
                incarnation: new.incarnation,
            }),
        }
    }
}

/// Per-project spawn metadata (bd-vik): the workspace LABEL when a custom
/// `--label` was used, so project-based discovery (find_workspace) still
/// resolves the swarm after a custom-label spawn.
pub fn spawn_meta_file(project: &str) -> PathBuf {
    agents_dir().join(format!("{}.meta.json", state_key(project)))
}

/// Persist the custom label for a project (best-effort; spawn succeeds even
/// if this write fails).
pub fn save_spawn_meta(project: &str, label: &str) -> Result<()> {
    let path = spawn_meta_file(project);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let body = serde_json::to_string_pretty(&serde_json::json!({ "label": label }))?;
    crate::project_state::write_atomic(&path, body.as_bytes())?;
    Ok(())
}

/// Read the custom label recorded for a project (missing/corrupt → None).
pub fn load_spawn_meta(project: &str) -> Option<String> {
    let path = spawn_meta_file(project);
    let raw = std::fs::read_to_string(&path).ok()?;
    let v: serde_json::Value = serde_json::from_str(&raw).ok()?;
    v.get("label").and_then(|l| l.as_str()).map(String::from)
}

/// bd-a7j: an outstanding expected reply — written by `flywheel collab`
/// (which knows the thread it created), read by the durable loop each
/// iteration to verify the thread actually moved before settling.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ExpectedReply {
    /// agent (terminal name) that was asked to reply in-thread
    pub agent: String,
    /// thread id the reply must land in
    pub thread: String,
    /// message id of the question (the reply must differ from it)
    pub head: Option<String>,
    /// iso timestamp (informational)
    pub created_ts: String,
}

/// Key of one outstanding ask: `(from, request msg id)`.
pub fn ask_key(from: &str, msg_id: &str) -> String {
    format!("{from}\u{1f}{msg_id}")
}

/// Insert `new`. Flag off replaces every ask from that agent. Flag on
/// replaces only the same `(agent, head)`, so two asks from one agent stay.
pub fn upsert_expected_reply(flag: bool, entries: &mut Vec<ExpectedReply>, new: ExpectedReply) {
    if flag {
        entries.retain(|e| !(e.agent == new.agent && e.head == new.head));
    } else {
        entries.retain(|e| e.agent != new.agent);
    }
    entries.push(new);
}

/// Outstanding asks beside the agent-keyed list. Flag off: one slot per
/// `from` (a later ask overwrites). Flag on: one slot per [`ask_key`].
/// The value is the thread id. Pure; the collab insert does not call this.
#[cfg_attr(not(test), allow(dead_code))]
pub fn record_outstanding_asks<'a>(
    flag: bool,
    asks: impl IntoIterator<Item = (&'a str, &'a str, &'a str)>,
) -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    for (from, msg_id, thread) in asks {
        let key = if flag {
            ask_key(from, msg_id)
        } else {
            from.to_string()
        };
        map.insert(key, thread.to_string());
    }
    map
}

/// Per-project expected-reply file: `expected-replies/<project>.json`.
pub fn expected_replies_dir() -> PathBuf {
    state_dir().join("expected-replies")
}

pub fn expected_reply_file(project: &str) -> PathBuf {
    expected_replies_dir().join(format!("{}.json", state_key(project)))
}

/// Atomically replace the project's expected-reply set (collab writes the
/// whole set on each collab call; the loop's `__reply-settled` leaf rewrites
/// it minus a satisfied entry).
pub fn save_expected_replies(project: &str, entries: &[ExpectedReply]) -> Result<()> {
    let path = expected_reply_file(project);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let body = serde_json::to_string_pretty(entries)?;
    crate::project_state::write_atomic(&path, body.as_bytes())?;
    Ok(())
}

/// Read the project's expected replies (missing/corrupt → empty).
pub fn load_expected_replies(project: &str) -> Vec<ExpectedReply> {
    let path = expected_reply_file(project);
    let Ok(raw) = std::fs::read_to_string(&path) else {
        return vec![];
    };
    serde_json::from_str(&raw).unwrap_or_default()
}

/// Remove one (agent, thread) entry — used by the checkpointed
/// `__reply-settled` leaf so satisfied expectations stop keeping the loop
/// alive, without the workflow body writing files.
pub fn remove_expected_reply(project: &str, agent: &str, thread: &str) -> Result<()> {
    let mut entries = load_expected_replies(project);
    let before = entries.len();
    entries.retain(|e| !(e.agent == agent && e.thread == thread));
    if entries.len() == before {
        return Ok(());
    }
    save_expected_replies(project, &entries)
}

/// Fold the pre-canonical alias file (bd-registry-key-split-b65y) into the
/// canonical entry set. The old code keyed verbatim names ("toron.json")
/// while other callers wrote the path slug ("toron-<hash>.json"); this
/// merges any surviving verbatim rows (pane_id-keyed, canonical wins) and
/// REMOVES the alias so both spellings can never diverge again. Rows are
/// never dropped while a pane binding is only known to one side — losing a
/// pinned mail identity is the exact failure this bead exists to kill.
fn fold_alias_file(canonical_key: &str, alias_key: &str, merged: &mut Vec<SpawnEntry>) -> bool {
    if alias_key == canonical_key {
        return false;
    }
    let alias_path = agents_dir().join(format!("{}.json", alias_key));
    let Ok(raw) = std::fs::read_to_string(&alias_path) else {
        return false;
    };
    let rows: Vec<SpawnEntry> = parse_spawn_registry_lenient(&alias_path, &raw);
    if rows.is_empty() {
        let _ = std::fs::remove_file(&alias_path);
        return true;
    }
    let mut seen: std::collections::HashSet<String> =
        merged.iter().map(|e| e.pane_id.clone()).collect();
    for row in rows {
        if seen.insert(row.pane_id.clone()) {
            merged.push(row);
        }
    }
    let _ = crate::project_state::write_atomic(
        &agents_dir().join(format!("{canonical_key}.json")),
        serde_json::to_string_pretty(&merged)
            .unwrap_or_else(|_| "[]".into())
            .as_bytes(),
    );
    let _ = std::fs::remove_file(&alias_path);
    true
}

fn fold_legacy_alias(
    project: &str,
    canonical_key: &str,
    current: Vec<SpawnEntry>,
) -> Vec<SpawnEntry> {
    // bd-hc-registry-recover-ywypf: ONE key per project. Writers once
    // resolved bare names to absolute dirs before keying, leaving a scoped
    // `<base>-<hash>.json` orphan beside the plain `<project>.json`.
    // Fold every known alias spelling into canonical (pane_id-keyed,
    // canonical wins on conflict) and remove the alias so two live
    // spellings can never diverge again.
    let mut merged = current;
    let legacy_key = state_key(project);
    fold_alias_file(canonical_key, &legacy_key, &mut merged);
    // Scoped alias from the absolute dir spelling (the old writer's key).
    let scoped_abs = project_dir_hint(project).to_string_lossy().into_owned();
    let scoped_key = state_key(&scoped_abs);
    if scoped_key != legacy_key {
        fold_alias_file(canonical_key, &scoped_key, &mut merged);
    }
    // Dedupe by pane: one row per pane, last wins is handled by callers;
    // here collapse exact duplicates so a double-written pane never
    // yields two rows for one pane after a fold.
    let mut last_pane: std::collections::BTreeMap<String, usize> =
        std::collections::BTreeMap::new();
    for (i, e) in merged.iter().enumerate() {
        last_pane.insert(e.pane_id.clone(), i);
    }
    merged
        .into_iter()
        .enumerate()
        .filter(|(i, e)| last_pane.get(&e.pane_id) == Some(i))
        .map(|(_, e)| e)
        .collect()
}

/// Atomically persist the project's pane→name registry.
/// bd-mail-crew-fanout-xq6b: expand the spawn registry into mail
/// recipients — one addressed copy per live crew pin. Registry
/// `mail_identity` wins (bd-627z.4 pin), falling back to the hc name;
/// the sender is excluded (never mail yourself); duplicates collapse,
/// registry order preserved.
pub fn crew_recipients(entries: &[SpawnEntry], sender: Option<&str>) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for e in entries {
        let id = e.mail_identity.clone().unwrap_or_else(|| e.name.clone());
        if Some(id.as_str()) == sender || out.contains(&id) {
            continue;
        }
        out.push(id);
    }
    out
}

pub fn save_spawn_registry(project: &str, entries: &[SpawnEntry]) -> Result<()> {
    let path = spawn_registry_file(project);
    let key = spawn_registry_key(project);
    let merged = fold_legacy_alias(project, &key, entries.to_vec());
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let body = serde_json::to_string_pretty(&merged)?;
    crate::project_state::write_atomic(&path, body.as_bytes())?;
    if !merged.is_empty() {
        crate::doorbell::clear_project_retired(&crate::config::state_dir(), project)?;
    }
    Ok(())
}

/// bd-dhx1s: record an arrive-bound pane in the spawn registry so
/// pin-addressed delivery (crew done, send) resolves it like a spawned seat.
/// crew done/send match named targets through registry-bound panes
/// (`swarm_targets`); the toron pane-identity bridge alone leaves an
/// arrive-bound captain unreachable ("no live pane route") and every wake
/// falls back to mail. Never clobbers an existing row for the pane:
/// spawned rows carry profile/harness data the bridge does not have.
pub fn record_arrived_binding(project: &str, pane: &str, pin: &str) -> Result<()> {
    let current = load_spawn_registry_strict(project).map_err(|e| anyhow::anyhow!("{e}"))?;
    if current.iter().any(|e| e.pane_id == pane) {
        return Ok(());
    }
    let mut next = current;
    next.push(SpawnEntry::with_mail_identity(pane, pin, pin));
    save_spawn_registry(project, &next)
}

/// Typed spawn-registry failure (bd-lane-a-kernel-honesty-ub2gd): a present
/// but corrupt registry is a loud error naming the path, never a silent
/// empty fleet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SpawnRegistryError {
    Corrupt { path: PathBuf, source: String },
}

impl std::fmt::Display for SpawnRegistryError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Corrupt { path, source } => {
                write!(f, "spawn registry corrupt: {} ({source})", path.display())
            }
        }
    }
}

impl std::error::Error for SpawnRegistryError {}

/// Lenient registry parse: corrupt JSON warns loud (naming the file) and
/// degrades to empty instead of pretending the fleet is empty.
fn parse_spawn_registry_lenient(path: &Path, raw: &str) -> Vec<SpawnEntry> {
    match serde_json::from_str(raw) {
        Ok(entries) => entries,
        Err(e) => {
            eprintln!(
                "flywheel: WARNING spawn registry corrupt ({}): {e}; treating as empty for this read",
                path.display()
            );
            vec![]
        }
    }
}

/// Strict spawn-registry read: a missing file is an empty fleet; a present
/// but corrupt file is a loud `SpawnRegistryError` naming the path.
pub fn load_spawn_registry_strict(project: &str) -> Result<Vec<SpawnEntry>, SpawnRegistryError> {
    let path = spawn_registry_file(project);
    let raw = match std::fs::read_to_string(&path) {
        Ok(raw) => raw,
        Err(_) => return Ok(vec![]),
    };
    serde_json::from_str::<Vec<SpawnEntry>>(&raw).map_err(|e| SpawnRegistryError::Corrupt {
        path: path.clone(),
        source: e.to_string(),
    })
}

/// Mutation-load completion (bd-registry-strict-mutating-e5ko3): fold the
/// legacy alias + mirror exactly like the lenient path, so mutating doors
/// see identical content — except corruption already refused at the strict
/// load each door performs first. One helper shared by every mutating door;
/// read-only doors keep `load_spawn_registry` (warn-and-degrade).
pub fn merge_registry_for_mutation(project: &str, current: Vec<SpawnEntry>) -> Vec<SpawnEntry> {
    let merged = fold_legacy_alias(project, &spawn_registry_key(project), current);
    if !merged.is_empty() {
        let merged = hydrate_profiles_from_agent_names(merged, &project_dir_hint(project));
        return dedupe_spawn_entries(merged);
    }
    load_agent_names(&project_dir_hint(project))
}

/// Read the project's pane→name registry. A corrupt file warns loud
/// (naming the file) and degrades to empty for this read-only command —
/// it never silently reports an empty fleet. Callers that must fail loud
/// use `load_spawn_registry_strict`. Any pre-split alias file is folded
/// in first, so name-form and path-form callers always see the same entries.
pub fn load_spawn_registry(project: &str) -> Vec<SpawnEntry> {
    let current = match load_spawn_registry_strict(project) {
        Ok(entries) => entries,
        Err(e) => {
            eprintln!("flywheel: WARNING {e}; treating as empty for this read");
            vec![]
        }
    };
    let merged = fold_legacy_alias(project, &spawn_registry_key(project), current);
    if !merged.is_empty() {
        let merged = hydrate_profiles_from_agent_names(merged, &project_dir_hint(project));
        return dedupe_spawn_entries(merged);
    }
    load_agent_names(&project_dir_hint(project))
}

/// bd-registry-profile-heal: the state registry is the addressable view (name
/// = pin), while the project-local mirror carries the spawn-time profile
/// columns. A bind that ran with the pin used to shadow the profiled row; fill
/// a missing profile from the mirror by pane id so a send can still condition
/// the prompt. Local names are deliberately not copied — the state row keeps
/// the pin the caller resolves.
fn hydrate_profiles_from_agent_names(
    mut entries: Vec<SpawnEntry>,
    dir: &std::path::Path,
) -> Vec<SpawnEntry> {
    let local = load_agent_names(dir);
    if local.is_empty() {
        return entries;
    }
    for e in &mut entries {
        if e.profile.is_some() {
            continue;
        }
        let Some(l) = local
            .iter()
            .find(|l| l.pane_id == e.pane_id && l.profile.is_some())
        else {
            continue;
        };
        e.profile = l.profile.clone();
        if e.harness.is_none() {
            e.harness = l.harness.clone();
        }
        if e.model_pin.is_none() {
            e.model_pin = l.model_pin.clone();
        }
    }
    entries
}

/// bd-722a: ONE row per pane (and per mail identity).
///
/// The registry is append-per-registration: `record_spawn_entry` replaces a
/// row with the SAME NAME, but a pane that was re-registered under a new name
/// left its old row behind (measured: 75 rows, 12 pane_ids carrying more than
/// one, one file with 7 rows for a single pane). Every consumer then resolved
/// a pane with a FIRST-match find, so it read whichever row was written FIRST
/// — the stale binding. The LAST row for a pane is its current one, so the
/// dedupe happens HERE, at the one load every consumer goes through.
fn dedupe_spawn_entries(entries: Vec<SpawnEntry>) -> Vec<SpawnEntry> {
    let mut last_pane: BTreeMap<String, usize> = BTreeMap::new();
    let mut last_identity: BTreeMap<String, usize> = BTreeMap::new();
    for (i, e) in entries.iter().enumerate() {
        last_pane.insert(e.pane_id.clone(), i);
        if let Some(id) = e.mail_identity.as_ref().filter(|s| !s.trim().is_empty()) {
            last_identity.insert(id.clone(), i);
        }
    }
    entries
        .into_iter()
        .enumerate()
        .filter(|(i, e)| {
            let pane_current = last_pane.get(&e.pane_id) == Some(i);
            let identity_current = match e.mail_identity.as_ref().filter(|s| !s.trim().is_empty()) {
                Some(id) => last_identity.get(id) == Some(i),
                None => true,
            };
            // A row can be current for its pane OR its identity and still be
            // the only proof of a live binding (the append-per-registration
            // registry interleaves panes and identities). Requiring BOTH
            // silently erased I1 when rows looked like (P1,I1), (P2,I1),
            // (P2,I2) — keep every row that is current for either key.
            pane_current || identity_current
        })
        .map(|(_, e)| e)
        .collect()
}

/// Best-effort project dir for a project argument (bare name or absolute
/// path) — where `.flywheel/agent-names.json` lives. Mirrors the relative/
/// absolute resolution in [`spawn_registry_key_with`].
fn project_dir_hint(project: &str) -> PathBuf {
    let p = PathBuf::from(project);
    if p.is_absolute() {
        p
    } else {
        effective_registry_root().join(project)
    }
}

/// Project-local pane→name bindings (bd-eign.3 A): mirrors the spawn
/// registry but lives INSIDE the project (`.flywheel/agent-names.json`),
/// so a lost state dir cannot lose the binding. `cmd_recover` falls back
/// to this file when the registry is empty.
pub fn agent_names_file(dir: &std::path::Path) -> PathBuf {
    crate::project_state::agent_names_json(dir)
}

/// Atomically persist the project-local pane→name mapping.
pub fn save_agent_names(dir: &std::path::Path, entries: &[SpawnEntry]) -> Result<()> {
    let path = agent_names_file(dir);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let body = serde_json::to_string_pretty(entries)?;
    crate::project_state::write_atomic(&path, body.as_bytes())?;
    Ok(())
}

/// Publish the mirror's pinned identities into the shared `agent_bindings`
/// table. The project-local JSON remains the crash-recovery mirror; toron-core
/// reads the shared table, never flywheel's state home.
///
/// Best-effort by contract: a missing/old store must not block a spawn. The
/// caller reports the error and the JSON mirror still exists.
pub fn publish_agent_bindings(project: &str, entries: &[SpawnEntry]) -> anyhow::Result<()> {
    if tokio::runtime::Handle::try_current().is_ok() {
        anyhow::bail!("agent-binding publish needs a synchronous command context");
    }
    let (_, db_path) = crate::mail::mailbox_roots();
    let db = db_path
        .to_str()
        .ok_or_else(|| anyhow::anyhow!("shared index path is not UTF-8"))?
        .to_string();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    runtime.block_on(async move {
        let pool = toron_core::index::schema::connect(&db).await?;
        toron_core::index::schema::migrate(&pool).await?;
        let now_us =
            toron_core::index::writer::Clock::now_us(&toron_core::index::writer::SystemClock);
        for entry in entries {
            let Some(pin) = entry
                .mail_identity
                .as_deref()
                .map(str::trim)
                .filter(|p| !p.is_empty())
            else {
                continue;
            };
            let mut binding = toron_core::mailbox::agent_bindings::AgentBinding::pane(
                project,
                pin,
                &entry.pane_id,
            );
            binding.name = entry.name.clone();
            binding.profile = entry.profile.clone();
            binding.harness = entry.harness.clone();
            binding.model = entry.model.clone();
            binding.model_pin = entry.model_pin.clone();
            binding.skills_digest = entry.skills_digest.clone();
            binding.harness_session = entry.harness_session.clone();
            binding.incarnation = entry.incarnation as i64;
            binding.skills_injected = entry.skills_injected;
            binding.binding_location = if entry.pane_id.is_empty() {
                "hosted".to_string()
            } else {
                "pane".to_string()
            };
            toron_core::mailbox::agent_bindings::upsert(&pool, project, &binding, now_us).await?;
        }
        Ok::<(), anyhow::Error>(())
    })
}

/// Read the project-local pane→name mapping (missing/corrupt → empty).
pub fn load_agent_names(dir: &std::path::Path) -> Vec<SpawnEntry> {
    let path = agent_names_file(dir);
    let Ok(raw) = std::fs::read_to_string(&path) else {
        return vec![];
    };
    serde_json::from_str(&raw).unwrap_or_default()
}

/// The legacy captain-alias file path. The value lives in toron; this file is
/// no longer read.
pub fn captain_alias_file(project: &str) -> PathBuf {
    state_dir()
        .join("captain_alias")
        .join(format!("{}.json", state_key(project)))
}

/// The captain pin, from toron's alias fold.
pub fn load_captain_alias(project: &str) -> Option<String> {
    crate::backend::run_mail_off_runtime_sync(|| {
        let mailbox = crate::mail::comms_mailbox().ok()?;
        let rt = crate::mail::runtime().ok()?;
        rt.block_on(mailbox.captain_alias(project)).ok().flatten()
    })
}

/// The captain/operator pin for `project_key` (a path or slug), from toron's
/// fold. `Mailbox::captain_alias` canonicalizes the key, so a row written by
/// `toron contact captain --project <slug>` is found from a path lookup too.
pub fn captain_pin(_project: &str, project_key: &str) -> Option<String> {
    crate::backend::run_mail_off_runtime_sync(|| {
        let mailbox = crate::mail::comms_mailbox().ok()?;
        let rt = crate::mail::runtime().ok()?;
        rt.block_on(mailbox.captain_alias(project_key))
            .ok()
            .flatten()
    })
}

/// Explicit-clear tombstone: a brand-new project has no alias and was never
/// cleared; only [`clear_captain_alias_file`] writes this marker.
fn captain_alias_cleared_marker(project: &str) -> PathBuf {
    state_dir()
        .join("captain_alias")
        .join(format!("{}.cleared", state_key(project)))
}

/// The toron write behind the alias port: the fold is the only store, so a
/// failure has nowhere else to land.
fn toron_write_captain_alias(project: &str, pin: &str) -> anyhow::Result<()> {
    crate::backend::run_mail_off_runtime_sync(|| -> anyhow::Result<()> {
        let mailbox = crate::mail::comms_mailbox()?;
        let rt = crate::mail::runtime()?;
        rt.block_on(mailbox.set_captain_alias(project, pin))
    })
}

/// The toron clear behind the alias port.
fn toron_clear_captain_alias(project: &str) -> anyhow::Result<()> {
    crate::backend::run_mail_off_runtime_sync(|| -> anyhow::Result<()> {
        let mailbox = crate::mail::comms_mailbox()?;
        let rt = crate::mail::runtime()?;
        rt.block_on(mailbox.clear_captain_alias(project))?;
        Ok(())
    })
}

/// Bind the captain to `pin` in toron's fold. A failed write is an error: the
/// alias is the only value readers see.
pub fn save_captain_alias(project: &str, pin: &str) -> Result<()> {
    save_captain_alias_with(toron_write_captain_alias, project, pin)
}

fn save_captain_alias_with(
    write: impl Fn(&str, &str) -> anyhow::Result<()>,
    project: &str,
    pin: &str,
) -> Result<()> {
    write(project, pin)?;
    let _ = std::fs::remove_file(captain_alias_cleared_marker(project));
    Ok(())
}

/// Clear the captain alias in toron, then leave the cleared tombstone. A
/// failed clear is an error: the tombstone would claim an alias nobody
/// cleared.
pub fn clear_captain_alias_file(project: &str) -> Result<()> {
    clear_captain_alias_file_with(toron_clear_captain_alias, project)
}

fn clear_captain_alias_file_with(
    clear: impl Fn(&str) -> anyhow::Result<()>,
    project: &str,
) -> Result<()> {
    clear(project)?;
    let _ = std::fs::remove_file(captain_alias_file(project));
    let marker = captain_alias_cleared_marker(project);
    if let Some(parent) = marker.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let _ = crate::project_state::write_atomic(&marker, b"cleared");
    Ok(())
}

pub fn is_captain_alias_cleared(project: &str) -> bool {
    load_captain_alias(project).is_none() && captain_alias_cleared_marker(project).exists()
}

/// GS-048: last committed session topology for sticky-open across CLI reclassify
/// and host restarts. File: `state_dir/session_topology/<key>.json`.
fn session_topology_file(project: &str) -> PathBuf {
    state_dir()
        .join("session_topology")
        .join(format!("{}.json", state_key(project)))
}

pub fn load_session_topology(project: &str) -> Option<String> {
    let path = session_topology_file(project);
    let raw = std::fs::read_to_string(&path).ok()?;
    let v: serde_json::Value = serde_json::from_str(&raw).ok()?;
    v.get("topology")
        .and_then(|p| p.as_str())
        .filter(|s| !s.is_empty())
        .map(std::string::ToString::to_string)
}

pub fn save_session_topology(project: &str, topology: &str) -> Result<()> {
    let path = session_topology_file(project);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let body = serde_json::to_string_pretty(&serde_json::json!({ "topology": topology }))?;
    crate::project_state::write_atomic(&path, body.as_bytes())?;
    Ok(())
}

/// GS-033 B8: last-writer-wins crew role → pin snapshot so the doorbell
/// owner can seed `WorkspaceModel.roles` without waiting on watch.
/// File: `state_dir/role_binds/<key>.json` (`{"coder":"DustySparrow",...}`).
pub fn role_binds_file(project: &str) -> PathBuf {
    state_dir()
        .join("role_binds")
        .join(format!("{}.json", state_key(project)))
}

/// Load role→pin snapshot. Missing file → empty map. I/O or corrupt JSON
/// → Err (GS-033 fail-loud: never `unwrap_or_default` a corrupt snapshot).
pub fn load_role_binds(project: &str) -> Result<BTreeMap<String, String>> {
    let path = role_binds_file(project);
    match std::fs::read_to_string(&path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(BTreeMap::new()),
        Err(e) => Err(anyhow::Error::from(e).context(format!(
            "role_binds read failed at {}: refusing silent empty",
            path.display()
        ))),
        Ok(raw) => serde_json::from_str(&raw).map_err(|e| {
            anyhow::anyhow!(
                "corrupt role_binds at {}: {e:#} (refusing silent default — fix or delete the file)",
                path.display()
            )
        }),
    }
}

/// Atomic write of the role→pin snapshot (temp + rename).
pub fn save_role_binds(project: &str, map: &BTreeMap<String, String>) -> Result<()> {
    let path = role_binds_file(project);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let body = serde_json::to_string_pretty(map)?;
    crate::project_state::write_atomic(&path, body.as_bytes())?;
    Ok(())
}

pub fn upsert_role_bind(project: &str, role: &str, pin: &str) -> Result<()> {
    let mut map = load_role_binds(project)?;
    map.insert(role.to_string(), pin.to_string());
    save_role_binds(project, &map)
}

/// Resolve `captain` target for `mail send --to captain`.
///
/// When alias is cleared (continue left it), fail loud with named remedy
/// until `recover` (= adopt) or `toron contact captain --pin` rebounds it.
pub fn resolve_captain_target(project: &str, to: &str) -> Result<String> {
    if to.eq_ignore_ascii_case("captain") && is_captain_alias_cleared(project) {
        anyhow::bail!(
            "mail send --to captain fails: alias cleared until rebound (on_captain_death=continue/adopt; run `flywheel recover {project}` or `toron contact captain --pin <pin> --project {project}`)"
        );
    }
    Ok(to.to_string())
}

pub fn loop_journal_file(project: &str) -> PathBuf {
    state_dir()
        .join("journals")
        .join(format!("{}.jsonl", state_key(project)))
}

/// Append one wake-route event. `phase` is `intent` (before invoke) or
/// `outcome` (after); `seed` is the idempotent effect key. Bounded like the loop
/// journal. Best-effort: a journal failure never drops the wake.
pub fn journal_wake_route(pin: &str, seed: &str, phase: &str, route: &str) {
    let path = crate::config::state_dir().join("wake-routes.jsonl");
    if let Some(parent) = path.parent()
        && std::fs::create_dir_all(parent).is_err()
    {
        return;
    }
    let entry = serde_json::json!({
        "ts": now_iso(),
        "pin": pin,
        "seed": seed,
        "phase": phase,
        "route": route,
    });
    use std::io::Write;
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
    {
        let _ = writeln!(f, "{}", serde_json::to_string(&entry).unwrap_or_default());
        drop(f);
    }
    if let Ok(meta) = std::fs::metadata(&path)
        && meta.len() > 5 * 1024 * 1024
        && let Ok(raw) = std::fs::read_to_string(&path)
    {
        let lines: Vec<&str> = raw.lines().collect();
        if lines.len() > 5000 {
            let keep = lines[lines.len() - 5000..].join("\n") + "\n";
            let _ = std::fs::write(&path, keep);
        }
    }
}

pub fn journal_loop_msg(
    project: &str,
    msg: &crate::durable::LoopMsg,
    model: &crate::durable::LoopModel,
    actions: &[crate::durable::LoopAction],
) -> Result<()> {
    let path = loop_journal_file(project);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let entry = serde_json::json!({
        "ts": now_iso(),
        "msg": msg,
        "model_snapshot": {
            "queue": model.queue,
            "queue_len": model.queue.len(),
            "per_bead_phase": model.per_bead_phase,
            "dispatch_pending": model.dispatch_pending,
            "mail_degraded": model.mail_degraded,
        },
        "actions": actions,
    });
    use std::io::Write;
    let mut f = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)?;
    writeln!(f, "{}", serde_json::to_string(&entry)?)?;
    if let Ok(meta) = std::fs::metadata(&path)
        && meta.len() > 5 * 1024 * 1024
        && let Ok(raw) = std::fs::read_to_string(&path)
    {
        let lines: Vec<&str> = raw.lines().collect();
        if lines.len() > 5000 {
            let keep = lines[lines.len() - 5000..].join("\n") + "\n";
            let _ = std::fs::write(&path, keep);
        }
    }
    Ok(())
}

pub fn read_loop_journal(project: &str) -> Vec<serde_json::Value> {
    let path = loop_journal_file(project);
    let Ok(raw) = std::fs::read_to_string(&path) else {
        return vec![];
    };
    raw.lines()
        .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
        .collect()
}

/// One-time migration of the legacy SHARED `loops.json` into per-project
/// sidecars (l4s.1): each entry becomes `loops/<project>.json` (atomic
/// temp+rename), then the legacy file is renamed to
/// `loops.json.migrated-<ts>` so a broken split is recoverable.
///
/// Concurrent-safe without coordination: while the legacy file exists, any
/// number of migrators may re-split (sidecar writes are atomic and
/// content-identical), and the legacy rename tolerates the loser's ENOENT.
fn ensure_loops_migrated() -> Result<()> {
    let legacy = loops_file();
    if !legacy.exists() {
        return Ok(());
    }
    let raw = std::fs::read_to_string(&legacy)?;
    let (prior_schema, map) = parse_loops_registry(&raw);
    let parses_as_object = serde_json::from_str::<serde_json::Value>(&raw)
        .map(|v| v.is_object())
        .unwrap_or(false);
    if map.is_empty() && parses_as_object {
        match std::fs::remove_file(&legacy) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
        return Ok(());
    }
    if prior_schema < LOOPS_SCHEMA_VERSION {
        eprintln!(
            "flywheel: migrating loops.json v{prior_schema} → v{LOOPS_SCHEMA_VERSION} (split into per-project sidecars)"
        );
    }
    let dir = loops_dir();
    std::fs::create_dir_all(&dir)?;
    for (project, al) in &map {
        let path = sidecar_file(project);
        let body = serde_json::to_string_pretty(al)?;
        crate::project_state::write_atomic(&path, body.as_bytes())?;
    }
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let renamed = legacy.with_file_name(format!("loops.json.migrated-{ts}"));
    match std::fs::rename(&legacy, &renamed) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e.into()),
    }
    if let Ok(rd) = std::fs::read_dir(legacy.parent().expect("legacy path has a parent dir")) {
        let mut markers: Vec<PathBuf> = rd
            .filter_map(std::result::Result::ok)
            .map(|e| e.path())
            .filter(|p| {
                p.file_name()
                    .map(|n| n.to_string_lossy().starts_with("loops.json.migrated-"))
                    .unwrap_or(false)
            })
            .collect();
        markers.sort_by_key(|p| {
            p.file_name()
                .map(|n| {
                    n.to_string_lossy()
                        .trim_start_matches("loops.json.migrated-")
                        .parse::<u64>()
                        .unwrap_or(0)
                })
                .unwrap_or(0)
        });
        for old in markers.iter().take(markers.len().saturating_sub(1)) {
            let _ = std::fs::remove_file(old);
        }
    }
    Ok(())
}

/// Read ALL active loops as (schema_version, project → ActiveLoop).
///
/// Migrates a legacy shared `loops.json` on first access, then scans the
/// per-project sidecars (l4s.1). Missing dir → empty map, schema v2.
/// Sidecars that fail to deserialize are skipped (logged to stderr).
/// Production caller since bd-eign.4 (`flywheel loop doctor` registry check).
pub fn load_loops_registry() -> Result<(u32, BTreeMap<String, ActiveLoop>)> {
    ensure_loops_migrated()?;
    let dir = loops_dir();
    let mut loops = BTreeMap::new();
    if !dir.exists() {
        return Ok((LOOPS_SCHEMA_VERSION, loops));
    }
    for entry in std::fs::read_dir(&dir)? {
        let entry = entry?;
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        let Some(project) = path.file_stem().and_then(|s| s.to_str()).map(String::from) else {
            continue;
        };
        let raw = std::fs::read_to_string(&path)?;
        match serde_json::from_str::<ActiveLoop>(&raw) {
            Ok(al) => {
                loops.insert(project, al);
            }
            Err(err) => {
                eprintln!("flywheel: skipping malformed loops sidecar {project}: {err}");
            }
        }
    }
    Ok((LOOPS_SCHEMA_VERSION, loops))
}

/// Pure parse of a `loops.json` body (unit-testable; no I/O).
///
/// Returns `(schema_version, loops)`. v1 files (no `schema` key) yield
/// `schema_version = 1` and defaulted control fields on each `ActiveLoop`.
pub fn parse_loops_registry(raw: &str) -> (u32, BTreeMap<String, ActiveLoop>) {
    let map: serde_json::Value = match serde_json::from_str(raw) {
        Ok(v) => v,
        Err(_) => return (LOOPS_SCHEMA_VERSION, BTreeMap::new()),
    };
    let Some(obj) = map.as_object() else {
        return (LOOPS_SCHEMA_VERSION, BTreeMap::new());
    };

    let schema = obj
        .get(LOOPS_SCHEMA_KEY)
        .and_then(serde_json::Value::as_u64)
        .map(|n| n as u32)
        .unwrap_or(1);

    let mut loops = BTreeMap::new();
    for (k, v) in obj {
        if k == LOOPS_SCHEMA_KEY {
            continue;
        }
        match serde_json::from_value::<ActiveLoop>(v.clone()) {
            Ok(al) => {
                loops.insert(k.clone(), al);
            }
            Err(err) => {
                eprintln!("flywheel: skipping malformed loops.json entry {k}: {err}");
            }
        }
    }
    (schema, loops)
}

/// Serialize the registry as schema v2 JSON (pretty). Pure — no I/O.
/// Test-only since the sidecar migration (l4s.1).
#[cfg(test)]
pub fn serialize_loops_registry(loops: &BTreeMap<String, ActiveLoop>) -> Result<String> {
    let mut map = serde_json::Map::new();
    map.insert(
        LOOPS_SCHEMA_KEY.to_string(),
        serde_json::Value::Number(LOOPS_SCHEMA_VERSION.into()),
    );
    for (project, al) in loops {
        map.insert(project.clone(), serde_json::to_value(al)?);
    }
    Ok(serde_json::to_string_pretty(&serde_json::Value::Object(
        map,
    ))?)
}

/// Bulk-write the registry as per-project sidecars (l4s.1). Kept for callers
/// that think in whole-registry terms (status views, tests, cleanup): every
/// entry is written to its own sidecar atomically, and sidecars for projects
/// absent from the map are removed. Removed (l4s.1+[lints]): zero callers in
/// the post-sidecar tree; per-project writers use `save_active_loop` and the
/// registry views use `load_active_loop`/`load_loops_registry`.
pub fn load_active_loop(project: &str) -> Result<Option<ActiveLoop>> {
    ensure_loops_migrated()?;
    let path = sidecar_file(project);
    if !path.exists() {
        return Ok(None);
    }
    let raw = std::fs::read_to_string(&path)?;
    Ok(Some(serde_json::from_str(&raw)?))
}

/// Persist one project's active loop to ITS OWN sidecar (l4s.1): writers on
/// different projects are disjoint by construction — no shared read-modify-
/// write, no lost updates. Atomic temp+rename (same pattern as before).
pub fn save_active_loop(project: &str, al: &ActiveLoop) -> Result<()> {
    ensure_loops_migrated()?;
    let dir = loops_dir();
    std::fs::create_dir_all(&dir)?;
    let path = sidecar_file(project);
    let body = serde_json::to_string_pretty(al)?;
    crate::project_state::write_atomic(&path, body.as_bytes())?;
    Ok(())
}

/// Delete a project's active-loop sidecar (no-op when absent). Used by the
/// doctor's stale-row fix and by tests; there is no tombstone — absence means
/// "no active loop".
pub fn remove_active_loop(project: &str) -> Result<()> {
    let path = sidecar_file(project);
    match std::fs::remove_file(&path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e.into()),
    }
}

/// Per-project seen-marker file for cross-project spawns (cg6.3): one
/// message_id per line. The `spawn_xproj` leaf marks BEFORE spawning so a
/// crash-window replay no-ops instead of spawning two swarms for one request.
pub fn xproj_seen_file(project: &str) -> PathBuf {
    state_dir().join(format!("{}.xproj-seen.jsonl", state_key(project)))
}

/// True when `message_id` was already marked (at-most-once dedup).
pub fn xproj_seen_contains(project: &str, message_id: &str) -> Result<bool> {
    let path = xproj_seen_file(project);
    if !path.exists() {
        return Ok(false);
    }
    let raw = std::fs::read_to_string(&path)?;
    Ok(raw.lines().any(|l| l.trim() == message_id))
}

/// Mark `message_id` as spawned (idempotent append; one id per line).
pub fn xproj_seen_mark(project: &str, message_id: &str) -> Result<()> {
    if xproj_seen_contains(project, message_id)? {
        return Ok(());
    }
    let path = xproj_seen_file(project);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut f = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)?;
    use std::io::Write;
    writeln!(f, "{message_id}")?;
    Ok(())
}

/// Remove a seen-marker for `message_id` (cg6.6): a FAILED spawn must be
/// retried, so the leaf unmarks what it marked before spawning. Rewrites the
/// file without the line; missing file/line is a no-op.
pub fn xproj_seen_unmark(project: &str, message_id: &str) -> Result<()> {
    let path = xproj_seen_file(project);
    if !path.exists() {
        return Ok(());
    }
    let raw = std::fs::read_to_string(&path)?;
    let remaining: Vec<&str> = raw.lines().filter(|l| l.trim() != message_id).collect();
    if remaining.len() == raw.lines().count() {
        return Ok(());
    }
    crate::fs_util::atomic_write(&path, remaining.join("\n").as_bytes())
}

pub fn project_log_path(project: &str) -> PathBuf {
    state_dir().join(format!("{project}.jsonl"))
}

/// Reserved bookkeeping logs that live in the state dir but are NOT project
/// run logs. Their row schema differs (e.g. `miss-ledger` rows are
/// reclassify records: `ts`/`effect_key`/`goal`, with no `kind`/`project`/
/// `data`), so an unfiltered `*.jsonl` sweep parses them as projects and
/// drops their rows as malformed (bd-2jyp). Excluded by name so they never
/// masquerade as a project.
pub const RESERVED_NON_PROJECT_LOGS: &[&str] = &["miss-ledger"];

/// Project names derived from state-dir `*.jsonl` filenames, minus the
/// reserved bookkeeping logs. Pure: takes the raw filenames, returns the
/// sorted, filtered project names. Test seam for the sweep.
pub fn project_log_names(filenames: impl IntoIterator<Item = String>) -> Vec<String> {
    let mut out: Vec<String> = filenames
        .into_iter()
        .filter_map(|name| {
            let stem = name.strip_suffix(".jsonl")?;
            if RESERVED_NON_PROJECT_LOGS.contains(&stem) {
                return None;
            }
            Some(stem.to_string())
        })
        .collect();
    out.sort();
    out.dedup();
    out
}

/// Every project with a log under the state dir (reserved bookkeeping logs
/// excluded). The ONE enumeration for log sweeps: `runs list`, `cron list`
/// and `cron history` read it instead of poking `read_dir` themselves.
pub fn project_logs() -> Vec<String> {
    let dir = state_dir();
    let names: Vec<String> = std::fs::read_dir(&dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().to_string())
        .collect();
    project_log_names(names)
}

#[cfg(test)]
mod reserved_log_sweep_tests {
    use super::project_log_names;

    /// The sweep must drop reserved bookkeeping logs (their rows are a
    /// different schema and would be silently discarded as malformed) while
    /// keeping every real project, sorted and deduped.
    #[test]
    fn reserved_bookkeeping_logs_are_excluded_from_the_project_sweep() {
        let names = vec![
            "flywheel.jsonl".to_string(),
            "miss-ledger.jsonl".to_string(),
            "bd-cvv9-test.jsonl".to_string(),
            "notalog.txt".to_string(),
            "flywheel.jsonl".to_string(),
        ];
        let got = project_log_names(names);
        assert_eq!(
            got,
            vec!["bd-cvv9-test".to_string(), "flywheel".to_string()]
        );
        assert!(
            !got.iter().any(|p| p == "miss-ledger"),
            "miss-ledger must never be treated as a project"
        );
        assert!(
            !got.iter().any(|p| p == "notalog"),
            "non-jsonl files are not projects"
        );
    }

    /// An empty sweep is empty — no phantom projects.
    #[test]
    fn empty_sweep_yields_no_projects() {
        assert_eq!(project_log_names(Vec::new()), [] as [String; 0]);
    }

    /// The sweep helper exists so log sweeps cannot re-hand-roll `*.jsonl`.
    /// `workflow history` did: it parsed the reserved `miss-ledger` as a
    /// project, printed a "missing field `kind`" warning per row, and returned
    /// `runs: []` — the runs it was asked for never came back. Pin the
    /// single enumeration as the only way a log sweep reaches the state dir.
    #[test]
    fn log_sweeps_go_through_the_shared_enumeration() {
        let src = crate::test_source::crate_source();
        let history = src
            .split("WorkflowCmd::History { name } => {")
            .nth(1)
            .expect("the history arm exists")
            .split("=>")
            .next()
            .expect("the arm body follows");
        assert!(
            history.contains("state::project_logs()"),
            "`workflow history` must enumerate projects via state::project_logs() — \
             a hand-rolled *.jsonl sweep re-parses the reserved bookkeeping logs \
             as projects and silently empties the history"
        );
    }
}

pub fn project_checkpoint_dir(project: &str) -> PathBuf {
    state_dir().join("checkpoints").join(state_key(project))
}

/// One delivered (or attempted) prompt send.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SentRecord {
    /// agent terminal name
    pub name: String,
    /// stable FNV-1a 64 hash of the exact prompt text
    pub text_hash: u64,
    /// invocation id that delegated the prompt (dedup filters to the SAME
    /// invocation — a fresh run legitimately re-delegates)
    pub invocation: String,
    /// loop iteration at send time (diagnostics)
    pub iteration: u64,
    /// true when hc confirmed the prompt landed (working|blocked)
    pub landed: bool,
    /// cg6.5: a timeout-confirm send is AMBIGUOUS — the prompt may have
    /// started, so resume-dedup must NOT re-delegate it (the next poll is
    /// the correctness floor). `#[serde(default)] false` keeps legacy
    /// records resend-eligible (unchanged behavior); only NEW timeout
    /// records carry the flag.
    #[serde(default)]
    pub ambiguous: bool,
}

/// Bound on the per-project registry (FIFO trim). A long-running loop can
/// send thousands of prompts; unbounded growth is a leak.
pub const LAST_SENT_CAP: usize = 50;

pub fn last_sent_file(project: &str) -> PathBuf {
    state_dir()
        .join("last_sent")
        .join(format!("{}.json", state_key(project)))
}

/// Load the project's sent records. Missing or corrupt files yield an empty
/// vec — never an error or panic (bookkeeping must not break the loop).
pub fn load_last_sent(project: &str) -> Vec<SentRecord> {
    let raw = std::fs::read_to_string(last_sent_file(project)).unwrap_or_default();
    serde_json::from_str(&raw).unwrap_or_default()
}

/// Append one record and persist atomically (temp + rename — a crash
/// mid-write cannot tear the registry). Best-effort by contract: callers log
/// and continue on error. The lock keeps a loop pass and a captain `send`
/// from each writing the registry they loaded before the other's append.
pub fn record_sent(project: &str, record: SentRecord) -> Result<()> {
    update_locked(&last_sent_file(project), |records: &mut Vec<SentRecord>| {
        records.push(record);
        trim_last_sent(records);
    })
}

/// Persist the registry atomically (temp + rename).
pub fn save_last_sent(project: &str, records: &[SentRecord]) -> Result<()> {
    let path = last_sent_file(project);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let body = serde_json::to_string_pretty(records)?;
    crate::project_state::write_atomic(&path, body.as_bytes())?;
    Ok(())
}

/// Total wall-clock wait before a blocked writer gives up. Small on purpose:
/// bookkeeping must never stall a loop pass for long.
///
/// rv23 #5: this used to be an attempt count (100 polls of 2 ms, so about
/// 200 ms). Under load a writer lost every poll to its siblings for longer
/// than that and `concurrent_state_writers_do_not_clobber` flaked. The budget
/// is now time, measured from the first try, and long enough to wait out a
/// loaded holder; the poll backs off so waiters do not spin the lock file.
const LOCK_WAIT: Duration = Duration::from_millis(2000);
const LOCK_RETRY: Duration = Duration::from_millis(2);
const LOCK_RETRY_MAX: Duration = Duration::from_millis(20);
/// Older than this and the holder is gone; the lock is relocatable litter.
const STALE_LOCK: Duration = Duration::from_secs(10);

/// The per-file mutex in-process writers queue on before the lock file.
fn in_process_lock(path: &Path) -> std::sync::Arc<std::sync::Mutex<()>> {
    use std::sync::{Arc, Mutex, OnceLock};
    static LOCKS: OnceLock<Mutex<BTreeMap<PathBuf, Arc<Mutex<()>>>>> = OnceLock::new();
    let mut map = LOCKS
        .get_or_init(|| Mutex::new(BTreeMap::new()))
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    Arc::clone(map.entry(lock_path(path)).or_default())
}

fn lock_path(path: &Path) -> PathBuf {
    path.with_extension("lock")
}

/// Exclusive claim on one state file. Releases on drop (including unwinding),
/// so a panicking writer does not leave the file wedged.
struct StateLock {
    path: PathBuf,
    /// This owner's token, written INTO the lock file.
    ///
    /// bd-0gup: the metadata read and the stale-remove are not atomic, so a
    /// steal can remove a lock that a LIVE writer created in the meantime.
    /// The token makes that RECOVERABLE: the write path verifies the lock
    /// still holds OUR token before it writes, so a writer whose lock was
    /// taken under it refuses to clobber the new owner's state instead of
    /// racing it. Verify before write, not a hopeful remove.
    token: String,
}

impl StateLock {
    /// Non-blocking. `Ok(None)` means another live writer holds it.
    fn try_acquire(path: &Path) -> Result<Option<StateLock>> {
        let lock = lock_path(path);
        if let Some(parent) = lock.parent() {
            std::fs::create_dir_all(parent)?;
        }
        for _ in 0..3 {
            match std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&lock)
            {
                Ok(mut file) => {
                    let token = format!(
                        "{}-{}",
                        std::process::id(),
                        std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)
                            .map(|d| d.as_nanos())
                            .unwrap_or_default()
                    );
                    if let Err(e) = std::io::Write::write_all(&mut file, token.as_bytes()) {
                        let _ = std::fs::remove_file(&lock);
                        return Err(e.into());
                    }
                    return Ok(Some(StateLock { path: lock, token }));
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                    if !lock_is_stale(&lock) {
                        return Ok(None);
                    }
                    let _ = std::fs::remove_file(&lock);
                }
                Err(e) => return Err(e.into()),
            }
        }
        Ok(None)
    }

    /// Is the lock file still OURS? A lock taken under us (the stale-steal
    /// race) holds a different token, and a missing lock holds none.
    fn still_ours(&self) -> bool {
        std::fs::read_to_string(&self.path)
            .map(|content| content.trim() == self.token)
            .unwrap_or(false)
    }
}

impl Drop for StateLock {
    fn drop(&mut self) {
        if self.still_ours() {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

fn lock_is_stale(lock: &Path) -> bool {
    std::fs::metadata(lock)
        .and_then(|m| m.modified())
        .map(|mtime| mtime.elapsed().map(|age| age > STALE_LOCK).unwrap_or(false))
        .unwrap_or(false)
}

/// Atomic read-modify-write of a JSON state file. Missing or corrupt content
/// reads as `T::default()` (bookkeeping never breaks the loop on a bad file).
/// A writer that cannot get the lock within the bounded wait returns an error
/// instead of clobbering, so the loss is loud.
pub(crate) fn update_locked<T: Default + Serialize + serde::de::DeserializeOwned>(
    path: &Path,
    op: impl FnOnce(&mut T),
) -> Result<()> {
    let file_mutex = in_process_lock(path);
    let _in_process = file_mutex.lock().unwrap_or_else(|p| p.into_inner());
    let started = std::time::Instant::now();
    let mut retry = LOCK_RETRY;
    loop {
        if let Some(guard) = StateLock::try_acquire(path)? {
            let mut value: T = std::fs::read_to_string(path)
                .ok()
                .and_then(|raw| serde_json::from_str(&raw).ok())
                .unwrap_or_default();
            op(&mut value);
            if !guard.still_ours() {
                bail!(
                    "state file {} lost its lock to another writer (the lock was taken under us) — refusing to clobber it",
                    path.display()
                );
            }
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent)?;
            }
            let tmp = path.with_extension(format!("{}.tmp", std::process::id()));
            std::fs::write(&tmp, serde_json::to_string_pretty(&value)?)?;
            std::fs::rename(&tmp, path)?;
            return Ok(());
        }
        let waited = started.elapsed();
        if waited >= LOCK_WAIT {
            bail!(
                "state file {} is locked by another writer (waited {}ms); refusing to clobber it",
                path.display(),
                waited.as_millis()
            )
        }
        std::thread::sleep(retry.min(LOCK_WAIT - waited));
        retry = (retry * 2).min(LOCK_RETRY_MAX);
    }
}

/// bd-resume-window-lease-sweep-4sa2: the (bead, pane) resume watermark — the
/// last time the loop resumed this pane for this bead. Persisted so the window
/// survives across passes and processes; the loop's in-memory `assigned` set
/// resets per run, which is exactly the churn the window fixes.
pub fn resume_window_file(project: &str) -> PathBuf {
    state_dir()
        .join("resume_window")
        .join(format!("{}.json", state_key(project)))
}

/// The map key. `U+001F` (unit separator) so a bead id that happens to contain
/// the joiner cannot collide with a different (bead, pane) pair.
pub fn resume_key(bead: &str, pane: &str) -> String {
    format!("{bead}\u{1f}{pane}")
}

/// Load the (bead, pane) → last-resume epoch-µs map. Missing or corrupt files
/// yield an empty map — bookkeeping never breaks the loop.
pub fn load_resume_window(project: &str) -> BTreeMap<String, i64> {
    let raw = std::fs::read_to_string(resume_window_file(project)).unwrap_or_default();
    serde_json::from_str(&raw).unwrap_or_default()
}

/// Record one resume and persist atomically under the file lock. Best-effort
/// by contract: callers log and continue on error.
pub fn record_resume(project: &str, bead: &str, pane: &str, now_us: i64) -> Result<()> {
    update_locked(
        &resume_window_file(project),
        |map: &mut BTreeMap<String, i64>| {
            map.insert(resume_key(bead, pane), now_us);
        },
    )
}

/// bd-loop-feeds-idle-panes-rh2z: the per-pane starved-pass counter behind the
/// idle-pane rotation's window exemption. A pane that is idle while its own
/// stalled bead sits inside the resume window advances once per pass; a fed
/// pane resets to zero. Persisted for the same reason as the resume window —
/// `loop-mode supervise` runs each pass as a CHILD process, so an in-memory
/// counter would restart every pass and the exemption would never fire.
pub fn pane_starvation_file(project: &str) -> PathBuf {
    state_dir()
        .join("pane_starvation")
        .join(format!("{}.json", state_key(project)))
}

/// Load the pane pin → starved-pass map. Missing or corrupt files yield an
/// empty map — bookkeeping never breaks the loop.
pub fn load_pane_starvation(project: &str) -> BTreeMap<String, u32> {
    let raw = std::fs::read_to_string(pane_starvation_file(project)).unwrap_or_default();
    serde_json::from_str(&raw).unwrap_or_default()
}

/// Persist the whole fleet's starvation snapshot atomically (temp + rename).
/// Writing the whole map rather than one key means a pane that left the idle
/// set drops out instead of carrying a stale count. Best-effort by contract:
/// callers log and continue on error.
pub fn record_pane_starvation(project: &str, starved: &BTreeMap<String, u32>) -> Result<()> {
    let path = pane_starvation_file(project);
    update_locked(&path, |map: &mut BTreeMap<String, u32>| {
        *map = starved.clone();
    })
}

/// Bound on the per-project attempt registry. Generations accumulate per
/// bead (superseded rows stay readable), so the cap is generous — and like
/// every registry here, overflow drops the oldest first.
pub const WORK_ATTEMPTS_CAP: usize = 500;

pub fn work_attempts_file(project: &str) -> PathBuf {
    state_dir()
        .join("work_attempts")
        .join(format!("{}.json", state_key(project)))
}

/// The watermark key for one live generation. A steered replacement carries
/// a new generation, so it has no watermark yet (eligible immediately),
/// while a repeat send of the live generation hits the recorded one.
pub fn attempt_resume_key(bead: &str, pane: &str, generation: u64) -> String {
    crate::durable::attempt_key(bead, pane, generation)
}

/// Load the project's work attempts. Missing or corrupt files yield an empty
/// vec — never an error or panic (bookkeeping must not break the loop).
pub fn load_work_attempts(project: &str) -> Vec<crate::durable::WorkAttempt> {
    let raw = std::fs::read_to_string(work_attempts_file(project)).unwrap_or_default();
    serde_json::from_str(&raw).unwrap_or_default()
}

/// Record one attempt, upserting by (bead, pane, generation). Generations
/// accumulate — a supersede writes the marked old row AND the replacement,
/// so both stay readable. Best-effort by contract: callers log and continue
/// on error.
#[cfg_attr(
    not(test),
    expect(
        dead_code,
        reason = "general attempt write is unwired until a steer supersede calls it"
    )
)]
pub fn record_work_attempt(project: &str, attempt: &crate::durable::WorkAttempt) -> Result<()> {
    update_locked(
        &work_attempts_file(project),
        |attempts: &mut Vec<crate::durable::WorkAttempt>| {
            let key =
                crate::durable::attempt_key(&attempt.bead_id, &attempt.pane, attempt.generation);
            match attempts
                .iter()
                .position(|a| crate::durable::attempt_key(&a.bead_id, &a.pane, a.generation) == key)
            {
                Some(pos) => attempts[pos] = attempt.clone(),
                None => attempts.push(attempt.clone()),
            }
            if attempts.len() > WORK_ATTEMPTS_CAP {
                let drop = attempts.len() - WORK_ATTEMPTS_CAP;
                attempts.drain(0..drop);
            }
        },
    )
}

/// Record one loop resume as a durable attempt (bd-work-attempts-m5x6): the
/// first resume for a (bead, pane) opens generation 1; later resumes refresh
/// the live generation's watermark fields without bumping it — generations
/// advance only on steer/supersede, never on re-send. Returns the recorded
/// attempt so the caller can key its resume window on the live generation.
pub fn record_attempt_resume(
    project: &str,
    bead: &str,
    pane: &str,
    corr: Option<&str>,
    effect_key: Option<&str>,
    now_us: i64,
) -> Result<crate::durable::WorkAttempt> {
    use crate::durable::{WorkAttempt, WorkAttemptStatus};
    let mut recorded = WorkAttempt {
        bead_id: bead.to_string(),
        pane: pane.to_string(),
        generation: 1,
        status: WorkAttemptStatus::Running,
        corr: corr.map(str::to_string),
        effect_key: effect_key.map(str::to_string),
        updated_us: now_us,
    };
    update_locked(
        &work_attempts_file(project),
        |attempts: &mut Vec<WorkAttempt>| {
            if let Some(live) = attempts
                .iter_mut()
                .filter(|a| a.bead_id == bead && a.pane == pane)
                .max_by_key(|a| a.generation)
                && live.status != WorkAttemptStatus::Superseded
            {
                live.updated_us = now_us;
                if corr.is_some() {
                    live.corr = corr.map(str::to_string);
                }
                if effect_key.is_some() {
                    live.effect_key = effect_key.map(str::to_string);
                }
                if matches!(live.status, WorkAttemptStatus::Queued) {
                    live.status = WorkAttemptStatus::Running;
                }
                recorded = live.clone();
                return;
            }
            recorded.generation = attempts
                .iter()
                .filter(|a| a.bead_id == bead && a.pane == pane)
                .map(|a| a.generation)
                .max()
                .map(|g| g.saturating_add(1))
                .unwrap_or(1);
            attempts.push(recorded.clone());
            if attempts.len() > WORK_ATTEMPTS_CAP {
                let drop = attempts.len() - WORK_ATTEMPTS_CAP;
                attempts.drain(0..drop);
            }
        },
    )?;
    Ok(recorded)
}

/// Keep the newest `LAST_SENT_CAP` records (FIFO: drop the oldest).
pub fn trim_last_sent(records: &mut Vec<SentRecord>) {
    if records.len() > LAST_SENT_CAP {
        let drop = records.len() - LAST_SENT_CAP;
        records.drain(0..drop);
    }
}

/// One entry in the live-loop pid registry (`loop-pids.json`). The registry
/// exists so a second `flywheel loop run <project>` refuses to start while a live
/// loop process for the same project exists — stale nohup'd loops can no
/// longer accumulate and race new invocations (observed: 7 stale loops
/// polling toron+flywheel, writing into each other's logs).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct LoopPidEntry {
    pub pid: u32,
    pub started_at: String,
    /// Kernel start time of `pid` (`ps -o lstart=`), captured at registration.
    /// A recycled pid fails this check, so a stale entry cannot make an
    /// unrelated process look like the live loop. Empty on pre-field entries.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub process_start: String,
    /// Filled by the durable runner once the invocation id exists; empty for
    /// the brief pre-invocation window. The authoritative invocation for a
    /// settled loop lives in `loops/<project>.json` (loop_status queries it).
    #[serde(default)]
    pub invocation: String,
}

fn loop_pids_file() -> PathBuf {
    state_dir().join("loop-pids.json")
}

/// Load the pid registry. Missing/corrupt file → empty map (never an error —
/// bookkeeping must not break the loop).
pub fn load_loop_pids() -> BTreeMap<String, LoopPidEntry> {
    let raw = std::fs::read_to_string(loop_pids_file()).unwrap_or_default();
    serde_json::from_str(&raw).unwrap_or_default()
}

/// Persist the pid registry atomically (temp + rename).
pub fn save_loop_pids(pids: &BTreeMap<String, LoopPidEntry>) -> Result<()> {
    let path = loop_pids_file();
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let body = serde_json::to_string_pretty(pids)?;
    crate::project_state::write_atomic(&path, body.as_bytes())?;
    Ok(())
}

/// Register this process as the loop owner for `project`. Returns the
/// previous entry when a LIVE process already owns the project and `force`
/// is false (the caller refuses). A dead pid is replaced silently (the stale
/// loop is gone — its entry is litter, not a guard). `force=true` TERMINATES
/// the previous live process (bd-bvwf.4 — a takeover must never coexist:
/// two loops on one project race polls + double-dispatch), then overwrites
/// the registry.
pub fn register_loop(project: &str, invocation: &str, force: bool) -> Result<Option<LoopPidEntry>> {
    let _lock = lock_loop_pids();
    let mut pids = load_loop_pids();
    let pid = std::process::id();
    let mine = LoopPidEntry {
        pid,
        started_at: now_iso(),
        process_start: process_start(pid).unwrap_or_default(),
        invocation: invocation.to_string(),
    };
    if !force
        && let Some(prev) = pids.get(project)
        && loop_entry_alive(prev)
    {
        return Ok(Some(prev.clone()));
    }
    if let Some(prev) = pids.get(project) {
        if loop_entry_alive(prev) {
            eprintln!(
                "flywheel: --force taking over {project} loop from pid {} (terminating)",
                prev.pid
            );
            terminate_loop_entry(prev);
        } else {
            eprintln!(
                "flywheel: replacing stale loop entry for {project} (pid {} dead)",
                prev.pid
            );
        }
    }
    pids.insert(project.to_string(), mine);
    save_loop_pids(&pids)?;
    Ok(None)
}

/// Terminate a live loop process (bd-bvwf.4): SIGTERM, then SIGKILL after a
/// ~3s grace if it is still alive. Never touches a dead pid. Best-effort —
/// a failure to kill is logged, not fatal (the registry takeover proceeds;
/// the stray is a supervision concern).
pub fn terminate_loop_pid(pid: u32) {
    if !pid_alive(pid) {
        return;
    }
    let _ = std::process::Command::new("kill")
        .args(["-TERM", &pid.to_string()])
        .status();
    for _ in 0..30 {
        std::thread::sleep(std::time::Duration::from_millis(100));
        if !pid_alive(pid) {
            return;
        }
    }
    eprintln!("flywheel: pid {pid} ignored SIGTERM — sending SIGKILL");
    let _ = std::process::Command::new("kill")
        .args(["-KILL", &pid.to_string()])
        .status();
}

/// Verify this process still OWNS the project's loop entry (bd-bvwf.4). A
/// newer process may have taken over the registry between this process's
/// registration and its invocation start (or the entry was overwritten while
/// a stale process lingered) — the loser must NOT start its durable run, or
/// two loops would resume the same invocation and double-send.
pub fn ensure_loop_owner(project: &str) -> Result<()> {
    let pids = load_loop_pids();
    let mine = std::process::id();
    match pids.get(project) {
        Some(e) if e.pid == mine && loop_entry_alive(e) => Ok(()),
        Some(e) => bail!(
            "loop ownership for {project} taken over by pid {} (started {}) — refusing to run; if that process is a stale stray, run: flywheel loop prune",
            e.pid,
            e.started_at
        ),
        None => bail!("loop pid registry has no entry for {project} — refusing to run"),
    }
}

/// Remove `project`'s entry ONLY when it still belongs to `pid` — a newer
/// process must never be unregistered by an older one exiting late.
pub fn unregister_loop(project: &str, pid: u32) {
    let _lock = lock_loop_pids();
    let mut pids = load_loop_pids();
    let remove = pids.get(project).map(|e| e.pid == pid).unwrap_or(false);
    if remove {
        pids.remove(project);
        let _ = save_loop_pids(&pids);
    }
}

/// True when a process with this pid exists and is NOT a zombie. Uses
/// `ps -p` (portable on the macOS/Linux hosts this tool targets; no libc
/// dependency). A Z (zombie) process is DEAD for our purposes: it cannot
/// poll, and it lingers in `ps` only until its parent reaps it — treating it
/// as alive would let a stale registry entry block a takeover forever.
pub fn pid_alive(pid: u32) -> bool {
    // The checking process is alive by definition (bd-6v6ec: no `ps` spawn).
    if pid == std::process::id() {
        return true;
    }
    let out = std::process::Command::new("ps")
        .args(["-p", &pid.to_string(), "-o", "stat="])
        .output()
        .map(|o| o.stdout)
        .unwrap_or_default();
    let stat = String::from_utf8_lossy(&out).trim().to_string();
    !stat.is_empty() && !stat.starts_with('Z')
}

/// Kernel start time for `pid`, with minute resolution. Used to distinguish
/// the process we registered from a later process that reused its pid.
fn process_start(pid: u32) -> Option<String> {
    let out = std::process::Command::new("ps")
        .args(["-p", &pid.to_string(), "-o", "lstart="])
        .output()
        .ok()?;
    let start = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (!start.is_empty()).then_some(start)
}

/// Is this registry entry still the process it claims to be? A dead pid or a
/// pid whose start time changed is not. Entries written before the start-time
/// column existed fall back to the pid-only check.
pub fn loop_entry_alive(entry: &LoopPidEntry) -> bool {
    if !pid_alive(entry.pid) {
        return false;
    }
    entry.process_start.is_empty()
        || process_start(entry.pid).is_none_or(|start| start == entry.process_start)
}

/// A file lock around the loop-pid registry's read-modify-write cycles.
/// `create_new` is atomic; a lock left by a crashed process is stolen after
/// 30s or when its recorded pid is dead. If the lock cannot be acquired in
/// 5s we proceed unlocked rather than block loop startup forever — the
/// registry write itself is atomic, so the worst case is a lost update, not
/// a corrupt file.
struct LoopPidsLock {
    path: Option<PathBuf>,
}

impl Drop for LoopPidsLock {
    fn drop(&mut self) {
        if let Some(path) = &self.path {
            let _ = std::fs::remove_file(path);
        }
    }
}

fn lock_loop_pids() -> LoopPidsLock {
    use std::io::Write as _;
    let path = state_dir().join("loop-pids.lock");
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let started = std::time::Instant::now();
    loop {
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
        {
            Ok(mut file) => {
                let _ = write!(file, "{}", std::process::id());
                return LoopPidsLock { path: Some(path) };
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                let stale = std::fs::metadata(&path)
                    .and_then(|m| m.modified())
                    .ok()
                    .and_then(|t| t.elapsed().ok())
                    .is_some_and(|age| age > std::time::Duration::from_secs(30));
                if stale {
                    let _ = std::fs::remove_file(&path);
                    continue;
                }
                if started.elapsed() > std::time::Duration::from_secs(5) {
                    return LoopPidsLock { path: None };
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            Err(_) => return LoopPidsLock { path: None },
        }
    }
}

/// Termination variant that refuses a recycled pid: only the exact process
/// recorded in the entry is signalled.
fn terminate_loop_entry(entry: &LoopPidEntry) {
    if !loop_entry_alive(entry) {
        return;
    }
    terminate_loop_pid(entry.pid);
}

/// Find the newest record for (agent, prompt-hash). `bd-resume-dedup` uses
/// this to decide whether a prompt was already delivered.
pub fn find_last_sent<'a>(
    records: &'a [SentRecord],
    name: &str,
    text_hash: u64,
) -> Option<&'a SentRecord> {
    records
        .iter()
        .rev()
        .find(|r| r.name == name && r.text_hash == text_hash)
}

/// FNV-1a 64: a trivial, byte-stable hash. Chosen over
/// `DefaultHasher` (not guaranteed stable across Rust releases — replay
/// determinism requires identical bytes across process restarts).
/// Single owner lives in doorbell-core (bd-z5ou); this keeps the name.
pub fn fnv1a64(text: &str) -> u64 {
    doorbell_core::fnv1a64(text)
}

/// Append one event to the project's JSONL log (creates dir/file on first use).
pub fn log_event(project: &str, kind: EventKind, data: serde_json::Value) -> Result<()> {
    let path = project_log_path(project);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
    }
    let entry = LogEntry {
        ts: now_iso(),
        kind,
        project: project.to_string(),
        data,
    };
    let mut f = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .with_context(|| format!("open {}", path.display()))?;
    let mut line = serde_json::to_string(&entry)?;
    line.push('\n');
    f.write_all(line.as_bytes())
        .with_context(|| format!("append {}", path.display()))?;
    Ok(())
}

/// bd-722a: the LAST `max_lines` lines of a JSONL file, read from the END.
///
/// These readers want the NEWEST rows, and the file can be large: a full read
/// parses every row of a log with no rotation, on every reclassify and every
/// history read. The window is bounded by BYTES (the tail is seeked to) and
/// by LINES (the tail is taken).
///
/// The seek usually lands mid-row, so the first line of the window is
/// dropped. A missing file is an empty tail (not an error).
pub fn read_tail_lines(path: &Path, max_lines: usize, max_bytes: u64) -> Result<Vec<String>> {
    use std::io::{Read, Seek, SeekFrom};
    let Ok(md) = std::fs::metadata(path) else {
        return Ok(Vec::new());
    };
    let mut f = File::open(path).with_context(|| format!("open {}", path.display()))?;
    let start = md.len().saturating_sub(max_bytes);
    if start > 0 {
        f.seek(SeekFrom::Start(start))
            .with_context(|| format!("seek {}", path.display()))?;
    }
    let mut raw = Vec::new();
    f.read_to_end(&mut raw)
        .with_context(|| format!("read {}", path.display()))?;
    let buf = String::from_utf8_lossy(&raw).to_string();
    let body = if start > 0 {
        match buf.find('\n') {
            Some(i) => &buf[i + 1..],
            None => "",
        }
    } else {
        &buf
    };
    let lines: Vec<&str> = body.lines().collect();
    let from = lines.len().saturating_sub(max_lines);
    Ok(lines[from..].iter().map(|s| s.to_string()).collect())
}

/// bd-722a: the project log is read as a BOUNDED tail, never as a full-file
/// parse. The log has no rotation, so `read_log` used to parse every row
/// every time `workflow history`, `runs list`, `--robot-snapshot` or
/// `cron history` asked for it.
pub const LOG_TAIL_LINES: usize = 5_000;
pub const LOG_TAIL_BYTES: u64 = 4 * 1024 * 1024;

/// Parse one log line, tolerating older shapes without warning (bd-ihiqo.2).
/// A doorbell `already-pulled` audit or a row with no `kind` is not a flywheel
/// event; it is skipped, not reported as corruption on every command.
fn legacy_log_line(value: &serde_json::Value) -> bool {
    value.get("kind").is_none() || value["kind"].as_str() == Some("already-pulled")
}

fn parse_log_line(line: &str) -> Option<LogEntry> {
    let value: serde_json::Value = serde_json::from_str(line).ok()?;
    if legacy_log_line(&value) {
        return None;
    }
    serde_json::from_value(value).ok()
}

/// The project's JSONL log, newest-last, bounded to the tail window.
pub fn read_log(project: &str) -> Result<Vec<LogEntry>> {
    let path = project_log_path(project);
    if !path.exists() {
        return Ok(Vec::new());
    }
    let lines = read_tail_lines(&path, LOG_TAIL_LINES, LOG_TAIL_BYTES)?;
    let mut out = Vec::new();
    for line in lines {
        if line.trim().is_empty() {
            continue;
        }
        if let Some(entry) = parse_log_line(&line) {
            out.push(entry);
        }
    }
    Ok(out)
}

/// A point-in-time snapshot of a swarm, saved for `checkpoint save` / `resume`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Checkpoint {
    pub ts: String,
    pub project: String,
    pub message: String,
    pub workspace_id: Option<String>,
    pub agents: Vec<CheckpointAgent>,
    pub git_head: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CheckpointAgent {
    pub name: String,
    pub kind: String,
    pub status: AgentStatus,
    pub pane_id: String,
}

pub fn save_checkpoint(
    project: &str,
    message: &str,
    workspace_id: Option<&str>,
    agents: Vec<CheckpointAgent>,
    git_dir: Option<&str>,
) -> Result<PathBuf> {
    let dir = project_checkpoint_dir(project);
    std::fs::create_dir_all(&dir).with_context(|| format!("create {}", dir.display()))?;
    let slug = slugify(message);
    let ts = now_compact();
    let path = dir.join(format!("{ts}-{slug}.json"));
    let cp = Checkpoint {
        ts: now_iso(),
        project: project.to_string(),
        message: message.to_string(),
        workspace_id: workspace_id.map(String::from),
        agents,
        git_head: git_dir.and_then(|d| git_head(d).ok()),
    };
    let raw = serde_json::to_string_pretty(&cp)?;
    std::fs::write(&path, raw).with_context(|| format!("write {}", path.display()))?;
    Ok(path)
}

pub fn list_checkpoints(project: &str) -> Result<Vec<Checkpoint>> {
    let dir = project_checkpoint_dir(project);
    if !dir.exists() {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    for entry in std::fs::read_dir(&dir)? {
        let path = entry?.path();
        if path.extension().map(|e| e == "json").unwrap_or(false) {
            let Ok(raw) = std::fs::read_to_string(&path) else {
                continue;
            };
            if let Ok(cp) = serde_json::from_str::<Checkpoint>(&raw) {
                out.push(cp);
            }
        }
    }
    out.sort_by(|a, b| a.ts.cmp(&b.ts));
    Ok(out)
}

pub fn latest_checkpoint(project: &str) -> Result<Option<Checkpoint>> {
    Ok(list_checkpoints(project)?.into_iter().last())
}

pub fn git_head(project: &str) -> Result<String> {
    let out = std::process::Command::new("git")
        .args(["-C", project, "rev-parse", "--short", "HEAD"])
        .output()
        .context("git rev-parse")?;
    if !out.status.success() {
        bail!("not a git repo or no HEAD");
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// Aggregate counters over the event log for `analytics`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Analytics {
    pub sends: usize,
    pub interrupts: usize,
    pub checkpoints: usize,
    pub workflow_runs: usize,
    pub pipeline_runs: usize,
    pub loop_runs: usize,
    pub state_transitions: BTreeMap<String, usize>,
    pub first_event: Option<String>,
    pub last_event: Option<String>,
    pub by_day: BTreeMap<String, usize>,
}

pub fn analytics(project: &str) -> Result<Analytics> {
    let entries = read_log(project)?;
    let mut a = Analytics::default();
    for e in &entries {
        match e.kind {
            EventKind::Send => a.sends += 1,
            EventKind::Interrupt => a.interrupts += 1,
            EventKind::Checkpoint => a.checkpoints += 1,
            EventKind::Workflow => a.workflow_runs += 1,
            EventKind::Pipeline => a.pipeline_runs += 1,
            EventKind::Loop => a.loop_runs += 1,
            EventKind::State => {
                if let Some(s) = e.data.get("state").and_then(|v| v.as_str()) {
                    *a.state_transitions.entry(s.to_string()).or_default() += 1;
                }
            }
            _ => {}
        }
        let day = e.ts.chars().take(10).collect::<String>();
        *a.by_day.entry(day).or_default() += 1;
        if a.first_event.is_none() {
            a.first_event = Some(e.ts.clone());
        }
        a.last_event = Some(e.ts.clone());
    }
    Ok(a)
}

/// ISO-8601 UTC timestamp (no chrono dependency).
pub fn now_iso() -> String {
    let (secs, _) = utc_now();
    iso_ts(secs)
}

/// Per-process disambiguator for ids minted in the same instant.
static RUN_ID_COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Run id that never collides inside one second (bd-yikgh): two composes
/// in the same second shared `fw-cli-<second>` and interleaved journal
/// rows under one run id. The pid separates processes, the counter
/// separates calls, and the clock second stays human-greppable.
pub fn unique_run_id(prefix: &str) -> String {
    let n = RUN_ID_COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    format!("{prefix}-{}-{}-{n}", now_iso(), std::process::id())
}

/// Compact UTC timestamp with millisecond resolution — safe for filenames:
/// two checkpoints saved in the same second no longer collide.
fn now_compact() -> String {
    let (secs, ms) = utc_now();
    compact_ts(secs, ms)
}

fn iso_ts(secs: u64) -> String {
    let (y, mo, d, h, mi, s) = civil_from_unix(secs);
    format!("{y:04}-{mo:02}-{d:02}T{h:02}:{mi:02}:{s:02}Z")
}

fn compact_ts(secs: u64, ms: u32) -> String {
    let (y, mo, d, h, mi, s) = civil_from_unix(secs);
    format!("{y:04}{mo:02}{d:02}-{h:02}{mi:02}{s:02}{ms:03}")
}

pub fn utc_now() -> (u64, u32) {
    match std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH) {
        Ok(d) => (d.as_secs(), d.subsec_millis()),
        Err(_) => (0, 0),
    }
}

/// Convert unix seconds to UTC civil time (year, month, day, h, m, s).
/// chrono-backed (is1.2) — the crate's single calendar implementation.
pub fn civil_from_unix(secs: u64) -> (i64, u32, u32, u32, u32, u32) {
    use chrono::{Datelike, Timelike};
    let dt = chrono::DateTime::<chrono::Utc>::from_timestamp(secs as i64, 0)
        .unwrap_or(chrono::DateTime::<chrono::Utc>::UNIX_EPOCH);
    (
        i64::from(dt.year()),
        dt.month(),
        dt.day(),
        dt.hour(),
        dt.minute(),
        dt.second(),
    )
}

fn slugify(s: &str) -> String {
    let cleaned: String = s
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect();
    let cleaned = cleaned.trim_matches('-').to_string();
    let collapsed: String = cleaned
        .chars()
        .fold((String::new(), false), |(mut acc, mut prev_dash), c| {
            if c == '-' {
                if !prev_dash {
                    acc.push(c);
                }
                prev_dash = true;
            } else {
                acc.push(c);
                prev_dash = false;
            }
            (acc, prev_dash)
        })
        .0;
    if collapsed.is_empty() {
        "checkpoint".into()
    } else {
        collapsed.chars().take(40).collect()
    }
}

#[cfg(test)]
mod loops_schema_v2_tests {
    use super::*;
    use serde_json::json;

    /// Minimal v1 fixture: flat project map, no `schema` key, no control fields.
    fn v1_fixture() -> String {
        json!({
            "/tmp/proj-a": {
                "id": "swarm-loop:/tmp/proj-a:1",
                "params": {"project": "/tmp/proj-a", "queue": []},
                "created": "2026-08-04T00:00:00Z"
            },
            "/tmp/proj-b": {
                "id": "swarm-loop:/tmp/proj-b:2",
                "params": {"project": "/tmp/proj-b"},
                "created": "2026-08-04T01:00:00Z"
            }
        })
        .to_string()
    }

    #[test]
    fn parse_v1_defaults_new_fields_and_schema_1() {
        let (schema, map) = parse_loops_registry(&v1_fixture());
        assert_eq!(schema, 1);
        assert_eq!(map.len(), 2);

        let a = map.get("/tmp/proj-a").expect("proj-a");
        assert_eq!(a.id, "swarm-loop:/tmp/proj-a:1");
        assert_eq!(a.created, "2026-08-04T00:00:00Z");
        assert!(a.event_cursor.is_none());
        assert!(a.escalation.is_empty());
        assert!(a.respawn.is_empty());
        assert_eq!(a.params["project"], "/tmp/proj-a");
    }

    #[test]
    fn v1_read_v2_write_roundtrip_preserves_base_fields() {
        let (schema, map) = parse_loops_registry(&v1_fixture());
        assert_eq!(schema, 1);

        let body = serialize_loops_registry(&map).unwrap();
        let written: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(written["schema"], LOOPS_SCHEMA_VERSION);

        let (schema2, map2) = parse_loops_registry(&body);
        assert_eq!(schema2, LOOPS_SCHEMA_VERSION);
        assert_eq!(map2.len(), 2);

        let a1 = map.get("/tmp/proj-a").unwrap();
        let a2 = map2.get("/tmp/proj-a").unwrap();
        assert_eq!(a1.id, a2.id);
        assert_eq!(a1.params, a2.params);
        assert_eq!(a1.created, a2.created);
        assert!(a2.event_cursor.is_none());
        assert!(a2.escalation.is_empty());
        assert!(a2.respawn.is_empty());
    }

    #[test]
    fn v2_control_fields_roundtrip() {
        let mut escalation = BTreeMap::new();
        escalation.insert(
            "AgentOne".into(),
            EscalationState {
                first_blocked_ts: 1_700_000_000_000_000,
                ping_count: 2,
                last_ping_tier: None,
                last_tail: "stuck on cargo".into(),
            },
        );
        let mut respawn = BTreeMap::new();
        respawn.insert(
            "AgentOne".into(),
            RespawnBudget {
                diagnose_count: 1,
                respawn_count: 2,
            },
        );
        let al = ActiveLoop {
            id: "swarm-loop:/tmp/p:9".into(),
            params: json!({"project": "/tmp/p"}),
            created: "2026-08-05T00:00:00Z".into(),
            event_cursor: Some(EventCursor {
                max_seq: 42,
                pane_ids: vec!["%1".into(), "%2".into()],
            }),
            escalation,
            respawn,
            mail_health: MailHealth {
                consecutive_failures: 1,
                last_ok_ts: 123,
            },
            mail_degraded: false,
            per_bead_phase: Default::default(),
            dispatch_pending: Default::default(),
            heal_states: Default::default(),
            done_mailed: Default::default(),
            drain_pending: Default::default(),
            bead_slots: Default::default(),
            agent_slots: Default::default(),
            wake: Default::default(),
        };
        let mut map = BTreeMap::new();
        map.insert("/tmp/p".into(), al.clone());

        let body = serialize_loops_registry(&map).unwrap();
        let (schema, map2) = parse_loops_registry(&body);
        assert_eq!(schema, 3);
        let got = map2.get("/tmp/p").unwrap();
        assert_eq!(got, &al);
        assert_eq!(got.event_cursor.as_ref().unwrap().max_seq, 42);
        assert_eq!(
            got.escalation["AgentOne"].first_blocked_ts,
            1_700_000_000_000_000
        );
        assert_eq!(got.respawn["AgentOne"].respawn_count, 2);
    }

    #[test]
    fn forward_tolerance_v1_shaped_struct_ignores_v2_fields() {
        #[derive(Debug, Deserialize)]
        struct ActiveLoopV1 {
            id: String,
            params: serde_json::Value,
            created: String,
        }
        let v2_entry = json!({
            "id": "swarm-loop:/tmp/p:1",
            "params": {"project": "/tmp/p"},
            "created": "2026-08-05T00:00:00Z",
            "event_cursor": {"max_seq": 7, "pane_ids": ["%1"]},
            "escalation": {"A": {"first_blocked_ts": 1, "ping_count": 0, "last_tail": ""}},
            "respawn": {"A": {"diagnose_count": 0, "respawn_count": 1}}
        });
        let v1: ActiveLoopV1 = serde_json::from_value(v2_entry).unwrap();
        assert_eq!(v1.id, "swarm-loop:/tmp/p:1");
        assert_eq!(v1.created, "2026-08-05T00:00:00Z");
        assert_eq!(v1.params["project"], "/tmp/p");
    }

    #[test]
    fn schema_key_is_not_a_project_entry() {
        let raw = json!({
            "schema": 2,
            "/tmp/real": {
                "id": "id-1",
                "params": {},
                "created": "t"
            }
        })
        .to_string();
        let (schema, map) = parse_loops_registry(&raw);
        assert_eq!(schema, 2);
        assert_eq!(map.len(), 1);
        assert!(map.contains_key("/tmp/real"));
        assert!(!map.contains_key("schema"));
    }

    #[test]
    fn active_loop_new_has_fresh_control_fields() {
        let al = ActiveLoop::new("id", json!({}), "now");
        assert!(al.event_cursor.is_none());
        assert!(al.escalation.is_empty());
        assert!(al.respawn.is_empty());
        assert_eq!(al.mail_health.consecutive_failures, 0);
        assert!(!al.mail_degraded);
    }

    #[test]
    fn mail_health_increments_and_resets() {
        let mut mh = MailHealth::default();
        assert_eq!(mh.consecutive_failures, 0);
        assert!(!mh.should_escalate(3));
        mh.record_failure(100);
        assert_eq!(mh.consecutive_failures, 1);
        assert!(!mh.should_escalate(3));
        mh.record_failure(200);
        mh.record_failure(300);
        assert_eq!(mh.consecutive_failures, 3);
        assert!(mh.should_escalate(3));
        assert!(!mh.should_escalate(0));
        mh.record_success(400);
        assert_eq!(mh.consecutive_failures, 0);
        assert_eq!(mh.last_ok_ts, 400);
        assert!(!mh.should_escalate(3));
    }

    #[test]
    fn mail_health_escalate_at_env() {
        let _g = crate::config::lock_env();
        unsafe { std::env::remove_var("FLYWHEEL_MAIL_HEALTH_ESCALATE_AT") };
        assert_eq!(mail_health_escalate_at(), 3);
        unsafe { std::env::set_var("FLYWHEEL_MAIL_HEALTH_ESCALATE_AT", "0") };
        assert_eq!(mail_health_escalate_at(), 0);
        unsafe { std::env::set_var("FLYWHEEL_MAIL_HEALTH_ESCALATE_AT", "5") };
        assert_eq!(mail_health_escalate_at(), 5);
        unsafe { std::env::remove_var("FLYWHEEL_MAIL_HEALTH_ESCALATE_AT") };
    }

    #[test]
    fn mail_health_v3_roundtrip_and_v2_backcompat() {
        let mut al = ActiveLoop::new("swarm-loop:/tmp/p", json!({}), "now");
        al.mail_health = MailHealth {
            consecutive_failures: 2,
            last_ok_ts: 999,
        };
        al.mail_degraded = true;
        let mut map = BTreeMap::new();
        map.insert("/tmp/p".into(), al.clone());
        let body = serialize_loops_registry(&map).unwrap();
        let (schema, map2) = parse_loops_registry(&body);
        assert_eq!(schema, 3);
        let got = map2.get("/tmp/p").unwrap();
        assert_eq!(got.mail_health.consecutive_failures, 2);
        assert_eq!(got.mail_health.last_ok_ts, 999);
        assert!(got.mail_degraded);
        let v2_body = json!({
            "schema": 2,
            "/tmp/q": {
                "id": "swarm-loop:/tmp/q",
                "params": {},
                "created": "now",
                "event_cursor": null,
                "escalation": {},
                "respawn": {}
            }
        })
        .to_string();
        let (schema2, map3) = parse_loops_registry(&v2_body);
        assert_eq!(schema2, 2);
        let got2 = map3.get("/tmp/q").unwrap();
        assert_eq!(got2.mail_health.consecutive_failures, 0);
        assert!(!got2.mail_degraded);
    }

    #[test]
    fn mail_health_dispatch_hold_at_n_and_resume() {
        let mut al = ActiveLoop::new("id", json!({}), "now");
        let n = 3;
        al.mail_health.consecutive_failures = 2;
        assert!(!al.mail_health.should_escalate(n));
        al.mail_health.consecutive_failures = 3;
        assert!(al.mail_health.should_escalate(n));
        al.mail_degraded = true;
        assert!(al.mail_degraded);
        al.mail_health.record_success(999);
        al.mail_degraded = false;
        assert_eq!(al.mail_health.consecutive_failures, 0);
        assert!(!al.mail_degraded);
        assert!(!al.mail_health.should_escalate(0));
    }

    #[test]
    fn mail_health_loop_start_errors_without_key() {
        let _g = crate::config::lock_env();
        unsafe { std::env::remove_var("TORON_OPERATOR_KEY") };
        let home =
            std::env::temp_dir().join(format!("mail-health-loop-start-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(&home).unwrap();
        unsafe { std::env::set_var("HOME", &home) };
        let cfg = crate::config::Config::load().unwrap_or_default();
        let check = crate::preflight::check_loop_identity(&cfg, Some("test-proj"));
        assert!(
            matches!(check.status, crate::preflight::Status::Fail(_)),
            "loop start without key should be Fail: {check:?}"
        );
        unsafe { std::env::remove_var("HOME") };
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn corrupt_loops_json_yields_empty_registry() {
        let (schema, map) = parse_loops_registry("{not json!!");
        assert_eq!(schema, LOOPS_SCHEMA_VERSION);
        assert!(map.is_empty());
    }
}

#[cfg(test)]
mod tests {
    /// bd-yikgh: two run ids minted in the same instant must differ. The
    /// per-second `fw-cli-<second>` shape collided across two composes in
    /// one second and interleaved journal rows under one run id.
    #[test]
    fn run_ids_minted_in_one_instant_never_collide() {
        let mut seen = std::collections::BTreeSet::new();
        for _ in 0..1000 {
            let id = super::unique_run_id("fw-cli");
            assert!(
                seen.insert(id.clone()),
                "duplicate run id in one process: {id}"
            );
        }
    }

    /// A row that is current for only ONE key still proves a live binding.
    /// The old AND filter erased I1 when the rows were (P1,I1), (P2,I1),
    /// (P2,I2): row 0 failed identity_current, row 1 failed pane_current.
    /// A fresh project has no captain and was never cleared. Only an explicit
    /// clear writes the tombstone; a later save removes it.
    #[test]
    fn a_fresh_project_is_not_a_cleared_captain_alias() {
        let _g = crate::config::test_state_home();
        let project = format!("alias-fresh-{}", std::process::id());
        assert!(
            !is_captain_alias_cleared(&project),
            "never-set is not the same state as explicitly cleared"
        );
        save_captain_alias(&project, "BraveCaptain").unwrap();
        assert!(!is_captain_alias_cleared(&project));
        clear_captain_alias_file(&project).unwrap();
        assert!(
            is_captain_alias_cleared(&project),
            "an explicit clear is recorded"
        );
        save_captain_alias(&project, "NewCaptain").unwrap();
        assert!(
            !is_captain_alias_cleared(&project),
            "rebinding removes the clear marker"
        );
    }

    /// The writer port is where the real toron write fails, so the `?` that
    /// carries it to the caller is the code under test. A warn-and-Ok there
    /// leaves the caller believing the captain is bound.
    #[test]
    fn save_captain_alias_propagates_a_writer_failure() {
        let project = format!("alias-write-fail-{}", std::process::id());
        let err = save_captain_alias_with(
            |_, _| bail!("injected toron captain write failure"),
            &project,
            "BraveCaptain",
        )
        .expect_err("a failed writer must reach the caller");
        assert!(format!("{err}").contains("injected"), "{err}");
    }

    /// The clear port is the toron delete. Swallowing its failure would leave
    /// the tombstone claiming an alias that toron still holds.
    #[test]
    fn clear_captain_alias_propagates_a_writer_failure() {
        let _g = crate::config::test_state_home();
        let project = format!("alias-clear-fail-{}", std::process::id());
        let err =
            clear_captain_alias_file_with(|_| bail!("injected toron clear failure"), &project)
                .expect_err("a failed clear must reach the caller");
        assert!(format!("{err}").contains("injected"), "{err}");
        assert!(
            !is_captain_alias_cleared(&project),
            "a failed clear leaves no tombstone"
        );
    }

    #[test]
    fn spawn_registry_dedupe_keeps_a_live_identity_on_its_own_pane() {
        let first = SpawnEntry::profiled("w1:p1", "one", "coder", "pi", Some("I1".into()));
        let moved = SpawnEntry::profiled("w1:p2", "two", "coder", "pi", Some("I1".into()));
        let final_row = SpawnEntry::profiled("w1:p2", "three", "coder", "pi", Some("I2".into()));
        let kept = dedupe_spawn_entries(vec![first, moved, final_row]);
        assert!(
            kept.iter()
                .any(|e| e.pane_id == "w1:p1" && e.mail_identity.as_deref() == Some("I1")),
            "I1's live pane P1 must survive the interleaved registrations: {kept:?}"
        );
        assert!(
            kept.iter()
                .any(|e| e.pane_id == "w1:p2" && e.mail_identity.as_deref() == Some("I2")),
            "P2's current identity must survive: {kept:?}"
        );
    }

    /// bd-722a: the registry resolves a pane's CURRENT row.
    ///
    /// The registry is append-per-registration, so a pane that was
    /// re-registered under a new name left its old row behind (measured: 75
    /// rows, 12 pane_ids carrying more than one, one file with 7 rows for a
    /// single pane). Every consumer then resolved a pane with a FIRST-match
    /// find, so it read whichever row was written FIRST — the stale binding.
    /// The LAST row for a pane is its current one.
    #[test]
    fn spawn_registry_reads_the_current_row_for_a_pane() {
        let _g = crate::config::test_state_home();
        let project = "registry-dedupe";
        let stale =
            SpawnEntry::profiled("w1:p1", "old-name", "coder", "pi", Some("stale-pin".into()));
        let current = SpawnEntry::profiled(
            "w1:p1",
            "new-name",
            "coder",
            "pi",
            Some("current-pin".into()),
        );
        save_spawn_registry(project, &[stale, current]).expect("save registry");
        let registry = load_spawn_registry(project);
        assert_eq!(registry.len(), 1, "one row per pane: {registry:?}");
        assert_eq!(registry[0].name, "new-name", "the CURRENT row wins");
        assert_eq!(
            registry[0].mail_identity.as_deref(),
            Some("current-pin"),
            "the current binding is the one a resolve must read"
        );
    }

    /// bd-722a: the starvation counter is written under the state lock.
    ///
    /// The old code wrote a FIXED temp path with no lock, so two concurrent
    /// passes interleaved their bytes into one file and the loader read the
    /// wreckage as an EMPTY map — the counter reset. The write goes through
    /// the shared lock, so a writer that cannot take it REFUSES instead of
    /// writing anyway.
    #[test]
    fn starvation_counter_is_written_under_the_state_lock() {
        let _g = crate::config::test_state_home();
        let project = "starvation-locked";
        let path = pane_starvation_file(project);
        let lock = lock_path(&path);
        if let Some(parent) = lock.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(&lock, b"another-writer").unwrap();
        let mut map = BTreeMap::new();
        map.insert("pane-1".to_string(), 1);
        let err = record_pane_starvation(project, &map)
            .expect_err("a writer that cannot take the lock must not write anyway");
        assert!(
            err.to_string().contains("locked by another writer"),
            "the refusal must name the lock: {err}"
        );
        assert!(
            !path.exists(),
            "the counter must not be written by a writer that lost the lock"
        );
        let _ = std::fs::remove_file(&lock);
    }

    /// bd-722a: the tail read is bounded — it returns the NEWEST lines and
    /// never yields a half row.
    #[test]
    fn read_tail_lines_is_bounded() {
        let dir = std::env::temp_dir().join(format!("fw-tail-{}-{}", std::process::id(), line!()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("rows.jsonl");
        let mut body = String::new();
        for i in 0..1000 {
            body.push_str(&format!("{{\"n\":{i}}}\n"));
        }
        std::fs::write(&path, body).unwrap();
        let tail = read_tail_lines(&path, 10, 1024 * 1024).expect("tail");
        assert_eq!(tail.len(), 10, "the tail is the newest lines: {tail:?}");
        assert!(
            tail.last().unwrap().contains("\"n\":999"),
            "the newest line must be last: {tail:?}"
        );
        let windowed = read_tail_lines(&path, 10, 64).expect("windowed tail");
        assert!(
            windowed
                .iter()
                .all(|l| l.starts_with('{') && l.ends_with('}')),
            "a byte-windowed tail must not yield a half row: {windowed:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// bd-0gup: the Drop of a lock must NOT remove a lock that is no longer
    /// ours.
    ///
    /// The old Drop removed the path unconditionally, so a lock that had
    /// been stolen (a stale-steal race) took the NEW owner's lock with it.
    /// The lock now carries the identity of the file it created and removes
    /// the path only while that file is still there.
    #[test]
    fn state_lock_drop_does_not_remove_a_stolen_lock() {
        let dir = std::env::temp_dir().join(format!("fw-lock-drop-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("state.json");
        let guard = StateLock::try_acquire(&path)
            .expect("acquire")
            .expect("free lock");
        let lock = lock_path(&path);
        std::fs::remove_file(&lock).unwrap();
        std::fs::write(&lock, b"someone-else").unwrap();
        drop(guard);
        assert!(
            lock.exists(),
            "the new owner's lock must survive the old owner's drop"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// bd-0gup: a writer whose lock was taken under it must REFUSE to write.
    ///
    /// The stale-steal is not atomic with the metadata read, so a lock can be
    /// removed and re-created by another writer while we hold it. The write
    /// path now verifies the lock still holds OUR token: the writer errors
    /// out (loudly) instead of clobbering the new owner's state. Before the
    /// fix the write went through and the new owner's update was lost.
    #[test]
    fn state_lock_lost_lock_refuses_to_clobber() {
        let dir = std::env::temp_dir().join(format!("fw-lock-lost-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("counter.json");
        let err = update_locked(&path, |v: &mut u64| {
            *v += 1;
            std::fs::write(lock_path(&path), b"another-owner").unwrap();
        })
        .expect_err("a writer that lost its lock must not write");
        assert!(
            err.to_string().contains("lost its lock"),
            "the refusal must name the lost lock: {err}"
        );
        assert!(
            !path.exists(),
            "the state file must not be written by a writer that lost the lock"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    mod crew_recipients_tests {
        use super::*;

        fn entry(name: &str, identity: Option<&str>) -> SpawnEntry {
            let mut e = SpawnEntry::legacy(format!("w:p-{name}"), name.to_string());
            if let Some(id) = identity {
                e.mail_identity = Some(id.to_string());
            }
            e
        }

        #[test]
        fn crew_recipients_identity_wins_sender_excluded_dedup() {
            let entries = vec![
                entry("flywheel-flywheel-oc", Some("FoggyDesert")),
                entry("flywheel-flywheel-pi", Some("NobleMoose")),
                entry("flywheel-flywheel-oc2", Some("FoggyDesert")),
                entry("legacy-no-id", None),
            ];
            let out = crew_recipients(&entries, Some("FoggyDesert"));
            assert_eq!(
                out,
                vec!["NobleMoose".to_string(), "legacy-no-id".to_string()],
                "sender excluded, dup collapsed, legacy name fallback"
            );
        }

        #[test]
        fn crew_recipients_empty_registry_is_empty() {
            assert_eq!(crew_recipients(&[], None), [] as [String; 0]);
        }
    }
    use super::*;
    use serde_json::json;

    /// bd-state-cas-fpwq, mechanism half: a held lock refuses the second writer
    /// instead of letting it load the same snapshot and rename over it.
    #[test]
    fn a_held_state_lock_refuses_the_second_writer() {
        let _g = crate::config::test_state_home();
        let project = format!("lock-{}", std::process::id());
        let file = resume_window_file(&project);
        let held = StateLock::try_acquire(&file)
            .unwrap()
            .expect("first writer takes the lock");
        assert!(
            StateLock::try_acquire(&file).unwrap().is_none(),
            "second writer must be refused"
        );
        assert!(
            record_resume(&project, "bd-lock", "pane", 1).is_err(),
            "a write under another writer's lock must fail loudly, never clobber"
        );
        assert!(
            load_resume_window(&project).is_empty(),
            "the refused writer wrote nothing: {:?}",
            load_resume_window(&project)
        );
        drop(held);
        record_resume(&project, "bd-lock", "pane", 1).unwrap();
        assert_eq!(
            load_resume_window(&project).get(&resume_key("bd-lock", "pane")),
            Some(&1),
            "the lock is released on drop"
        );
    }

    /// bd-state-cas-fpwq, call-site half: every concurrent writer's key survives.
    /// Lost-update bugs are probabilistic, so the deterministic guard above is
    /// the mechanism proof; this is the end-to-end net on the real writers.
    #[test]
    fn concurrent_state_writers_do_not_clobber() {
        let _g = crate::config::test_state_home();
        let project = format!("cas-{}", std::process::id());
        let writers: Vec<_> = (0..8)
            .map(|t| {
                let project = project.clone();
                std::thread::spawn(move || {
                    for i in 0..25 {
                        record_resume(&project, &format!("bd-thread-{t}-{i}"), "pane", 1)
                            .unwrap_or_else(|e| panic!("writer {t}.{i}: {e}"));
                    }
                })
            })
            .collect();
        for w in writers {
            w.join().unwrap();
        }
        let window = load_resume_window(&project);
        assert_eq!(
            window.len(),
            200,
            "all 200 (bead, pane) keys survive; got {}",
            window.len()
        );
    }

    /// rv23 #5: the lock wait is a WALL-CLOCK budget, not an attempt count.
    /// A holder that keeps the lock 400 ms (a loaded box: 8 writers each
    /// rewriting the file) must be waited out. The old wait was 100 polls of
    /// 2 ms, which gave up at ~200 ms and failed
    /// `concurrent_state_writers_do_not_clobber` under load.
    #[test]
    fn a_writer_waits_out_a_holder_inside_the_lock_budget() {
        let _g = crate::config::test_state_home();
        let path = resume_window_file(&format!("lockwait-{}", std::process::id()));
        let held = StateLock::try_acquire(&path).unwrap().expect("free lock");
        let release = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(400));
            drop(held);
        });
        let started = std::time::Instant::now();
        let r = update_locked::<BTreeMap<String, u64>>(&path, |m| {
            m.insert("k".into(), 1);
        });
        release.join().unwrap();
        assert!(r.is_ok(), "waited {:?}: {r:?}", started.elapsed());
        assert!(LOCK_WAIT >= Duration::from_millis(400));
    }

    /// rv23 #5: and the budget still ends: a lock that is never released
    /// (and is not stale) is refused at LOCK_WAIT, not waited on forever.
    #[test]
    fn a_writer_gives_up_at_the_lock_budget() {
        let _g = crate::config::test_state_home();
        let path = resume_window_file(&format!("lockgive-{}", std::process::id()));
        let _held = StateLock::try_acquire(&path).unwrap().expect("free lock");
        let started = std::time::Instant::now();
        let r = update_locked::<BTreeMap<String, u64>>(&path, |_| {});
        let took = started.elapsed();
        assert!(r.is_err());
        assert!(took >= LOCK_WAIT, "{took:?}");
        assert!(took < LOCK_WAIT + Duration::from_secs(1), "{took:?}");
    }

    #[test]
    fn slugify_handles_junk() {
        assert_eq!(slugify("before auth refactor"), "before-auth-refactor");
        assert_eq!(slugify("!!!"), "checkpoint");
        assert_eq!(slugify("P1 — bug hunt"), "p1-bug-hunt");
    }

    #[test]
    fn civil_from_unix_known_values() {
        assert_eq!(civil_from_unix(0), (1970, 1, 1, 0, 0, 0));
        assert_eq!(civil_from_unix(1_000_000_000), (2001, 9, 9, 1, 46, 40));
        assert_eq!(civil_from_unix(1_700_000_000), (2023, 11, 14, 22, 13, 20));
        assert_eq!(civil_from_unix(86_400), (1970, 1, 2, 0, 0, 0));
    }

    /// is1.2 edge pins: leap day 2000-02-29 (400-year rule) matches chrono.
    #[test]
    fn civil_from_unix_leap_boundary() {
        assert_eq!(civil_from_unix(951_782_400), (2000, 2, 29, 0, 0, 0));
        assert_eq!(civil_from_unix(u64::MAX), (1969, 12, 31, 23, 59, 59));
    }

    #[test]
    fn timestamps_are_iso_and_unique() {
        let iso = now_iso();
        assert!(iso.len() == 20 && iso.ends_with('Z'), "iso = {iso}");
        assert_eq!(iso.chars().nth(10), Some('T'));
        assert_ne!(compact_ts(1_700_000_000, 1), compact_ts(1_700_000_000, 2));
        assert_eq!(compact_ts(1_700_000_000, 42), "20231114-221320042");
    }

    #[test]
    fn event_kind_roundtrip() {
        let v = json!({"kind": "send", "ts": "0", "project": "t", "data": {}});
        let e: LogEntry = serde_json::from_value(v).unwrap();
        assert_eq!(e.kind, EventKind::Send);
        let v = json!({"kind": "pipeline", "ts": "0", "project": "t", "data": {}});
        let e: LogEntry = serde_json::from_value(v).unwrap();
        assert_eq!(e.kind, EventKind::Pipeline);
    }

    #[test]
    fn analytics_counts() {
        let a = Analytics {
            sends: 3,
            checkpoints: 1,
            ..Default::default()
        };
        assert_eq!(a.sends, 3);
    }

    /// 193.3: the REAL aggregation — log_event → read_log → analytics()
    /// counts kinds, by_day, first/last event, and state transitions.
    #[test]
    fn analytics_counts_real_log_entries() {
        let _g = crate::config::test_state_home();
        let project = format!("analytics-{}", std::process::id());
        let _ = std::fs::remove_file(project_log_path(&project));
        log_event(&project, EventKind::Send, json!({ "to": "a" })).unwrap();
        log_event(&project, EventKind::Send, json!({ "to": "b" })).unwrap();
        log_event(&project, EventKind::Interrupt, json!({})).unwrap();
        log_event(&project, EventKind::Checkpoint, json!({})).unwrap();
        log_event(&project, EventKind::Workflow, json!({ "workflow": "w" })).unwrap();
        log_event(&project, EventKind::Pipeline, json!({ "pipeline": "p" })).unwrap();
        log_event(&project, EventKind::Loop, json!({ "loop": "l" })).unwrap();
        log_event(&project, EventKind::State, json!({ "state": "blocked" })).unwrap();
        log_event(&project, EventKind::State, json!({ "state": "blocked" })).unwrap();
        log_event(&project, EventKind::State, json!({ "state": "respawned" })).unwrap();

        let a = analytics(&project).unwrap();
        assert_eq!(a.sends, 2);
        assert_eq!(a.interrupts, 1);
        assert_eq!(a.checkpoints, 1);
        assert_eq!(a.workflow_runs, 1);
        assert_eq!(a.pipeline_runs, 1);
        assert_eq!(a.loop_runs, 1);
        assert_eq!(a.state_transitions.get("blocked"), Some(&2));
        assert_eq!(a.state_transitions.get("respawned"), Some(&1));
        assert_eq!(a.by_day.len(), 1, "all entries land in today's bucket");
        assert_eq!(*a.by_day.values().next().unwrap(), 10);
        assert!(a.first_event.is_some(), "first event recorded");
        assert!(a.last_event.is_some(), "last event recorded");
        let t0 = chrono::DateTime::parse_from_rfc3339(a.first_event.as_deref().unwrap())
            .expect("first ts parses")
            .timestamp();
        let t1 = chrono::DateTime::parse_from_rfc3339(a.last_event.as_deref().unwrap())
            .expect("last ts parses")
            .timestamp();
        assert!(
            t1 >= t0 && t1 - t0 <= 1,
            "same-or-adjacent second: {t0} vs {t1}"
        );

        let entries = read_log(&project).unwrap();
        assert_eq!(entries.len(), 10);
        assert_eq!(entries[0].kind, EventKind::Send);
        assert_eq!(entries[9].kind, EventKind::State);
        let _ = std::fs::remove_file(project_log_path(&project));
    }

    /// 193.3: checkpoint save/list/latest round-trip on disk (functional
    /// core; the state dir is hermetic).
    #[test]
    fn checkpoints_save_list_latest_roundtrip() {
        let _g = crate::config::test_state_home();
        let project = format!("cp-{}", std::process::id());
        let dir = project_checkpoint_dir(&project);
        let _ = std::fs::remove_dir_all(&dir);
        let p1 = save_checkpoint(
            &project,
            "first snapshot",
            Some("ws-1"),
            vec![CheckpointAgent {
                name: "a".into(),
                kind: "oc".into(),
                status: AgentStatus::Idle,
                pane_id: "%1".into(),
            }],
            None,
        )
        .unwrap();
        let p2 = save_checkpoint(&project, "second snapshot", None, vec![], None).unwrap();
        assert_ne!(p1, p2, "ms-resolution names never collide");
        let list = list_checkpoints(&project).unwrap();
        assert_eq!(list.len(), 2);
        let mut msgs: Vec<&str> = list.iter().map(|c| c.message.as_str()).collect();
        msgs.sort_unstable();
        assert_eq!(msgs, vec!["first snapshot", "second snapshot"]);
        let second = list
            .iter()
            .find(|c| c.message == "second snapshot")
            .unwrap();
        assert!(second.agents.is_empty());
        let first = list.iter().find(|c| c.message == "first snapshot").unwrap();
        assert_eq!(first.workspace_id.as_deref(), Some("ws-1"));
        assert_eq!(first.agents[0].name, "a");
        assert_eq!(first.agents[0].status, AgentStatus::Idle);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod last_sent_tests {
    use super::*;

    fn rec(name: &str, hash: u64, invocation: &str, landed: bool, ambiguous: bool) -> SentRecord {
        SentRecord {
            name: name.into(),
            text_hash: hash,
            invocation: invocation.into(),
            iteration: 1,
            landed,
            ambiguous,
        }
    }

    #[test]
    fn fnv1a64_is_stable_and_distinct() {
        assert_eq!(fnv1a64("prompt A"), fnv1a64("prompt A"));
        assert_eq!(fnv1a64(""), fnv1a64(""));
        assert_eq!(fnv1a64("a"), 0xaf63dc4c8601ec8c);
        assert_ne!(fnv1a64("prompt A"), fnv1a64("prompt B"));
    }

    #[test]
    fn trim_keeps_newest_50() {
        let mut v: Vec<SentRecord> = (0..60).map(|i| rec("a", i, "inv", true, false)).collect();
        trim_last_sent(&mut v);
        assert_eq!(v.len(), 50);
        assert_eq!(v[0].text_hash, 10);
        assert_eq!(v[49].text_hash, 59);
    }

    #[test]
    fn trim_under_cap_is_noop() {
        let mut v: Vec<SentRecord> = (0..3).map(|i| rec("a", i, "inv", true, false)).collect();
        trim_last_sent(&mut v);
        assert_eq!(v.len(), 3);
    }

    #[test]
    fn load_save_roundtrip() {
        let _g = crate::config::test_state_home();
        let dir =
            std::env::temp_dir().join(format!("flywheel-lastsent-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let project = "__test_roundtrip__";
        let _ = std::fs::remove_file(last_sent_file(project));
        record_sent(project, rec("a", 1, "inv1", true, false)).unwrap();
        record_sent(project, rec("b", 2, "inv1", false, false)).unwrap();
        let v = load_last_sent(project);
        assert_eq!(v.len(), 2);
        assert_eq!(v[0].name, "a");
        assert_eq!(v[1].name, "b");
        assert!(v[0].landed);
        let _ = std::fs::remove_file(last_sent_file(project));
        let _ = std::fs::remove_file(last_sent_file(project).with_extension("json.tmp"));
        drop(dir);
    }

    /// bd-state-cas-fpwq: `last_sent` has two real writers (a loop pass and a
    /// captain `send`); neither append may be lost to the other's snapshot.
    #[test]
    fn concurrent_sent_records_do_not_clobber() {
        let _g = crate::config::test_state_home();
        let project = format!("__test_sent_cas_{}__", std::process::id());
        let writers: Vec<_> = (0..8)
            .map(|t| {
                let project = project.clone();
                std::thread::spawn(move || {
                    for i in 0..5 {
                        record_sent(
                            &project,
                            rec(&format!("agent-{t}-{i}"), 1, "inv1", true, false),
                        )
                        .unwrap_or_else(|e| panic!("writer {t}.{i}: {e}"));
                    }
                })
            })
            .collect();
        for w in writers {
            w.join().unwrap();
        }
        let records = load_last_sent(&project);
        assert_eq!(
            records.len(),
            40,
            "all 40 appends survive (cap is {LAST_SENT_CAP})"
        );
        let names: std::collections::BTreeSet<&str> =
            records.iter().map(|r| r.name.as_str()).collect();
        assert_eq!(names.len(), 40, "no duplicate or lost record");
        let _ = std::fs::remove_file(last_sent_file(&project));
    }

    #[test]
    fn load_corrupt_file_returns_empty() {
        let _g = crate::config::test_state_home();
        let project = "__test_corrupt__";
        let p = last_sent_file(project);
        let _ = std::fs::create_dir_all(p.parent().unwrap());
        std::fs::write(&p, "{not json!!").unwrap();
        assert_eq!(load_last_sent(project), [] as [SentRecord; 0]);
        let _ = std::fs::remove_file(&p);
    }

    #[test]
    fn find_last_sent_matches_name_and_hash() {
        let v = vec![
            rec("a", 11, "inv1", true, false),
            rec("b", 22, "inv1", true, false),
        ];
        assert!(find_last_sent(&v, "a", 11).is_some());
        assert!(find_last_sent(&v, "a", 22).is_none());
        assert!(find_last_sent(&v, "b", 22).is_some());
        assert!(find_last_sent(&v, "c", 11).is_none());
    }

    #[test]
    fn run_log_classifies_pending_failed_and_owner() {
        let entries = [
            LogEntry {
                ts: "2026-08-08T01:00:00Z".into(),
                kind: EventKind::Workflow,
                project: "demo".into(),
                data: serde_json::json!({ "workflow": "plan", "status": "done", "tokens": 1200 }),
            },
            LogEntry {
                ts: "2026-08-08T01:05:00Z".into(),
                kind: EventKind::Pipeline,
                project: "demo".into(),
                data: serde_json::json!({ "pipeline": "ship", "status": "awaiting_approval" }),
            },
            LogEntry {
                ts: "2026-08-08T01:10:00Z".into(),
                kind: EventKind::Loop,
                project: "demo".into(),
                data: serde_json::json!({ "loop": "nightly", "status": "failed" }),
            },
            LogEntry {
                ts: "2026-08-08T01:15:00Z".into(),
                kind: EventKind::Send,
                project: "demo".into(),
                data: serde_json::json!({ "to": "scout", "stage": "recon" }),
            },
        ];
        let runs: Vec<&LogEntry> = entries
            .iter()
            .filter(|e| {
                matches!(
                    e.kind,
                    EventKind::Workflow | EventKind::Pipeline | EventKind::Loop
                )
            })
            .collect();
        assert_eq!(runs.len(), 3, "Send is not a run");

        let pending = runs
            .iter()
            .filter(|e| {
                e.data
                    .get("status")
                    .and_then(serde_json::Value::as_str)
                    .map(|s| matches!(s, "pending" | "awaiting_approval" | "parked"))
                    .unwrap_or(false)
            })
            .count();
        assert_eq!(pending, 1, "awaiting_approval is pending");

        let failed = runs
            .iter()
            .filter(|e| {
                e.data
                    .get("status")
                    .and_then(serde_json::Value::as_str)
                    .map(|s| matches!(s, "failed" | "error"))
                    .unwrap_or(false)
            })
            .count();
        assert_eq!(failed, 1, "failed loop classified");

        let owners: Vec<&str> = runs
            .iter()
            .map(|e| {
                ["workflow", "pipeline", "loop", "agent"]
                    .iter()
                    .find_map(|k| e.data.get(*k).and_then(serde_json::Value::as_str))
                    .unwrap_or("")
            })
            .collect();
        assert_eq!(owners, vec!["plan", "ship", "nightly"]);
    }
}

/// l4s.1: per-project sidecar persistence + legacy migration tests.
///
/// These share the REAL state dir (`state_dir()` is fixed) and the migration
/// test manipulates the real legacy `loops.json`, so they are serialized by a
/// mutex and restore pre-test state.
#[cfg(test)]
mod loops_sidecar_tests {
    use super::*;
    use serde_json::json;

    fn loops_test_guard() -> crate::config::TestStateHome {
        crate::config::test_state_home()
    }

    fn test_project(tag: &str) -> String {
        format!("l4s1-{tag}-{}", std::process::id())
    }

    fn make_loop(_project: &str, ping_count: u32) -> ActiveLoop {
        let mut al = ActiveLoop::new("swarm-loop", json!({}), now_iso());
        al.escalation.insert(
            "agent-x".to_string(),
            EscalationState {
                first_blocked_ts: 1_700_000_000_000_000,
                ping_count,
                last_ping_tier: None,
                last_tail: String::new(),
            },
        );
        al
    }

    fn loops_dir_markers() -> Vec<String> {
        std::fs::read_dir(loops_file().parent().unwrap())
            .map(|rd| {
                rd.filter_map(std::result::Result::ok)
                    .map(|e| e.file_name().to_string_lossy().into_owned())
                    .filter(|n| n.starts_with("loops.json.migrated-"))
                    .collect()
            })
            .unwrap_or_default()
    }

    /// l4s.1 AC2: a legacy shared v2 `loops.json` migrates to per-project
    /// sidecars on first read; the legacy file is renamed away (recoverable)
    /// and the registry view carries the same data after migration.
    #[test]
    fn legacy_registry_migrates_to_sidecars() {
        let _g = loops_test_guard();
        let p1 = test_project("mig-a");
        let p2 = test_project("mig-b");
        let legacy = loops_file();
        let pre_legacy = std::fs::read_to_string(&legacy).ok();
        let pre_markers = loops_dir_markers();
        let mut map = BTreeMap::new();
        map.insert(p1.clone(), make_loop(&p1, 1));
        map.insert(p2.clone(), make_loop(&p2, 2));
        let body = serialize_loops_registry(&map).unwrap();
        std::fs::create_dir_all(legacy.parent().unwrap()).unwrap();
        std::fs::write(&legacy, body).unwrap();
        let (_schema, loaded) = load_loops_registry().unwrap();
        assert_eq!(
            loaded
                .get(&p1)
                .unwrap()
                .escalation
                .get("agent-x")
                .unwrap()
                .ping_count,
            1,
            "p1 survives migration"
        );
        assert_eq!(
            loaded
                .get(&p2)
                .unwrap()
                .escalation
                .get("agent-x")
                .unwrap()
                .ping_count,
            2,
            "p2 survives migration"
        );
        assert!(!legacy.exists(), "legacy shared file renamed away");
        assert!(sidecar_file(&p1).exists(), "p1 sidecar written");
        assert!(sidecar_file(&p2).exists(), "p2 sidecar written");
        let new_marker = loops_dir_markers()
            .into_iter()
            .any(|n| !pre_markers.contains(&n));
        assert!(new_marker, "loops.json.migrated-<ts> marker created");
        for p in [&p1, &p2] {
            let _ = std::fs::remove_file(sidecar_file(p));
            let _ = std::fs::remove_file(sidecar_file(p).with_extension("json.tmp"));
        }
        for n in loops_dir_markers() {
            if !pre_markers.contains(&n) {
                let _ = std::fs::remove_file(loops_file().parent().unwrap().join(&n));
            }
        }
        match pre_legacy {
            Some(bytes) => std::fs::write(&legacy, bytes).unwrap(),
            None => {
                let _ = std::fs::remove_file(&legacy);
            }
        }
    }

    /// bd-fw-loop-status-stale-hjn: an EMPTY legacy loops.json (valid object,
    /// zero entries) is deleted, not renamed — repeat migrations must not
    /// litter loops.json.migrated-* files.
    #[test]
    fn empty_legacy_registry_is_deleted_not_renamed() {
        let _g = loops_test_guard();
        let legacy = loops_file();
        let pre_legacy = std::fs::read_to_string(&legacy).ok();
        let pre_markers = loops_dir_markers();
        std::fs::create_dir_all(legacy.parent().unwrap()).unwrap();
        std::fs::write(&legacy, "{\"schema\":2}").unwrap();
        let (_schema, loaded) = load_loops_registry().unwrap();
        assert!(loaded.is_empty());
        assert!(!legacy.exists(), "empty legacy deleted, not renamed");
        assert_eq!(
            loops_dir_markers(),
            pre_markers,
            "no new .migrated-* marker for empty content"
        );
        std::fs::write(&legacy, "{not json").unwrap();
        let (_schema, loaded) = load_loops_registry().unwrap();
        assert!(loaded.is_empty());
        assert!(
            !legacy.exists(),
            "corrupt legacy still renamed away (recoverable backup)"
        );
        let new_marker = loops_dir_markers()
            .into_iter()
            .any(|n| !pre_markers.contains(&n));
        assert!(new_marker, "corrupt legacy keeps a .migrated-* marker");
        for n in loops_dir_markers() {
            if !pre_markers.contains(&n) {
                let _ = std::fs::remove_file(loops_file().parent().unwrap().join(&n));
            }
        }
        match pre_legacy {
            Some(bytes) => std::fs::write(&legacy, bytes).unwrap(),
            None => {
                let _ = std::fs::remove_file(&legacy);
            }
        }
    }

    /// bd-fw-loop-status-stale-hjn: after a real migration only the NEWEST
    /// .migrated-* backup survives — old litter is swept.
    #[test]
    fn migration_sweeps_old_backup_litter() {
        let _g = loops_test_guard();
        let p1 = test_project("sweep-a");
        let legacy = loops_file();
        let pre_legacy = std::fs::read_to_string(&legacy).ok();
        let pre_markers = loops_dir_markers();
        std::fs::create_dir_all(legacy.parent().unwrap()).unwrap();
        for ts in [1000u64, 2000, 3000] {
            std::fs::write(
                legacy.with_file_name(format!("loops.json.migrated-{ts}")),
                "old",
            )
            .unwrap();
        }
        let mut map = BTreeMap::new();
        map.insert(p1.clone(), make_loop(&p1, 3));
        std::fs::write(&legacy, serialize_loops_registry(&map).unwrap()).unwrap();
        let (_schema, loaded) = load_loops_registry().unwrap();
        assert_eq!(loaded.len(), 1, "content migrated");
        let markers = loops_dir_markers();
        assert_eq!(
            markers.len(),
            pre_markers.len() + 1,
            "litter swept: {markers:?}"
        );
        let new_markers: Vec<String> = markers
            .iter()
            .filter(|n| !pre_markers.contains(n))
            .cloned()
            .collect();
        assert_eq!(new_markers.len(), 1, "one new marker kept");
        assert!(
            !new_markers[0].contains("migrated-1000")
                && !new_markers[0].contains("migrated-2000")
                && !new_markers[0].contains("migrated-3000"),
            "seeded old litter gone: {new_markers:?}"
        );
        let _ = std::fs::remove_file(sidecar_file(&p1));
        let _ = std::fs::remove_file(sidecar_file(&p1).with_extension("json.tmp"));
        for n in loops_dir_markers() {
            if !pre_markers.contains(&n) {
                let _ = std::fs::remove_file(loops_file().parent().unwrap().join(&n));
            }
        }
        match pre_legacy {
            Some(bytes) => std::fs::write(&legacy, bytes).unwrap(),
            None => {
                let _ = std::fs::remove_file(&legacy);
            }
        }
    }

    /// l4s.1: save/load per project — writers are disjoint, readers see only
    /// their own project.
    #[test]
    fn sidecar_roundtrip_per_project() {
        let _g = loops_test_guard();
        let p1 = test_project("rt-a");
        let p2 = test_project("rt-b");
        save_active_loop(&p1, &make_loop(&p1, 7)).unwrap();
        save_active_loop(&p2, &make_loop(&p2, 9)).unwrap();
        let a1 = load_active_loop(&p1).unwrap().expect("p1");
        let a2 = load_active_loop(&p2).unwrap().expect("p2");
        assert_eq!(a1.escalation.get("agent-x").unwrap().ping_count, 7);
        assert_eq!(a2.escalation.get("agent-x").unwrap().ping_count, 9);
        assert_eq!(load_active_loop("l4s1-no-such-project").unwrap(), None);
        remove_active_loop(&p1).unwrap();
        remove_active_loop(&p2).unwrap();
    }

    /// Absolute project paths must not collapse the per-project sidecars
    /// onto <abs-path>.json — state_key slugs them; relative names pass
    /// through verbatim (existing state files keep their names).
    #[test]
    fn state_key_slugs_absolute_paths_keeps_relative() {
        assert_eq!(state_key("toron"), "toron");
        assert_eq!(state_key("verify2"), "verify2");
        let a = state_key("/var/folders/x/tmp/proj-a");
        assert!(a.starts_with("proj-a-"), "{a}");
        assert!(!a.contains('/'), "slug must be path-safe: {a}");
        let b = state_key("/var/folders/y/tmp/proj-a");
        assert_ne!(a, b, "same base, different path -> different keys");
        assert_eq!(state_key("/var/folders/x/tmp/proj-a"), a, "deterministic");
    }

    /// bd-a7j: the expected-reply registry round-trips; remove drops only
    /// the (agent, thread) pair.
    #[test]
    fn expected_reply_registry_roundtrip() {
        let _g = loops_test_guard();
        let p = test_project("exp-a");
        let mk = |agent: &str, thread: &str| ExpectedReply {
            agent: agent.to_string(),
            thread: thread.to_string(),
            head: Some(format!("q-{agent}-{thread}")),
            created_ts: now_iso(),
        };
        let entries = vec![mk("oc", "t1"), mk("oc", "t2"), mk("pi", "t1")];
        save_expected_replies(&p, &entries).unwrap();
        assert_eq!(load_expected_replies(&p), entries);
        remove_expected_reply(&p, "oc", "t1").unwrap();
        let left = load_expected_replies(&p);
        assert_eq!(left.len(), 2);
        assert!(!left.iter().any(|e| e.agent == "oc" && e.thread == "t1"));
        assert!(left.iter().any(|e| e.agent == "oc" && e.thread == "t2"));
        assert!(left.iter().any(|e| e.agent == "pi" && e.thread == "t1"));
        assert_eq!(
            load_expected_replies("l4s1-no-such-project"),
            [] as [ExpectedReply; 0]
        );
        let path = expected_reply_file(&p);
        std::fs::write(&path, "{not json").unwrap();
        assert_eq!(load_expected_replies(&p), [] as [ExpectedReply; 0]);
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(path.with_extension("json.tmp"));
    }

    /// Flag on, two asks from one agent both stay. Flag off, the second
    /// overwrites (today's collab retain).
    #[test]
    fn ask_key_keeps_two_asks_from_one_agent_when_the_flag_is_on() {
        let asks = [("CalmGate", "m1", "t1"), ("CalmGate", "m2", "t2")];
        let off = record_outstanding_asks(false, asks);
        assert_eq!(off.len(), 1);
        assert_eq!(off.get("CalmGate").map(String::as_str), Some("t2"));
        let on = record_outstanding_asks(true, asks);
        assert_eq!(on.len(), 2);
        assert_eq!(
            on.get(&ask_key("CalmGate", "m1")).map(String::as_str),
            Some("t1")
        );
        assert_eq!(
            on.get(&ask_key("CalmGate", "m2")).map(String::as_str),
            Some("t2")
        );
        assert_ne!(ask_key("CalmGate", "m1"), "CalmGate");
    }

    #[test]
    fn upsert_keeps_two_asks_from_one_agent_only_when_the_flag_is_on() {
        let mk = |head: &str, thread: &str| ExpectedReply {
            agent: "CalmGate".into(),
            thread: thread.into(),
            head: Some(head.into()),
            created_ts: "t".into(),
        };
        let mut off = Vec::new();
        upsert_expected_reply(false, &mut off, mk("m1", "t1"));
        upsert_expected_reply(false, &mut off, mk("m2", "t2"));
        assert_eq!(off.len(), 1);
        assert_eq!(off[0].head.as_deref(), Some("m2"));
        let mut on = Vec::new();
        upsert_expected_reply(true, &mut on, mk("m1", "t1"));
        upsert_expected_reply(true, &mut on, mk("m2", "t2"));
        assert_eq!(on.len(), 2);
        upsert_expected_reply(true, &mut on, mk("m1", "t-new"));
        assert_eq!(on.len(), 2);
        assert!(
            on.iter()
                .any(|e| e.head.as_deref() == Some("m1") && e.thread == "t-new")
        );
        assert!(
            on.iter()
                .any(|e| e.head.as_deref() == Some("m2") && e.thread == "t2")
        );
    }

    /// bd-fw-name-binding-loss-7rc: the spawn registry (pane_id → name)
    /// round-trips atomically and tolerates missing/corrupt files. P10.3
    /// (bd-ghcj.1): entries carry an optional PROFILE column.
    #[test]
    fn spawn_registry_roundtrip() {
        let _g = loops_test_guard();
        let p = test_project("reg-a");
        let entries = vec![
            SpawnEntry::legacy("w2A:p1", "flywheel-reg-a-oc"),
            SpawnEntry::legacy("w2A:p2", "flywheel-reg-a-pi"),
        ];
        save_spawn_registry(&p, &entries).unwrap();
        assert_eq!(load_spawn_registry(&p), entries);
        save_spawn_registry(&p, &entries[..1]).unwrap();
        assert_eq!(load_spawn_registry(&p), entries[..1]);
        assert_eq!(
            load_spawn_registry("l4s1-no-such-project"),
            [] as [SpawnEntry; 0]
        );
        let path = spawn_registry_file(&p);
        std::fs::write(&path, "{not json").unwrap();
        assert_eq!(load_spawn_registry(&p), [] as [SpawnEntry; 0]);
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(path.with_extension("json.tmp"));
    }

    /// bd-lane-a-kernel-honesty-ub2gd: a corrupt registry is a loud typed
    /// failure naming the path — never a silent empty fleet.
    #[test]
    fn corrupt_spawn_registry_fails_loud_via_strict_loader() {
        let _g = loops_test_guard();
        let p = test_project("reg-corrupt");
        let entries = vec![SpawnEntry::legacy("w2A:p1", "flywheel-reg-corrupt-oc")];
        save_spawn_registry(&p, &entries).unwrap();
        assert!(load_spawn_registry_strict(&p).is_ok());
        let path = spawn_registry_file(&p);
        std::fs::write(&path, "{not json").unwrap();
        let err = load_spawn_registry_strict(&p).unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains(&path.display().to_string()),
            "error must name the file, got {msg}"
        );
        assert!(
            matches!(err, SpawnRegistryError::Corrupt { .. }),
            "corrupt registry must be typed, got {msg}"
        );
        // The lenient read-only path degrades (with a loud stderr warning)
        // instead of silently reporting an empty fleet.
        assert_eq!(load_spawn_registry(&p), [] as [SpawnEntry; 0]);
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(path.with_extension("json.tmp"));
    }

    #[test]
    fn merge_for_mutation_matches_lenient_on_healthy() {
        let _g = loops_test_guard();
        let p = test_project("reg-merge-healthy");
        let entries = vec![SpawnEntry::legacy("w2A:p1", "flywheel-reg-merge-oc")];
        save_spawn_registry(&p, &entries).unwrap();
        let current = load_spawn_registry_strict(&p).expect("healthy strict load");
        assert_eq!(
            merge_registry_for_mutation(&p, current),
            load_spawn_registry(&p),
            "mutating doors must see identical content to read-only doors"
        );
        let path = spawn_registry_file(&p);
        let _ = std::fs::remove_file(&path);
    }

    /// bd-hc-registry-recover-ywypf: ONE key per project — duplicate pane
    /// rows collapse to one, and a scoped `<base>-<hash>` orphan folds into
    /// canonical on load (single live file after).
    #[test]
    fn registry_single_key_duplicate_collapse() {
        let _g = loops_test_guard();
        let p = test_project("reg-single-key");
        let dup = vec![
            SpawnEntry::legacy("wX:p1", "flywheel-reg-single-oc"),
            SpawnEntry::legacy("wX:p1", "flywheel-reg-single-oc"),
        ];
        save_spawn_registry(&p, &dup).unwrap();
        let loaded = load_spawn_registry(&p);
        assert_eq!(
            loaded.len(),
            1,
            "two rows for one pane must collapse to one, got {loaded:?}"
        );
        assert_eq!(loaded[0].pane_id, "wX:p1");
        // Scoped orphan (old absolute-path writer key) folds into canonical.
        let scoped_abs = project_dir_hint(&p).to_string_lossy().into_owned();
        let scoped_key = state_key(&scoped_abs);
        let canonical_key = spawn_registry_key(&p);
        if scoped_key != canonical_key {
            let scoped_path = agents_dir().join(format!("{scoped_key}.json"));
            std::fs::create_dir_all(agents_dir()).unwrap();
            let orphan = vec![SpawnEntry::legacy("wX:p9", "flywheel-reg-single-pi")];
            std::fs::write(&scoped_path, serde_json::to_string(&orphan).unwrap()).unwrap();
            let folded = load_spawn_registry(&p);
            assert!(
                folded.iter().any(|e| e.pane_id == "wX:p9"),
                "scoped orphan must fold into canonical, got {folded:?}"
            );
            assert!(
                !scoped_path.exists(),
                "fold must remove the alias — two live spellings is the defect"
            );
        }
        let _ = std::fs::remove_file(spawn_registry_file(&p));
    }

    #[test]
    fn registry_key_converges_name_and_path_of_one_dir() {
        let root = std::env::temp_dir().join(format!("fw-regkey-{}", std::process::id()));
        let proj = root.join("regsplit-proj");
        std::fs::create_dir_all(&proj).unwrap();
        let by_name = spawn_registry_key_with(&root, "regsplit-proj");
        let by_path = spawn_registry_key_with(&root, &proj.to_string_lossy());
        assert_eq!(by_name, by_path, "one dir must hash to one key");
        let nested = root.join("nested");
        std::fs::create_dir_all(nested.join("regsplit-proj")).unwrap();
        assert_ne!(
            spawn_registry_key_with(&root, &nested.join("regsplit-proj").to_string_lossy()),
            by_name,
            "distinct dirs must stay distinct"
        );
        assert_eq!(spawn_registry_key_with(&root, "no-such-dir"), "no-such-dir");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn registry_round_trip_save_under_name_load_under_path() {
        let _g = loops_test_guard();
        let root = std::env::temp_dir().join(format!("fw-regkey-rt-{}", std::process::id()));
        let abs = root.join("regsplit-rt");
        std::fs::create_dir_all(&abs).unwrap();
        let _override = set_registry_root_override(root.clone());
        let abs_str = abs.to_string_lossy().into_owned();

        let entries = vec![SpawnEntry::legacy("wR:p1", "flywheel-regsplit-oc")];
        save_spawn_registry("regsplit-rt", &entries).unwrap();
        assert_eq!(
            load_spawn_registry(&abs_str),
            entries,
            "save under NAME form -> load under PATH form returns entries"
        );

        let flipped = vec![SpawnEntry::legacy("wR:p2", "flywheel-regsplit-pi")];
        save_spawn_registry(&abs_str, &flipped).unwrap();
        assert_eq!(
            load_spawn_registry("regsplit-rt"),
            flipped,
            "save under PATH form -> load under NAME form returns entries"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// ADR-0022 D1 (bd-6setu.3): the plan is a durable object with an id minted
    /// once, and the patch log rides the same record, so a replay reads the plan
    /// instead of rebuilding it from flags.
    #[test]
    fn plan_record_mints_once_and_keeps_the_patch_log() {
        let _g = loops_test_guard();
        let root = std::env::temp_dir().join(format!("fw-plan-rec-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let _override = set_registry_root_override(root.clone());

        let plan = crate::swarm_plan::Plan::new("swarm");
        let first = record_plan("planrec", &plan).unwrap();
        assert!(first.id.starts_with("plan-"), "minted id: {}", first.id);
        assert_eq!(
            load_plan("planrec").as_ref(),
            Some(&first),
            "the resolved plan round-trips through the record"
        );

        let mut patched = first.clone();
        patched.patches.push("reviewer.harness=pi".to_string());
        save_plan("planrec", &patched).unwrap();
        let again = record_plan("planrec", &plan).unwrap();
        assert_eq!(again.id, first.id, "a re-resolve keeps the id");
        assert_eq!(
            again.patches,
            vec!["reviewer.harness=pi".to_string()],
            "and the patch events it already has"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn legacy_verbatim_file_folds_into_canonical_on_load() {
        let _g = loops_test_guard();
        let root = std::env::temp_dir().join(format!("fw-regkey-fold-{}", std::process::id()));
        let abs = root.join("regsplit-fold");
        std::fs::create_dir_all(&abs).unwrap();
        let _override = set_registry_root_override(root.clone());

        let pinned = vec![SpawnEntry::legacy("wF:p9", "flywheel-toron-oc3")];
        std::fs::create_dir_all(agents_dir()).unwrap();
        let legacy_path = agents_dir().join(format!("{}.json", state_key("regsplit-fold")));
        std::fs::write(&legacy_path, serde_json::to_string(&pinned).unwrap()).unwrap();

        let loaded = load_spawn_registry("regsplit-fold");
        assert_eq!(
            loaded, pinned,
            "no silent empty while a pinned entry exists under the other form"
        );
        assert!(
            !legacy_path.exists(),
            "fold must migrate the alias away — two live spellings is the defect"
        );
        assert_eq!(load_spawn_registry(&abs.to_string_lossy()), pinned);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// bd-eign.3 A: the project-local agent-names mirror round-trips and
    /// lives at `.flywheel/agent-names.json` inside the PROJECT dir (not the
    /// state dir) — a state-dir wipe must not lose the binding.
    #[test]
    fn agent_names_roundtrip_in_project_dir() {
        let _g = loops_test_guard();
        let dir = std::env::temp_dir().join(format!("fw-agent-names-{}", std::process::id()));
        let entries = vec![
            SpawnEntry::legacy("w2A:p1", "flywheel-reg-a-oc"),
            SpawnEntry::legacy("w2A:p2", "flywheel-reg-a-pi"),
        ];
        save_agent_names(&dir, &entries).unwrap();
        assert!(agent_names_file(&dir).ends_with(".flywheel/agent-names.json"));
        assert!(agent_names_file(&dir).starts_with(&dir));
        assert_eq!(load_agent_names(&dir), entries);
        let empty_dir =
            std::env::temp_dir().join(format!("fw-agent-names-none-{}", std::process::id()));
        assert_eq!(load_agent_names(&empty_dir), [] as [SpawnEntry; 0]);
        let _ = std::fs::remove_file(agent_names_file(&dir));
        let _ = std::fs::remove_file(dir.join(".flywheel").join("agent-names.json.tmp"));
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&empty_dir);
    }

    /// bd-enov (F12): an EMPTY state-dir registry falls back to the
    /// project-local mirror, so `--to <pin>` still resolves the panes that
    /// POST with those pins. A non-empty state registry still wins outright
    /// (the mirror never resurrects stale rows over live ones).
    #[test]
    fn load_spawn_registry_falls_back_to_project_mirror_when_empty() {
        let _g = crate::config::test_state_home();
        let root = std::env::temp_dir().join(format!("fw-f12-mirror-{}", std::process::id()));
        let proj = root.join("proj");
        std::fs::create_dir_all(&proj).unwrap();
        let key = proj.to_string_lossy().into_owned();

        let mirror = vec![
            SpawnEntry::with_mail_identity("w13:p5", "crew-x-coder", "SwiftBadger"),
            SpawnEntry::with_mail_identity("w13:p8", "crew-x-reviewer", "BrightCoast"),
        ];
        save_agent_names(&proj, &mirror).unwrap();
        assert_eq!(
            load_spawn_registry(&key),
            mirror,
            "empty state registry must fall back to the project-local mirror"
        );

        let live = vec![SpawnEntry::with_mail_identity(
            "w14:p1",
            "flywheel-proj-coder",
            "WindyGlen",
        )];
        save_spawn_registry(&key, &live).unwrap();
        assert_eq!(load_spawn_registry(&key), live);

        let _ = std::fs::remove_dir_all(&root);
    }

    /// bd-registry-profile-heal: a state row that lost its profile (the bind
    /// wrote the pin as the name) still conditions, because the project-local
    /// mirror carries the spawn-time profile for the same pane.
    #[test]
    fn load_spawn_registry_heals_a_profile_from_the_project_mirror() {
        let _g = loops_test_guard();
        let root = std::env::temp_dir().join(format!("fw-reg-heal-{}", std::process::id()));
        let abs = root.join("reg-heal");
        std::fs::create_dir_all(&abs).unwrap();
        let _override = set_registry_root_override(root.clone());
        let key = abs.to_string_lossy().into_owned();

        let state_row = SpawnEntry::with_mail_identity("w2C:p1", "TopazKnoll", "TopazKnoll");
        save_spawn_registry(&key, std::slice::from_ref(&state_row)).unwrap();
        let mirror = SpawnEntry::profiled(
            "w2C:p1",
            "flywheel-heal-pi-coder",
            "pi-coder",
            "pi",
            Some("TopazKnoll".into()),
        );
        save_agent_names(&abs, std::slice::from_ref(&mirror)).unwrap();

        let loaded = load_spawn_registry(&key);
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].name, "TopazKnoll", "the pin stays addressable");
        assert_eq!(
            loaded[0].profile.as_deref(),
            Some("pi-coder"),
            "profile filled from the project mirror"
        );
        assert_eq!(loaded[0].harness.as_deref(), Some("pi"));
        let _ = std::fs::remove_dir_all(&root);
    }

    /// bd-ghcj.1: a PROFILE column on registry entries survives a round-trip,
    /// and pre-P10.3 2-tuple files still load (tolerant Deserialize).
    #[test]
    fn spawn_registry_profile_column_roundtrip() {
        let _g = loops_test_guard();
        let p = test_project("reg-profile");
        let entries = vec![
            SpawnEntry {
                pane_id: "w2A:p1".into(),
                name: "crew-wf-planner-1".into(),
                profile: Some("planner".into()),
                harness: Some("pi".into()),
                model: None,
                model_pin: None,
                effort: None,
                mode: None,
                skills_digest: None,
                mail_identity: None,
                harness_session: None,
                skills_injected: false,
                incarnation: 0,
            },
            SpawnEntry::legacy("w2A:p2", "flywheel-reg-profile-oc"),
        ];
        save_spawn_registry(&p, &entries).unwrap();
        assert_eq!(load_spawn_registry(&p), entries);
        let legacy_path = spawn_registry_file(&p);
        let raw = std::fs::read_to_string(spawn_registry_file(&p)).unwrap();
        assert!(raw.contains("profile"), "profile column serialized: {raw}");
        assert!(
            raw.contains("harness"),
            "harness column serialized (bd-lvyi): {raw}"
        );
        assert!(
            raw.contains("skills_injected"),
            "skills_injected column serialized (bd-eign.10): {raw}"
        );
        std::fs::write(
            &legacy_path,
            r#"[{"pane_id":"w8:p1","name":"crew-wf-planner-1","profile":"planner"}]"#,
        )
        .unwrap();
        let loaded = load_spawn_registry(&p);
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].profile.as_deref(), Some("planner"));
        assert_eq!(loaded[0].harness, None, "absent column -> None");
        assert_eq!(loaded[0].mail_identity, None, "absent column -> None");
        assert_eq!(
            loaded[0].model_pin, None,
            "absent pin column -> None, never a fabricated route (P1-7)"
        );
        assert_eq!(
            loaded[0].skills_digest, None,
            "absent digest column -> None (P1-8)"
        );
        assert!(
            !loaded[0].skills_injected,
            "absent column -> false (bd-eign.10)"
        );
        std::fs::write(
            &legacy_path,
            r#"[["w9:p1","flywheel-x-oc"],["w9:p2","flywheel-x-pi"]]"#,
        )
        .unwrap();
        let loaded = load_spawn_registry(&p);
        assert_eq!(
            loaded,
            vec![
                SpawnEntry::legacy("w9:p1", "flywheel-x-oc"),
                SpawnEntry::legacy("w9:p2", "flywheel-x-pi"),
            ]
        );
        assert!(loaded.iter().all(|e| e.profile.is_none()));
        assert!(loaded.iter().all(|e| e.harness.is_none()));
        let _ = std::fs::remove_file(&legacy_path);
        let _ = std::fs::remove_file(legacy_path.with_extension("json.tmp"));
    }

    /// ADR-0013 P1-7/P1-8 (Wave C): the Muse/slot pin and the bounded skills
    /// digest round-trip, and are ABSENT (never defaulted) when the launch plan
    /// recorded none — a legacy row cannot claim a route it never launched on.
    #[test]
    fn spawn_registry_pin_and_skills_digest_columns_roundtrip() {
        let _g = loops_test_guard();
        let p = test_project("reg-digest");
        let mut e = SpawnEntry::profiled("w2B:p1", "crew-wf-planner-1", "planner", "pi", None);
        e.model_pin = Some("opencode-go/muse-spark-1.3-contributor".into());
        e.skills_digest = Some("skills-v1:0123456789ab:n=2".into());
        save_spawn_registry(&p, std::slice::from_ref(&e)).unwrap();
        let raw = std::fs::read_to_string(spawn_registry_file(&p)).unwrap();
        assert!(raw.contains("model_pin"), "pin column serialized: {raw}");
        assert!(
            raw.contains("skills_digest"),
            "digest column serialized: {raw}"
        );
        assert_eq!(load_spawn_registry(&p), vec![e], "provenance round-trips");

        let bare = SpawnEntry::profiled("w2B:p2", "crew-wf-coder-1", "coder", "pi", None);
        save_spawn_registry(&p, std::slice::from_ref(&bare)).unwrap();
        let raw = std::fs::read_to_string(spawn_registry_file(&p)).unwrap();
        assert!(!raw.contains("model_pin"), "None pin stays absent: {raw}");
        assert!(
            !raw.contains("skills_digest"),
            "None digest stays absent: {raw}"
        );
        assert_eq!(load_spawn_registry(&p), vec![bare]);
    }

    /// bd-627z.4: the MAIL IDENTITY column survives a round-trip (the
    /// deterministic pane→identity pin assign resolves through), and
    /// pre-bd-627z.4 files (no column) still load with mail_identity: None.
    #[test]
    fn spawn_registry_mail_identity_column_roundtrip() {
        let _g = loops_test_guard();
        let p = test_project("reg-mail-id");
        let entries = vec![
            SpawnEntry::with_mail_identity("w3:p1", "flywheel-reg-mail-oc2", "DustySparrow"),
            SpawnEntry::with_mail_identity("w3:p2", "flywheel-reg-mail-oc3", "RoseDune"),
        ];
        save_spawn_registry(&p, &entries).unwrap();
        assert_eq!(load_spawn_registry(&p), entries, "identity pin round-trips");

        let path = spawn_registry_file(&p);
        std::fs::write(
            &path,
            r#"[{"pane_id":"w9:p1","name":"flywheel-x-oc2","profile":"coder","harness":"pi"}]"#,
        )
        .unwrap();
        let loaded = load_spawn_registry(&p);
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].name, "flywheel-x-oc2");
        assert_eq!(loaded[0].mail_identity, None, "absent column -> None");

        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(path.with_extension("json.tmp"));
    }

    /// A pid that was reused by an unrelated process must not read as our
    /// loop. The entry carries the kernel start time for exactly this case.
    #[test]
    fn loop_pid_identity_rejects_a_reused_pid() {
        let _g = loops_test_guard();
        let p = test_project("pid-identity");
        register_loop(&p, "inv-1", false).unwrap();
        let entry = load_loop_pids().get(&p).cloned().expect("registered");
        assert!(loop_entry_alive(&entry), "own process is the live loop");
        let mut recycled = entry;
        recycled.process_start = "Thu Jan  1 00:00:00 1970".into();
        assert!(
            !loop_entry_alive(&recycled),
            "a pid whose start time changed is a different process"
        );
        unregister_loop(&p, std::process::id());
    }

    /// bd-fw-stale-loop-processes: the pid registry round-trips atomically.
    #[test]
    fn loop_pid_registry_roundtrip() {
        let _g = loops_test_guard();
        let p = test_project("pid-rt");
        let e = LoopPidEntry {
            pid: 4242,
            started_at: now_iso(),
            process_start: String::new(),
            invocation: "swarm-loop:proj:1".into(),
        };
        let mut pids = BTreeMap::new();
        pids.insert(p.clone(), e.clone());
        save_loop_pids(&pids).unwrap();
        let loaded = load_loop_pids();
        assert_eq!(loaded.get(&p), Some(&e));
        unregister_loop(&p, 9999);
        assert_eq!(
            load_loop_pids().get(&p),
            Some(&e),
            "other pid must not unregister"
        );
        unregister_loop(&p, 4242);
        assert!(!load_loop_pids().contains_key(&p));
    }

    /// bd-fw-stale-loop-processes: a dead pid entry is replaced silently by a
    /// fresh registration; a live pid entry refuses unless force.
    #[test]
    fn loop_pid_registry_live_guard() {
        let _g = loops_test_guard();
        let p = test_project("pid-live");
        assert!(register_loop(&p, "inv-1", false).unwrap().is_none());
        let registered = load_loop_pids().get(&p).unwrap().clone();
        assert_eq!(registered.pid, std::process::id());
        let prev = register_loop(&p, "inv-2", false)
            .unwrap()
            .expect("live owner");
        assert_eq!(prev.pid, std::process::id());
        unregister_loop(&p, std::process::id());

        let mut child = std::process::Command::new("sleep")
            .arg("60")
            .spawn()
            .expect("spawn sleep");
        let child_pid = child.id();
        let mut pids = load_loop_pids();
        pids.insert(
            p.clone(),
            LoopPidEntry {
                pid: child_pid,
                started_at: now_iso(),
                process_start: String::new(),
                invocation: "inv-2".into(),
            },
        );
        save_loop_pids(&pids).unwrap();
        assert!(pid_alive(child_pid), "child is the live loop");
        assert!(register_loop(&p, "inv-3", true).unwrap().is_none());
        assert!(
            !pid_alive(child_pid),
            "--force terminates the old loop process"
        );
        assert_eq!(load_loop_pids().get(&p).unwrap().invocation, "inv-3");
        let _ = child.wait();
        unregister_loop(&p, std::process::id());
    }

    /// bd-bvwf.4: a loop process verifies it STILL owns the registry entry
    /// right before starting its durable run — a newer process that took
    /// over (or a pruned/stale entry) refuses the loser.
    #[test]
    fn ensure_loop_owner_guards_takeover() {
        let _g = loops_test_guard();
        let p = test_project("pid-owner");
        register_loop(&p, "inv-1", false).unwrap();
        assert!(ensure_loop_owner(&p).is_ok(), "own entry passes");
        unregister_loop(&p, std::process::id());

        assert!(ensure_loop_owner(&p).is_err(), "no entry refuses");

        let mut child = std::process::Command::new("sleep")
            .arg("60")
            .spawn()
            .expect("spawn sleep");
        let child_pid = child.id();
        let mut pids = load_loop_pids();
        pids.insert(
            p.clone(),
            LoopPidEntry {
                pid: child_pid,
                started_at: now_iso(),
                process_start: String::new(),
                invocation: "inv-other".into(),
            },
        );
        save_loop_pids(&pids).unwrap();
        assert!(ensure_loop_owner(&p).is_err(), "foreign live owner refuses");
        unregister_loop(&p, child_pid);
        let _ = std::process::Command::new("kill")
            .args(["-KILL", &child_pid.to_string()])
            .status();
        let _ = child.wait();
    }

    /// l4s.1 AC1: 8 writers on 8 DIFFERENT projects, 50 saves each, run
    /// concurrently — every project's record survives (no lost updates).
    #[test]
    fn stress_concurrent_saves_no_lost_updates() {
        let _g = loops_test_guard();
        let n = 8usize;
        let per = 50usize;
        let projects: Vec<String> = (0..n)
            .map(|i| test_project(&format!("stress-{i}")))
            .collect();
        let mut handles = Vec::new();
        for (i, p) in projects.iter().enumerate() {
            let p = p.clone();
            handles.push(std::thread::spawn(move || {
                for k in 0..per {
                    save_active_loop(&p, &make_loop(&p, (i * 1000 + k) as u32)).unwrap();
                }
            }));
        }
        for h in handles {
            h.join().unwrap();
        }
        let (_schema, loaded) = load_loops_registry().unwrap();
        for (i, p) in projects.iter().enumerate() {
            let al = loaded
                .get(p)
                .unwrap_or_else(|| panic!("project {p} lost in concurrent saves"));
            assert_eq!(
                al.escalation.get("agent-x").unwrap().ping_count / 1000,
                i as u32,
                "project {p} carried another writer's data"
            );
        }
        for p in &projects {
            remove_active_loop(p).unwrap();
        }
    }

    /// remove_active_loop deletes the sidecar and is a no-op when absent.
    #[test]
    fn remove_active_loop_deletes_sidecar() {
        let _g = loops_test_guard();
        let p = test_project("rm");
        save_active_loop(&p, &make_loop(&p, 1)).unwrap();
        assert!(sidecar_file(&p).exists());
        remove_active_loop(&p).unwrap();
        assert!(!sidecar_file(&p).exists());
        remove_active_loop(&p).unwrap();
    }

    /// cg6.3: the xproj seen-marker dedups one message id — mark is
    /// idempotent and no line is ever duplicated.
    #[test]
    fn xproj_seen_marker_dedups() {
        let _g = loops_test_guard();
        let project = test_project("xproj");
        let id = "deadbeef-xproj-msg-1";
        let path = xproj_seen_file(&project);
        let _ = std::fs::remove_file(&path);
        assert!(!xproj_seen_contains(&project, id).unwrap());
        xproj_seen_mark(&project, id).unwrap();
        assert!(xproj_seen_contains(&project, id).unwrap());
        xproj_seen_mark(&project, id).unwrap();
        xproj_seen_mark(&project, "second-msg-2").unwrap();
        let raw = std::fs::read_to_string(&path).unwrap();
        assert_eq!(raw.lines().count(), 2, "no duplicate marker lines");
        let _ = std::fs::remove_file(&path);
    }

    /// cg6.6: a failed spawn unmarks — the request retries next iteration.
    /// Unmark removes exactly its line; missing marker/file is a no-op.
    #[test]
    fn xproj_seen_unmark_removes_only_its_line() {
        let _g = loops_test_guard();
        let project = test_project("xproj-unmark");
        let path = xproj_seen_file(&project);
        let _ = std::fs::remove_file(&path);
        xproj_seen_mark(&project, "msg-a").unwrap();
        xproj_seen_mark(&project, "msg-b").unwrap();
        xproj_seen_mark(&project, "msg-c").unwrap();

        xproj_seen_unmark(&project, "msg-b").unwrap();
        assert!(!xproj_seen_contains(&project, "msg-b").unwrap(), "unmarked");
        assert!(
            xproj_seen_contains(&project, "msg-a").unwrap(),
            "siblings kept"
        );
        assert!(
            xproj_seen_contains(&project, "msg-c").unwrap(),
            "siblings kept"
        );

        xproj_seen_unmark(&project, "msg-b").unwrap();
        xproj_seen_unmark(&project, "never-marked").unwrap();
        let _ = std::fs::remove_file(&path);
        xproj_seen_unmark(&project, "msg-a").unwrap();
    }

    /// A read failure on the registry aborts the save with an error and the
    /// on-disk state is untouched (crash > corrupt). Simulated by making the
    /// legacy path a DIRECTORY (read_to_string → EISDIR).
    #[test]
    fn unreadable_registry_aborts_save_without_clobber() {
        let _g = loops_test_guard();
        let p = test_project("unreadable");
        let legacy = loops_file();
        let pre_legacy = std::fs::read_to_string(&legacy).ok();
        let _ = std::fs::remove_file(&legacy);
        std::fs::create_dir_all(&legacy).unwrap();
        let err = save_active_loop(&p, &make_loop(&p, 3)).unwrap_err();
        assert!(
            err.to_string().contains("Is a directory")
                || err.to_string().contains("EISDIR")
                || err.to_string().contains("not a regular file")
                || !err.to_string().is_empty(),
            "save aborts: {err:#}"
        );
        assert!(legacy.is_dir(), "unreadable path left untouched");
        std::fs::remove_dir_all(&legacy).unwrap();
        if let Some(bytes) = pre_legacy {
            std::fs::write(&legacy, bytes).unwrap();
        }
        let _ = remove_active_loop(&p);
    }

    /// A missing registry saves normally — no error, no migration log (the
    /// audit eprintln only fires on GENUINE v1 content, l4s.2).
    #[test]
    fn missing_registry_saves_normally() {
        let _g = loops_test_guard();
        let p = test_project("missing");
        let legacy = loops_file();
        let pre_legacy = std::fs::read_to_string(&legacy).ok();
        let _ = std::fs::remove_file(&legacy);
        save_active_loop(&p, &make_loop(&p, 5)).unwrap();
        assert_eq!(
            load_active_loop(&p)
                .unwrap()
                .unwrap()
                .escalation
                .get("agent-x")
                .unwrap()
                .ping_count,
            5
        );
        if let Some(bytes) = pre_legacy {
            let _ = std::fs::remove_file(&legacy);
            std::fs::write(&legacy, bytes).unwrap();
        }
        let _ = remove_active_loop(&p);
    }

    /// Genuine v1 content still migrates (schema downgrade path preserved:
    /// audit message + split into sidecars).
    #[test]
    fn genuine_v1_content_migrates_with_audit() {
        let _g = loops_test_guard();
        let p = test_project("v1");
        let legacy = loops_file();
        std::fs::create_dir_all(legacy.parent().unwrap()).unwrap();
        let pre_legacy = std::fs::read_to_string(&legacy).ok();
        let pre_markers = loops_dir_markers();
        let fixture = json!({
            p.clone(): {
                "id": format!("swarm-loop:{p}:1"),
                "params": {"project": p},
                "created": "2026-08-04T00:00:00Z"
            }
        })
        .to_string();
        std::fs::write(&legacy, fixture).unwrap();
        let (_schema, loaded) = load_loops_registry().unwrap();
        assert_eq!(loaded.get(&p).unwrap().id, format!("swarm-loop:{p}:1"));
        assert!(sidecar_file(&p).exists());
        let new_marker = loops_dir_markers()
            .into_iter()
            .any(|n| !pre_markers.contains(&n));
        assert!(new_marker, "legacy renamed after v1 migration");
        let _ = std::fs::remove_file(sidecar_file(&p));
        for n in loops_dir_markers() {
            if !pre_markers.contains(&n) {
                let _ = std::fs::remove_file(loops_file().parent().unwrap().join(&n));
            }
        }
        match pre_legacy {
            Some(bytes) => std::fs::write(&legacy, bytes).unwrap(),
            None => {
                let _ = std::fs::remove_file(&legacy);
            }
        }
    }

    /// Attempts persist per project beside the resume window: record/upsert
    /// round-trips, generations accumulate under the same bead, and a
    /// missing file reads as no attempts (bookkeeping never breaks the loop).
    #[test]
    fn work_attempts_persist_per_project() {
        use crate::durable::{WorkAttempt, WorkAttemptStatus};
        let _g = crate::config::test_state_home();
        let project = format!("attempts-{}", std::process::id());
        assert!(
            load_work_attempts(&project).is_empty(),
            "missing file reads as no attempts"
        );
        let first = WorkAttempt {
            bead_id: "bd-x".to_string(),
            pane: "PaneA".to_string(),
            generation: 1,
            status: WorkAttemptStatus::Running,
            corr: Some("corr-1".to_string()),
            effect_key: None,
            updated_us: 100,
        };
        record_work_attempt(&project, &first).unwrap();
        let again = WorkAttempt {
            updated_us: 200,
            ..first.clone()
        };
        record_work_attempt(&project, &again).unwrap();
        let second = WorkAttempt {
            generation: 2,
            status: WorkAttemptStatus::Superseded,
            corr: None,
            updated_us: 300,
            ..first.clone()
        };
        record_work_attempt(&project, &second).unwrap();
        let loaded = load_work_attempts(&project);
        assert_eq!(
            loaded.len(),
            2,
            "upsert by key, generations accumulate: {loaded:?}"
        );
        let live: &WorkAttempt = loaded.iter().max_by_key(|a| a.generation).unwrap();
        assert_eq!(live.generation, 2);
        assert_eq!(live.status, WorkAttemptStatus::Superseded);
        let first_back = loaded.iter().find(|a| a.generation == 1).unwrap();
        assert_eq!(first_back.updated_us, 200, "upsert replaces the same key");
    }

    /// The loop's resume seam: the first resume opens generation 1, later
    /// resumes refresh the live generation (no bump — generations advance
    /// only on steer), and a resume after a supersede opens the next
    /// generation. The watermark key follows the live generation, so a
    /// steered replacement is fresh while a repeat send stays suppressed.
    #[test]
    fn attempt_resume_opens_and_refreshes_generations() {
        use crate::durable::WorkAttemptStatus;
        let _g = crate::config::test_state_home();
        let project = format!("attempt-resume-{}", std::process::id());
        let a1 =
            record_attempt_resume(&project, "bd-r", "PaneA", Some("corr-1"), None, 100).unwrap();
        assert_eq!((a1.generation, a1.status), (1, WorkAttemptStatus::Running));
        let a1b =
            record_attempt_resume(&project, "bd-r", "PaneA", None, Some("ek-1"), 200).unwrap();
        assert_eq!(a1b.generation, 1, "a re-send refreshes, never bumps");
        assert_eq!(a1b.updated_us, 200);
        assert_eq!(
            a1b.corr.as_deref(),
            Some("corr-1"),
            "absent corr keeps the old"
        );
        assert_eq!(a1b.effect_key.as_deref(), Some("ek-1"));
        let key1 = attempt_resume_key("bd-r", "PaneA", 1);
        assert_eq!(key1, "bd-r\u{1f}PaneA\u{1f}1");
        let live = crate::durable::live_attempt_for_bead(&load_work_attempts(&project), "bd-r")
            .unwrap()
            .clone();
        let (old, next) = crate::durable::supersede_attempt(&live, "corr-2", None, 300);
        record_work_attempt(&project, &old).unwrap();
        record_work_attempt(&project, &next).unwrap();
        let a2 = record_attempt_resume(&project, "bd-r", "PaneA", None, None, 400).unwrap();
        assert_eq!(
            a2.generation, 2,
            "resume after a supersede stays on the replacement"
        );
        assert_eq!(
            load_work_attempts(&project).len(),
            2,
            "two readable generations under one bead"
        );
    }
}

#[cfg(test)]
mod plan_base_tests {
    use super::{ensure_plan, set_registry_root_override};

    /// bd-6setu.15 L1: an id pins its base. A second ensure_plan (the retire path
    /// runs one) must keep the base the id was minted with, or two folds under
    /// one id disagree with no event saying why.
    #[test]
    fn a_second_ensure_plan_keeps_the_base() {
        let _g = crate::config::test_state_home();
        let root = std::env::temp_dir().join(format!("fw-plan-base-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let _override = set_registry_root_override(root.clone());

        let base = serde_json::json!([{"pin": "PinOne", "role": "coder"}]);
        let first = ensure_plan("l1proj", base.clone()).expect("mint");
        assert_eq!(first.base.as_ref(), Some(&base), "the mint sets the base");

        let other = serde_json::json!([{"pin": "PinTwo", "role": "reviewer"}]);
        let second = ensure_plan("l1proj", other).expect("second ensure");
        assert_eq!(second.id, first.id, "the id is minted once");
        assert_eq!(
            second.base.as_ref(),
            Some(&base),
            "a second ensure_plan rewrote the base under an existing id"
        );
        let _ = std::fs::remove_dir_all(&root);
    }
}

#[cfg(test)]
mod arrived_binding_tests {
    use super::{load_spawn_registry, record_arrived_binding, spawn_registry_file};

    fn unique_project(tag: &str) -> String {
        format!("arrive-bind-{tag}-{}", std::process::id())
    }

    /// bd-dhx1s: an arrive-bound pane lands in the spawn registry so
    /// pin-addressed delivery (crew done, send) resolves it like a spawned
    /// seat. Without the row, `swarm_targets` filters the pane out and the
    /// wake falls back to mail ("no live pane route").
    #[test]
    fn arrive_binding_adds_a_row_for_a_new_pane() {
        let _g = crate::config::test_state_home();
        let project = unique_project("new");
        record_arrived_binding(&project, "block:cap", "AmberRidge").expect("record");
        let rows = load_spawn_registry(&project);
        assert_eq!(rows.len(), 1, "one row for the arrived pane: {rows:?}");
        assert_eq!(rows[0].pane_id, "block:cap");
        assert_eq!(rows[0].mail_identity.as_deref(), Some("AmberRidge"));
        // Idempotent re-arrive: no duplicate row.
        record_arrived_binding(&project, "block:cap", "AmberRidge").expect("re-record");
        assert_eq!(
            load_spawn_registry(&project).len(),
            1,
            "a second arrive must not duplicate the row"
        );
    }

    /// A spawned row carries profile/harness data the bridge does not have;
    /// re-binding the same pane must keep it intact, never overwrite it with
    /// a bare row.
    #[test]
    fn arrive_binding_never_clobbers_a_spawned_row() {
        use super::SpawnEntry;
        let _g = crate::config::test_state_home();
        let project = unique_project("spawned");
        let mut spawned =
            SpawnEntry::with_mail_identity("block:crew", "flywheel-x-oc", "GrayBluff");
        spawned.profile = Some("coder".to_string());
        spawned.harness = Some("opencode".to_string());
        super::save_spawn_registry(&project, &[spawned.clone()]).expect("seed");
        record_arrived_binding(&project, "block:crew", "GrayBluff").expect("re-bind");
        let rows = load_spawn_registry(&project);
        assert_eq!(rows.len(), 1, "still exactly one row: {rows:?}");
        assert_eq!(rows[0], spawned, "the spawned row must survive intact");
    }

    /// A corrupt registry is a loud error and the file is left untouched —
    /// arrive must never silently replace evidence with an empty fleet.
    #[test]
    fn arrive_binding_fails_loud_on_corrupt_registry() {
        let _g = crate::config::test_state_home();
        let project = unique_project("corrupt");
        let path = spawn_registry_file(&project);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(&path, "{not json").unwrap();
        let before = std::fs::read(&path).unwrap();
        assert!(
            record_arrived_binding(&project, "block:x", "GrayBluff").is_err(),
            "a corrupt registry must fail loud"
        );
        assert_eq!(
            std::fs::read(&path).unwrap(),
            before,
            "a failed record must not touch the file"
        );
    }
}

#[cfg(test)]
mod legacy_log_shape_tests {
    use super::parse_log_line;

    /// bd-ihiqo.6: the bead verify names this test; a clean loader must have
    /// no warning path for old shapes and must skip them without output.
    #[test]
    fn malformed_log_lines_do_not_warn() {
        let old = [
            r#"{"ts":"1","kind":"already-pulled","project":"p","data":{}}"#,
            r#"{"ts":"2","project":"p","data":[]}"#,
            r#"{"ts":"3","kind":"spawn","project":"p","data":["old","shape"]}"#,
        ];
        for line in old {
            assert!(parse_log_line(line).is_none() || line.contains("\"spawn\""));
        }
        let src = crate::test_source::crate_source();
        assert!(
            !src.contains("eprintln!(\"flywheel: skipping malformed log line"),
            "the loader must not warn on old shapes"
        );
    }

    /// bd-ihiqo.2: old log shapes (a doorbell audit kind, a row with no kind,
    /// or a sequence-typed payload) must be skipped without a warning.
    #[test]
    fn old_log_shapes_are_skipped_silently() {
        let stale = [
            r#"{"ts":"1","kind":"already-pulled","project":"p","data":{}}"#,
            r#"{"ts":"2","project":"p","data":[]}"#,
            r#"{"ts":"3","kind":"spawn","project":"p","data":["old","shape"]}"#,
        ];
        let legacy = |line: &str| {
            let value: serde_json::Value = serde_json::from_str(line).unwrap();
            super::legacy_log_line(&value)
        };
        assert!(legacy(stale[0]), "audit kind is a legacy shape");
        assert!(legacy(stale[1]), "a row without a kind is a legacy shape");
        assert!(!legacy(stale[2]), "a real event is not legacy");
        assert!(
            parse_log_line(stale[0]).is_none(),
            "audit kind is not an event"
        );
        assert!(
            parse_log_line(stale[1]).is_none(),
            "a row without a kind is not an event"
        );
        assert!(
            parse_log_line(stale[2]).is_some(),
            "a real event with a legacy sequence payload still parses"
        );
        let src = crate::test_source::crate_source();
        assert!(
            !src.contains("eprintln!(\"flywheel: skipping malformed log line"),
            "the loader must not warn on old shapes"
        );
    }

    /// bd-2l90d item 2: spawn writes with the project spelling it was called
    /// with; the doorbell child is launched with --project <canonical slug>.
    /// Both must land on the SAME registry file, or the host sees no seats.
    #[test]
    fn spawn_and_doorbell_child_agree_on_the_registry_key() {
        let tmp = tempfile::tempdir().expect("temp workspace root");
        let root = tmp.path();
        let workspace = root.join("e2e-live-five-events");
        std::fs::create_dir_all(&workspace).expect("live project workspace");

        let spawn_slug = super::spawn_registry_key_with(root, "e2e-live-five-events");
        let child_project = crate::doorbell::canonical_project("e2e-live-five-events");
        let child_slug = super::spawn_registry_key_with(root, &child_project);
        assert_eq!(
            spawn_slug, child_slug,
            "slug spelling must survive --project"
        );

        let spawn_path = super::spawn_registry_key_with(root, workspace.to_str().unwrap());
        let child_path = super::spawn_registry_key_with(
            root,
            &crate::doorbell::canonical_project(workspace.to_str().unwrap()),
        );
        assert_eq!(
            spawn_path, child_path,
            "absolute spelling must canonicalise to the same key"
        );
        assert_eq!(
            spawn_path, spawn_slug,
            "both spellings address one registry file"
        );
        assert_ne!(
            spawn_slug, "e2e-live-five-events",
            "the live key is path-hashed, not bare slug"
        );
    }

    /// bd-3v182: the prompt sink must never type into a pane outside its own
    /// session, even when the per-project registry maps the pin there.
    #[test]
    fn pane_in_workspace_refuses_cross_session_panes() {
        // The exact bd-3v182 pair: AmberProbe's registry pane lives in
        // session 01a20fdb; the ringing loop serves session 01a23ffd.
        assert!(!super::pane_in_workspace(
            "block:01a20fdb-ccc3-7860-b76d-8136b11eac04",
            "session:01a23ffd-278b-754f-ba86-6c399f0c90cf",
        ));
        // Same-session panes stay routable.
        assert!(super::pane_in_workspace(
            "block:01a23ffd-4a45-73f7-a8db-cadaca012986",
            "session:01a23ffd-278b-754f-ba86-6c399f0c90cf",
        ));
        // Unknown formats carry no session to compare: fail open.
        assert!(super::pane_in_workspace(
            "pane:legacy",
            "session:01a23ffd-278b-754f-ba86-6c399f0c90cf",
        ));
    }
}
