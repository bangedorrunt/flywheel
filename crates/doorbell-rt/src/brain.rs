// governed-by: ADR-0012
//! Brain — the single writer. Owns budgets, hear, cursors, digest, stats,
//! journal, and sinks. Loop: recv → [`Host::tick`] → journal(decided)
//! → execute effects → journal(out). File I/O is local and brief; the
//! brain never awaits a sink endpoint (shed, don't block) or the network
//! (sensors fetch off-loop and deliver results as messages).

use crate::api::Stats;
use crate::file_host::should_audit_count;
use crate::host::{Effect, Host};
use crate::msg::{AskKind, AskReply, BrainMsg};
use crate::sinks::{SendOutcome, SinkManager, Undelivered};
use crate::store::FileStore;
use bbtree::unsync::{BBTreeMap as BTreeMap, BBTreeSet as BTreeSet};
use doorbell_core::{PinBudget, take_allowed_like};

/// bd-5qyt: a journal append that failed. The row carries the seq the write
/// could not take and the running count, so a lost row NAMES itself instead of
/// surfacing later as an unattributable hole in the seq stream.
pub const AUDIT_JOURNAL_WRITE_FAILED: &str = "journal_write_failed";

/// bd-jcys: the D4.2 write-ahead flush failed. The decided row is IN the
/// journal but not on disk, so the prompt it describes can reach a sink with
/// nothing durable to explain it. Delivery is NOT withheld (see
/// `Brain::flush_journal`), so this row is the only trace — it cannot be
/// silent.
pub const AUDIT_JOURNAL_SYNC_FAILED: &str = "journal_sync_failed";

/// bd-jcys: a wake-state write failed. `persist_wake` already warned on its own
/// path; the two direct `save_wake` call sites discarded the error. One helper
/// now names all three, with the same sampled-row shape as the other repeats.
pub const AUDIT_WAKE_SAVE_FAILED: &str = "wake_save_failed";

/// bd-0uzrq.20: how long a structurally unroutable pin waits between inbox
/// probes. Its rows cannot become a ring (no covered pane), so fetching it
/// every sweep is pure cost: live 2026-11-15 showed one toron round trip every
/// ~3s for the captain's pin, each returning rows nobody could route.
pub(crate) const FETCH_BACKOFF_SECS: u64 = 60;

pub struct BrainConfig {
    pub workspace: String,
    pub digest_threshold: usize,
    pub digest_interval_secs: u64,
    pub main_sink: String,
    /// Owning subscription tag for journal rows (D5; default
    /// `workspace:{ws}` until the subscription store binds in .8+).
    pub subscriber: String,
    /// Per-subscriber budget override (D5 policy evaluation).
    pub budget: crate::subscribe::Budget,
}

impl BrainConfig {
    pub fn new(workspace: impl Into<String>) -> Self {
        let workspace = workspace.into();
        let subscriber = format!("workspace:{workspace}");
        Self {
            workspace,
            digest_threshold: 10,
            digest_interval_secs: 300,
            main_sink: "hc".into(),
            subscriber,
            budget: crate::subscribe::Budget::default_530(),
        }
    }
}

/// A fetch handed to the off-loop lane that never reports back is retried
/// after this long.
const FETCH_INFLIGHT_SECS: u64 = 30;

/// The event id of a watch line, when it carries one. Local to the brain:
/// the pure core keeps the time helpers, and the id-based dedup needs both
/// halves in one place to decide "same event, or merely same second".
fn watch_line_id(line: &str) -> Option<String> {
    serde_json::from_str::<serde_json::Value>(line)
        .ok()?
        .get("id")?
        .as_str()
        .map(str::to_owned)
}

pub struct RunReport {
    pub undelivered: Vec<Undelivered>,
    pub stats: Stats,
}

/// bd-y40k: sampled liveness for the drain's straggler diagnosis. The brain
/// touches it on every select wake; the drain reads age + wake growth AT the
/// budget deadline, through a shared `Arc`. The clock is tokio's (substituted
/// under `start_paused`) and arrives as a parameter on read, so no probe path
/// samples wall time on its own.
pub struct BrainLiveness {
    epoch: tokio::time::Instant,
    last_wake_ms: std::sync::atomic::AtomicU64,
    wakes: std::sync::atomic::AtomicU64,
}

impl BrainLiveness {
    pub fn new() -> Self {
        Self {
            epoch: tokio::time::Instant::now(),
            last_wake_ms: std::sync::atomic::AtomicU64::new(0),
            wakes: std::sync::atomic::AtomicU64::new(0),
        }
    }

    /// Stamp the virtual clock and count the wake (relaxed atomics: the
    /// probe is diagnostic, never a synchronization point).
    pub fn touch(&self) {
        let ms = u64::try_from(self.epoch.elapsed().as_millis()).unwrap_or(u64::MAX);
        self.last_wake_ms
            .store(ms, std::sync::atomic::Ordering::Relaxed);
        self.wakes
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }

    /// Milliseconds since the last select wake, read at the caller's `now`.
    pub fn age_ms(&self, now: tokio::time::Instant) -> u64 {
        let elapsed = u64::try_from(now.duration_since(self.epoch).as_millis()).unwrap_or(u64::MAX);
        elapsed.saturating_sub(self.last_wake_ms.load(std::sync::atomic::Ordering::Relaxed))
    }

    pub fn wakes(&self) -> u64 {
        self.wakes.load(std::sync::atomic::Ordering::Relaxed)
    }
}

impl Default for BrainLiveness {
    fn default() -> Self {
        Self::new()
    }
}

/// No select wake for this long at the probe = the executor never scheduled
/// the task (bd-burk's live signature: silent for the whole 10s window).
pub const STARVATION_THRESHOLD_MS: u64 = 2_000;

/// bd-y40k's three-way straggler verdict: starvation wins on age (a stale
/// wake already answers "was it ever scheduled"); growth is only consulted
/// while the wake is recent, where it separates a churning backlog from a
/// task that woke once and went flat (the silent-park class).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LivenessVerdict {
    Starved { age_ms: u64 },
    Churning { age_ms: u64 },
    LostWake { age_ms: u64 },
}

impl LivenessVerdict {
    /// The straggler note renders these labels verbatim.
    pub fn describe(&self) -> String {
        match self {
            Self::Starved { age_ms } => format!(
                "starved: no select wake for {age_ms}ms (>= {STARVATION_THRESHOLD_MS}ms) — unscheduled, or a >2s dispatch (which logs its own warn)"
            ),
            Self::Churning { age_ms } => format!(
                "churning: last wake {age_ms}ms ago, wake count still growing — chewing queued work"
            ),
            Self::LostWake { age_ms } => format!(
                "lost-wake: last wake {age_ms}ms ago, count flat across the probe — parked, mid-exit-path, or mid-dispatch"
            ),
        }
    }
}

/// Pure classification (bd-y40k): age first, growth second.
pub fn classify_liveness(age_ms: u64, wakes_grew: bool) -> LivenessVerdict {
    if age_ms >= STARVATION_THRESHOLD_MS {
        LivenessVerdict::Starved { age_ms }
    } else if wakes_grew {
        LivenessVerdict::Churning { age_ms }
    } else {
        LivenessVerdict::LostWake { age_ms }
    }
}

/// `Some(next)` when the plane-S cursor moves. Same-second lines stay put
/// so a burst does not rewrite the wake file once per line.
pub(crate) fn watch_cursor_next(prev: Option<i64>, us: i64) -> Option<i64> {
    let next = prev.map(|c| c.max(us)).unwrap_or(us);
    if prev == Some(next) { None } else { Some(next) }
}

/// Fsync only to protect a prompt. A quiet watch must not `sync_data` the
/// whole journal: that stall fills the brain channel and the 5s wait drops.
pub(crate) fn watch_journal_due(pending_prompts: usize) -> bool {
    pending_prompts > 0
}

#[cfg(test)]
mod watch_batch_tests {
    use super::*;

    #[test]
    fn same_second_cursor_does_not_rewrite_and_a_prompt_syncs_now() {
        assert_eq!(watch_cursor_next(None, 5), Some(5));
        assert_eq!(watch_cursor_next(Some(5), 5), None);
        assert_eq!(watch_cursor_next(Some(5), 4), None);
        assert_eq!(watch_cursor_next(Some(5), 6), Some(6));
        assert!(!watch_journal_due(0));
        assert!(watch_journal_due(1));
    }
}

pub const LIVE_PINS_EVERY_SECS: u64 = 30;

fn live_pins_due(has_rings: bool, last_read: Option<u64>, now: u64) -> bool {
    has_rings && last_read.is_none_or(|last| now.saturating_sub(last) >= LIVE_PINS_EVERY_SECS)
}

pub struct Brain<H: Host> {
    cfg: BrainConfig,
    host: H,
    store: FileStore,
    sinks: SinkManager,
    /// Budgets cross into `doorbell_core::take_allowed_like`, which takes
    /// std's map, and are keyed by pin (tens of rows), so this stays std.
    budgets: std::collections::BTreeMap<String, PinBudget>,
    hear: HearTracker,
    /// bd-jhz8x.2: when each pin's pane entered `blocked`, and the episodes
    /// already escalated (so one blocked bead rings once, not every sweep).
    blocked_since: std::collections::BTreeMap<String, u64>,
    escalated: doorbell_core::observe::EscalateSet,
    /// Forks seen in inbox rows since the last sweep (`[fork] <bead>: <q>`).
    pending_forks: Vec<doorbell_core::observe::ObserveEscalation>,
    /// bd-jhz8x.2 arm (b): unanswered peer request-release asks.
    release_waits: doorbell_core::observe::ReleaseWaits,
    wake: doorbell_core::WakeState,
    digest: Vec<(String, String)>,
    digest_since: Option<tokio::time::Instant>,
    stats: Stats,
    claims_lost: u64,
    /// ADR-0024: claim intents refolded at construction, keyed by event id.
    /// Re-emitted through the normal gate; never bypasses A1.
    owed: BTreeMap<String, (String, String)>,
    /// Intent stamp in unix secs, from the journal row's `ts`; used by the
    /// sweep to expire stale owed wakes without rereading the journal.
    owed_at: BTreeMap<String, u64>,
    /// Fallback intents exist because the claim was lost to a foreign owner.
    /// Their replay must not depend on a marker we could never own; ordinary
    /// owed intents keep the owner check (ADR-0024).
    owed_fallback: BTreeSet<String>,
    /// Owed intents already handed to a sink worker this run, with the unix
    /// second they were queued. The sweep's replay skips them: the worker's
    /// `Delivered` receipt closes them, and a busy refusal or a parked sink
    /// hands them back. Without this the first sweep after a ring typed the
    /// same wake again, because the receipt carried no id to close it.
    inflight: BTreeMap<String, u64>,
    intent_seen: BTreeSet<String>,
    sweep_last: Option<u64>,
    live_pins_read_at: Option<u64>,
    /// Next journal seq (D4.4): resumed from the tail so rows stay
    /// monotonic per workspace across restarts.
    next_seq: u64,
    /// Deaths since the last restart that decided NOTHING (single-flight
    /// `restart_wake` suppressed them). Journaled at 1, 2, 4, 8 ... so a storm
    /// costs log2(deaths) rows instead of one per death, and the row states how
    /// many deaths it stands for. Reset on a real restart. Same shape as
    /// `dedup_high_us`: bounded sampling of a repeat, never silence.
    inert_died: u64,
    /// Journal appends that FAILED (bd-5qyt). A failed write must not consume a
    /// seq, so this is the tally of rows the journal still owes; the audit rows
    /// ride it for the row count and it names the seq that could not be written.
    journal_write_failed: u64,
    /// bd-jcys: write-ahead flushes that FAILED (see `flush_journal`). Same
    /// sampled shape as `journal_write_failed`: a repeat is a COUNT, not a row
    /// each, and the row names the context that failed to flush.
    journal_sync_failed: u64,
    /// bd-jcys: wake-state saves that FAILED (see `flush_wake`).
    wake_save_failed: u64,
    /// Sampled `watch` audit rows. One row per line filled the sidecar.
    watch_audits: u64,
    /// Consecutive unanswered expiries per pin (S3 deaf digest names
    /// subscriber + attempts; corr binds in bd-asr2.11 with receipts).
    deaf_attempts: BTreeMap<String, u32>,
    /// High-water of traced watch-dedup suppressions (bd-bpj1 F3): redelivered
    /// lines repeat identically (observed 82x per line), so only a suppression
    /// newer than every traced one earns a journal row — O(1) sampling that
    /// keeps the journal bounded while staying answerable.
    dedup_high_us: Option<i64>,
    /// Redelivery window: ids of watch lines already handled this process
    /// lifetime, in arrival order. The plane-S high-water cannot do this job
    /// (a second holds many events), and the window is what keeps the
    /// same-second case from reading as a redelivery. Bounded, because a
    /// forgotten id can only allow a duplicate ring, never hide a new one.
    watch_seen: std::collections::VecDeque<String>,
    watch_seen_set: BTreeSet<String>,
    /// Pins handed to the off-loop fetch whose `InboxFetched` has not been
    /// dispatched yet, with the unix second they were handed out.
    fetch_inflight: std::collections::BTreeMap<String, u64>,
    /// Delivery-log mail ids already fed as rung facts, per pin (bd-qcnuo).
    plugin_fed: std::collections::BTreeMap<String, BTreeSet<String>>,
    /// Fetched batches waiting for their detached cursor read to answer.
    pending_fetch: std::collections::BTreeMap<String, Vec<serde_json::Value>>,
    /// bd-adms: the last ack-SLA expiry set `toron ack-sla` reported. A corr
    /// past SLA is re-reported on EVERY scan (live: the same 89 ids every
    /// 60s, forever), so only a CHANGE is news — a steady backlog is one
    /// fact, not one row per minute.
    sla_seen: BTreeSet<String>,
    /// bd-y40k: the shared probe the drain reads at its deadline — the
    /// brain touches it on every select wake, the drain classifies
    /// starve/churn/lost-wake from age + wake growth.
    liveness: std::sync::Arc<BrainLiveness>,
    /// Side signal for [`crate::msg::BrainMsg::Died`]. `None` keeps the
    /// channel-only path (tests that enqueue Died).
    died_bell: Option<std::sync::Arc<crate::msg::DiedBell>>,
    /// bd-0uzrq.20: last time the brain probed an unroutable pin's inbox. A
    /// pin with no prompt route is fetched at most once per
    /// [`FETCH_BACKOFF_SECS`]; the entry is dropped the moment a fetch routes.
    unroutable_park: BTreeMap<String, u64>,
    /// bd-0uzrq.20: the last unroutable row set already reported per pin, so a
    /// parked pin re-probing the same rows makes one journal row, not one per
    /// backoff window.
    unroutable_reported: BTreeMap<String, u64>,
}

impl<H: Host> Brain<H> {
    /// Wire: `let (tx, rx) = mpsc::channel(BRAIN_CAP);`
    /// `let sinks = SinkManager::new(tx.clone());`
    /// `Brain::new(cfg, host, store, sinks).run(rx).await`.
    pub fn new(cfg: BrainConfig, host: H, store: FileStore, sinks: SinkManager) -> Self {
        let wake = store.load_wake(&cfg.workspace);
        let mut hear = HearTracker::default();
        hear.seed_unanswered(store.load_unanswered(&cfg.workspace));
        // A seeded ring has no pending entry, so the only way the agent's
        // own reply clears it is the pin→npub map: fill it from the host
        // index at start (an unseeded restart otherwise kept a pin that had
        // already answered unanswered forever).
        for pin in hear.unanswered_pins() {
            hear.remember_npub(&pin, host.pin_npub(&pin).as_deref());
        }
        let next_seq = store.last_seq(&cfg.workspace) + 1;
        // bd-lxwg6: the dedup set survives restarts via the escalated file —
        // the fork mail stays in the inbox, so a fresh set would re-page the
        // captain after every daemon restart. Missing/corrupt reads as empty.
        let mut escalated = doorbell_core::observe::EscalateSet::default();
        escalated.restore(store.load_escalated(&cfg.workspace));
        let fold = store.fold_workspace(&cfg.workspace);
        let mut budgets = std::collections::BTreeMap::new();
        let mut watch_seen: std::collections::VecDeque<String> = std::collections::VecDeque::new();
        let mut watch_seen_set = BTreeSet::new();
        let mut dedup_high_us: Option<i64> = None;
        for row in &fold.rows {
            let is_budget = row
                .get("executed")
                .and_then(|e| e.get("stage"))
                .and_then(|s| s.as_str())
                == Some("budget");
            if !is_budget {
                continue;
            }
            let ts = row
                .get("ts")
                .and_then(|t| t.as_str())
                .and_then(|t| doorbell_core::parse_rfc3339_micros(t).ok())
                .map(|us| (us / 1_000_000) as u64)
                .unwrap_or(0);
            let grants: Vec<String> = row
                .get("executed")
                .and_then(|e| e.get("grants"))
                .and_then(|g| g.as_array())
                .map(|a| {
                    a.iter()
                        .filter_map(|v| v.as_str().map(str::to_string))
                        .collect()
                })
                .unwrap_or_default();
            for pin in grants {
                budgets
                    .entry(pin)
                    .or_insert_with(|| {
                        PinBudget::new(cfg.budget.window_minutes, cfg.budget.max_prompts, ts)
                    })
                    .record_at(ts);
            }
        }
        for row in &fold.rows {
            let executed = row.get("executed");
            match executed
                .and_then(|e| e.get("stage"))
                .and_then(|s| s.as_str())
            {
                Some("decided") => {
                    if let Some(id) = executed
                        .and_then(|e| e.get("effect"))
                        .and_then(|f| f.get("watch_id"))
                        .and_then(|v| v.as_str())
                    {
                        if watch_seen_set.insert(id.to_string()) {
                            watch_seen.push_back(id.to_string());
                        }
                        while watch_seen.len() > 512 {
                            if let Some(old) = watch_seen.pop_front() {
                                watch_seen_set.remove(&old);
                            }
                        }
                    }
                }
                Some("dedup") => {
                    if let Some(us) = executed
                        .and_then(|e| e.get("cursor_us"))
                        .and_then(|v| v.as_i64())
                        && dedup_high_us.is_none_or(|h| us > h)
                    {
                        dedup_high_us = Some(us);
                    }
                }
                _ => {}
            }
        }
        let redelivered = count_journaled_prompts(&store, &cfg.workspace);
        let boot_secs = host.now_unix();
        let mut owed: BTreeMap<String, (String, String)> = BTreeMap::new();
        let mut owed_at: BTreeMap<String, u64> = BTreeMap::new();
        let mut owed_fallback: BTreeSet<String> = BTreeSet::new();
        let mut intent_seen: BTreeSet<String> = BTreeSet::new();
        for row in &fold.rows {
            let ex = row.get("executed");
            let stage = ex.and_then(|e| e.get("stage")).and_then(|s| s.as_str());
            match stage {
                Some("claim_intent") => {
                    let id = ex.and_then(|e| e.get("event_id")).and_then(|v| v.as_str());
                    let pin = ex.and_then(|e| e.get("pin")).and_then(|v| v.as_str());
                    let line = ex.and_then(|e| e.get("line")).and_then(|v| v.as_str());
                    if let (Some(id), Some(pin), Some(line)) = (id, pin, line) {
                        let ts = row
                            .get("ts")
                            .and_then(|t| t.as_str())
                            .and_then(|t| doorbell_core::parse_rfc3339_micros(t).ok())
                            .map(|us| (us / 1_000_000) as u64)
                            .unwrap_or(boot_secs);
                        owed.insert(id.to_string(), (pin.to_string(), line.to_string()));
                        owed_at.insert(id.to_string(), ts);
                        if ex.and_then(|e| e.get("fallback")).and_then(|v| v.as_bool())
                            == Some(true)
                        {
                            owed_fallback.insert(id.to_string());
                        }
                        intent_seen.insert(id.to_string());
                    }
                }
                Some("delivered" | "shed" | "released" | "expired") => {
                    if let Some(id) = ex.and_then(|e| e.get("event_id")).and_then(|v| v.as_str()) {
                        owed.remove(id);
                        owed_at.remove(id);
                        owed_fallback.remove(id);
                    }
                }
                _ => {}
            }
        }
        let mut this = Self {
            cfg,
            host,
            store,
            sinks,
            budgets,
            hear,
            blocked_since: std::collections::BTreeMap::new(),
            escalated,
            pending_forks: Vec::new(),
            release_waits: doorbell_core::observe::ReleaseWaits::default(),
            wake,
            digest: Vec::new(),
            digest_since: None,
            stats: Stats::default(),
            claims_lost: 0,
            owed,
            owed_at,
            owed_fallback,
            inflight: BTreeMap::new(),
            intent_seen,
            sweep_last: None,
            live_pins_read_at: None,
            next_seq,
            inert_died: 0,
            journal_write_failed: 0,
            journal_sync_failed: 0,
            wake_save_failed: 0,
            watch_audits: 0,
            deaf_attempts: BTreeMap::new(),
            dedup_high_us,
            watch_seen,
            watch_seen_set,
            fetch_inflight: std::collections::BTreeMap::new(),
            plugin_fed: std::collections::BTreeMap::new(),
            pending_fetch: std::collections::BTreeMap::new(),
            sla_seen: BTreeSet::new(),
            liveness: std::sync::Arc::new(BrainLiveness::new()),
            died_bell: None,
            unroutable_park: BTreeMap::new(),
            unroutable_reported: BTreeMap::new(),
        };
        if redelivered > 0 {
            this.journal(
                &serde_json::json!({"rt_kind": "Resume"}),
                &[],
                serde_json::json!({"stage": "resume", "redelivered": redelivered}),
                &[],
            );
        }
        this
    }

    /// bd-y40k: share ONE probe between the brain's touches and the drain's
    /// deadline read (spawn wires the same Arc into both).
    pub fn with_liveness(mut self, liveness: std::sync::Arc<BrainLiveness>) -> Self {
        self.liveness = liveness;
        self
    }

    /// Death arrives on this bell, ahead of any watch already queued.
    pub fn with_died_bell(mut self, bell: std::sync::Arc<crate::msg::DiedBell>) -> Self {
        self.died_bell = Some(bell);
        self
    }

    /// bd-y40k: the handle the drain keeps for its straggler diagnosis.
    pub fn liveness(&self) -> std::sync::Arc<BrainLiveness> {
        self.liveness.clone()
    }

    pub async fn run(self, rx: tokio::sync::mpsc::Receiver<BrainMsg>) -> RunReport {
        self.run_with_status(rx, None).await
    }

    /// bd-0uzrq.17: the same loop with a SECOND, status-only lane polled
    /// `biased` first. Live 16:16-16:19Z a PlaneStatus took 76-155s to reach
    /// the journal because it queued behind mail-bound dispatches on the one
    /// channel; the wake it should have drained waited with it. Statuses are
    /// small, idempotent and edge-triggered, so letting them overtake mail is
    /// safe in the direction that matters — a drain never clears mail the fold
    /// has not seen (`spec/doorbell/deferred_queue_lanes.spock`, `bug_drain_unreceived`).
    pub async fn run_with_status(
        mut self,
        mut rx: tokio::sync::mpsc::Receiver<BrainMsg>,
        mut status_rx: Option<tokio::sync::mpsc::Receiver<BrainMsg>>,
    ) -> RunReport {
        let mut digest_tick = tokio::time::interval(std::time::Duration::from_secs(
            self.cfg.digest_interval_secs.max(1),
        ));
        digest_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let ws = self.cfg.workspace.clone();
        let started = tokio::time::Instant::now();
        let mut dispatched = 0usize;
        let elapsed_ms = || started.elapsed().as_millis();
        let died_bell = self.died_bell.clone();
        loop {
            self.liveness.touch();
            let died = async {
                match &died_bell {
                    Some(bell) => bell.wait().await,
                    None => std::future::pending().await,
                }
            };
            tokio::select! {
                biased;
                _ = died => {
                    let label = brain_msg_label(&BrainMsg::Died);
                    dispatched += 1;
                    let ws_d = ws.clone();
                    run_dispatch_with_slow_warn(label, self.dispatch(BrainMsg::Died), move |label| {
                        eprintln!(
                            "doorbell serve: brain {ws_d} dispatch {label} still running after {}s",
                            SLOW_DISPATCH_WARN.as_secs()
                        );
                    })
                    .await;
                }
                msg = async {
                    match status_rx.as_mut() {
                        Some(r) => r.recv().await,
                        None => std::future::pending().await,
                    }
                } => {
                    // A closed status lane is not the end of the brain: the
                    // poll thread can be restarted without losing mail.
                    let Some(msg) = msg else {
                        status_rx = None;
                        continue;
                    };
                    let label = brain_msg_label(&msg);
                    dispatched += 1;
                    let ws_s = ws.clone();
                    run_dispatch_with_slow_warn(label, self.dispatch(msg), move |label| {
                        eprintln!(
                            "doorbell serve: brain {ws_s} dispatch {label} still running after {}s",
                            SLOW_DISPATCH_WARN.as_secs()
                        );
                    })
                    .await;
                }
                msg = rx.recv() => {
                    let Some(msg) = msg else { break };
                    if matches!(msg, BrainMsg::Shutdown) {
                        eprintln!(
                            "{}",
                            ExitStep::ShutdownReceived.note(&ws, dispatched, elapsed_ms())
                        );
                        break;
                    }
                    let label = brain_msg_label(&msg);
                    dispatched += 1;
                    let ws_d = ws.clone();
                    run_dispatch_with_slow_warn(label, self.dispatch(msg), move |label| {
                        eprintln!(
                            "doorbell serve: brain {ws_d} dispatch {label} still running after {}s",
                            SLOW_DISPATCH_WARN.as_secs()
                        );
                    })
                    .await;
                }
                _ = digest_tick.tick() => {
                    let ws_t = ws.clone();
                    run_dispatch_with_slow_warn(
                        "digest-flush",
                        self.maybe_flush_digest(),
                        move |label| {
                            eprintln!(
                                "doorbell serve: brain {ws_t} dispatch {label} still running after {}s",
                                SLOW_DISPATCH_WARN.as_secs()
                            );
                        },
                    )
                    .await;
                }
            }
        }
        eprintln!(
            "{}",
            ExitStep::FlushDigest.note(&ws, dispatched, elapsed_ms())
        );
        self.maybe_flush_digest().await;
        eprintln!(
            "{}",
            ExitStep::SinkShutdown.note(&ws, dispatched, elapsed_ms())
        );
        let undelivered = self.sinks.shutdown().await;
        if !undelivered.is_empty() {
            eprintln!(
                "{}",
                ExitStep::JournalUndelivered.note(&ws, dispatched, elapsed_ms())
            );
            let pins: Vec<String> = undelivered.iter().map(|u| u.pin.clone()).collect();
            self.journal(
                &serde_json::json!({"rt_kind": "Shutdown"}),
                &[],
                serde_json::json!({"stage": "drain", "undelivered": undelivered.len()}),
                &pins,
            );
        }
        eprintln!("{}", ExitStep::Complete.note(&ws, dispatched, elapsed_ms()));
        RunReport {
            undelivered,
            stats: self.stats.clone(),
        }
    }

    pub(crate) async fn dispatch(&mut self, msg: BrainMsg) {
        match msg {
            BrainMsg::Watch(line) => self.on_watch(line).await,
            BrainMsg::PlaneStatus {
                pin,
                status,
                now_us,
            } => self.on_status(pin, status, now_us).await,
            BrainMsg::Died => self.on_died().await,
            BrainMsg::Sweep { now } => self.on_sweep(now).await,
            BrainMsg::RoleBound { role, pin } => self.on_rolebound(role, pin).await,
            BrainMsg::Fact { summary } => self.on_fact(summary).await,
            BrainMsg::AckSlaTick { now } => self.on_ack_sla(now).await,
            BrainMsg::EventsAckDeadline { now_us } => {
                let effects = self.host.tick(&BrainMsg::EventsAckDeadline { now_us });
                // bd-2l90d: expiry now asks for a fresh cursor instead of
                // deciding from a synchronous cache read. Answer the journaled
                // ReadToronCursor through the same reader as the watch and idle
                // paths; the ToronCursor row decides the parked deferral.
                for answer in self.answer_cursor_reads(&effects) {
                    let BrainMsg::ToronCursor {
                        pin,
                        cursor_us,
                        cursor_ids,
                        read_at_secs,
                    } = answer
                    else {
                        continue;
                    };
                    self.on_toron_cursor(pin, cursor_us, cursor_ids, read_at_secs)
                        .await;
                }
                self.deliver(effects, "events-ack-deadline").await;
            }
            BrainMsg::Presence { pin, state } => {
                let effects = self.host.tick(&BrainMsg::Presence {
                    pin: pin.clone(),
                    state: state.clone(),
                });
                self.deliver(effects, "presence").await;
            }
            BrainMsg::PromptRefused {
                pin,
                line,
                event_id,
            } => {
                if let Some(id) = &event_id {
                    self.inflight.remove(id);
                }
                let effects = self.host.tick(&BrainMsg::PromptRefused {
                    pin: pin.clone(),
                    line: line.clone(),
                    event_id: event_id.clone(),
                });
                self.deliver(effects, "prompt-refused").await;
            }
            BrainMsg::EventsHint {
                event_id,
                pin,
                line,
                mid,
            } => {
                self.on_events(
                    &BrainMsg::EventsHint {
                        event_id,
                        pin,
                        line,
                        mid,
                    },
                    "events-hint",
                )
                .await;
            }
            BrainMsg::EventsGap { pin } => {
                self.on_events(&BrainMsg::EventsGap { pin }, "events-gap")
                    .await;
            }
            BrainMsg::ToronCursor {
                pin,
                cursor_us,
                cursor_ids,
                read_at_secs,
            } => {
                self.on_toron_cursor(pin.clone(), cursor_us, cursor_ids, read_at_secs)
                    .await;
                if let Some(rows) = self.pending_fetch.remove(&pin) {
                    self.fold_fetched(pin, rows).await;
                }
            }
            BrainMsg::InboxFetched { pin, rows } => self.on_inbox_fetched(pin, rows).await,
            BrainMsg::PluginDelivered { pin, mid } => self.on_plugin_delivered(pin, mid).await,
            BrainMsg::SlaFired { posts } => self.on_sla_fired(posts).await,
            BrainMsg::Degraded { source, reason } => {
                self.stats.degraded += 1;
                self.audit(
                    "degraded",
                    serde_json::json!({ "source": source, "reason": reason }),
                );
                self.journal(
                    &serde_json::json!({"rt_kind": "Degraded", "source": source}),
                    &[],
                    serde_json::json!({"stage": "degraded", "reason": reason}),
                    &[],
                );
                if let Some(sink) = source.strip_prefix("sink:") {
                    let now = self.host.now_unix();
                    if self.sinks.restart_sink(sink, now).await {
                        let n = self.sinks.requeue_shed_overflow(sink).await;
                        if n > 0 {
                            self.audit(
                                "sink_restarted",
                                serde_json::json!({ "sink": sink, "requeued": n }),
                            );
                        }
                    } else {
                        for u in self.sinks.drain_shed_overflow().await {
                            self.stats.sheds += 1;
                            self.audit(
                                "shed_overflow",
                                serde_json::json!({ "sink": u.sink, "pin": u.pin }),
                            );
                            self.digest_push(u.pin, u.line);
                        }
                    }
                } else {
                    for u in self.sinks.drain_shed_overflow().await {
                        self.stats.sheds += 1;
                        self.audit(
                            "shed_overflow",
                            serde_json::json!({ "sink": u.sink, "pin": u.pin }),
                        );
                        self.digest_push(u.pin, u.line);
                    }
                }
                self.maybe_flush_digest().await;
            }
            BrainMsg::Delivered { pin, event_id } => {
                if let Some(id) = event_id {
                    self.close_delivered(&id, &pin);
                }
                self.hear.note_inject(
                    &pin,
                    self.host.pin_npub(&pin).as_deref(),
                    self.host.now_unix(),
                );
                self.persist_hear();
            }
            BrainMsg::Ask { kind, reply } => {
                let _ = reply.send(match kind {
                    AskKind::Stats => AskReply::Stats(self.snapshot_stats()),
                    AskKind::Digest => {
                        let digest = std::mem::take(&mut self.digest);
                        self.digest_since = None;
                        AskReply::Digest(digest)
                    }
                });
            }
            BrainMsg::Shutdown => {}
        }
    }

    /// A toron pull-cursor answer re-enters here (bd-yc6jf): fold the parked
    /// mail by max(host cursor, toron cursor), journal the decision, then
    /// deliver. Shared by the watch hook and `dispatch` so the decision is
    /// journaled with the same value on replay either way.
    async fn on_toron_cursor(
        &mut self,
        pin: String,
        cursor_us: Option<i64>,
        cursor_ids: Vec<String>,
        read_at_secs: u64,
    ) {
        // bd-cursor-reask-dropped-15ail: an answer can itself emit a re-ask
        // (a second mail landing after the read was taken). Execute it
        // through the same reader as the watch hook — deliver only routes
        // Digest/Prompt, so dropping the effect wedged the pin behind
        // cursor_inflight forever. Bound at two rounds so a broken reader
        // cannot spin, and make the cut-off loud.
        let mut answer = Some((pin, cursor_us, cursor_ids, read_at_secs));
        let mut rounds = 0u8;
        while let Some((answer_pin, cursor_us, cursor_ids, read_at_secs)) = answer.take() {
            rounds += 1;
            let effects = self.host.tick(&BrainMsg::ToronCursor {
                pin: answer_pin.clone(),
                cursor_us,
                cursor_ids,
                read_at_secs,
            });
            self.journal(
                &serde_json::json!({"rt_kind": "ToronCursor"}),
                &effects,
                serde_json::json!({"stage": "answered"}),
                std::slice::from_ref(&answer_pin),
            );
            self.deliver(effects.clone(), "toron-cursor").await;
            answer = self
                .answer_cursor_reads(&effects)
                .into_iter()
                .find_map(|msg| match msg {
                    BrainMsg::ToronCursor {
                        pin,
                        cursor_us,
                        cursor_ids,
                        read_at_secs,
                    } => Some((pin, cursor_us, cursor_ids, read_at_secs)),
                    _ => None,
                });
            if answer.is_some() && rounds >= 2 {
                self.audit(
                    "toron-cursor-ask-dropped",
                    serde_json::json!({"pin": answer_pin, "reason": "bounded"}),
                );
                answer = None;
            }
        }
    }

    /// bd-cursor-reask: run the interpreter for every toron-cursor ask in
    /// these effects and build each answer as a ToronCursor message. The
    /// caller feeds answers to on_toron_cursor. Synchronous: reading the
    /// cursor never awaits, so answering can never recurse the dispatch
    /// loop. Used by the watch hook and by on_toron_cursor's bounded re-ask
    /// loop; a third re-ask is cut off loud, never silently dropped.
    fn answer_cursor_reads(&mut self, effects: &[Effect]) -> Vec<BrainMsg> {
        let pins: Vec<String> = effects
            .iter()
            .filter_map(|e| match e {
                Effect::ReadToronCursor { pin } => Some(pin.clone()),
                _ => None,
            })
            .collect();
        let mut answers = Vec::new();
        for pin in pins {
            if self.host.read_toron_cursor_detached(&pin) {
                continue;
            }
            let (cursor_us, cursor_ids) = self.host.read_toron_cursor(&pin);
            let read_at_secs = self.host.now_unix();
            answers.push(BrainMsg::ToronCursor {
                pin,
                cursor_us,
                cursor_ids,
                read_at_secs,
            });
        }
        answers
    }

    async fn on_watch(&mut self, line: String) {
        let id = watch_line_id(&line);
        let redelivered = id
            .as_deref()
            .is_some_and(|id| self.watch_seen_set.contains(id));
        let us = doorbell_core::watch_created_at(&line).map(|c| (c as i64) * 1_000_000);
        let history = us.is_some_and(|us| us < self.wake.plane_s_cursor_us.unwrap_or(i64::MIN));
        if redelivered || history {
            *self
                .stats
                .rings_by_class
                .entry("watch_dedup".into())
                .or_default() += 1;
            let ring_candidate = serde_json::from_str::<serde_json::Value>(&line)
                .ok()
                .and_then(|v| v.get("kind").and_then(|k| k.as_u64()))
                .is_none_or(|k| k != 20001);
            if ring_candidate {
                if let Some(us) = us
                    && self.dedup_high_us.is_none_or(|h| us > h)
                {
                    self.dedup_high_us = Some(us);
                }
                self.journal(
                    &serde_json::json!({"rt_kind": "Watch"}),
                    &[],
                    serde_json::json!({
                        "stage": "dedup",
                        "reason": if redelivered { "redelivered" } else { "history" },
                        "cursor_us": us,
                        "watch_id": id,
                    }),
                    &[],
                );
            }
            return;
        }
        if let Some(us) = us
            && let Some(next) = watch_cursor_next(self.wake.plane_s_cursor_us, us)
        {
            self.wake.plane_s_cursor_us = Some(next);
            self.flush_wake("watch-cursor");
        }
        if let Some(id) = &id {
            self.remember_watch_id(id.clone());
        }
        *self.stats.rings_by_class.entry("watch".into()).or_default() += 1;
        let effects = self.host.tick(&BrainMsg::Watch(line.clone()));
        let effects = self.claim_effects(effects);
        // bd-yc6jf: answer ring-time toron reads before any Prompt for the
        // parked candidate is delivered. The ask stays in this row (journal
        // before the provider runs); each answer re-enters through
        // on_toron_cursor so the re-tick's max(host, toron) decision is
        // journaled with the same value on replay. Fail-open: an unanswered
        // toron rings anyway and the fold audits the miss.
        for answer in self.answer_cursor_reads(&effects) {
            let BrainMsg::ToronCursor {
                pin,
                cursor_us,
                cursor_ids,
                read_at_secs,
            } = answer
            else {
                continue;
            };
            self.on_toron_cursor(pin, cursor_us, cursor_ids, read_at_secs)
                .await;
        }
        self.absorb_digests(&effects);
        let raw: Vec<(String, String)> = effects
            .iter()
            .filter_map(|e| match e {
                Effect::Prompt { pin, line, .. } => Some((pin.clone(), line.clone())),
                _ => None,
            })
            .collect();
        let now = self.host.now_unix();
        let injects = self.gated(raw.clone(), now);
        let (class, targets) = self.host.doorbell_index().map_or((None, 0), |idx| {
            (
                doorbell_core::parse_watch_ndjson(&line, idx).map(|(c, _)| format!("{c:?}")),
                doorbell_core::watch_targets(&line, idx).len(),
            )
        });
        let mut effect = serde_json::json!({
            "allowed": injects.len(), "gated": raw.len().saturating_sub(injects.len()),
            "targets": targets,
        });
        if let Some(c) = class {
            effect["class"] = serde_json::Value::String(c);
        }
        if targets > 0 && effects.is_empty() {
            effect["note"] = serde_json::Value::String(
                "targets matched but the fold returned no prompt, digest or audit".into(),
            );
        }
        if let Some(id) = id {
            effect["watch_id"] = serde_json::Value::String(id);
        }
        let pins: Vec<String> = raw.iter().map(|(p, _)| p.clone()).collect();
        self.journal(
            &serde_json::json!({"rt_kind": "Watch"}),
            &effects,
            serde_json::json!({"stage": "decided", "effect": effect}),
            &pins,
        );
        if raw.len() != injects.len() {
            self.stats.drops += (raw.len() - injects.len()) as u64;
            self.audit(
                "budget_drop",
                serde_json::json!({ "dropped": raw.len() - injects.len() }),
            );
        }
        if crate::file_host::should_audit_count(self.watch_audits as usize) {
            self.audit("watch", serde_json::json!({"n": self.watch_audits + 1}));
        }
        self.watch_audits = self.watch_audits.saturating_add(1);
        if let Some(pk) = doorbell_core::watch_pubkey(&line) {
            self.hear.note_heard_pubkey(&pk);
            self.persist_hear();
        }
        if watch_journal_due(injects.len()) {
            self.flush_journal("watch");
        }
        let ids = prompt_ids(&effects);
        let delivered = self.deliver_prompts_with_ids(injects, &ids).await;
        let woke = delivered.first().cloned();
        self.persist_wake(woke.as_deref(), "watch");
    }

    /// One events hint/gap through the same single budget gate as a watch ring
    /// (bd-l5vb2). Journal the decided effects BEFORE delivering any prompt,
    /// so a crash replays from the persisted cursor and the bus event id
    /// deduper absorbs the duplicate.
    async fn on_events(&mut self, msg: &BrainMsg, stage: &str) {
        let effects = self.host.tick(msg);
        let effects = self.claim_effects(effects);
        self.absorb_digests(&effects);
        let raw = self.prompts_of(&effects);
        let now = self.host.now_unix();
        let injects = self.gated(raw.clone(), now);
        let pins: Vec<String> = raw.iter().map(|(p, _)| p.clone()).collect();
        self.journal(
            &serde_json::json!({"rt_kind": "Events"}),
            &effects,
            serde_json::json!({
                "stage": stage,
                "allowed": injects.len(),
                "gated": raw.len().saturating_sub(injects.len()),
            }),
            &pins,
        );
        if raw.len() != injects.len() {
            self.stats.drops += (raw.len() - injects.len()) as u64;
            self.audit(
                "budget_drop",
                serde_json::json!({ "dropped": raw.len() - injects.len() }),
            );
        }
        self.flush_journal("events");
        let ids = prompt_ids(&effects);
        let delivered = self.deliver_prompts_with_ids(injects, &ids).await;
        self.persist_wake(delivered.first().map(String::as_str), "events");
    }

    async fn on_status(&mut self, pin: String, status: String, now_us: u64) {
        let from = self.host.prev_status(&pin).map(|f| f.to_ascii_lowercase());
        let effects = self.host.tick(&BrainMsg::PlaneStatus {
            pin: pin.clone(),
            status: status.clone(),
            now_us,
        });
        let effects = self.claim_effects(effects);
        // bd-ba4nl: at an idle edge the core parks mail wakes and asks for a
        // drain-time toron read. The watch hook is not on this path, so answer
        // it here through the host's reader (the fake reader in the host test,
        // the toron CLI in production). A reader with no answer leaves the
        // slot parked for the Sweep bound — fail toward delivery, never a
        // silent drop of the whole queue.
        for effect in &effects {
            let Effect::ReadToronCursor { pin } = effect else {
                continue;
            };
            if let (Some(cursor_us), cursor_ids) = self.host.read_toron_cursor(pin) {
                let read_at_secs = self.host.now_unix();
                self.on_toron_cursor(pin.clone(), Some(cursor_us), cursor_ids, read_at_secs)
                    .await;
            }
        }
        self.absorb_digests(&effects);
        let raw = self.prompts_of(&effects);
        let now = self.host.now_unix();
        let injects = self.gated(raw.clone(), now);
        self.journal(
            &serde_json::json!({
                "rt_kind": "PlaneStatus", "pin": pin, "status": status.as_str()
            }),
            &effects,
            serde_json::json!({"stage": "drain"}),
            &raw.iter().map(|(p, _)| p.clone()).collect::<Vec<_>>(),
        );
        self.flush_journal("status");
        let ids = prompt_ids(&effects);
        let delivered = self.deliver_prompts_with_ids(injects, &ids).await;
        let s = status.to_ascii_lowercase();
        // bd-jhz8x.2 arm (a): the clock starts when the pane ENTERS blocked and
        // is cleared the moment it leaves — a flapping pane never accumulates.
        if s == "blocked" {
            self.blocked_since
                .entry(pin.clone())
                .or_insert_with(|| self.host.now_unix());
        } else {
            self.blocked_since.remove(&pin);
        }
        let transitioned = match from.as_deref() {
            Some(f) => f != s.as_str(),
            None => true,
        };
        let observed =
            transitioned && matches!(s.as_str(), "working" | "idle" | "done" | "blocked");
        let woke = if observed {
            Some(pin.clone())
        } else {
            delivered.first().cloned()
        };
        self.persist_wake(woke.as_deref(), "status");
    }

    async fn on_died(&mut self) {
        let effects = self.host.tick(&BrainMsg::Died);
        let restarted = self.host.restart_wake();
        let decided: Vec<Effect> = if restarted {
            effects
        } else {
            effects
                .into_iter()
                .filter(|effect| !matches!(effect, Effect::RestartWatch))
                .collect()
        };
        if !restarted {
            self.inert_died += 1;
        }
        let quiet = !restarted && !self.inert_died.is_power_of_two();
        if !quiet {
            let mut executed = serde_json::json!({"stage": "executed", "restarted": restarted});
            if !restarted {
                executed["coalesced_deaths"] = serde_json::json!(self.inert_died);
            }
            self.journal(
                &serde_json::json!({"rt_kind": "Died"}),
                &decided,
                executed,
                &[],
            );
        }
        if restarted {
            self.inert_died = 0;
        }
        let _ = self
            .hear
            .expire(self.host.now_unix(), doorbell_core::UNANSWERED_SECS);
        self.persist_hear();
    }

    async fn on_rolebound(&mut self, role: String, pin: String) {
        let effects = self.host.tick(&BrainMsg::RoleBound {
            role: role.clone(),
            pin: pin.clone(),
        });
        self.journal(
            &serde_json::json!({"rt_kind": "RoleBound", "role": role}),
            &effects,
            serde_json::json!({"stage": "role_bound_live", "role": role, "pin": pin}),
            std::slice::from_ref(&pin),
        );
        self.deliver(effects, "role_bound").await;
    }

    async fn on_fact(&mut self, summary: String) {
        let effects = self.host.tick(&BrainMsg::Fact {
            summary: summary.clone(),
        });
        self.journal(
            &serde_json::json!({"rt_kind": "Fact"}),
            &effects,
            serde_json::json!({"stage": "fact_live", "summary": summary}),
            &self.pins_of(&effects),
        );
        self.deliver(effects, "fact").await;
    }
    async fn on_sweep(&mut self, now: u64) {
        self.replay_owed().await;
        for (role, pin) in self.host.drain_role_bounds() {
            self.on_rolebound(role, pin).await;
        }
        for summary in self.host.drain_facts() {
            self.on_fact(summary).await;
        }
        for (pin, state) in self.host.sweep_maintenance() {
            let effects = self.host.tick(&BrainMsg::Presence {
                pin: pin.clone(),
                state: state.clone(),
            });
            self.deliver(effects, "presence").await;
            self.hear.note_heard_pin(&pin);
        }
        // bd-nh0hz: the sweep tick journals its own timing on every decision
        // row, so a post-mortem can tell a stalled decision loop (large
        // sweep_lag_s) from a fast-but-undecided one, and price the fetch.
        let sweep_lag_s = self
            .sweep_last
            .map(|last| now.saturating_sub(last))
            .unwrap_or(0);
        self.sweep_last = Some(now);
        let effects = self.host.tick(&BrainMsg::Sweep { now });
        self.host.sweep_wake_rungs(now);
        let (fetch_targets, fetch_latency_ms) =
            if effects.iter().any(|e| matches!(e, Effect::FetchInbox)) {
                let targets = self.fetch_targets(now);
                let count = targets.len();
                let started = tokio::time::Instant::now();
                let inline = self.host.fetch_inbox_detached(targets);
                for (pin, rows) in inline {
                    self.on_inbox_fetched(pin, rows).await;
                }
                (
                    count,
                    u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
                )
            } else {
                (0, 0)
            };
        if is_decision(&effects) {
            self.journal(
                &serde_json::json!({"rt_kind": "Sweep"}),
                &effects,
                serde_json::json!({
                    "stage": "sweep",
                    "sweep_lag_s": sweep_lag_s,
                    "fetch_latency_ms": fetch_latency_ms,
                    "fetch_targets": fetch_targets,
                }),
                &[],
            );
        }
        let _ = self.store.touch_sweep(&self.cfg.workspace, now);
        self.deliver(effects.clone(), "sweep").await;
        // bd-doorbell-read-fallback-cnwtr: journal Sweep before asking toron for
        // a fresh cursor read, then feed answers back into on_toron_cursor.
        for answer in self.answer_cursor_reads(&effects) {
            let BrainMsg::ToronCursor {
                pin,
                cursor_us,
                cursor_ids,
                read_at_secs,
            } = answer
            else {
                continue;
            };
            self.on_toron_cursor(pin, cursor_us, cursor_ids, read_at_secs)
                .await;
        }
        for pin in self.hear.expire(now, doorbell_core::UNANSWERED_SECS) {
            *self.deaf_attempts.entry(pin).or_insert(0) += 1;
        }
        // A pin with no pane cannot hear: resolve its ring instead of letting
        // it age into a permanent conflict (bd-3vkpe). Only an authoritative
        // live set may drop a ring; a host that cannot tell keeps them all.
        let resolved = if live_pins_due(self.hear.has_rings(), self.live_pins_read_at, now) {
            self.live_pins_read_at = Some(now);
            match self.host.live_pins() {
                Some(live) => self.hear.retain_live(&live),
                None => Vec::new(),
            }
        } else {
            Vec::new()
        };
        for pin in resolved {
            self.deaf_attempts.remove(&pin);
            self.journal(
                &serde_json::json!({"rt_kind": "RingResolved"}),
                &[],
                serde_json::json!({"stage": "ring_resolved", "pin": pin, "why": "no pane, nothing to ring"}),
                std::slice::from_ref(&pin),
            );
        }
        self.emit_observe_escalations(now).await;
        let unanswered = self.hear.unanswered_pins();
        self.deaf_attempts.retain(|pin, _| unanswered.contains(pin));
        // Post-start hear-map gap: the host index learns npubs after
        // `Brain::new` (the registry refresh lands in `sweep_maintenance`
        // above), so a seeded unanswered pin's map entry stays empty until a
        // sweep refreshes it — without this its late reply never clears it.
        // Bounded to unanswered pins (no registry-wide scan); the
        // `persist_hear` below already fires every sweep, so no write is added.
        for pin in unanswered {
            self.hear
                .remember_npub(&pin, self.host.pin_npub(&pin).as_deref());
        }
        self.persist_hear();
    }

    /// bd-jhz8x.2 (ADR-0021 D4.5): the observe arms, in the engine. One line per
    /// (kind, subject) EPISODE, addressed to the captain. A host that cannot
    /// name the captain gets a journaled audit instead — never a silent drop.
    async fn emit_observe_escalations(&mut self, now: u64) {
        use doorbell_core::observe::{BLOCKED_AFTER_SECS, ObserveEscalation};

        let mut escalations: Vec<ObserveEscalation> = Vec::new();
        let mut blocked: Vec<(&String, u64)> = self
            .blocked_since
            .iter()
            .map(|(pin, since)| (pin, now.saturating_sub(*since)))
            .filter(|(_, age)| *age >= BLOCKED_AFTER_SECS)
            .collect();
        blocked.sort();
        for (pin, age) in blocked {
            escalations.push(ObserveEscalation::blocked_bead(
                pin,
                pin,
                age,
                "unblock a blocked pane earlier: split the step, or mark the fork before it blocks",
            ));
        }
        escalations.append(&mut self.pending_forks);
        escalations.extend(self.release_waits.expired(now));

        let fresh = self
            .escalated
            .new_since(&escalations)
            .into_iter()
            .cloned()
            .collect::<Vec<_>>();
        // bd-lxwg6: persist the dedup set whenever it changes (new episode
        // or a cleared one). A restart between sweeps must not re-page an
        // open episode. A failed write warns loud; the sweep already rang,
        // so delivery degrades to at-most-once-per-restart, never silence.
        if self.escalated.take_dirty()
            && let Err(e) = self
                .store
                .save_escalated(&self.cfg.workspace, &self.escalated.snapshot())
        {
            eprintln!("observe escalated set not persisted: {e}");
        }
        if fresh.is_empty() {
            return;
        }
        let captain = self.host.captain_pin();
        let mut effects = Vec::new();
        for escalation in &fresh {
            let line = escalation.line();
            match &captain {
                Some(pin) => effects.push(Effect::Prompt {
                    event_id: doorbell_core::watch_id(&line),
                    pin: pin.clone(),
                    line,
                }),
                None => effects.push(Effect::Audit {
                    kind: "observe-escalation".into(),
                    pin: escalation.subject.clone(),
                    detail: serde_json::json!({
                        "reason": "no captain bound for this project",
                        "line": line,
                    }),
                }),
            }
        }
        self.journal(
            &serde_json::json!({"rt_kind": "Observe"}),
            &effects,
            serde_json::json!({"stage": "escalate", "count": fresh.len()}),
            &fresh.iter().map(|e| e.subject.clone()).collect::<Vec<_>>(),
        );
        self.deliver(effects, "observe").await;
    }

    async fn on_inbox_fetched(&mut self, pin: String, rows: Vec<serde_json::Value>) {
        self.fetch_inflight.remove(&pin);
        // brief AmberGorge-1796301091737137: gate the fold on the same pull
        // cursor toron next uses (peek semantics). A fetched mail the seat
        // already pulled has read_ts null — toron next moves only the cursor
        // — so deciding on a stale cached cursor (or the row's read flag)
        // rings with nothing to pull. Refresh first; the answer is journaled
        // as a toron-cursor row, so `why` can see what the fold decided on.
        // Skipped when there is nothing to decide.
        if !rows.is_empty() {
            if self.host.read_toron_cursor_detached(&pin) {
                self.pending_fetch.insert(pin, rows);
                return;
            }
            let (cursor_us, cursor_ids) = self.host.read_toron_cursor(&pin);
            let read_at_secs = self.host.now_unix();
            self.on_toron_cursor(pin.clone(), cursor_us, cursor_ids, read_at_secs)
                .await;
        }
        self.fold_fetched(pin, rows).await;
    }

    /// The fold of one fetched batch, after its cursor read has been answered.
    async fn fold_fetched(&mut self, pin: String, rows: Vec<serde_json::Value>) {
        // bd-jhz8x.2 arm (c): an explicit fork is a mail SUBJECT of
        // `[fork] <bead>: <question>`. Parks until the next sweep so the
        // episode rule and the captain address live in one place.
        for row in &rows {
            let Some(subject) = row.get("subject").and_then(serde_json::Value::as_str) else {
                continue;
            };
            if let Some((bead, question)) = doorbell_core::observe::fork_subject(subject) {
                self.pending_forks
                    .push(doorbell_core::observe::ObserveEscalation::fork(
                        bead, question,
                    ));
            }
        }
        // Arm (b): asks this pin holds, and answers to its own asks (a
        // release-response lands in the REQUESTER's inbox, so the fetch pin is
        // the requester the answer clears).
        for row in &rows {
            if let Some(wait) = doorbell_core::observe::release_request(row, &pin) {
                self.release_waits.note_request(wait);
            } else if let Some(path) = doorbell_core::observe::release_answer(row) {
                self.release_waits.note_answered(&path, &pin);
            }
        }
        let fetched = !rows.is_empty();
        let refs: Vec<&serde_json::Value> = rows.iter().collect();
        let hw = doorbell_core::inbox_high_water_from_values(refs.clone());
        // A wake row must not be consumed while it cannot be routed: the
        // queued line lives only in the fold's model, and a host restart
        // would lose it after the cursor moved past it. Advance the cursor
        // only when the fetch carried no wake rows, or when the fold
        // actually decided (Prompt/Digest). A stuck pin re-fetches until it
        // becomes injectable — bounded, and no mail is eaten silently.
        let wake_rows = refs
            .iter()
            .filter(|r| doorbell_core::parse_inbox_item(r).is_some())
            .count();
        let rows_digest = inbox_rows_digest(&rows);
        let effects = self.host.tick(&BrainMsg::InboxFetched {
            pin: pin.clone(),
            rows,
        });
        let decided = effects
            .iter()
            .any(|e| matches!(e, Effect::Prompt { .. } | Effect::Digest { .. }));
        // A queued wake is HELD by the fold (drained on the next idle
        // status): that is a decision, and holding the cursor here made the
        // sweep re-fetch the same rows every few seconds (observed live as a
        // 3s toron-CLI hot loop). Advance once the line is queued.
        let queued = effects
            .iter()
            .any(|e| matches!(e, Effect::Audit { kind, .. } if kind == "queued"));
        // bd-0uzrq.20: rows that produced neither a ring nor a queue entry can
        // never become one — no later sweep decides them. For a pin with no
        // prompt route (the captain: a subscriber with no covered pane) that
        // used to hold the cursor, so every Sweep refetched the same rows: one
        // toron round trip every ~3s, forever. Report the row set ONCE and park
        // the pin; the park is what bounds the probes. A routable pin keeps the
        // old hold — its wake may still become deliverable.
        let mut effects = effects;
        let stuck = wake_rows > 0 && !decided && !queued;
        let unroutable = stuck && !self.host.has_route(&pin);
        if unroutable && self.unroutable_reported.get(&pin) != Some(&rows_digest) {
            self.unroutable_reported.insert(pin.clone(), rows_digest);
            effects.push(Effect::Audit {
                kind: "unroutable".into(),
                pin: pin.clone(),
                detail: serde_json::json!({
                    "reason": "no prompt route; rows stay unread in the mailbox",
                    "rows": wake_rows,
                    "backoff_secs": FETCH_BACKOFF_SECS,
                }),
            });
        }
        // Rows the fold settled for good (already rung under one of their
        // ids, or already pulled by the seat) can never ring again. Holding
        // the cursor on them re-fetched the same rows on every sweep, about
        // once a second per pin, each with a toron cursor read and an
        // already_rung audit (seen live as a 14-lines-a-second log).
        let settled = rows_all_settled(&effects, wake_rows);
        if let Some(hw) = hw
            && (wake_rows == 0 || decided || queued || unroutable || settled)
        {
            self.wake.since_by_pin.insert(pin.clone(), hw);
            self.flush_wake("inbox-cursor");
        }
        if decided || queued {
            self.unroutable_park.remove(&pin);
            self.unroutable_reported.remove(&pin);
        }
        let pin_for_feed = pin.clone();
        if fetched || is_decision(&effects) {
            self.journal(
                &serde_json::json!({"rt_kind": "InboxFetched", "pin": pin}),
                &effects,
                serde_json::json!({"stage": "executed"}),
                &[pin],
            );
        }
        self.deliver(effects, "inbox").await;
        self.feed_plugin_deliveries(&pin_for_feed).await;
    }

    /// bd-qcnuo: feed each new plugin delivery-log id for this pin as a
    /// rung fact keyed by mail id, whether or not the unread fetch still
    /// shows the mail. Deduped per pin for the life of the brain.
    async fn feed_plugin_deliveries(&mut self, pin: &str) {
        let mut fresh = Vec::new();
        {
            let fed = self.plugin_fed.entry(pin.to_string()).or_default();
            for mid in self.host.plugin_deliveries(pin) {
                if fed.insert(mid.clone()) {
                    fresh.push(mid);
                }
            }
        }
        for mid in fresh {
            self.on_plugin_delivered(pin.to_string(), mid).await;
        }
    }

    async fn on_plugin_delivered(&mut self, pin: String, mid: String) {
        let effects = self.host.tick(&BrainMsg::PluginDelivered {
            pin: pin.clone(),
            mid: mid.clone(),
        });
        self.journal(
            &serde_json::json!({"rt_kind": "PluginDelivered", "pin": pin, "mid": mid}),
            &effects,
            serde_json::json!({"stage": "executed"}),
            &[pin],
        );
        self.deliver(effects, "plugin-delivered").await;
    }

    fn fetch_targets(&mut self, now_unix: u64) -> Vec<(String, String)> {
        let floor = doorbell_core::redelivery_floor_rfc3339(now_unix);
        let mut targets = Vec::new();
        for pin in self.host.pins() {
            if !self.host.has_route(&pin) {
                let due = self
                    .unroutable_park
                    .get(&pin)
                    .is_none_or(|at| now_unix.saturating_sub(*at) >= FETCH_BACKOFF_SECS);
                if !due {
                    continue;
                }
                // Hand out the probe and start the next window now, so an
                // empty probe (the common case once the cursor has advanced)
                // cannot put this pin back on the every-sweep path.
                self.unroutable_park.insert(pin.clone(), now_unix);
            }
            if self
                .fetch_inflight
                .get(&pin)
                .is_some_and(|at| now_unix.saturating_sub(*at) < FETCH_INFLIGHT_SECS)
            {
                continue;
            }
            let pin_since = self
                .wake
                .since_by_pin
                .get(&pin)
                .cloned()
                .unwrap_or_else(|| floor.clone());
            self.fetch_inflight.insert(pin.clone(), now_unix);
            targets.push((pin, pin_since));
        }
        targets
    }

    async fn on_ack_sla(&mut self, now: u64) {
        let effects = self.host.tick(&BrainMsg::AckSlaTick { now });
        let scan = effects.iter().any(|e| matches!(e, Effect::CheckAckSla));
        self.journal(
            &serde_json::json!({"rt_kind": "AckSlaTick"}),
            &effects,
            serde_json::json!({"stage": "executed", "scanned": scan}),
            &[],
        );
        if scan {
            let posts = self.host.scan_ack_sla_detached();
            self.on_sla_fired(posts).await;
        }
        if effects.iter().any(|e| matches!(e, Effect::FetchInbox)) {
            let targets = self.fetch_targets(now);
            let inline = self.host.fetch_inbox_detached(targets);
            for (pin, rows) in inline {
                self.on_inbox_fetched(pin, rows).await;
            }
        }
        self.deliver(effects, "acksla").await;
    }
    async fn on_sla_fired(&mut self, posts: Vec<String>) {
        let current: BTreeSet<String> = posts.iter().cloned().collect();
        if current == self.sla_seen {
            return;
        }
        let cleared = self.sla_seen.len();
        self.sla_seen = current;
        if posts.is_empty() {
            if cleared > 0 {
                self.audit("ack_sla_cleared", serde_json::json!({ "cleared": cleared }));
            }
            return;
        }
        self.audit("ack_sla_fired", serde_json::json!({ "count": posts.len() }));
        let effects = self.host.tick(&BrainMsg::SlaFired {
            posts: posts.clone(),
        });
        self.journal(
            &serde_json::json!({"rt_kind": "SlaFired", "count": posts.len()}),
            &effects,
            serde_json::json!({"stage": "executed"}),
            &self.pins_of(&effects),
        );
        let fetch = effects.iter().any(|e| matches!(e, Effect::FetchInbox));
        self.deliver(effects, "sla").await;
        if fetch {
            let targets = self.fetch_targets(self.host.now_unix());
            let inline = self.host.fetch_inbox_detached(targets);
            for (pin, rows) in inline {
                self.on_inbox_fetched(pin, rows).await;
            }
        }
    }

    /// Budget gate + sink delivery shared by every arm. Returns delivered pins.
    /// Audit/FactMiss/LoudMiss/Digest effects are recorded by the Host layer
    /// (single ownership); the journal row above already carries them as data.
    async fn deliver(&mut self, effects: Vec<Effect>, _stage: &str) -> Vec<String> {
        let effects = self.claim_effects(effects);
        self.absorb_digests(&effects);
        let ids = prompt_ids(&effects);
        let raw = self.prompts_of(&effects);
        if raw.is_empty() {
            self.maybe_flush_digest().await;
            return Vec::new();
        }
        let now = self.host.now_unix();
        let injects = self.gated(raw.clone(), now);
        if raw.len() != injects.len() {
            self.stats.drops += (raw.len() - injects.len()) as u64;
        }
        self.flush_journal("deliver");
        self.deliver_prompts_with_ids(injects, &ids).await
    }

    /// Per-subscriber budget gate (D5): new pins inherit the owning
    /// subscription's template instead of flat 5/30/3. Every grant set is
    /// journaled as a budget row (D4.5) so crash-resume refolds exact state.
    fn gated(&mut self, raw: Vec<(String, String)>, now: u64) -> Vec<(String, String)> {
        let b = self.cfg.budget;
        // A direct address is never dropped by the budget: urgent wakes and
        // job-assignment wakes (only @mentioned jobs reach a pane) pass.
        let (direct, raw): (Vec<_>, Vec<_>) = raw.into_iter().partition(|(_, line)| {
            doorbell_core::is_urgent_line(line) || doorbell_core::is_job_wake(line)
        });
        let mut allowed =
            take_allowed_like(raw, &mut self.budgets, now, b.window_minutes, b.max_prompts);
        // Only the charged grants go in the budget row: a rebuild refolds
        // every pin listed there, so listing direct wakes would charge them
        // after a restart when the live brain never did.
        let charged: Vec<String> = allowed.iter().map(|(p, _)| p.clone()).collect();
        allowed.extend(direct);
        if !charged.is_empty() {
            let grants = charged;
            self.journal(
                &serde_json::json!({"rt_kind": "Budget"}),
                &[],
                serde_json::json!({
                    "stage": "budget",
                    "grants": grants,
                    "window_minutes": b.window_minutes,
                    "max_prompts": b.max_prompts,
                }),
                &grants,
            );
        }
        allowed
    }

    /// bd-8ulu: the sink a wake for `pin` goes to.
    ///
    /// The subscription row's `sink` is the operator's explicit choice
    /// (identity x scope x sink), so it outranks the workspace-wide
    /// `main_sink`; `main_sink` remains the fallback so every single-sink
    /// deployment — and every host that does not implement [`Host::sink_for`]
    /// — behaves exactly as before.
    fn sink_for(&self, pin: &str) -> String {
        self.host
            .sink_for(pin)
            .unwrap_or_else(|| self.cfg.main_sink.clone())
    }

    /// Does a wake for `pin` on `sink` have anywhere to land?
    ///
    /// bd-bk9t made "no prompt route" mean "keep it in the digest" because
    /// the hc sink MISSES an unknown pin and still reports `Ok`, so
    /// flushing would stamp a `Delivered` receipt for a wake nobody received.
    /// A registered non-pane sink is the opposite case: the webhook endpoint
    /// IS the destination, so the pane-less pin finally has a route
    /// (bd-8ulu). An unregistered name is not a route — the send would be
    /// absorbed by nobody.
    fn route_exists(&mut self, pin: &str, sink: &str) -> bool {
        self.host.has_route(pin) || self.sinks.has(sink)
    }

    #[cfg(test)]
    async fn deliver_prompts(&mut self, injects: Vec<(String, String)>) -> Vec<String> {
        let none = std::collections::HashMap::new();
        self.deliver_prompts_with_ids(injects, &none).await
    }

    async fn deliver_prompts_with_ids(
        &mut self,
        injects: Vec<(String, String)>,
        ids: &std::collections::HashMap<(String, String), Option<String>>,
    ) -> Vec<String> {
        let mut queued = Vec::new();
        for (pin, line) in injects {
            if !self.host.inject_allowed(&pin) {
                continue;
            }
            let sink = self.sink_for(&pin);
            let event_id = ids.get(&(pin.clone(), line.clone())).cloned().flatten();
            let owed_id = event_id.clone().filter(|id| self.owed.contains_key(id));
            match self.sinks.send_with_id(&sink, &pin, &line, event_id).await {
                crate::sinks::SendOutcome::Queued => {
                    if let Some(id) = owed_id {
                        self.inflight.insert(id, self.host.now_unix());
                    }
                    self.stats.injects += 1;
                    queued.push(pin);
                }
                crate::sinks::SendOutcome::Shed { pin, line } => {
                    self.stats.sheds += 1;
                    self.close_owed(&line, "shed");
                    self.digest_push(pin, line);
                }
                crate::sinks::SendOutcome::Absent => {
                    self.close_owed(&line, "released");
                    self.audit("sink_absent", serde_json::json!({ "sink": sink }));
                }
            }
        }
        self.maybe_flush_digest().await;
        queued
    }

    /// Fold every `Effect::Digest` into the batch (bd-bk9t). Every arm that
    /// consumes effects calls this before its prompt path, so a wake with no
    /// prompt route still lands in the human-visible digest. The flush is
    /// left to the arm (`deliver_prompts` ends with one unconditionally).
    fn absorb_digests(&mut self, effects: &[Effect]) {
        for e in effects {
            if let Effect::Digest { pin, line, .. } = e {
                self.digest_push(pin.clone(), line.clone());
            }
        }
    }

    fn digest_push(&mut self, pin: String, line: String) {
        if self.digest_since.is_none() {
            self.digest_since = Some(tokio::time::Instant::now());
        }
        self.digest.push((pin, line));
    }

    async fn maybe_flush_digest(&mut self) {
        let due_len = self.digest.len() >= self.cfg.digest_threshold;
        let due_time = self
            .digest_since
            .is_some_and(|t| t.elapsed().as_secs() >= self.cfg.digest_interval_secs);
        if !(due_len || due_time) {
            return;
        }
        let mut by_pin: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for (pin, line) in std::mem::take(&mut self.digest) {
            by_pin.entry(pin).or_default().push(line);
        }
        for pin in self.hear.unanswered_pins() {
            if let Some(n) = self.deaf_attempts.get(&pin) {
                by_pin.entry(pin.clone()).or_default().push(format!(
                    "[deaf] subscriber={} attempts={n} unanswered",
                    self.cfg.subscriber,
                ));
            }
        }
        if by_pin.is_empty() {
            return;
        }
        self.digest_since = None;
        self.stats.digest_batches += 1;
        for (pin, lines) in by_pin {
            let sink = self.sink_for(&pin);
            if !self.route_exists(&pin, &sink) {
                continue;
            }
            let batch = format!("[digest] {} queued: {}", lines.len(), lines.join(" | "));
            match self.sinks.send(&sink, &pin, &batch).await {
                SendOutcome::Queued => {}
                SendOutcome::Shed { pin, line } => {
                    self.digest_push(pin, line);
                }
                SendOutcome::Absent => {}
            }
        }
    }

    fn journal(
        &mut self,
        msg: &serde_json::Value,
        effects: &[Effect],
        executed: serde_json::Value,
        pins: &[String],
    ) {
        let actions = serde_json::json!(
            effects
                .iter()
                .map(|e| match e {
                    Effect::Prompt { pin, line, .. } => {
                        serde_json::json!({"Prompt": {"pin": pin, "line": line}})
                    }
                    Effect::FetchInbox => {
                        serde_json::json!("FetchInbox")
                    }
                    Effect::ReadToronCursor { pin } => {
                        serde_json::json!({"ReadToronCursor": {"pin": pin}})
                    }
                    Effect::CheckAckSla => serde_json::json!("CheckAckSla"),
                    Effect::RestartWatch => serde_json::json!("RestartWatch"),
                    Effect::Audit { kind, pin, detail } => {
                        serde_json::json!({"Audit": {"kind": kind, "pin": pin, "detail": detail}})
                    }
                    Effect::Digest { pin, line, why } => serde_json::json!({
                        "Digest": {"pin": pin, "line": line, "why": why}
                    }),
                })
                .collect::<Vec<_>>()
        );
        let seq = self.next_seq;
        let written = self.store.append_journal_seq(
            &self.cfg.workspace,
            msg,
            &actions,
            executed,
            pins,
            Some(seq),
            Some(self.cfg.subscriber.as_str()),
        );
        match written {
            Ok(()) => self.next_seq += 1,
            Err(e) => {
                self.journal_write_failed += 1;
                eprintln!(
                    "doorbell-rt: journal append FAILED on {} — refuse silent drop (GS-039), \
                     seq {seq} stays owed: {e:#}",
                    self.cfg.workspace
                );
                if should_audit_count(self.journal_write_failed as usize - 1) {
                    self.audit(
                        AUDIT_JOURNAL_WRITE_FAILED,
                        serde_json::json!({
                            "seq": seq,
                            "failed": self.journal_write_failed,
                            "error": format!("{e:#}"),
                        }),
                    );
                }
            }
        }
    }

    fn audit(&self, kind: &str, mut detail: serde_json::Value) {
        if let Some(obj) = detail.as_object_mut() {
            obj.insert(
                "ts".into(),
                chrono::Utc::now()
                    .to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
                    .into(),
            );
            obj.insert("workspace".into(), self.cfg.workspace.clone().into());
            obj.insert("kind".into(), kind.into());
        }
        let _ = self.store.append_audit(&self.cfg.workspace, detail);
    }

    /// Remember one handled watch id, evicting oldest-first past the cap.
    fn remember_watch_id(&mut self, id: String) {
        const WATCH_SEEN_CAP: usize = 512;
        if self.watch_seen_set.insert(id.clone()) {
            self.watch_seen.push_back(id);
        }
        while self.watch_seen.len() > WATCH_SEEN_CAP {
            if let Some(old) = self.watch_seen.pop_front() {
                self.watch_seen_set.remove(&old);
            }
        }
    }

    fn persist_hear(&self) {
        self.store
            .save_unanswered(&self.cfg.workspace, &self.hear.unanswered_pins());
    }

    fn persist_wake(&mut self, woke: Option<&str>, ctx: &str) {
        let mut changed = false;
        if let Some(pin) = woke {
            changed |= doorbell_core::note_wake(&mut self.wake, pin, self.host.now_unix());
        }
        if changed {
            self.flush_wake(ctx);
        }
    }

    /// bd-jcys: the D4.2 write-ahead flush, named on failure.
    ///
    /// The invariant is decided-before-delivery: the decided row must be
    /// durable before a Prompt intent reaches a sink. When the flush fails the
    /// row is written but not on disk, and the prompt still goes out — that is
    /// deliberate. Withholding it would LOSE the wake: `on_watch` has already
    /// advanced and persisted the plane-S cursor, so the next ring dedups the
    /// event away and the prompt is gone for good. At-least-once delivery is
    /// the contract, so a delivered prompt with an undurable row is the smaller
    /// loss — and naming it is what keeps "the journal is the truth" honest.
    fn flush_journal(&mut self, ctx: &str) {
        let Err(e) = self.store.sync_journal(&self.cfg.workspace) else {
            return;
        };
        self.journal_sync_failed += 1;
        eprintln!(
            "doorbell-rt: journal write-ahead flush FAILED on {} ({ctx}) — refuse silent \
             drop (GS-039), the decided row may not be durable: {e:#}",
            self.cfg.workspace
        );
        if should_audit_count(self.journal_sync_failed as usize - 1) {
            self.audit(
                AUDIT_JOURNAL_SYNC_FAILED,
                serde_json::json!({
                    "context": ctx,
                    "failed": self.journal_sync_failed,
                    "error": format!("{e:#}"),
                }),
            );
        }
    }

    /// bd-jcys: a wake-state write that failed. Both consumers already fail
    /// SAFE — a lost plane-S cursor re-rings old history, a lost inbox
    /// high-water re-fetches — so this names the failure instead of changing
    /// the flow. `persist_wake` warned on its own path; the direct `save_wake`
    /// sites discarded the error entirely.
    fn flush_wake(&mut self, ctx: &str) {
        let Err(e) = self.store.save_wake(&self.cfg.workspace, &self.wake) else {
            return;
        };
        self.wake_save_failed += 1;
        eprintln!(
            "doorbell-rt: wake state write FAILED on {} ({ctx}) — refuse silent drop \
             (GS-039): {e:#}",
            self.cfg.workspace
        );
        if should_audit_count(self.wake_save_failed as usize - 1) {
            self.audit(
                AUDIT_WAKE_SAVE_FAILED,
                serde_json::json!({
                    "context": ctx,
                    "failed": self.wake_save_failed,
                    "error": format!("{e:#}"),
                }),
            );
        }
    }

    fn prompts_of(&self, effects: &[Effect]) -> Vec<(String, String)> {
        effects
            .iter()
            .filter_map(|e| match e {
                Effect::Prompt { pin, line, .. } => Some((pin.clone(), line.clone())),
                _ => None,
            })
            .collect()
    }

    /// ADR-0024: re-emit intents our dead instance owned. They go through the
    /// normal gate: a full window defers them to the next sweep, never drops
    /// them and never bypasses A1.
    async fn replay_owed(&mut self) {
        if self.owed.is_empty() {
            return;
        }
        let now = self.host.now_unix();
        let expired: Vec<String> = self
            .owed_at
            .iter()
            .filter(|(_, stamp)| now.saturating_sub(**stamp) > 86_400)
            .map(|(id, _)| id.clone())
            .collect();
        for id in expired {
            self.journal(
                &serde_json::json!({"rt_kind": "WakeClaim"}),
                &[],
                serde_json::json!({"stage": "expired", "event_id": id}),
                &[],
            );
            self.owed.remove(&id);
            self.owed_at.remove(&id);
            self.owed_fallback.remove(&id);
        }
        if self.owed.is_empty() {
            return;
        }
        let ws = self.cfg.workspace.clone();
        // A worker that holds an intent answers with Delivered or a refusal.
        // Only an intent whose receipt never came back is replayed.
        self.inflight
            .retain(|_, queued| now.saturating_sub(*queued) <= INFLIGHT_RECEIPT_SECS);
        let ready: Vec<(String, String, String)> = self
            .owed
            .iter()
            .filter(|(id, _)| !self.inflight.contains_key(id.as_str()))
            .filter_map(|(id, (pin, line))| {
                let ours = self
                    .host
                    .wake_marker_owner(id)
                    .is_some_and(|owner| owner.as_str() == ws.as_str());
                // A fallback exists because the claim went to a foreign owner;
                // that marker can never say our workspace. Still pass the A1
                // gate below — only the owner check is waived.
                if ours || self.owed_fallback.contains(id) {
                    Some((id.clone(), pin.clone(), line.clone()))
                } else {
                    None
                }
            })
            .collect();
        if ready.is_empty() {
            return;
        }
        let raw: Vec<(String, String)> = ready
            .iter()
            .map(|(_, pin, line)| (pin.clone(), line.clone()))
            .collect();
        let injects = self.gated(raw, now);
        // The replayed intent stays owed until its own receipt closes it.
        let ids: std::collections::HashMap<(String, String), Option<String>> = ready
            .iter()
            .map(|(id, pin, line)| ((pin.clone(), line.clone()), Some(id.clone())))
            .collect();
        self.deliver_prompts_with_ids(injects, &ids).await;
    }

    /// The sink typed this owed wake: journal the terminal row and drop it
    /// from the replay set. An id we do not owe (already closed, or a wake
    /// with no claim) is a no-op.
    fn close_delivered(&mut self, id: &str, pin: &str) {
        self.inflight.remove(id);
        if self.owed.remove(id).is_none() {
            return;
        }
        self.owed_at.remove(id);
        self.owed_fallback.remove(id);
        self.journal(
            &serde_json::json!({"rt_kind": "WakeClaim"}),
            &[],
            serde_json::json!({"stage": "delivered", "event_id": id}),
            &[pin.to_string()],
        );
    }

    /// Close an owed intent when a sink refuses it. The line is the only key
    /// carried through delivery, so the map is matched by line.
    fn close_owed(&mut self, line: &str, stage: &str) {
        let Some(id) = self
            .owed
            .iter()
            .find(|(_, (_, owed_line))| owed_line == line)
            .map(|(id, _)| id.clone())
        else {
            return;
        };
        self.journal(
            &serde_json::json!({"rt_kind": "WakeClaim"}),
            &[],
            serde_json::json!({"stage": stage, "event_id": id}),
            &[],
        );
        self.owed.remove(&id);
        self.owed_at.remove(&id);
        self.owed_fallback.remove(&id);
    }

    fn claim_effects(&mut self, effects: Vec<Effect>) -> Vec<Effect> {
        // bd-doorbell-read-fallback-cnwtr: the fallback mark rides the event
        // id, not the pin, so an ordinary wake for the same pin in the same
        // batch cannot borrow a fallback's pass through a foreign claim.
        let fallback_events: BTreeSet<String> = effects
            .iter()
            .filter_map(|e| match e {
                Effect::Audit { kind, detail, .. } if kind == "events-ack-timeout" => {
                    let detail: serde_json::Value = detail
                        .as_str()
                        .and_then(|s| serde_json::from_str(s).ok())
                        .unwrap_or_else(|| detail.clone());
                    detail
                        .get("event_id")
                        .and_then(|v| v.as_str())
                        .map(str::to_string)
                }
                _ => None,
            })
            .collect();
        let mut out = Vec::with_capacity(effects.len());
        for effect in effects {
            let key = match &effect {
                Effect::Prompt {
                    pin,
                    line,
                    event_id: Some(id),
                } => Some((id.clone(), pin.clone(), line.clone())),
                _ => None,
            };
            let is_fallback = key
                .as_ref()
                .is_some_and(|(id, _, _)| fallback_events.contains(id));
            if let Some((id, pin, line)) = &key
                && self.intent_seen.insert(id.clone())
            {
                self.journal(
                    &serde_json::json!({"rt_kind": "WakeClaim"}),
                    &[],
                    serde_json::json!({
                        "stage": "claim_intent", "event_id": id, "pin": pin, "line": line,
                        "fallback": is_fallback
                    }),
                    std::slice::from_ref(pin),
                );
                self.owed.insert(id.clone(), (pin.clone(), line.clone()));
                self.owed_at.insert(id.clone(), self.host.now_unix());
                if is_fallback {
                    self.owed_fallback.insert(id.clone());
                }
            }
            let claimed = match &effect {
                Effect::Prompt {
                    event_id: Some(id), ..
                } => self.host.claim_wake(Some(id)),
                _ => true,
            };
            if !claimed && !is_fallback {
                if let Some((id, pin, _)) = &key {
                    self.journal(
                        &serde_json::json!({"rt_kind": "WakeClaim"}),
                        &[],
                        serde_json::json!({
                            "stage": "released", "event_id": id, "reason": "foreign"
                        }),
                        std::slice::from_ref(pin),
                    );
                    self.owed.remove(id);
                    self.owed_at.remove(id);
                    self.owed_fallback.remove(id);
                }
                self.claims_lost += 1;
                continue;
            }
            if claimed && let Some((id, _, _)) = &key {
                self.host.mark_wake_owner(id);
            }
            // A lost claim on a fallback keeps its intent owed. No terminal row
            // before the ring: a crash here must replay it, and only a real
            // Delivered / Shed / Expired receipt closes it.
            out.push(effect);
        }
        out
    }

    fn pins_of(&self, effects: &[Effect]) -> Vec<String> {
        self.prompts_of(effects)
            .iter()
            .map(|(p, _)| p.clone())
            .collect()
    }

    fn snapshot_stats(&self) -> Stats {
        let mut s = self.stats.clone();
        if let Some(last) = self.sweep_last {
            s.sweep_lag_s = self.host.now_unix().saturating_sub(last);
        }
        s.deaf = self.hear.unanswered_pins().len() as u64;
        s.journal_rows = self.store.journal_row_count(&self.cfg.workspace);
        s
    }
}

/// The claimed wake id of every Prompt, keyed the way the sink queue is fed
/// (pin, line). Every arm hands these to the sink so the worker's receipt can
/// close the owed intent; an arm that dropped them left the wake owed and the
/// next sweep typed it a second time.
fn prompt_ids(effects: &[Effect]) -> std::collections::HashMap<(String, String), Option<String>> {
    effects
        .iter()
        .filter_map(|effect| match effect {
            Effect::Prompt {
                pin,
                line,
                event_id,
            } => Some(((pin.clone(), line.clone()), event_id.clone())),
            _ => None,
        })
        .collect()
}

/// True when the fold of a fetched batch did nothing but settle each wake
/// row: every effect is an `already_rung` or `already-pulled` audit, one or
/// more per row. Anything else (a ring, a queue, a deferral, a parked read)
/// keeps the old hold so a wake still in flight is never skipped.
fn rows_all_settled(effects: &[Effect], wake_rows: usize) -> bool {
    let settled_kind = |kind: &str| matches!(kind, "already_rung" | "already-pulled");
    let mut settled = 0usize;
    for effect in effects {
        match effect {
            Effect::Audit { kind, .. } if settled_kind(kind) => settled += 1,
            _ => return false,
        }
    }
    wake_rows > 0 && settled >= wake_rows
}

/// How long a queued intent may wait for its sink receipt before the sweep
/// treats the receipt as lost and replays it. A rex prompt waits up to 10 s
/// for the pane to reach a prompt, so this sits well above one send.
const INFLIGHT_RECEIPT_SECS: u64 = 60;

/// rv23 #3: does this tick decide anything worth a journal row? The inbox
/// fetch request alone is the sweep's clock, not a decision: it re-enters as
/// `InboxFetched`, which journals when rows came back.
fn is_decision(effects: &[Effect]) -> bool {
    effects.iter().any(|e| !matches!(e, Effect::FetchInbox))
}

/// A stable fingerprint of one fetched row set (bd-0uzrq.20), so a parked pin
/// that keeps seeing the same rows reports them once instead of once per
/// backoff window.
fn inbox_rows_digest(rows: &[serde_json::Value]) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    for row in rows {
        row.to_string().hash(&mut hasher);
    }
    hasher.finish()
}

/// Journaled Prompt intents awaiting confirmation (crash-resume redelivery
/// set). Counts `{"Prompt": …}` actions across the loud fold.
fn count_journaled_prompts(store: &FileStore, workspace: &str) -> usize {
    store
        .fold_workspace(workspace)
        .rows
        .iter()
        .filter_map(|r| r.get("actions")?.as_array())
        .flatten()
        .filter(|a| a.get("Prompt").is_some())
        .count()
}

/// bd-zzgb: bound on one dispatch before the Brain warns it is holding
/// the message loop. A dispatch outliving this cannot see the Shutdown
/// queued behind it, so the Brain misses the 10s SIGTERM drain — naming
/// the variant HERE, while the process still lives, is the live pin.
const SLOW_DISPATCH_WARN: std::time::Duration = std::time::Duration::from_secs(2);

/// Variant name for the slow-dispatch warn. Exhaustive on purpose: a new
/// `BrainMsg` variant fails the build here instead of silently losing the
/// diagnostic.
fn brain_msg_label(msg: &BrainMsg) -> &'static str {
    match msg {
        BrainMsg::Watch(_) => "watch",
        BrainMsg::PlaneStatus { .. } => "status",
        BrainMsg::Died => "died",
        BrainMsg::Sweep { .. } => "sweep",
        BrainMsg::RoleBound { .. } => "rolebound",
        BrainMsg::Fact { .. } => "fact",
        BrainMsg::AckSlaTick { .. } => "ack-sla",
        BrainMsg::EventsAckDeadline { .. } => "events-ack-deadline",
        BrainMsg::Presence { .. } => "presence",
        BrainMsg::InboxFetched { .. } => "inbox-fetched",
        BrainMsg::PluginDelivered { .. } => "plugin-delivered",
        BrainMsg::SlaFired { .. } => "sla-fired",
        BrainMsg::ToronCursor { .. } => "toron-cursor",
        BrainMsg::Degraded { .. } => "degraded",
        BrainMsg::Delivered { .. } => "delivered",
        BrainMsg::PromptRefused { .. } => "prompt-refused",
        BrainMsg::EventsHint { .. } => "events-hint",
        BrainMsg::EventsGap { .. } => "events-gap",
        BrainMsg::Ask { .. } => "ask",
        BrainMsg::Shutdown => "shutdown",
    }
}

/// Warns (via `on_slow`) when `work` outlives `SLOW_DISPATCH_WARN`, then
/// STILL awaits it to completion — never cancels (effect law: a mid-write
/// abort corrupts; the drain budget is what exits the process anyway). The
/// raced timer is what lets the warn print while a hung dispatch is still
/// running, i.e. before the drain deadline kills the daemon.
async fn run_dispatch_with_slow_warn<F>(label: &str, work: F, on_slow: impl FnOnce(&str))
where
    F: std::future::Future<Output = ()>,
{
    let mut work = std::pin::pin!(work);
    tokio::select! {
        _ = work.as_mut() => {}
        _ = tokio::time::sleep(SLOW_DISPATCH_WARN) => {
            on_slow(label);
            let _ = work.as_mut().await;
        }
    }
}

/// bd-burk: typed steps of the post-shutdown exit path. Each logs ON ENTRY,
/// so when a Brain never joins, doorbell.log's last line for it IS the step
/// holding it. Typed so a new step is spelled through the enum — no bare
/// literals at call sites — and the labels stay grep-stable for operators.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ExitStep {
    ShutdownReceived,
    FlushDigest,
    SinkShutdown,
    JournalUndelivered,
    Complete,
}

impl ExitStep {
    fn as_str(self) -> &'static str {
        match self {
            ExitStep::ShutdownReceived => "shutdown received",
            ExitStep::FlushDigest => "flush digest",
            ExitStep::SinkShutdown => "sink shutdown",
            ExitStep::JournalUndelivered => "journal undelivered",
            ExitStep::Complete => "exit complete",
        }
    }

    /// One log line: step, workspace, dispatch backlog cleared, and elapsed
    /// since `Brain::run` started — the backlog discriminator (a Brain that
    /// logs `shutdown received` with a huge count ate its drain window
    /// clearing a deep queue; one that never logs it was parked).
    fn note(self, ws: &str, dispatched: usize, since_ms: u128) -> String {
        format!(
            "doorbell serve: brain {ws} exit: {} (dispatched={dispatched} +{since_ms}ms)",
            self.as_str()
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host::MockHost;
    use crate::sinks::MockSink;
    use std::collections::VecDeque;

    type Sent = std::sync::Arc<std::sync::Mutex<Vec<(String, String)>>>;

    fn lost_claim_brain(name: &str) -> (Brain<MockHost>, Sent) {
        let dir =
            std::env::temp_dir().join(format!("dbrt-bd-y5dvc9-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let (tx, _rx) = tokio::sync::mpsc::channel(16);
        let mut host = MockHost::new(1_700_000_000);
        host.lost_claims.insert("lost-id".into());
        host.script.push_back(vec![Effect::Prompt {
            pin: "p".into(),
            line: "wake".into(),
            event_id: Some("lost-id".into()),
        }]);
        let (sink, sent) = MockSink::new();
        let mut sinks = crate::sinks::SinkManager::new(tx);
        sinks.add_sink("hc", Box::new(sink));
        let brain = Brain::new(
            BrainConfig::new(name),
            host,
            crate::store::FileStore::new(&dir),
            sinks,
        );
        (brain, sent)
    }

    fn assert_lost_claim_gate(brain: &Brain<MockHost>, sent: &Sent, name: &str) {
        assert!(
            sent.lock().unwrap().is_empty(),
            "a lost claim reached a sink"
        );
        assert_eq!(brain.claims_lost, 1, "the arm did not run the claim");
        let rows = brain.store.fold_workspace(name).rows;
        assert!(
            rows.iter()
                .filter(|row| {
                    !matches!(
                        row["executed"]["stage"].as_str(),
                        Some("claim_intent" | "released")
                    )
                })
                .all(|row| !row.to_string().contains("lost-id")),
            "a lost claim reached a decided or delivered row"
        );
        assert!(
            rows.iter()
                .filter(|row| row["executed"]["stage"].as_str() == Some("budget"))
                .all(|row| {
                    row["executed"]["grants"]
                        .as_array()
                        .is_none_or(|g| !g.iter().any(|v| v.as_str() == Some("p")))
                }),
            "a lost claim spent budget"
        );
    }

    /// bd-svw08: with an empty owed set a sweep only walks memory; it does not
    /// append journal rows or reread the marker directory.
    #[tokio::test]
    async fn sweeps_with_nothing_owed_do_not_append() {
        let dir = std::env::temp_dir().join(format!("dbrt-sweep-count-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let (tx, _rx) = tokio::sync::mpsc::channel(16);
        let (sink, _sent) = MockSink::new();
        let mut sinks = crate::sinks::SinkManager::new(tx);
        sinks.add_sink("hc", Box::new(sink));
        let mut brain = Brain::new(
            BrainConfig::new("w"),
            MockHost::new(1_700_000_000),
            crate::store::FileStore::new(&dir),
            sinks,
        );
        let path = crate::store::FileStore::new(&dir).journal_file("w");
        let count = || {
            std::fs::read_to_string(&path)
                .map(|raw| raw.lines().count())
                .unwrap_or(0)
        };
        let before = count();
        for n in 0..8 {
            brain
                .dispatch(BrainMsg::Sweep {
                    now: 1_700_000_001 + n,
                })
                .await;
        }
        assert_eq!(count(), before, "eight idle sweeps appended journal rows");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// bd-nh0hz: every journaled sweep row carries its timing, so a gate
    /// post-mortem can tell a stalled decision loop from a fast-but-undecided
    /// one. RED until the sweep arm journals sweep_lag_s + fetch_latency_ms.
    #[tokio::test]
    async fn sweep_journal_row_carries_sweep_timing() {
        let dir = std::env::temp_dir().join(format!("dbrt-sweep-timing-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let (tx, _rx) = tokio::sync::mpsc::channel(16);
        let (sink, _sent) = MockSink::new();
        let mut sinks = crate::sinks::SinkManager::new(tx);
        sinks.add_sink("hc", Box::new(sink));
        let mut host = MockHost::new(1_700_000_000);
        let decision = || {
            vec![
                Effect::FetchInbox,
                Effect::Audit {
                    kind: "probe".into(),
                    pin: "p".into(),
                    detail: serde_json::json!({}),
                },
            ]
        };
        host.script.push_back(decision());
        host.script.push_back(decision());
        let mut brain = Brain::new(
            BrainConfig::new("w"),
            host,
            crate::store::FileStore::new(&dir),
            sinks,
        );
        brain.dispatch(BrainMsg::Sweep { now: 1_700_000_001 }).await;
        brain.dispatch(BrainMsg::Sweep { now: 1_700_000_010 }).await;
        let path = crate::store::FileStore::new(&dir).journal_file("w");
        let rows: Vec<serde_json::Value> = std::fs::read_to_string(&path)
            .unwrap_or_default()
            .lines()
            .filter_map(|line| serde_json::from_str(line).ok())
            .collect();
        let sweeps: Vec<&serde_json::Value> = rows
            .iter()
            .filter(|doc| {
                doc.get("executed")
                    .and_then(|e| e.get("stage"))
                    .and_then(serde_json::Value::as_str)
                    == Some("sweep")
            })
            .collect();
        assert_eq!(sweeps.len(), 2, "both decision sweeps journal a row");
        for row in &sweeps {
            let executed = row.get("executed").expect("sweep row has executed");
            assert!(
                executed
                    .get("fetch_latency_ms")
                    .and_then(serde_json::Value::as_u64)
                    .is_some(),
                "sweep row carries fetch_latency_ms: {row}"
            );
        }
        assert_eq!(
            sweeps[1]
                .get("executed")
                .and_then(|e| e.get("sweep_lag_s"))
                .and_then(serde_json::Value::as_u64),
            Some(9),
            "second sweep row carries the 9s gap since the previous sweep"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// bd-svw08: a claim lost to a foreign owner closes its intent in the same
    /// step, so a restart neither owes nor rings it.
    #[tokio::test]
    async fn lost_claim_closes_its_intent_before_a_restart() {
        let dir = std::env::temp_dir().join(format!("dbrt-lost-claim-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let (tx, _rx) = tokio::sync::mpsc::channel(16);
        let mut host = MockHost::new(1_700_000_000);
        host.lost_claims.insert("lost-id".into());
        host.script.push_back(vec![Effect::Prompt {
            pin: "p".into(),
            line: "wake".into(),
            event_id: Some("lost-id".into()),
        }]);
        let (sink, sent) = MockSink::new();
        let mut sinks = crate::sinks::SinkManager::new(tx);
        sinks.add_sink("hc", Box::new(sink));
        let mut brain = Brain::new(
            BrainConfig::new("w"),
            host,
            crate::store::FileStore::new(&dir),
            sinks,
        );
        brain.dispatch(BrainMsg::Watch("{}".into())).await;
        assert!(brain.owed.is_empty(), "a lost claim must not stay owed");

        let (tx2, _rx2) = tokio::sync::mpsc::channel(16);
        let (sink2, sent2) = MockSink::new();
        let mut sinks2 = crate::sinks::SinkManager::new(tx2);
        sinks2.add_sink("hc", Box::new(sink2));
        let mut restarted = Brain::new(
            BrainConfig::new("w"),
            MockHost::new(1_700_000_001),
            crate::store::FileStore::new(&dir),
            sinks2,
        );
        assert!(
            restarted.owed.is_empty(),
            "the restart must refold no owed wake"
        );
        restarted
            .dispatch(BrainMsg::Sweep { now: 1_700_000_002 })
            .await;
        for _ in 0..16 {
            tokio::task::yield_now().await;
        }
        assert!(sent.lock().expect("sent").is_empty());
        assert!(sent2.lock().expect("sent2").is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    async fn replayed_rings(dir: &std::path::Path, owner: Option<&str>) -> usize {
        let (tx, _rx) = tokio::sync::mpsc::channel(16);
        let mut host = MockHost::new(1_700_000_000);
        if let Some(owner) = owner {
            host.wake_owners
                .insert("crash-id".to_string(), owner.to_string());
        }
        let (sink, sent) = MockSink::new();
        let mut sinks = crate::sinks::SinkManager::new(tx);
        sinks.add_sink("hc", Box::new(sink));
        let mut brain = Brain::new(
            BrainConfig::new("w"),
            host,
            crate::store::FileStore::new(dir),
            sinks,
        );
        brain.dispatch(BrainMsg::Sweep { now: 1_700_000_001 }).await;
        for _ in 0..16 {
            tokio::task::yield_now().await;
        }
        sent.lock().expect("sent").len()
    }

    /// bd-svw08: a crash between claim and send leaves the intent row as the
    /// only witness. The rebuilt brain re-emits it through the gate, and never
    /// re-emits a foreign-owned or already-delivered wake.
    #[tokio::test]
    async fn claim_crash_window() {
        use std::io::Write;

        let dir = std::env::temp_dir().join(format!("dbrt-claim-crash-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let store = crate::store::FileStore::new(&dir);
        let path = store.journal_file("w");
        std::fs::create_dir_all(path.parent().expect("journal parent")).expect("journal dir");
        let intent = serde_json::json!({
            "executed": {
                "stage": "claim_intent",
                "event_id": "crash-id",
                "pin": "p",
                "line": "wake"
            }
        });
        let delivered = serde_json::json!({
            "executed": {"stage": "delivered", "event_id": "crash-id"}
        });
        let write_rows = |rows: &[serde_json::Value]| {
            let mut file = std::fs::OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(true)
                .open(&path)
                .expect("journal");
            for (i, row) in rows.iter().enumerate() {
                let mut row = row.clone();
                row["seq"] = serde_json::json!((i + 1) as u64);
                writeln!(file, "{}", row).expect("row");
            }
        };

        // Crash at claim, journal or fsync: one ring is owed. A crash at send
        // may ring once or twice at-least-once; this is the upper bound.
        write_rows(std::slice::from_ref(&intent));
        let rings = replayed_rings(&dir, Some("w")).await;
        assert!(
            (1..=2).contains(&rings),
            "send-step crash re-emitted {rings} rings"
        );
        write_rows(std::slice::from_ref(&intent));
        assert_eq!(
            replayed_rings(&dir, Some("other")).await,
            0,
            "a foreign-owned marker must never be re-emitted"
        );
        write_rows(std::slice::from_ref(&intent));
        assert_eq!(
            replayed_rings(&dir, None).await,
            0,
            "an absent marker is foreign"
        );
        write_rows(&[intent, delivered]);
        assert_eq!(
            replayed_rings(&dir, Some("w")).await,
            0,
            "a terminal row closes the intent"
        );

        let stale = serde_json::json!({
            "ts": "2020-01-01T00:00:00Z",
            "executed": {
                "stage": "claim_intent",
                "event_id": "crash-id",
                "pin": "p",
                "line": "wake"
            }
        });
        write_rows(std::slice::from_ref(&stale));
        assert_eq!(
            replayed_rings(&dir, Some("w")).await,
            0,
            "an intent older than the TTL is expired, not replayed"
        );
        let raw = std::fs::read_to_string(&path).expect("journal after expiry");
        assert!(raw.contains("\"expired\""), "no expiry terminal row: {raw}");

        let old = std::env::temp_dir().join(format!("dbrt-claim-old-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&old);
        let old_path = crate::store::FileStore::new(&old).journal_file("w");
        std::fs::create_dir_all(old_path.parent().expect("parent")).expect("old dir");
        let mut old_file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(old_path)
            .expect("old journal");
        writeln!(
            old_file,
            "{}",
            serde_json::json!({"seq": 1, "executed": {"stage": "decided", "pin": "p"}})
        )
        .expect("old row");
        assert_eq!(
            replayed_rings(&old, Some("w")).await,
            0,
            "a pre-change journal without event_id must not replay"
        );
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&old);
    }

    #[tokio::test]
    async fn bd_y5dvc9_watch_arm_claims_before_gate() {
        let (mut brain, sent) = lost_claim_brain("watch-arm");
        brain.dispatch(BrainMsg::Watch("{}".into())).await;
        assert_lost_claim_gate(&brain, &sent, "watch-arm");
    }

    #[tokio::test]
    async fn bd_y5dvc9_events_arm_claims_before_gate() {
        let (mut brain, sent) = lost_claim_brain("events-arm");
        brain
            .dispatch(BrainMsg::EventsHint {
                event_id: "lost-id".into(),
                pin: "p".into(),
                line: "wake".into(),
                mid: None,
            })
            .await;
        assert_lost_claim_gate(&brain, &sent, "events-arm");
    }

    #[tokio::test]
    async fn bd_y5dvc9_status_arm_claims_before_gate() {
        let (mut brain, sent) = lost_claim_brain("status-arm");
        brain
            .dispatch(BrainMsg::PlaneStatus {
                pin: "p".into(),
                status: "idle".into(),
                now_us: 1_700_000_000_000_000,
            })
            .await;
        assert_lost_claim_gate(&brain, &sent, "status-arm");
    }

    #[tokio::test]
    async fn bd_y5dvc9_deliver_arm_claims_before_gate() {
        let (mut brain, sent) = lost_claim_brain("deliver-arm");
        brain
            .dispatch(BrainMsg::PromptRefused {
                pin: "p".into(),
                line: "wake".into(),
                event_id: Some("lost-id".into()),
            })
            .await;
        assert_lost_claim_gate(&brain, &sent, "deliver-arm");

        brain.host.script.push_back(vec![Effect::Prompt {
            pin: "p".into(),
            line: "wake".into(),
            event_id: None,
        }]);
        brain
            .dispatch(BrainMsg::PromptRefused {
                pin: "p".into(),
                line: "wake".into(),
                event_id: None,
            })
            .await;
        for _ in 0..16 {
            tokio::task::yield_now().await;
        }
        assert_eq!(
            sent.lock().unwrap().len(),
            1,
            "an id-less boot drain keeps today's pass-through"
        );
    }

    #[tokio::test]
    async fn foreign_claim_never_gates_events_ack_timeout_fallback() {
        let dir = std::env::temp_dir().join(format!("dbrt-cnwtr-fk-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let (tx, _rx) = tokio::sync::mpsc::channel(16);
        let mut host = MockHost::new(1_700_000_031);
        host.lost_claims.insert("lost-id".into());
        host.script.push_back(vec![
            Effect::Prompt {
                pin: "p".into(),
                line: "fallback-wake".into(),
                event_id: Some("lost-id".into()),
            },
            Effect::Audit {
                kind: "events-ack-timeout".into(),
                pin: "p".into(),
                detail: serde_json::json!({"event_id": "lost-id"}),
            },
        ]);
        let (sink, sent) = MockSink::new();
        let mut sinks = crate::sinks::SinkManager::new(tx);
        sinks.add_sink("hc", Box::new(sink));
        let mut brain = Brain::new(
            BrainConfig::new("cnwtr-fk"),
            host,
            crate::store::FileStore::new(&dir),
            sinks,
        );
        brain
            .dispatch(BrainMsg::ToronCursor {
                pin: "p".into(),
                cursor_us: Some(0),
                cursor_ids: Vec::new(),
                read_at_secs: 1_700_000_031,
            })
            .await;
        for _ in 0..16 {
            tokio::task::yield_now().await;
        }
        assert_eq!(
            sent.lock().unwrap().as_slice(),
            &[("p".to_string(), "fallback-wake".to_string())],
            "foreign wake-rung claim must never gate events-ack-timeout fallback"
        );
        assert_eq!(brain.claims_lost, 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn sweep_answers_read_toron_cursor_for_events_fallback() {
        let dir = std::env::temp_dir().join(format!("dbrt-cnwtr-sw-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let (tx, _rx) = tokio::sync::mpsc::channel(16);
        let mut host = MockHost::new(1_700_000_031);
        host.toron_cursor = None;
        host.lost_claims.insert("fb-1".into());
        host.script
            .push_back(vec![Effect::ReadToronCursor { pin: "p".into() }]);
        host.script.push_back(vec![
            Effect::Prompt {
                pin: "p".into(),
                line: "wake-fb".into(),
                event_id: Some("fb-1".into()),
            },
            Effect::Audit {
                kind: "events-ack-timeout".into(),
                pin: "p".into(),
                detail: serde_json::json!({"event_id": "fb-1"}),
            },
        ]);
        let (sink, sent) = MockSink::new();
        let mut sinks = crate::sinks::SinkManager::new(tx);
        sinks.add_sink("hc", Box::new(sink));
        let mut brain = Brain::new(
            BrainConfig::new("cnwtr-sw"),
            host,
            crate::store::FileStore::new(&dir),
            sinks,
        );
        brain.dispatch(BrainMsg::Sweep { now: 1_700_000_031 }).await;
        for _ in 0..16 {
            tokio::task::yield_now().await;
        }
        assert_eq!(
            sent.lock().unwrap().as_slice(),
            &[("p".to_string(), "wake-fb".to_string())],
            "sweep must answer ReadToronCursor and deliver fallback even on unreachable cursor + foreign claim"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn fallback_mark_rides_the_event_id_not_the_pin() {
        let dir = std::env::temp_dir().join(format!("dbrt-cnwtr-perid-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let (tx, _rx) = tokio::sync::mpsc::channel(16);
        let mut host = MockHost::new(1_700_000_031);
        host.lost_claims.insert("fallback-id".into());
        host.lost_claims.insert("ordinary-id".into());
        host.script.push_back(vec![
            Effect::Prompt {
                pin: "p".into(),
                line: "fallback-wake".into(),
                event_id: Some("fallback-id".into()),
            },
            Effect::Prompt {
                pin: "p".into(),
                line: "ordinary-wake".into(),
                event_id: Some("ordinary-id".into()),
            },
            Effect::Audit {
                kind: "events-ack-timeout".into(),
                pin: "p".into(),
                detail: serde_json::json!({"event_id": "fallback-id"}),
            },
        ]);
        let (sink, sent) = MockSink::new();
        let mut sinks = crate::sinks::SinkManager::new(tx);
        sinks.add_sink("hc", Box::new(sink));
        let mut brain = Brain::new(
            BrainConfig::new("cnwtr-perid"),
            host,
            crate::store::FileStore::new(&dir),
            sinks,
        );
        brain
            .dispatch(BrainMsg::ToronCursor {
                pin: "p".into(),
                cursor_us: Some(0),
                cursor_ids: Vec::new(),
                read_at_secs: 1_700_000_031,
            })
            .await;
        for _ in 0..16 {
            tokio::task::yield_now().await;
        }
        assert_eq!(
            sent.lock().unwrap().as_slice(),
            &[("p".to_string(), "fallback-wake".to_string())],
            "only the fallback event id rings; an ordinary wake for the same pin must stay dropped"
        );
        assert_eq!(brain.claims_lost, 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn fallback_lost_claim_stays_owed_until_a_real_receipt() {
        let dir = std::env::temp_dir().join(format!("dbrt-cnwtr-owed-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let (tx, _rx) = tokio::sync::mpsc::channel(16);
        let mut host = MockHost::new(1_700_000_000);
        host.lost_claims.insert("crash-id".into());
        host.script.push_back(vec![
            Effect::Prompt {
                pin: "p".into(),
                line: "fallback-wake".into(),
                event_id: Some("crash-id".into()),
            },
            Effect::Audit {
                kind: "events-ack-timeout".into(),
                pin: "p".into(),
                detail: serde_json::json!({"event_id": "crash-id"}),
            },
        ]);
        let (sink, sent) = MockSink::new();
        let mut sinks = crate::sinks::SinkManager::new(tx);
        sinks.add_sink("hc", Box::new(sink));
        let mut brain = Brain::new(
            BrainConfig::new("w"),
            host,
            crate::store::FileStore::new(&dir),
            sinks,
        );
        brain
            .dispatch(BrainMsg::ToronCursor {
                pin: "p".into(),
                cursor_us: Some(0),
                cursor_ids: Vec::new(),
                read_at_secs: 1_700_000_000,
            })
            .await;
        for _ in 0..16 {
            tokio::task::yield_now().await;
        }
        assert_eq!(sent.lock().unwrap().len(), 1, "the ring passes");
        assert!(
            brain.owed.contains_key("crash-id"),
            "no terminal row before the ring: the intent stays owed"
        );

        let (tx2, _rx2) = tokio::sync::mpsc::channel(16);
        let (sink2, sent2) = MockSink::new();
        let mut sinks2 = crate::sinks::SinkManager::new(tx2);
        sinks2.add_sink("hc", Box::new(sink2));
        let restarted_host = MockHost::new(1_700_000_001);
        let mut restarted = Brain::new(
            BrainConfig::new("w"),
            restarted_host,
            crate::store::FileStore::new(&dir),
            sinks2,
        );
        restarted
            .dispatch(BrainMsg::Sweep { now: 1_700_000_002 })
            .await;
        for _ in 0..16 {
            tokio::task::yield_now().await;
        }
        assert_eq!(
            sent2.lock().unwrap().len(),
            1,
            "crash before the receipt replays the owed fallback once"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Live finding (2026-12-13): one urgent mail typed two [wake] lines
    /// 0.6 s apart. The ring queued the claimed wake, the worker typed it,
    /// and the next sweep's replay typed it again because the receipt
    /// carried no id to close the owed intent. A typed wake is closed by
    /// its own receipt; the sweep never re-types a wake a worker holds.
    #[tokio::test]
    async fn a_typed_wake_is_closed_by_its_receipt_not_retyped_by_the_sweep() {
        let dir = std::env::temp_dir().join(format!("dbrt-no-retype-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let (tx, mut rx) = tokio::sync::mpsc::channel(16);
        let mut host = MockHost::new(1_700_000_000);
        host.script.push_back(vec![Effect::Prompt {
            pin: "p".into(),
            line: "urgent-wake".into(),
            event_id: Some("bus-1".into()),
        }]);
        let (sink, sent) = MockSink::new();
        let mut sinks = crate::sinks::SinkManager::new(tx);
        sinks.add_sink("hc", Box::new(sink));
        let mut brain = Brain::new(
            BrainConfig::new("w"),
            host,
            crate::store::FileStore::new(&dir),
            sinks,
        );
        brain
            .dispatch(BrainMsg::ToronCursor {
                pin: "p".into(),
                cursor_us: Some(0),
                cursor_ids: Vec::new(),
                read_at_secs: 1_700_000_000,
            })
            .await;
        for _ in 0..16 {
            tokio::task::yield_now().await;
        }
        assert_eq!(sent.lock().unwrap().len(), 1, "the ring types once");
        // A sweep that runs before the receipt is folded must not re-type.
        brain.dispatch(BrainMsg::Sweep { now: 1_700_000_001 }).await;
        for _ in 0..16 {
            tokio::task::yield_now().await;
        }
        assert_eq!(
            sent.lock().unwrap().len(),
            1,
            "the sweep never re-types a held wake"
        );
        // The worker's receipt names the wake and closes it.
        let receipt = rx.try_recv().expect("the worker reports Delivered");
        assert!(
            matches!(&receipt, BrainMsg::Delivered { event_id: Some(id), .. } if id == "bus-1"),
            "the receipt carries the wake id: {receipt:?}"
        );
        brain.dispatch(receipt).await;
        assert!(
            !brain.owed.contains_key("bus-1"),
            "the receipt closes the owed wake"
        );
        brain.dispatch(BrainMsg::Sweep { now: 1_700_000_002 }).await;
        for _ in 0..16 {
            tokio::task::yield_now().await;
        }
        assert_eq!(
            sent.lock().unwrap().len(),
            1,
            "still one [wake] for one mail"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The live path: the ring came from a watch line, whose arm used to
    /// drop the wake id on the way to the sink.
    #[tokio::test]
    async fn a_watch_ring_is_not_retyped_by_the_next_sweep() {
        let dir = std::env::temp_dir().join(format!("dbrt-watch-retype-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let (tx, mut rx) = tokio::sync::mpsc::channel(16);
        let mut host = MockHost::new(1_700_000_000);
        host.script.push_back(vec![Effect::Prompt {
            pin: "p".into(),
            line: "urgent-wake".into(),
            event_id: Some("bus-3".into()),
        }]);
        let (sink, sent) = MockSink::new();
        let mut sinks = crate::sinks::SinkManager::new(tx);
        sinks.add_sink("hc", Box::new(sink));
        let mut brain = Brain::new(
            BrainConfig::new("w"),
            host,
            crate::store::FileStore::new(&dir),
            sinks,
        );
        brain
            .dispatch(BrainMsg::Watch(
                r#"{"id":"bus-3","kind":9,"created_at":1700000000,"tags":[]}"#.into(),
            ))
            .await;
        for _ in 0..16 {
            tokio::task::yield_now().await;
        }
        assert_eq!(sent.lock().unwrap().len(), 1, "the watch ring types once");
        brain.dispatch(BrainMsg::Sweep { now: 1_700_000_001 }).await;
        for _ in 0..16 {
            tokio::task::yield_now().await;
        }
        assert_eq!(sent.lock().unwrap().len(), 1, "the sweep never re-types it");
        let receipt = rx.try_recv().expect("receipt");
        brain.dispatch(receipt).await;
        assert!(!brain.owed.contains_key("bus-3"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn only_rows_settled_for_good_release_the_fetch_cursor() {
        let rung = |kind: &str| Effect::Audit {
            kind: kind.into(),
            pin: "p".into(),
            detail: serde_json::Value::Null,
        };
        assert!(super::rows_all_settled(&[rung("already_rung")], 1));
        assert!(super::rows_all_settled(
            &[rung("already_rung"), rung("already-pulled")],
            2
        ));
        assert!(
            !super::rows_all_settled(&[rung("already_rung")], 2),
            "one row still open"
        );
        assert!(
            !super::rows_all_settled(&[rung("already_rung"), rung("deferred-owns-it")], 1),
            "a deferral still owns delivery"
        );
        assert!(!super::rows_all_settled(&[], 0), "no rows is not a settle");
        assert!(!super::rows_all_settled(
            &[Effect::Prompt {
                pin: "p".into(),
                line: "l".into(),
                event_id: None
            }],
            1
        ));
    }

    /// A busy refusal hands the wake back: it stays owed and the sweep may
    /// replay it, exactly as before the receipt fix.
    #[tokio::test]
    async fn a_refused_wake_stays_owed_for_the_sweep() {
        let dir = std::env::temp_dir().join(format!("dbrt-refused-owed-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let (tx, _rx) = tokio::sync::mpsc::channel(16);
        let mut host = MockHost::new(1_700_000_000);
        host.script.push_back(vec![Effect::Prompt {
            pin: "p".into(),
            line: "busy-wake".into(),
            event_id: Some("bus-2".into()),
        }]);
        let (sink, _sent) = MockSink::new();
        let mut sinks = crate::sinks::SinkManager::new(tx);
        sinks.add_sink("hc", Box::new(sink));
        let mut brain = Brain::new(
            BrainConfig::new("w"),
            host,
            crate::store::FileStore::new(&dir),
            sinks,
        );
        brain
            .dispatch(BrainMsg::ToronCursor {
                pin: "p".into(),
                cursor_us: Some(0),
                cursor_ids: Vec::new(),
                read_at_secs: 1_700_000_000,
            })
            .await;
        assert!(brain.inflight.contains_key("bus-2"), "queued wake is held");
        brain
            .dispatch(BrainMsg::PromptRefused {
                pin: "p".into(),
                line: "busy-wake".into(),
                event_id: Some("bus-2".into()),
            })
            .await;
        assert!(
            !brain.inflight.contains_key("bus-2"),
            "refusal hands it back"
        );
        assert!(
            brain.owed.contains_key("bus-2"),
            "and it stays owed for replay"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn ordinary_owed_with_foreign_owner_still_does_not_replay() {
        let dir =
            std::env::temp_dir().join(format!("dbrt-ordinary-foreign-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let store = crate::store::FileStore::new(&dir);
        store
            .append_journal(
                "w",
                &serde_json::json!({}),
                &serde_json::json!([]),
                serde_json::json!({
                    "stage": "claim_intent",
                    "event_id": "ordinary-crash-id",
                    "pin": "p",
                    "line": "ordinary-wake"
                }),
                &["p".to_string()],
            )
            .expect("journal");

        let (tx, _rx) = tokio::sync::mpsc::channel(16);
        let mut host = MockHost::new(1_700_000_001);
        host.wake_owners
            .insert("ordinary-crash-id".into(), "foreign".into());
        let (sink, sent) = MockSink::new();
        let mut sinks = crate::sinks::SinkManager::new(tx);
        sinks.add_sink("hc", Box::new(sink));
        let mut brain = Brain::new(BrainConfig::new("w"), host, store, sinks);
        brain.dispatch(BrainMsg::Sweep { now: 1_700_000_002 }).await;
        for _ in 0..16 {
            tokio::task::yield_now().await;
        }
        assert!(
            sent.lock().unwrap().is_empty(),
            "only a fallback intent waives the owner check"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Death on the bell restarts before a watch that was already queued.
    /// If Died were `blocking_send`'d onto that channel, the watch would tick first.
    #[tokio::test]
    async fn death_bell_restarts_while_a_watch_is_still_queued() {
        let dir = std::env::temp_dir().join(format!("died-bell-brain-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let (tx, rx) = tokio::sync::mpsc::channel(1);
        tx.try_send(BrainMsg::Watch("still-queued".into())).unwrap();
        let bell = crate::msg::DiedBell::new();
        bell.ring();
        let order = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let host = BellOrderHost {
            order: order.clone(),
        };
        let sinks = crate::sinks::SinkManager::new(tx.clone());
        let brain = Brain::new(
            BrainConfig::new("bell"),
            host,
            crate::store::FileStore::new(&dir),
            sinks,
        )
        .with_died_bell(bell);
        let run = tokio::spawn(brain.run(rx));
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        let _ = tx.send(BrainMsg::Shutdown).await;
        let _ = tokio::time::timeout(std::time::Duration::from_secs(2), run).await;
        let got = order.lock().expect("order").clone();
        assert_eq!(got.first().map(String::as_str), Some("died"), "{got:?}");
        let restart_at = got
            .iter()
            .position(|s| s == "restart")
            .unwrap_or_else(|| panic!("{got:?}"));
        if let Some(watch_at) = got.iter().position(|s| s == "watch") {
            assert!(restart_at < watch_at, "{got:?}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// bd-mjjgd: the live roster is a rex process fan-out, so the sweep must not
    /// read it every second. It reads it only when a ring waits on an answer,
    /// and at most once per LIVE_PINS_EVERY_SECS.
    #[tokio::test]
    async fn sweep_reads_live_pins_only_for_waiting_rings_and_throttled() {
        struct CountHost {
            calls: std::sync::Arc<std::sync::atomic::AtomicUsize>,
        }
        impl Host for CountHost {
            fn tick(&mut self, _msg: &BrainMsg) -> Vec<crate::host::Effect> {
                Vec::new()
            }
            fn now_unix(&self) -> u64 {
                1_000
            }
            fn live_pins(&self) -> Option<Vec<String>> {
                self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Some(vec!["CyanCove".to_string()])
            }
            fn fetch_inbox(&self, _pin: &str, _since: &str) -> Vec<serde_json::Value> {
                Vec::new()
            }
            fn scan_ack_sla(&mut self) -> Vec<String> {
                Vec::new()
            }
            fn restart_wake(&mut self) -> bool {
                false
            }
        }
        let dir = std::env::temp_dir().join(format!("live-pins-brain-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (tx, _rx) = tokio::sync::mpsc::channel(crate::BRAIN_CAP);
        let mut brain = Brain::new(
            BrainConfig::new("live-pins"),
            CountHost {
                calls: calls.clone(),
            },
            FileStore::new(dir.clone()),
            SinkManager::new(tx),
        );
        let count = || calls.load(std::sync::atomic::Ordering::SeqCst);

        for now in 1_000..1_010 {
            brain.dispatch(BrainMsg::Sweep { now }).await;
        }
        assert_eq!(count(), 0, "no ring waits, so the roster is never read");

        brain.hear.note_inject("CyanCove", None, 1_010);
        for now in 1_010..1_020 {
            brain.dispatch(BrainMsg::Sweep { now }).await;
        }
        assert_eq!(
            count(),
            1,
            "a waiting ring reads the roster once, then waits"
        );

        brain
            .dispatch(BrainMsg::Sweep {
                now: 1_010 + LIVE_PINS_EVERY_SECS,
            })
            .await;
        assert_eq!(count(), 2, "the next read comes after the throttle window");

        brain.hear.note_heard_pin("CyanCove");
        brain
            .dispatch(BrainMsg::Sweep {
                now: 1_010 + 3 * LIVE_PINS_EVERY_SECS,
            })
            .await;
        assert_eq!(count(), 2, "an answered ring stops the reads");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// bd-jhz8x.2 arm (a)+(c): a blocked pane past the window reaches the
    /// CAPTAIN as one observe line carrying its lesson, once per episode; a
    /// resolved block re-rings on a recurrence. This is what replaces the
    /// `wave-observe` seat.
    #[tokio::test]
    async fn a_blocked_pane_escalates_to_the_captain_once_per_episode() {
        struct ObserveHost {
            captain: Option<String>,
        }
        impl Host for ObserveHost {
            fn tick(&mut self, _msg: &BrainMsg) -> Vec<crate::host::Effect> {
                Vec::new()
            }
            fn now_unix(&self) -> u64 {
                1_000
            }
            fn pins(&self) -> Vec<String> {
                vec!["CyanCove".to_string()]
            }
            fn captain_pin(&self) -> Option<String> {
                self.captain.clone()
            }
            fn fetch_inbox(&self, _pin: &str, _since: &str) -> Vec<serde_json::Value> {
                Vec::new()
            }
            fn scan_ack_sla(&mut self) -> Vec<String> {
                Vec::new()
            }
            fn restart_wake(&mut self) -> bool {
                false
            }
        }
        let dir = std::env::temp_dir().join(format!("observe-brain-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let (tx, _rx) = tokio::sync::mpsc::channel(crate::BRAIN_CAP);
        let sinks = SinkManager::new(tx.clone());
        let (sink, sent) = MockSink::new();
        let mut brain = Brain::new(
            BrainConfig::new("observe"),
            ObserveHost {
                captain: Some("SlateHarbor".to_string()),
            },
            FileStore::new(dir.clone()),
            sinks,
        );
        brain.sinks.add_sink("hc", Box::new(sink));

        // Blocked at t=1000; the window is 600s.
        brain
            .dispatch(BrainMsg::PlaneStatus {
                pin: "CyanCove".into(),
                status: "blocked".into(),
                now_us: 1_700_000_000_000_000,
            })
            .await;
        // The sink worker is its own task, so "nothing sent" needs a settle
        // window and "sent" needs a wait — never a bare len() right after.
        async fn settle() {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        async fn wait_for(
            sent: &std::sync::Arc<std::sync::Mutex<Vec<(String, String)>>>,
            want: usize,
        ) {
            tokio::time::timeout(std::time::Duration::from_secs(5), async {
                loop {
                    if sent.lock().unwrap_or_else(|e| e.into_inner()).len() >= want {
                        return;
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
                }
            })
            .await
            .unwrap_or_else(|_| panic!("expected {want} escalation line(s)"));
        }

        brain.dispatch(BrainMsg::Sweep { now: 1_599 }).await;
        settle().await;
        assert!(
            sent.lock().unwrap_or_else(|e| e.into_inner()).is_empty(),
            "under the window nothing escalates"
        );
        brain.dispatch(BrainMsg::Sweep { now: 1_600 }).await;
        wait_for(&sent, 1).await;
        let lines: Vec<String> = sent
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .map(|(pin, line)| format!("{pin}|{line}"))
            .collect();
        assert_eq!(lines.len(), 1, "one escalation: {lines:?}");
        assert!(lines[0].starts_with("SlateHarbor|"), "{lines:?}");
        assert!(lines[0].contains("[observe] blocked-bead"), "{lines:?}");
        assert!(
            lines[0].contains("lesson:"),
            "the lesson rides along: {lines:?}"
        );

        // Same episode: silent on the next sweep.
        brain.dispatch(BrainMsg::Sweep { now: 1_900 }).await;
        settle().await;
        assert_eq!(
            sent.lock().unwrap_or_else(|e| e.into_inner()).len(),
            1,
            "one ring per episode"
        );

        // Resolved, then blocked again: a new episode rings again.
        brain
            .dispatch(BrainMsg::PlaneStatus {
                pin: "CyanCove".into(),
                status: "idle".into(),
                now_us: 1_700_000_000_000_000,
            })
            .await;
        brain.dispatch(BrainMsg::Sweep { now: 2_000 }).await;
        brain
            .dispatch(BrainMsg::PlaneStatus {
                pin: "CyanCove".into(),
                status: "blocked".into(),
                now_us: 1_700_000_000_000_000,
            })
            .await;
        brain.dispatch(BrainMsg::Sweep { now: 2_601 }).await;
        wait_for(&sent, 2).await;
        assert_eq!(
            sent.lock().unwrap_or_else(|e| e.into_inner()).len(),
            2,
            "a recurrence is a new episode"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// bd-jhz8x.2 arm (c): a `[fork] <bead>: <question>` SUBJECT reaches the
    /// captain once per bead, with the question as evidence. Two forks on one
    /// bead are still one episode; a normal subject is never a fork.
    #[tokio::test]
    async fn a_fork_subject_escalates_to_the_captain_once_per_bead() {
        struct ForkHost;
        impl Host for ForkHost {
            fn tick(&mut self, _msg: &BrainMsg) -> Vec<crate::host::Effect> {
                Vec::new()
            }
            fn now_unix(&self) -> u64 {
                1_000
            }
            fn pins(&self) -> Vec<String> {
                vec!["CyanCove".to_string()]
            }
            fn captain_pin(&self) -> Option<String> {
                Some("SlateHarbor".to_string())
            }
            fn fetch_inbox(&self, _pin: &str, _since: &str) -> Vec<serde_json::Value> {
                Vec::new()
            }
            fn scan_ack_sla(&mut self) -> Vec<String> {
                Vec::new()
            }
            fn restart_wake(&mut self) -> bool {
                false
            }
        }
        let dir = std::env::temp_dir().join(format!("fork-brain-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let (tx, _rx) = tokio::sync::mpsc::channel(crate::BRAIN_CAP);
        let sinks = SinkManager::new(tx.clone());
        let (sink, sent) = MockSink::new();
        let mut brain = Brain::new(
            BrainConfig::new("fork"),
            ForkHost,
            FileStore::new(dir.clone()),
            sinks,
        );
        brain.sinks.add_sink("hc", Box::new(sink));

        brain
            .dispatch(BrainMsg::InboxFetched {
                pin: "CyanCove".into(),
                rows: vec![
                    serde_json::json!({"subject": "[fork] bd-a: fix here or hand over?"}),
                    serde_json::json!({"subject": "[fork] bd-a: or split the bead?"}),
                    serde_json::json!({"subject": "bd-b: not a fork"}),
                ],
            })
            .await;
        brain.dispatch(BrainMsg::Sweep { now: 1_100 }).await;
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                if !sent.lock().unwrap_or_else(|e| e.into_inner()).is_empty() {
                    return;
                }
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the fork reaches the captain");
        let lines: Vec<String> = sent
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .map(|(pin, line)| format!("{pin}|{line}"))
            .collect();
        assert_eq!(lines.len(), 1, "one episode per bead: {lines:?}");
        assert!(
            lines[0].starts_with("SlateHarbor|[observe] fork bd-a:"),
            "{lines:?}"
        );
        assert!(lines[0].contains("fix here or hand over?"), "{lines:?}");
        assert!(lines[0].contains("lesson:"), "{lines:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// bd-jhz8x.2 arm (b): a request-release the holder never answered inside
    /// one lease period reaches the captain once, with holder, bead and age;
    /// the response clears it, and a later ask is a fresh episode.
    #[tokio::test]
    async fn an_unanswered_release_request_escalates_to_the_captain_once() {
        struct ReleaseHost;
        impl Host for ReleaseHost {
            fn tick(&mut self, _msg: &BrainMsg) -> Vec<crate::host::Effect> {
                Vec::new()
            }
            fn now_unix(&self) -> u64 {
                1_000
            }
            fn pins(&self) -> Vec<String> {
                vec!["CyanCove".to_string()]
            }
            fn captain_pin(&self) -> Option<String> {
                Some("SlateHarbor".to_string())
            }
            fn fetch_inbox(&self, _pin: &str, _since: &str) -> Vec<serde_json::Value> {
                Vec::new()
            }
            fn scan_ack_sla(&mut self) -> Vec<String> {
                Vec::new()
            }
            fn restart_wake(&mut self) -> bool {
                false
            }
        }
        let dir = std::env::temp_dir().join(format!("release-brain-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let (tx, _rx) = tokio::sync::mpsc::channel(crate::BRAIN_CAP);
        let sinks = SinkManager::new(tx.clone());
        let (sink, sent) = MockSink::new();
        let mut brain = Brain::new(
            BrainConfig::new("release"),
            ReleaseHost,
            FileStore::new(dir.clone()),
            sinks,
        );
        brain.sinks.add_sink("hc", Box::new(sink));

        // asked at t=2000s by BoldBay, held by CyanCove, on bd-a.
        let request = serde_json::json!({
            "subject": "p2p:request-release src/a.rs",
            "sender": "BoldBay",
            "created_ts_us": 2_000_000_000i64,
            "body": r#"{"verb":"request-release","path":"src/a.rs","bead":"bd-a"}"#,
        });
        brain
            .dispatch(BrainMsg::InboxFetched {
                pin: "CyanCove".into(),
                rows: vec![request.clone()],
            })
            .await;
        brain.dispatch(BrainMsg::Sweep { now: 2_179 }).await;
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert!(
            sent.lock().unwrap_or_else(|e| e.into_inner()).is_empty(),
            "under one lease period it is just a request"
        );
        brain.dispatch(BrainMsg::Sweep { now: 2_180 }).await;
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                if !sent.lock().unwrap_or_else(|e| e.into_inner()).is_empty() {
                    return;
                }
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the unanswered ask reaches the captain");
        let lines: Vec<String> = sent
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .map(|(pin, line)| format!("{pin}|{line}"))
            .collect();
        assert_eq!(lines.len(), 1, "one ring per episode: {lines:?}");
        assert!(
            lines[0].starts_with("SlateHarbor|[observe] reservation-ladder src/a.rs:"),
            "{lines:?}"
        );
        for field in ["CyanCove", "bd-a", "180s", "BoldBay"] {
            assert!(lines[0].contains(field), "missing {field}: {lines:?}");
        }

        // Answered: the ask is cleared, never repeats.
        brain
            .dispatch(BrainMsg::InboxFetched {
                pin: "BoldBay".into(),
                rows: vec![serde_json::json!({
                    "subject": "p2p:release-response src/a.rs",
                    "sender": "CyanCove",
                })],
            })
            .await;
        brain.dispatch(BrainMsg::Sweep { now: 2_300 }).await;
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert_eq!(
            sent.lock().unwrap_or_else(|e| e.into_inner()).len(),
            1,
            "an answered ask is silent"
        );

        // A LATER ask on the same path is a new episode.
        brain
            .dispatch(BrainMsg::InboxFetched {
                pin: "CyanCove".into(),
                rows: vec![serde_json::json!({
                    "subject": "p2p:request-release src/a.rs",
                    "sender": "BoldBay",
                    "created_ts_us": 2_400_000_000i64,
                    "body": r#"{"verb":"request-release","path":"src/a.rs","bead":"bd-a"}"#,
                })],
            })
            .await;
        brain.dispatch(BrainMsg::Sweep { now: 2_580 }).await;
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                if sent.lock().unwrap_or_else(|e| e.into_inner()).len() >= 2 {
                    return;
                }
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("a recurrence rings again");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// bd-1i8c: the brain must hand the inbox fetch to the host's OFF-LOOP
    /// lane, never fetch inline.
    ///
    /// The brain is a SINGLE-SERIAL writer: an inline fetch parked it for
    /// the whole scan (one CLI per pin, each with its own ceiling), so the
    /// wake channel filled and real wake lines were DROPPED (live: 196,167
    /// forwarded, 27,791 brain_full, 1,879 dropped). The rows re-enter as
    /// `InboxFetched` messages instead.
    ///
    /// The host's inline `fetch_inbox` and `scan_ack_sla` PANIC here: an
    /// inline fetch must fail this test, not merely change its output.
    #[tokio::test]
    async fn brain_hands_the_inbox_fetch_off_the_dispatch() {
        struct FetchHost {
            handed: std::sync::Arc<std::sync::Mutex<Vec<(String, String)>>>,
            scanned: std::sync::Arc<std::sync::atomic::AtomicBool>,
        }
        impl Host for FetchHost {
            fn tick(&mut self, _msg: &BrainMsg) -> Vec<crate::host::Effect> {
                vec![crate::host::Effect::FetchInbox]
            }
            fn now_unix(&self) -> u64 {
                1
            }
            fn fetch_inbox(&self, _pin: &str, _since: &str) -> Vec<serde_json::Value> {
                panic!("bd-1i8c: the brain must not fetch inline");
            }
            fn scan_ack_sla(&mut self) -> Vec<String> {
                panic!("bd-1i8c: the brain must not scan the SLA inline");
            }
            fn fetch_inbox_detached(
                &mut self,
                pins: Vec<(String, String)>,
            ) -> Vec<(String, Vec<serde_json::Value>)> {
                self.handed.lock().expect("handed").extend(pins);
                Vec::new()
            }
            fn scan_ack_sla_detached(&mut self) -> Vec<String> {
                self.scanned
                    .store(true, std::sync::atomic::Ordering::SeqCst);
                Vec::new()
            }
            fn restart_wake(&mut self) -> bool {
                false
            }
            fn pins(&self) -> Vec<String> {
                vec!["AmberOwl".to_string()]
            }
        }
        let handed = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let scanned = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let host = FetchHost {
            handed: handed.clone(),
            scanned: scanned.clone(),
        };
        let dir = std::env::temp_dir().join(format!("dbrt-1i8c-brain-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let (tx, _rx) = tokio::sync::mpsc::channel(4);
        let mut brain = Brain::new(
            BrainConfig::new("dbrt-1i8c"),
            host,
            crate::store::FileStore::new(&dir),
            crate::sinks::SinkManager::new(tx),
        );
        brain.dispatch(BrainMsg::Sweep { now: 1 }).await;
        let handed = handed.lock().expect("handed").clone();
        assert_eq!(
            handed.len(),
            1,
            "the sweep must hand the (pin, since) pair to the off-loop lane: {handed:?}"
        );
        assert_eq!(handed[0].0, "AmberOwl", "the pin is the sweep's pin");
        assert!(
            !handed[0].1.is_empty(),
            "the hand-off carries the cursor, not an empty window"
        );
        assert!(
            !scanned.load(std::sync::atomic::Ordering::SeqCst),
            "a sweep does not scan the SLA"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Live S4 (child 8d26): every sweep handed every pin to the off-loop
    /// fetch again before the last result had been dispatched. A pin with
    /// unread mail returns rows each time, and each InboxFetched costs a
    /// blocking toron cursor read, so results queued faster than the brain
    /// drained them and the wake lines behind them (the S4 mention) sat in
    /// the channel for minutes. One fetch per pin at a time.
    #[tokio::test]
    async fn a_pin_is_not_fetched_again_before_its_last_fetch_is_dispatched() {
        struct FetchHost {
            handed: std::sync::Arc<std::sync::Mutex<Vec<(String, String)>>>,
        }
        impl Host for FetchHost {
            fn tick(&mut self, _msg: &BrainMsg) -> Vec<crate::host::Effect> {
                vec![crate::host::Effect::FetchInbox]
            }
            fn now_unix(&self) -> u64 {
                1
            }
            fn fetch_inbox(&self, _: &str, _: &str) -> Vec<serde_json::Value> {
                Vec::new()
            }
            fn scan_ack_sla(&mut self) -> Vec<String> {
                Vec::new()
            }
            fn fetch_inbox_detached(
                &mut self,
                pins: Vec<(String, String)>,
            ) -> Vec<(String, Vec<serde_json::Value>)> {
                self.handed.lock().expect("handed").extend(pins);
                Vec::new()
            }
            fn scan_ack_sla_detached(&mut self) -> Vec<String> {
                Vec::new()
            }
            fn restart_wake(&mut self) -> bool {
                false
            }
            fn pins(&self) -> Vec<String> {
                vec!["AmberOwl".to_string()]
            }
        }
        let handed = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let dir = std::env::temp_dir().join(format!("dbrt-inflight-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let (tx, _rx) = tokio::sync::mpsc::channel(4);
        let mut brain = Brain::new(
            BrainConfig::new("dbrt-inflight"),
            FetchHost {
                handed: handed.clone(),
            },
            crate::store::FileStore::new(&dir),
            crate::sinks::SinkManager::new(tx),
        );
        let count = || handed.lock().expect("handed").len();
        brain.dispatch(BrainMsg::Sweep { now: 1 }).await;
        brain.dispatch(BrainMsg::Sweep { now: 4 }).await;
        brain.dispatch(BrainMsg::Sweep { now: 7 }).await;
        assert_eq!(count(), 1, "no second fetch while the first is in flight");
        brain
            .dispatch(BrainMsg::InboxFetched {
                pin: "AmberOwl".into(),
                rows: Vec::new(),
            })
            .await;
        brain.dispatch(BrainMsg::Sweep { now: 10 }).await;
        assert_eq!(count(), 2, "the result frees the pin for the next fetch");
        brain.dispatch(BrainMsg::Sweep { now: 100 }).await;
        assert_eq!(count(), 3, "a fetch that never reports back is retried");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Effect law: the brain does not wait on the toron cursor. A fetched
    /// batch asks a detached read and parks; a Watch line dispatched while the
    /// read is out folds at once; the answer message then releases the batch.
    #[tokio::test]
    async fn a_detached_cursor_read_does_not_hold_the_brain() {
        let name = "detached-cursor";
        let (mut brain, _rx, _tx) = test_brain(name, vec![vec![], vec![], vec![], vec![]]);
        brain.host.detach_cursor_reads = true;
        let row = serde_json::json!({
            "id": "m1", "subject": "done", "importance": "normal",
            "created_ts_us": 1_700_000_000_000_000_i64, "tags": [["mid", "m1"]],
        });
        brain
            .dispatch(BrainMsg::InboxFetched {
                pin: "PinA".into(),
                rows: vec![row],
            })
            .await;
        assert_eq!(
            brain.host.detached_reads,
            ["PinA"],
            "the read was handed off"
        );
        assert!(
            !journal_kinds(name).iter().any(|k| k == "InboxFetched"),
            "the batch waits for the answer instead of reading inline"
        );
        brain
            .dispatch(BrainMsg::Watch(job_line(1_796_447_306)))
            .await;
        assert!(
            journal_kinds(name).iter().any(|k| k == "Watch"),
            "a watch line folds while the read is out"
        );
        brain
            .dispatch(BrainMsg::ToronCursor {
                pin: "PinA".into(),
                cursor_us: None,
                cursor_ids: Vec::new(),
                read_at_secs: 1,
            })
            .await;
        let kinds = journal_kinds(name);
        assert!(kinds.iter().any(|k| k == "ToronCursor"), "{kinds:?}");
        assert!(
            kinds.iter().any(|k| k == "InboxFetched"),
            "the answer releases the parked batch: {kinds:?}"
        );
    }

    struct BellOrderHost {
        order: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    }

    impl Host for BellOrderHost {
        fn tick(&mut self, msg: &BrainMsg) -> Vec<crate::host::Effect> {
            let label = match msg {
                BrainMsg::Died => "died",
                BrainMsg::Watch(_) => "watch",
                _ => "other",
            };
            self.order.lock().expect("order").push(label.to_string());
            Vec::new()
        }
        fn now_unix(&self) -> u64 {
            1
        }
        fn fetch_inbox(&self, _: &str, _: &str) -> Vec<serde_json::Value> {
            Vec::new()
        }
        fn scan_ack_sla(&mut self) -> Vec<String> {
            Vec::new()
        }
        /// bd-1i8c: the order host has no mailbox — the default (inline)
        /// fetch is the honest shape for it.
        fn fetch_inbox_detached(
            &mut self,
            _pins: Vec<(String, String)>,
        ) -> Vec<(String, Vec<serde_json::Value>)> {
            Vec::new()
        }
        /// bd-1i8c: same — no SLA set to scan.
        fn scan_ack_sla_detached(&mut self) -> Vec<String> {
            Vec::new()
        }
        fn restart_wake(&mut self) -> bool {
            self.order.lock().expect("order").push("restart".into());
            true
        }
    }

    /// bd-y40k: the three-way straggler diagnosis, pure. Starvation wins on
    /// age (the bead's rule: stale = starved); growth is only consulted
    /// while the wake is recent, because a moving age already answers.
    #[test]
    fn liveness_classifies_starved_churning_lost_wake() {
        use super::{LivenessVerdict, STARVATION_THRESHOLD_MS, classify_liveness};
        assert!(
            matches!(
                classify_liveness(STARVATION_THRESHOLD_MS, false),
                LivenessVerdict::Starved { .. }
            ),
            "age at threshold is starved"
        );
        assert!(
            matches!(
                classify_liveness(10_200, false),
                LivenessVerdict::Starved { .. }
            ),
            "a whole budget without a wake is starved"
        );
        assert!(
            matches!(
                classify_liveness(80, true),
                LivenessVerdict::Churning { .. }
            ),
            "recent wake + growing count = backlog churn"
        );
        assert!(
            matches!(
                classify_liveness(80, false),
                LivenessVerdict::LostWake { .. }
            ),
            "recent wake + flat count across the probe = parked after one wake"
        );
        assert!(
            LivenessVerdict::LostWake { age_ms: 80 }
                .describe()
                .contains("parked, mid-exit-path, or mid-dispatch"),
            "LostWake names all three candidates: {}",
            LivenessVerdict::LostWake { age_ms: 80 }.describe()
        );
        assert!(
            LivenessVerdict::Starved { age_ms: 10_200 }
                .describe()
                .contains("dispatch"),
            "Starved points at the slow-dispatch-warn cross-check: {}",
            LivenessVerdict::Starved { age_ms: 10_200 }.describe()
        );
    }

    /// The probe follows the substituted clock: touch stamps virtual now,
    /// sleeps advance it, and age reads the gap since the last touch. A
    /// brain that never touches again crosses the starvation threshold.
    #[tokio::test(start_paused = true)]
    async fn liveness_touch_tracks_wakes_and_age_on_the_clock() {
        use super::{BrainLiveness, STARVATION_THRESHOLD_MS, classify_liveness};
        let liv = BrainLiveness::new();
        liv.touch();
        tokio::time::sleep(std::time::Duration::from_millis(3_000)).await;
        liv.touch();
        let age = liv.age_ms(tokio::time::Instant::now());
        assert_eq!(liv.wakes(), 2, "one count per wake");
        assert!(age < 100, "just touched: age {age}ms");
        tokio::time::sleep(std::time::Duration::from_millis(5_000)).await;
        let age = liv.age_ms(tokio::time::Instant::now());
        assert!(
            age >= STARVATION_THRESHOLD_MS,
            "parked 5s: age {age}ms crosses the threshold"
        );
        assert!(
            matches!(
                classify_liveness(age, false),
                super::LivenessVerdict::Starved { .. }
            ),
            "parked classifies starved"
        );
    }

    /// A fresh probe starts at wake-zero-with-creation-baseline: age is 0
    /// right after construction/touch and never underflows.
    #[tokio::test(start_paused = true)]
    async fn liveness_fresh_probe_reads_age_zero() {
        let liv = super::BrainLiveness::new();
        liv.touch();
        assert_eq!(liv.age_ms(tokio::time::Instant::now()), 0);
        assert_eq!(liv.wakes(), 1);
    }

    fn test_brain(
        name: &str,
        script: Vec<Vec<Effect>>,
    ) -> (
        Brain<MockHost>,
        tokio::sync::mpsc::Receiver<BrainMsg>,
        tokio::sync::mpsc::Sender<BrainMsg>,
    ) {
        let dir = std::env::temp_dir().join(format!("dbrt-brain-{}-{}", std::process::id(), name));
        let _ = std::fs::remove_dir_all(&dir);
        let (tx, rx) = tokio::sync::mpsc::channel(crate::BRAIN_CAP);
        let mut host = MockHost::new(1_000_000);
        host.script = VecDeque::from(script);
        let sinks = SinkManager::new(tx.clone());
        let brain = Brain::new(BrainConfig::new("w"), host, FileStore::new(dir), sinks);
        (brain, rx, tx)
    }

    fn journal_kinds(name: &str) -> Vec<String> {
        let dir = std::env::temp_dir().join(format!("dbrt-brain-{}-{}", std::process::id(), name));
        let raw =
            std::fs::read_to_string(FileStore::new(&dir).journal_file("w")).unwrap_or_default();
        raw.lines()
            .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
            .filter_map(|v| v["msg"]["rt_kind"].as_str().map(str::to_string))
            .collect()
    }

    fn job_line(created_at: u64) -> String {
        serde_json::json!({
            "kind": 43001,
            "id": "4341b93c30047c42bc92ebed15ee333184ca1d95b25c9a00ca61ffdc9819d742",
            "pubkey": "b328f0359d80d58563d35b1543fc9cde4efa3615d0302b470b4897a0761f4066",
            "content": "",
            "tags": [["p", "a".repeat(64)], ["assignee", "IvoryBluff"]],
            "created_at": created_at,
        })
        .to_string()
    }

    fn journal_rows(name: &str) -> Vec<serde_json::Value> {
        let dir = std::env::temp_dir().join(format!("dbrt-brain-{}-{}", std::process::id(), name));
        std::fs::read_to_string(FileStore::new(&dir).journal_file("w"))
            .unwrap_or_default()
            .lines()
            .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
            .collect()
    }

    /// Live S4 rows: the child held plane cursor 1796447060 and had seen mail
    /// watch ids; the job event at 1796447306 must reach the fold and journal.
    #[tokio::test]
    async fn a_job_event_newer_than_the_plane_cursor_is_folded_and_journaled() {
        let name = "job-after-cursor";
        let (mut brain, _rx, _tx) = test_brain(name, vec![vec![]]);
        brain.wake.plane_s_cursor_us = Some(1_796_447_060_000_000);
        for n in 0..8 {
            brain.remember_watch_id(format!("{n:064x}"));
        }
        brain
            .dispatch(BrainMsg::Watch(job_line(1_796_447_306)))
            .await;
        let rows = journal_rows(name);
        assert!(
            rows.iter().any(|r| r["msg"]["rt_kind"] == "Watch"
                && r["executed"]["effect"]["watch_id"]
                    == "4341b93c30047c42bc92ebed15ee333184ca1d95b25c9a00ca61ffdc9819d742"),
            "the job event must journal a decided Watch row: {rows:?}"
        );
    }

    /// No event may vanish: every dropped repeat or history line journals one
    /// row naming why, not only the one that advances the dedup high-water.
    #[tokio::test]
    async fn every_dropped_watch_line_journals_its_reason() {
        let name = "watch-drop-reasons";
        let (mut brain, _rx, _tx) = test_brain(name, vec![vec![], vec![], vec![]]);
        brain
            .dispatch(BrainMsg::Watch(job_line(1_796_447_306)))
            .await;
        brain
            .dispatch(BrainMsg::Watch(job_line(1_796_447_306)))
            .await;
        let older = serde_json::json!({
            "kind": 43001, "id": "b".repeat(64), "pubkey": "p", "content": "",
            "tags": [], "created_at": 1_796_447_100,
        })
        .to_string();
        brain.dispatch(BrainMsg::Watch(older.clone())).await;
        brain.dispatch(BrainMsg::Watch(older)).await;
        let reasons: Vec<String> = journal_rows(name)
            .iter()
            .filter(|r| r["executed"]["stage"] == "dedup")
            .map(|r| {
                r["executed"]["reason"]
                    .as_str()
                    .unwrap_or("none")
                    .to_string()
            })
            .collect();
        assert_eq!(
            reasons,
            ["redelivered", "history", "history"],
            "one reason row per dropped line: {reasons:?}"
        );
    }

    /// Live S4: a Watch decision with targets and no effect at all (class Job,
    /// targets 1, actions []) must say why in the row, not read as a lost line.
    #[tokio::test]
    async fn a_decision_with_targets_and_no_effect_says_so() {
        let name = "targets-no-effect";
        let (mut brain, _rx, _tx) = test_brain(name, vec![vec![]]);
        brain.host.seed_pin("PinA", None);
        let line = serde_json::json!({
            "kind": 43001, "id": "37f74eea".repeat(8), "pubkey": "p",
            "content": "", "tags": [["p", "PinA"]], "created_at": 1_796_458_653,
        })
        .to_string();
        brain.dispatch(BrainMsg::Watch(line)).await;
        let rows = journal_rows(name);
        let row = rows
            .iter()
            .find(|r| r["msg"]["rt_kind"] == "Watch")
            .expect("a Watch row");
        assert_eq!(row["executed"]["effect"]["targets"], 1);
        assert!(
            row["executed"]["effect"]["note"]
                .as_str()
                .is_some_and(|n| n.contains("no prompt, digest or audit")),
            "the row names the empty fold: {row}"
        );
    }

    /// bd-0uzrq.20: an unroutable pin's rows used to hold the cursor, so every
    /// sweep refetched them — live: one toron round trip every ~3s for the
    /// captain's pin, each returning rows nobody could route. The pin is parked
    /// now: 60 sweeps at 3s across 180s fetch it once per backoff window, not
    /// 60 times, and the same row set journals ONE typed unroutable row.
    #[tokio::test]
    async fn bd20_unroutable_pin_is_fetched_once_per_backoff_window() {
        let name = "bd20-unroutable-backoff";
        let script: Vec<Vec<Effect>> = (0..200).map(|_| vec![Effect::FetchInbox]).collect();
        let (mut brain, _rx, _tx) = test_brain(name, script);
        brain.host.pin_list = vec!["SlateHarbor".to_string()];
        brain.host.unroutable.insert("SlateHarbor".to_string());
        // A wake the fold never decides, and no timestamp to advance a cursor
        // to: the live shape that refetched the same rows forever.
        let rows = vec![serde_json::json!({
            "id": "m1",
            "subject": "brief from the human",
            "sender": "SlateHarbor",
        })];
        let t0 = 1_000_000u64;
        for step in [0u64, 20, 40] {
            let at = t0 + step * 3;
            let floor = doorbell_core::redelivery_floor_rfc3339(at);
            brain
                .host
                .inbox
                .insert(("SlateHarbor".to_string(), floor), rows.clone());
        }
        for step in 0..60u64 {
            brain.dispatch(BrainMsg::Sweep { now: t0 + step * 3 }).await;
        }
        let fetches = brain
            .host
            .fetch_calls
            .load(std::sync::atomic::Ordering::Relaxed);
        assert_eq!(
            fetches, 3,
            "180s of sweeps at a 60s backoff is three probes, not sixty"
        );
        let dir = std::env::temp_dir().join(format!("dbrt-brain-{}-{}", std::process::id(), name));
        let raw =
            std::fs::read_to_string(FileStore::new(&dir).journal_file("w")).unwrap_or_default();
        assert_eq!(
            raw.lines()
                .filter(|line| line.contains("\"unroutable\""))
                .count(),
            1,
            "the same row set is reported once, not once per window: {raw}"
        );
    }

    /// The backoff is for pins with NO route only. A routable pin must keep the
    /// every-sweep fetch that rings its mail — parking it would starve a real
    /// crew wake.
    #[tokio::test]
    async fn bd20_routable_pin_still_fetches_every_sweep() {
        let name = "bd20-routable-every-sweep";
        let script: Vec<Vec<Effect>> = (0..10).map(|_| vec![Effect::FetchInbox]).collect();
        let (mut brain, _rx, _tx) = test_brain(name, script);
        brain.host.pin_list = vec!["PinA".to_string()];
        for step in 0..10u64 {
            brain
                .dispatch(BrainMsg::Sweep {
                    now: 1_000_000 + step * 3,
                })
                .await;
            brain.fetch_inflight.clear();
        }
        assert_eq!(
            brain
                .host
                .fetch_calls
                .load(std::sync::atomic::Ordering::Relaxed),
            10,
            "a routable pin is polled every sweep its last result has landed, backoff or not"
        );
    }

    /// The other half of the contract (bd-0uzrq.20): a ROUTABLE pin whose rows
    /// the fold does not decide keeps its cursor, so the next sweep re-reads
    /// them. That hold is how a wake survives until the pane can take it, and
    /// it must never be parked like an unroutable pin.
    #[tokio::test]
    async fn bd20_routable_pin_keeps_its_cursor_on_undecided_rows() {
        let name = "bd20-routable-hold";
        let script: Vec<Vec<Effect>> = (0..4).map(|_| vec![Effect::FetchInbox]).collect();
        let (mut brain, _rx, _tx) = test_brain(name, script);
        brain.host.pin_list = vec!["PinA".to_string()];
        let rows = vec![serde_json::json!({
            "id": "m1",
            "subject": "brief from a peer",
            "sender": "Peer",
            "created_ts_us": 1_000_000_500i64,
        })];
        let t0 = 1_000_000u64;
        for step in [0u64, 1] {
            let floor = doorbell_core::redelivery_floor_rfc3339(t0 + step);
            brain
                .host
                .inbox
                .insert(("PinA".to_string(), floor), rows.clone());
        }
        brain.dispatch(BrainMsg::Sweep { now: t0 }).await;
        brain.dispatch(BrainMsg::Sweep { now: t0 + 1 }).await;
        assert!(
            !brain.wake.since_by_pin.contains_key("PinA"),
            "a routable pin keeps its cursor while its rows are undecided"
        );
        assert_eq!(
            brain
                .host
                .fetch_calls
                .load(std::sync::atomic::Ordering::Relaxed),
            2,
            "and it is re-read on every sweep, not parked"
        );
    }

    /// bd-0uzrq.17: the status lane is polled BEFORE mail. With one channel a
    /// status queued behind a backlog of mail-bound dispatches reached the fold
    /// 76-155s late (live 16:16-16:19Z) and the idle edge it carried drained
    /// nothing. A `Shutdown` already queued on the mail lane is the sharpest
    /// form of that backlog: FIFO would end the loop before the status is ever
    /// seen, and the biased lane must journal the status instead.
    #[tokio::test]
    async fn a_status_lane_overtakes_mail_already_queued() {
        let (brain, rx, tx) = test_brain("lane-order", vec![]);
        let (status_tx, status_rx) = tokio::sync::mpsc::channel(4);
        tx.send(BrainMsg::Shutdown).await.expect("mail lane");
        status_tx
            .send(BrainMsg::PlaneStatus {
                pin: "PinA".into(),
                status: "idle".into(),
                now_us: 1_700_000_000_000_000,
            })
            .await
            .expect("status lane");
        brain.run_with_status(rx, Some(status_rx)).await;
        let kinds = journal_kinds("lane-order");
        assert!(
            kinds.iter().any(|k| k == "PlaneStatus"),
            "the status overtook the queued shutdown: {kinds:?}"
        );
    }

    /// A ring loaded from disk has no pending entry, so only the pin→npub
    /// map can clear it when the agent replies. Live: SwiftBay answered and
    /// the status still reported it unanswered until the host index filled
    /// that map at start.
    #[tokio::test]
    async fn a_seeded_unanswered_pin_clears_when_its_known_npub_is_heard() {
        let dir = std::env::temp_dir().join(format!("dbrt-brain-seed-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let store = FileStore::new(&dir);
        store.save_unanswered("w", &["SwiftBay".to_string()]);
        let mut host = MockHost::new(1_000_000);
        host.npubs.insert("SwiftBay".into(), "ab12".into());
        let (tx, _rx) = tokio::sync::mpsc::channel(crate::BRAIN_CAP);
        let sinks = SinkManager::new(tx);
        let mut brain = Brain::new(BrainConfig::new("w"), host, store, sinks);
        assert_eq!(brain.hear.unanswered_pins(), vec!["SwiftBay".to_string()]);
        brain.hear.note_heard_pubkey("AB12");
        assert!(
            brain.hear.unanswered_pins().is_empty(),
            "the seeded ring must carry the host-known npub"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The post-start gap: the host index learns the npub AFTER `Brain::new`
    /// (registry refresh on the 1s tick), so the seeded pin's map entry is
    /// empty until a sweep refreshes it. Without the refresh the late reply
    /// never clears the pin — it only expires at `UNANSWERED_SECS`.
    #[tokio::test]
    async fn sweep_refreshes_a_late_learned_npub_so_the_seeded_pin_clears_on_reply() {
        let dir = std::env::temp_dir().join(format!("dbrt-brain-sweep-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let store = FileStore::new(&dir);
        store.save_unanswered("w", &["LatePin".to_string()]);
        let host = MockHost::new(1_000_000);
        let (tx, _rx) = tokio::sync::mpsc::channel(crate::BRAIN_CAP);
        let sinks = SinkManager::new(tx);
        let mut brain = Brain::new(BrainConfig::new("w"), host, store, sinks);
        assert_eq!(brain.hear.unanswered_pins(), vec!["LatePin".to_string()]);
        // The host index learns the npub after start.
        brain.host.npubs.insert("LatePin".into(), "cd34".into());
        // An unknown npub keeps today's behavior: the pin stays.
        brain.hear.note_heard_pubkey("zzzz");
        assert_eq!(brain.hear.unanswered_pins(), vec!["LatePin".to_string()]);
        brain.dispatch(BrainMsg::Sweep { now: 1_000_001 }).await;
        brain.hear.note_heard_pubkey("CD34");
        assert!(
            brain.hear.unanswered_pins().is_empty(),
            "the sweep must refresh the pin→npub map for unanswered pins"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// rv23 #3: an idle sweep decides nothing, so it writes no journal row
    /// (it was ~1 row/s, and the journal is what `/health` folds). The beat
    /// still lands, in the sweep stamp. A sweep that DOES decide journals.
    #[tokio::test]
    async fn an_idle_sweep_writes_no_journal_row_but_stamps_the_beat() {
        let name = "rv23-idle-sweep";
        let audit = Effect::Audit {
            kind: "k".into(),
            pin: "p".into(),
            detail: serde_json::json!({}),
        };
        let (mut brain, _rx, _tx) = test_brain(
            name,
            vec![
                vec![Effect::FetchInbox],
                vec![],
                vec![Effect::FetchInbox, audit],
            ],
        );
        brain.dispatch(BrainMsg::Sweep { now: 1_000_001 }).await;
        brain.dispatch(BrainMsg::Sweep { now: 1_000_002 }).await;
        assert!(
            journal_kinds(name).is_empty(),
            "two no-op sweeps, no rows: {:?}",
            journal_kinds(name)
        );
        let dir = std::env::temp_dir().join(format!("dbrt-brain-{}-{}", std::process::id(), name));
        let stamp = FileStore::new(&dir).sweep_stamp_file("w");
        assert_eq!(
            std::fs::read_to_string(&stamp).unwrap().trim(),
            "1000002",
            "the beat is stamped every sweep"
        );
        brain.dispatch(BrainMsg::Sweep { now: 1_000_003 }).await;
        assert_eq!(journal_kinds(name), vec!["Sweep".to_string()]);
    }

    /// rv23 #3: an empty inbox fetch that decides nothing is not a row; a
    /// fetch that brought rows back is.
    #[tokio::test]
    async fn an_empty_inbox_fetch_writes_no_journal_row() {
        let name = "rv23-empty-fetch";
        let (mut brain, _rx, _tx) = test_brain(name, vec![]);
        brain
            .dispatch(BrainMsg::InboxFetched {
                pin: "p".into(),
                rows: vec![],
            })
            .await;
        assert!(journal_kinds(name).is_empty(), "{:?}", journal_kinds(name));
        brain
            .dispatch(BrainMsg::InboxFetched {
                pin: "p".into(),
                rows: vec![serde_json::json!({"id": 1, "created_ts": "2026-10-23T00:00:00Z"})],
            })
            .await;
        // The fold decides on a fresh pull-cursor read, so a deciding fetch
        // journals the ToronCursor answer ahead of the InboxFetched row.
        assert_eq!(
            journal_kinds(name),
            vec!["ToronCursor".to_string(), "InboxFetched".to_string()]
        );
    }

    /// bd-nuf2: Brain::run exits inside the drain budget with a hung
    /// endpoint — Shutdown breaks the loop, the digest flushes, the sink
    /// join gives up on the straggler, the drain journals, and the report
    /// returns. Multi-thread: the stall blocks a thread, like the live
    /// 30s CLI send.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn brain_run_exits_inside_budget_with_hung_endpoint() {
        let (mut brain, rx, tx) = test_brain("drain", vec![]);
        let (mut sink, _sent) = MockSink::new();
        sink.stall_ms = 12_000;
        brain.sinks.add_sink("hc", Box::new(sink));
        brain.sinks.send("hc", "p", "slow").await;
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        tx.send(BrainMsg::Shutdown).await.expect("shutdown queues");
        let report = tokio::time::timeout(std::time::Duration::from_secs(8), brain.run(rx))
            .await
            .expect("run must exit inside budget with a hung endpoint");
        let _ = report;
    }

    /// bd-3mrc: graceful shutdown journals the drain AND boot still resumes.
    /// Crash-resume is pinned by crash_abort_restart_...; this pins the drain
    /// path end to end: endpoint down parks the sink, queued intents drain into
    /// the journaled drain row, reboot on the same store refolds budgets and
    /// logs the resume row. If the drain row ever stops riding journal() or
    /// pre-delivery journaling regresses, this goes red while crash stays green.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn graceful_shutdown_boot_still_resumes_drained_prompts() {
        use std::collections::VecDeque;
        let dir = std::env::temp_dir().join(format!("dbrt-graceful-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mk = || {
            let (tx, rx) = tokio::sync::mpsc::channel(crate::BRAIN_CAP);
            let mut host = MockHost::new(1_000_000);
            host.script = VecDeque::from(vec![
                vec![Effect::Prompt {
                    event_id: None,
                    pin: "p".into(),
                    line: "m1".into(),
                }],
                vec![Effect::Prompt {
                    event_id: None,
                    pin: "p".into(),
                    line: "m2".into(),
                }],
                vec![Effect::Prompt {
                    event_id: None,
                    pin: "p".into(),
                    line: "m3".into(),
                }],
            ]);
            let sinks = SinkManager::new(tx.clone());
            let brain = Brain::new(BrainConfig::new("w"), host, FileStore::new(&dir), sinks);
            (brain, rx, tx)
        };
        let (mut a, rx, tx) = mk();
        let (mut sink, _sent) = MockSink::new();
        sink.fail_after = Some(0);
        a.sinks.add_sink("hc", Box::new(sink));
        tx.send(BrainMsg::Watch("{\"kind\":9}".into()))
            .await
            .expect("watch queues");
        tx.send(BrainMsg::Fact {
            summary: "x".into(),
        })
        .await
        .expect("fact queues");
        tx.send(BrainMsg::Fact {
            summary: "y".into(),
        })
        .await
        .expect("fact queues");
        tx.send(BrainMsg::Shutdown).await.expect("shutdown queues");
        let report = tokio::time::timeout(std::time::Duration::from_secs(8), a.run(rx))
            .await
            .expect("run must exit on shutdown");
        assert_eq!(
            report.undelivered.len(),
            1,
            "the first failure parks the sink and the rest shed to digest by design; the queued remainder must drain as undelivered"
        );
        let journal = std::fs::read_to_string(FileStore::new(&dir).journal_file("w")).unwrap();
        assert!(
            journal.contains("\"stage\":\"drain\"") && journal.contains("\"undelivered\":1"),
            "drain row journals the set: {journal}"
        );
        drop(report);
        let (b, _rx2, _tx2) = mk();
        let budget = b.budgets.get("p").expect("refolded budget row");
        assert_eq!(budget.prompts.len(), 3, "all three grants refolded");
        let journal = std::fs::read_to_string(FileStore::new(&dir).journal_file("w")).unwrap();
        assert!(
            journal.contains("\"stage\":\"resume\""),
            "boot logs its resume row: {journal}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// bd-zzgb: a dispatch outliving the warn bound must be NAMED while it
    /// still runs (the drain prints this before the process exits) and must
    /// NOT be cancelled — a mid-write abort corrupts, and the budget is what
    /// exits us. The work still runs to completion after the warn.
    #[tokio::test(start_paused = true)]
    async fn slow_dispatch_warns_once_and_still_finishes() {
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen_c = seen.clone();
        super::run_dispatch_with_slow_warn(
            "sweep",
            async { tokio::time::sleep(std::time::Duration::from_secs(30)).await },
            move |label| seen_c.lock().unwrap().push(label.to_string()),
        )
        .await;
        assert_eq!(seen.lock().unwrap().join(","), "sweep");
    }

    #[tokio::test(start_paused = true)]
    async fn fast_dispatch_never_warns() {
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen_c = seen.clone();
        super::run_dispatch_with_slow_warn("fact", std::future::ready(()), move |label| {
            seen_c.lock().unwrap().push(label.to_string())
        })
        .await;
        assert!(seen.lock().unwrap().is_empty(), "fast dispatch stays quiet");
    }

    /// bd-burk: the exit-path note must name the step, the workspace, the
    /// dispatch backlog it cleared, and the elapsed time — that note IS the
    /// pin (doorbell.log's last line for a straggler = the step holding it).
    #[test]
    fn exit_step_note_names_the_blocking_step_with_backlog_and_time() {
        let note = super::ExitStep::FlushDigest.note("flywheel/flywheel-flywheel", 41, 12);
        assert!(note.contains("exit: flush digest"), "{note}");
        assert!(note.contains("flywheel/flywheel-flywheel"), "{note}");
        assert!(note.contains("dispatched=41"), "{note}");
        assert!(note.contains("+12ms"), "{note}");
    }

    /// The step strings are what operators grep for — pin them, and force
    /// every new exit step to be spelled through the enum (no bare literals
    /// at the call sites).
    #[test]
    fn exit_step_labels_are_stable() {
        use super::ExitStep::*;
        assert_eq!(ShutdownReceived.as_str(), "shutdown received");
        assert_eq!(FlushDigest.as_str(), "flush digest");
        assert_eq!(SinkShutdown.as_str(), "sink shutdown");
        assert_eq!(JournalUndelivered.as_str(), "journal undelivered");
        assert_eq!(Complete.as_str(), "exit complete");
    }

    /// The backlog discriminator: a Brain that logs "shutdown received" with
    /// a huge dispatched count ate its 10s clearing a deep queue (no single
    /// slow dispatch exists); one that NEVER logs it was parked pre-break
    /// (timer flush or undelivered Shutdown).
    #[test]
    fn shutdown_received_note_carries_the_dispatch_backlog() {
        let note = super::ExitStep::ShutdownReceived.note("flywheel/flywheel-flywheel", 41, 10_230);
        assert!(note.contains("shutdown received"), "{note}");
        assert!(note.contains("dispatched=41"), "{note}");
        assert!(note.contains("+10230ms"), "{note}");
    }

    /// bd-adms: `toron ack-sla` re-reports every corr still past SLA, so an
    /// unchanged backlog re-fired the same wake ~1440x/day (live: `count: 89`
    /// on every beat) — noise that buries a genuine regression. Only a CHANGE
    /// is news.
    /// bd-w98c residual: the SlaFired hit list is a real reducer Msg. When
    /// the tick answers FetchInbox, the brain pipes rows back as
    /// InboxFetched (same shape as the sweep/acksla live arms) — that
    /// re-entry is what registers overdue corrs on the ladder.
    #[tokio::test]
    async fn sla_fired_fetch_answer_pipes_rows_back() {
        let (mut brain, _rx, _tx) = test_brain(
            "sla-pipe",
            vec![
                vec![
                    Effect::Audit {
                        kind: "ack-sla-hit".into(),
                        pin: String::new(),
                        detail: serde_json::json!({ "overdue": ["c-1"] }),
                    },
                    Effect::FetchInbox,
                ],
                vec![],
            ],
        );
        brain.host.pin_list = vec!["p".into()];
        let floor = doorbell_core::redelivery_floor_rfc3339(brain.host.now);
        brain.host.inbox.insert(
            ("p".into(), floor),
            vec![serde_json::json!({
                "id": "m1", "corr": "c-1", "ack_required": true,
                "importance": "high", "read_ts_us": null, "created_ts": "2026-09-16T23:59:00.000000Z"
            })],
        );
        brain
            .dispatch(BrainMsg::SlaFired {
                posts: vec!["c-1".into()],
            })
            .await;
        assert_eq!(
            brain.host.tick_log.len(),
            3,
            "hit list must pipe the inbox fold, not stop at the audit: {:?}",
            brain.host.tick_log
        );
        assert!(
            brain.host.tick_log[1].starts_with("ToronCursor"),
            "a fresh pull-cursor read precedes the fold (peek semantics): {:?}",
            brain.host.tick_log
        );
        assert!(
            brain.host.tick_log[2].starts_with("InboxFetched"),
            "rows re-enter as InboxFetched: {:?}",
            brain.host.tick_log
        );
    }

    /// bd-qcnuo: a plugin delivery the unread fetch never saw (empty rows,
    /// because the seat already pulled it) must still reach the brain as a
    /// rung fact keyed by mail id, exactly once per id.
    #[tokio::test]
    async fn empty_fetch_feeds_plugin_delivery_rung_fact_once() {
        let (mut brain, _rx, _tx) = test_brain("plugin-rung", vec![vec![], vec![], vec![]]);
        brain.host.pin_list = vec!["p".into()];
        brain.host.scripted_plugin_deliveries = vec!["m1".into()];
        brain
            .dispatch(BrainMsg::InboxFetched {
                pin: "p".into(),
                rows: vec![],
            })
            .await;
        assert!(
            brain
                .host
                .tick_log
                .iter()
                .any(|t| t.starts_with("PluginDelivered")),
            "empty fetch must still feed the delivery-log rung fact: {:?}",
            brain.host.tick_log
        );
        assert!(
            journal_kinds("plugin-rung").contains(&"PluginDelivered".to_string()),
            "the rung fact must be journaled: {:?}",
            journal_kinds("plugin-rung")
        );
        brain
            .dispatch(BrainMsg::InboxFetched {
                pin: "p".into(),
                rows: vec![],
            })
            .await;
        assert_eq!(
            brain
                .host
                .tick_log
                .iter()
                .filter(|t| t.starts_with("PluginDelivered"))
                .count(),
            1,
            "a second empty fetch must not re-feed the same delivery: {:?}",
            brain.host.tick_log
        );
    }

    /// bd-yc6jf: a ring-time toron ask re-enters through dispatch. Scripted
    /// folds (the fold's own max() decision is pinned in doorbell-core);
    /// the brain owns the ask-answer-re-dispatch wiring and journals the
    /// answer row before anything it decides is delivered.
    #[tokio::test]
    async fn toron_cursor_answer_reenters_through_dispatch() {
        let (mut brain, _rx, _tx) = test_brain(
            "toron-cursor-pipe",
            vec![
                vec![Effect::ReadToronCursor {
                    pin: "BlueRidge".into(),
                }],
                vec![],
            ],
        );
        brain.host.toron_cursor = Some(1_700_000_000_000_000);
        brain.dispatch(BrainMsg::Watch("{\"kind\":9}".into())).await;
        assert_eq!(
            brain.host.tick_log.len(),
            2,
            "watch asks, answer re-ticks: {:?}",
            brain.host.tick_log
        );
        assert!(
            brain.host.tick_log[1].contains("ToronCursor")
                && brain.host.tick_log[1].contains("Some(1700000000000000)"),
            "the answered cursor feeds the re-tick: {:?}",
            brain.host.tick_log
        );
        assert!(
            journal_kinds("toron-cursor-pipe").contains(&"ToronCursor".to_string()),
            "the answer is journaled before anything it decides"
        );
    }

    /// bd-cursor-reask-dropped-15ail: a re-ask emitted while answering must
    /// be executed through the same reader as the watch hook, not dropped.
    /// Dropping it left the pin parked with cursor_inflight set forever.
    #[tokio::test]
    async fn toron_cursor_reask_while_answering_is_executed() {
        let (mut brain, _rx, _tx) = test_brain(
            "toron-cursor-reask",
            vec![vec![Effect::ReadToronCursor {
                pin: "BlueRidge".into(),
            }]],
        );
        brain
            .on_toron_cursor("BlueRidge".into(), Some(0), Vec::new(), 1_700_000_000)
            .await;
        assert_eq!(
            brain.host.tick_log.len(),
            2,
            "the answer re-tick must answer the re-ask: {:?}",
            brain.host.tick_log
        );
        assert!(
            brain.host.tick_log[1].contains("ToronCursor"),
            "the re-ask re-enters as a ToronCursor answer: {:?}",
            brain.host.tick_log
        );
        let audit = std::fs::read_to_string(brain.store.audit_file("w")).unwrap_or_default();
        assert!(
            !audit.contains("toron-cursor-ask-dropped"),
            "an executed re-ask is not a loud drop: {audit}"
        );
    }

    /// bd-cursor-reask-dropped-15ail: a broken reader that re-asks on every
    /// answer is bounded, and the cut-off is loud rather than an endless loop.
    #[tokio::test]
    async fn toron_cursor_reask_loop_is_bounded_and_loud() {
        let (mut brain, _rx, _tx) = test_brain(
            "toron-cursor-reask-bound",
            vec![
                vec![Effect::ReadToronCursor {
                    pin: "BlueRidge".into(),
                }],
                vec![Effect::ReadToronCursor {
                    pin: "BlueRidge".into(),
                }],
                vec![Effect::ReadToronCursor {
                    pin: "BlueRidge".into(),
                }],
            ],
        );
        brain
            .on_toron_cursor("BlueRidge".into(), Some(0), Vec::new(), 1_700_000_000)
            .await;
        assert_eq!(
            brain.host.tick_log.len(),
            2,
            "two answer rounds, then the bound cuts the loop: {:?}",
            brain.host.tick_log
        );
        let audit = std::fs::read_to_string(brain.store.audit_file("w")).unwrap_or_default();
        assert!(
            audit.contains("toron-cursor-ask-dropped"),
            "the cut-off is a loud miss: {audit}"
        );
    }

    /// bd-ba4nl host-level fake toron: the brain's `Host` seam backed by the
    /// REAL doorbell-core reducer, with a fake clock and a fake cursor reader.
    /// The test drives the production dispatch path (InboxFetched →
    /// PlaneStatus → Sweep), so it proves the drain-time read is asked and
    /// answered through the host, never reused from arrival time.
    struct DrainHost {
        model: doorbell_core::DoorbellModel,
        now_secs: u64,
        cursor: Option<i64>,
        effects: Vec<Vec<Effect>>,
    }

    impl DrainHost {
        fn new(now_secs: u64, cursor: Option<i64>) -> Self {
            let model = doorbell_core::DoorbellModel {
                project: "flywheel".into(),
                ..Default::default()
            };
            Self {
                model,
                now_secs,
                cursor,
                effects: Vec::new(),
            }
        }
        fn recent(&self, from: usize) -> Vec<&Effect> {
            self.effects[from..].iter().flatten().collect()
        }
    }

    impl Host for DrainHost {
        fn tick(&mut self, msg: &BrainMsg) -> Vec<Effect> {
            use doorbell_core::{DoorbellAction as A, DoorbellMsg as M};
            let core_msg = match msg {
                BrainMsg::Watch(line) => M::WatchNdjson { line: line.clone() },
                BrainMsg::PlaneStatus { pin, status, .. } => M::PlaneStatus {
                    pin: pin.clone(),
                    status: status.clone(),
                    now_us: self.now_secs.saturating_mul(1_000_000),
                },
                BrainMsg::Sweep { now } => M::Sweep {
                    now_us: now.saturating_mul(1_000_000),
                },
                BrainMsg::ToronCursor {
                    pin,
                    cursor_us,
                    cursor_ids,
                    read_at_secs,
                } => M::ToronCursor {
                    pin: pin.clone(),
                    cursor_us: *cursor_us,
                    cursor_ids: cursor_ids.clone(),
                    read_at_secs: *read_at_secs,
                },
                BrainMsg::InboxFetched { pin, rows } => M::InboxRows {
                    pin: pin.clone(),
                    rows: rows.clone(),
                },
                _ => return Vec::new(),
            };
            let (next, actions) = doorbell_core::tick(&self.model, &core_msg);
            self.model = next;
            let effects: Vec<Effect> = actions
                .into_iter()
                .map(|a| match a {
                    A::Prompt {
                        pin,
                        line,
                        event_id,
                    } => Effect::Prompt {
                        pin,
                        line,
                        event_id,
                    },
                    A::FetchInbox => Effect::FetchInbox,
                    A::ReadToronCursor { pin } => Effect::ReadToronCursor { pin },
                    A::CheckAckSla => Effect::CheckAckSla,
                    A::RestartWatch => Effect::RestartWatch,
                    A::Audit { kind, pin, detail } => Effect::Audit {
                        kind,
                        pin,
                        detail: serde_json::json!(detail),
                    },
                    A::Digest { pin, line, why } => Effect::Digest { pin, line, why },
                    A::FactMiss { why } => Effect::Audit {
                        kind: "fact_miss".into(),
                        pin: String::new(),
                        detail: serde_json::json!({ "why": why }),
                    },
                })
                .collect();
            self.effects.push(effects.clone());
            effects
        }
        fn now_unix(&self) -> u64 {
            self.now_secs
        }
        fn read_toron_cursor(&self, _pin: &str) -> (Option<i64>, Vec<String>) {
            (self.cursor, Vec::new())
        }
        fn fetch_inbox(&self, _pin: &str, _since: &str) -> Vec<serde_json::Value> {
            Vec::new()
        }
        fn scan_ack_sla(&mut self) -> Vec<String> {
            Vec::new()
        }
        fn restart_wake(&mut self) -> bool {
            false
        }
    }

    fn drain_brain(now_secs: u64, cursor: Option<i64>, name: &str) -> Brain<DrainHost> {
        let dir = std::env::temp_dir().join(format!("dbrt-drain-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let (tx, _rx) = tokio::sync::mpsc::channel(crate::BRAIN_CAP);
        Brain::new(
            BrainConfig::new("bd-ba4nl"),
            DrainHost::new(now_secs, cursor),
            FileStore::new(dir),
            SinkManager::new(tx),
        )
    }

    async fn queue_mail_wake(brain: &mut Brain<DrainHost>, pin: &str, created_us: i64) {
        brain
            .host
            .model
            .statuses
            .insert(pin.to_string(), "working".to_string());
        let row = serde_json::json!({
            "created_ts_us": created_us,
            "importance": "normal",
            "wake": "tasked",
            "sender": "SlateHarbor",
            "subject": "mail",
            "body": "body",
        });
        brain
            .dispatch(BrainMsg::InboxFetched {
                pin: pin.to_string(),
                rows: vec![row],
            })
            .await;
    }

    /// (1) The fake cursor is past the row at FETCH time: the fetch-time read
    /// proves it pulled, so the mail is dropped with one already-pulled audit
    /// and never queues — the idle edge has nothing to ask about and rings
    /// nothing. (Pre-peek-semantics this parked until the drain asked.)
    #[tokio::test]
    async fn host_drain_read_past_the_row_drops_the_mail_wake() {
        let now = 1_700_000_000u64;
        let row_us = 1_699_999_900_000_000i64;
        let mut brain = drain_brain(now, Some(row_us + 1), "drop");
        queue_mail_wake(&mut brain, "BlueRidge", row_us).await;
        assert!(
            !brain
                .host
                .effects
                .iter()
                .flatten()
                .any(|e| matches!(e, Effect::Prompt { .. })),
            "a pulled wake must not ring, queued or not"
        );
        assert_eq!(
            brain
                .host
                .effects
                .iter()
                .flatten()
                .filter(|e| matches!(e, Effect::Audit { kind, .. } if kind == "already-pulled"))
                .count(),
            1,
            "exactly one already-pulled audit, at fetch time"
        );
        let from = brain.host.effects.len();
        brain
            .dispatch(BrainMsg::PlaneStatus {
                pin: "BlueRidge".into(),
                status: "idle".into(),
                now_us: 1_700_000_000_000_000,
            })
            .await;
        let recent = brain.host.recent(from);
        assert!(
            !recent.iter().any(|e| matches!(
                e,
                Effect::ReadToronCursor { pin } if pin == "BlueRidge"
            )),
            "nothing queued, so the idle edge asks nothing: {recent:?}"
        );
        assert!(
            !recent.iter().any(|e| matches!(e, Effect::Prompt { .. })),
            "mail past the fetch-time cursor must not ring: {recent:?}"
        );
    }

    /// (2) Same flow with the cursor still below the row: the drain-time read
    /// says unread, so exactly one Prompt is delivered.
    #[tokio::test]
    async fn host_drain_read_below_the_row_rings_once() {
        let now = 1_700_000_000u64;
        let row_us = 1_699_999_900_000_000i64;
        let mut brain = drain_brain(now, Some(row_us - 1), "ring");
        queue_mail_wake(&mut brain, "BlueRidge", row_us).await;
        let from = brain.host.effects.len();
        brain
            .dispatch(BrainMsg::PlaneStatus {
                pin: "BlueRidge".into(),
                status: "idle".into(),
                now_us: 1_700_000_000_000_000,
            })
            .await;
        let prompts = brain
            .host
            .recent(from)
            .into_iter()
            .filter(|e| matches!(e, Effect::Prompt { .. }))
            .count();
        assert_eq!(prompts, 1, "an unread drain-time mail rings once");
    }

    /// (3) The reader never answers: the queue stays parked (no ring at the
    /// idle edge, nor before the bound) and one Prompt fires only after a
    /// Sweep past 3s, with the loud toron-cursor-unavailable audit.
    #[tokio::test]
    async fn host_drain_with_no_read_rings_only_after_the_bound() {
        let now = 1_700_000_000u64;
        let row_us = 1_699_999_900_000_000i64;
        let mut brain = drain_brain(now, None, "timeout");
        queue_mail_wake(&mut brain, "BlueRidge", row_us).await;
        let from = brain.host.effects.len();
        brain
            .dispatch(BrainMsg::PlaneStatus {
                pin: "BlueRidge".into(),
                status: "idle".into(),
                now_us: 1_700_000_000_000_000,
            })
            .await;
        let recent = brain.host.recent(from);
        assert!(
            recent
                .iter()
                .any(|e| matches!(e, Effect::ReadToronCursor { .. })),
            "the drain must ask even when no reader is available: {recent:?}"
        );
        assert!(
            !recent.iter().any(|e| matches!(e, Effect::Prompt { .. })),
            "without an answer the queue is parked, not dropped or rung: {recent:?}"
        );
        brain.dispatch(BrainMsg::Sweep { now: now + 2 }).await;
        assert!(
            !brain
                .host
                .recent(from)
                .iter()
                .any(|e| matches!(e, Effect::Prompt { .. })),
            "2s is inside the 3s bound: still parked"
        );
        brain.dispatch(BrainMsg::Sweep { now: now + 4 }).await;
        let recent = brain.host.recent(from);
        assert_eq!(
            recent
                .iter()
                .filter(|e| matches!(e, Effect::Prompt { .. }))
                .count(),
            1,
            "past the bound, exactly one fail-toward-delivery ring: {recent:?}"
        );
        assert!(
            recent.iter().any(|e| matches!(
                e,
                Effect::Audit { kind, .. } if kind == "toron-cursor-unavailable"
            )),
            "the timeout ring is loud: {recent:?}"
        );
    }

    /// brief AmberGorge-1796301091737137: a fetched mail the seat already
    /// pulled (pull cursor past it; read_ts stays null because toron next
    /// never marks read) must not ring. The fold decides on a fresh
    /// pull-cursor read taken at fetch time (peek semantics), never on a
    /// stale cached cursor or the row's read flag.
    #[tokio::test]
    async fn inbox_fetch_of_pulled_mail_with_null_read_ts_does_not_ring() {
        let now = 1_700_000_000u64;
        let row_us = 1_699_999_900_000_000i64;
        // cursor past the row: toron next already pulled it.
        let mut brain = drain_brain(now, Some(row_us + 1), "pulled-null-read");
        brain
            .host
            .model
            .statuses
            .insert("BlueRidge".into(), "idle".into());
        let from = brain.host.effects.len();
        brain
            .dispatch(BrainMsg::InboxFetched {
                pin: "BlueRidge".into(),
                rows: vec![serde_json::json!({
                    "id": "m-pulled",
                    "created_ts_us": row_us,
                    "read_ts_us": null,
                    "importance": "normal",
                    "sender": "SlateHarbor",
                    "subject": "[crew] done",
                    "body": "receipt",
                })],
            })
            .await;
        let recent = brain.host.recent(from);
        assert!(
            !recent
                .iter()
                .any(|e| matches!(e, Effect::Prompt { pin, .. } if pin == "BlueRidge")),
            "pulled mail with null read_ts must not ring: {recent:?}"
        );
        assert!(
            recent
                .iter()
                .any(|e| matches!(e, Effect::Audit { kind, .. } if kind == "already-pulled")),
            "one already-pulled audit: {recent:?}"
        );
    }

    /// bd-cursor-reask-dropped-15ail: the skew case through the production
    /// dispatch with the REAL core and a fake clock. A future-dated mail
    /// parks and asks once; the stale answer (host clock >5s behind the
    /// event) rings it and never emits a second ask for anything to drop.
    #[tokio::test]
    async fn host_skew_mail_rings_once_without_a_second_ask() {
        let now = 1_700_000_000u64;
        let mut brain = drain_brain(now, Some(0), "skew");
        let npub = "00112233445566778899aabbccddeeff00112233445566778899aabbccddeeff";
        brain
            .host
            .model
            .index
            .insert_pin("BlueRidge".into(), Some(npub.to_string()));
        brain
            .host
            .model
            .statuses
            .insert("BlueRidge".into(), "idle".into());
        let watch = format!(
            r#"{{"kind":9,"id":"wake-skew-host-1","pubkey":"senderpk","created_at":1800000000,"tags":[["p","{npub}"],["t","flywheel"],["h","thread-1"],["toron-kind","mail-delivered"],["thread","thread-1"],["importance","normal"],["from","SlateHarbor"],["mid","msg-skew-host-1"]],"content":"mail"}}"#
        );
        let from = brain.host.effects.len();
        brain.dispatch(BrainMsg::Watch(watch)).await;
        let recent = brain.host.recent(from);
        assert_eq!(
            recent
                .iter()
                .filter(|e| matches!(e, Effect::ReadToronCursor { .. }))
                .count(),
            1,
            "one ask per burst, even under skew: {recent:?}"
        );
        assert_eq!(
            recent
                .iter()
                .filter(|e| matches!(e, Effect::Prompt { pin, .. } if pin == "BlueRidge"))
                .count(),
            1,
            "the stale answer rings the pinned mail exactly once: {recent:?}"
        );
        let toron_ticks = brain
            .host
            .effects
            .iter()
            .enumerate()
            .filter(|(i, _)| *i >= from)
            .count();
        assert!(
            toron_ticks >= 2,
            "ask and answer both re-tick the real core: {} ticks",
            toron_ticks
        );
    }

    #[tokio::test]
    async fn sla_refire_is_a_delta_not_a_repeat() {
        let (mut brain, _rx, _tx) = test_brain(
            "sla-delta",
            (0..8).map(|_| vec![Effect::CheckAckSla]).collect(),
        );
        let overdue = |ids: &[&str]| ids.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        brain.host.sla = overdue(&["corr-1", "corr-2"]);
        brain.on_ack_sla(1_000).await;
        brain.host.sla = overdue(&["corr-1", "corr-2"]);
        brain.on_ack_sla(1_060).await;
        brain.host.sla = overdue(&["corr-1", "corr-2", "corr-3"]);
        brain.on_ack_sla(1_120).await;
        brain.host.sla = Vec::new();
        brain.on_ack_sla(1_180).await;

        let audit = std::fs::read_to_string(brain.store.audit_file("w")).unwrap();
        let fired = audit.matches("\"ack_sla_fired\"").count();
        assert_eq!(
            fired, 2,
            "two changes, two audits (not one per beat): {audit}"
        );
        assert!(
            audit.contains("\"ack_sla_cleared\""),
            "the backlog clearing is named once: {audit}"
        );
    }

    #[tokio::test]
    async fn decided_before_delivery_write_ahead() {
        let prompt = Effect::Prompt {
            event_id: None,
            pin: "p".into(),
            line: "[doorbell] test".into(),
        };
        let (mut brain, _rx, _tx) = test_brain("decided", vec![vec![prompt]]);
        brain.dispatch(BrainMsg::Watch("{\"kind\":9}".into())).await;
        assert_eq!(brain.stats.injects, 0, "no sink registered");
        let journal = std::fs::read_to_string(brain.store.journal_file("w")).unwrap();
        assert!(journal.contains("\"stage\":\"decided\""), "{journal}");
    }

    #[tokio::test]
    async fn watch_dedup_leaves_a_journal_trace() {
        let (mut brain, _rx, _tx) = test_brain("dedup", vec![vec![], vec![], vec![]]);
        brain
            .dispatch(BrainMsg::Watch("{\"kind\":9,\"created_at\":100}".into()))
            .await;
        for ts in [90, 95, 95] {
            brain
                .dispatch(BrainMsg::Watch(format!(
                    "{{\"kind\":9,\"created_at\":{ts}}}"
                )))
                .await;
        }
        let journal = std::fs::read_to_string(brain.store.journal_file("w")).unwrap();
        assert_eq!(
            journal.matches("\"stage\":\"dedup\"").count(),
            3,
            "90, 95 and the repeated 95 each trace with a reason: {journal}"
        );
    }

    /// bd-5qyt: a failing append must not consume a seq and must not be silent.
    ///
    /// Live shape this reproduces: `doorbell-journal-flywheel-opencode.jsonl`
    /// ran contiguous through 4,633 sequenced rows except one hole — seq 153410
    /// then 153427, with the 16 values between them in NO journal file and no
    /// retention record covering the range. `journal()` took the seq, advanced
    /// `next_seq` and threw the append's error away (`let _ = ...`), so each
    /// failed write burned a seq and the hole was its only trace.
    ///
    /// The fault is real, not mocked: a DIRECTORY sits where the active journal
    /// belongs, so `private_append` fails with EISDIR while the audit sidecar
    /// (a different subdirectory) stays writable.
    #[tokio::test]
    async fn journal_write_failure_is_named_not_swallowed() {
        let (mut brain, _rx, _tx) = test_brain("writefail", vec![]);
        let blocked = brain.store.journal_file("w");
        std::fs::create_dir_all(&blocked).expect("block the journal path");
        let start = brain.next_seq;
        let sweep = serde_json::json!({"rt_kind": "Sweep"});
        for _ in 0..3 {
            brain.journal(&sweep, &[], serde_json::json!({}), &[]);
        }
        assert_eq!(
            brain.next_seq, start,
            "a seq that was never written must not be consumed; the failed rows owe {start}"
        );

        let audit = std::fs::read_to_string(brain.store.audit_file("w")).expect("audit sidecar");
        let rows: Vec<serde_json::Value> = audit
            .lines()
            .filter_map(|l| serde_json::from_str(l).ok())
            .filter(|v: &serde_json::Value| {
                v.get("kind").and_then(|k| k.as_str()) == Some("journal_write_failed")
            })
            .collect();
        let last = rows.last().expect("the loss must NAME itself, not vanish");
        assert_eq!(
            last.get("seq").and_then(|s| s.as_u64()),
            Some(start),
            "the row carries the seq that could not be written: {last}"
        );
        assert_eq!(
            last.get("failed").and_then(|f| f.as_u64()),
            Some(3),
            "and the counter, so a run of failures reads as N not as one: {last}"
        );
        assert!(
            last.get("error").is_some_and(|e| !e.is_null()),
            "nor may it drop WHY: {last}"
        );

        std::fs::remove_dir_all(&blocked).expect("unblock the journal path");
        brain.journal(&sweep, &[], serde_json::json!({}), &[]);
        assert_eq!(
            brain.next_seq,
            start + 1,
            "the row landed, so now the seq is spent"
        );
        assert_eq!(
            brain.store.last_seq("w"),
            start,
            "the recovered row carries exactly the seq that failed"
        );
        assert!(
            brain.store.fold_workspace("w").torn.is_none(),
            "a recovered write leaves no tear behind"
        );
        assert_eq!(
            brain.journal_write_failed, 3,
            "and the tally survives the recovery"
        );
    }

    /// bd-jcys: the D4.2 write-ahead flush is the one durable write whose
    /// failure changes what the journal can PROVE — the decided row is in the
    /// file but not on disk, so a crash there leaves a delivered prompt with
    /// nothing to explain it. Two things must both hold: the failure is NAMED,
    /// and the prompt still goes out. Withholding it would lose the wake
    /// outright, because `on_watch` has already advanced the plane-S cursor
    /// and the next ring would dedup it away.
    ///
    /// The fault is real, not mocked: a FILE sits where the `journals/`
    /// directory belongs, so every journal open fails ENOTDIR while the audit
    /// sidecar (a different subdirectory) stays writable.
    #[tokio::test]
    async fn a_failed_write_ahead_flush_is_named_and_delivery_survives() {
        let prompt = Effect::Prompt {
            event_id: None,
            pin: "p".into(),
            line: "[doorbell] write-ahead".into(),
        };
        let (mut brain, _rx, _tx) = test_brain("sync-fail", vec![vec![prompt]]);
        let (sink, _sent) = MockSink::new();
        brain.sinks.add_sink("hc", Box::new(sink));
        let journals = brain
            .store
            .journal_file("w")
            .parent()
            .expect("journals dir")
            .to_path_buf();
        std::fs::create_dir_all(journals.parent().expect("state dir")).expect("state dir");
        std::fs::write(&journals, b"not a directory").expect("block the journals dir");

        brain.dispatch(BrainMsg::Watch("{\"kind\":9}".into())).await;

        let audit = std::fs::read_to_string(brain.store.audit_file("w")).expect("audit sidecar");
        assert!(
            audit.contains("\"kind\":\"journal_sync_failed\""),
            "the failed write-ahead flush must NAME itself, not vanish: {audit}"
        );
        assert_eq!(
            brain.stats.injects, 1,
            "delivery is NOT withheld: the cursor already advanced, so dropping the \
             prompt here would lose the wake outright"
        );
    }

    /// bd-jcys (Tier 2): the plane-S cursor save is the durable write in
    /// `on_watch` that could fail with no trace — `persist_wake` already warned
    /// on its own path, the direct `save_wake` sites did not. A lost cursor
    /// re-rings old history (the safe direction), so this NAMES the failure
    /// instead of changing the flow; the audit sidecar is what an operator
    /// greps.
    #[tokio::test]
    async fn a_failed_wake_save_is_named_in_the_audit() {
        let (mut brain, _rx, _tx) = test_brain("wake-save-fail", vec![vec![]]);
        std::fs::create_dir_all(brain.store.wake_file("w")).expect("block the wake state");

        brain
            .dispatch(BrainMsg::Watch("{\"kind\":9,\"created_at\":100}".into()))
            .await;

        assert!(
            brain.wake.plane_s_cursor_us.is_some(),
            "premise: the cursor advanced in memory, so a save really was attempted"
        );
        let audit = std::fs::read_to_string(brain.store.audit_file("w")).expect("audit sidecar");
        assert!(
            audit.contains("\"kind\":\"wake_save_failed\""),
            "a wake-state write that did not land must NAME itself: {audit}"
        );
    }

    /// Two events can share a second, so `created_at` alone cannot answer
    /// "already handled": the plane-S high-water is compared with `<=`, so the
    /// second event of a busy second was dropped before it could ring, and the
    /// drop was indistinguishable from a redelivery. The id is what
    /// distinguishes them, and a redelivery must still dedup.
    #[tokio::test]
    async fn two_events_in_one_second_both_ring_and_a_redelivery_still_dedups() {
        let line = |id: &str| format!("{{\"kind\":9,\"id\":\"{id}\",\"created_at\":100}}");
        let (mut brain, _rx, _tx) = test_brain(
            "same-second",
            vec![
                vec![Effect::Prompt {
                    event_id: None,
                    pin: "p".into(),
                    line: "first".into(),
                }],
                vec![Effect::Prompt {
                    event_id: None,
                    pin: "p".into(),
                    line: "second".into(),
                }],
            ],
        );
        let (sink, sent) = MockSink::new();
        brain.sinks.add_sink("hc", Box::new(sink));

        brain.dispatch(BrainMsg::Watch(line("aa"))).await;
        brain.dispatch(BrainMsg::Watch(line("bb"))).await;
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                if sent.lock().expect("sent log").len() >= 2 {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("both same-second wakes deliver");
        let lines: Vec<String> = sent
            .lock()
            .expect("sent log")
            .iter()
            .map(|(_, l)| l.clone())
            .collect();
        assert_eq!(
            lines,
            vec!["first".to_string(), "second".to_string()],
            "a shared second is not a reason to drop a wake: {lines:?}"
        );

        brain.dispatch(BrainMsg::Watch(line("aa"))).await;
        assert_eq!(
            sent.lock().expect("sent log").len(),
            2,
            "a redelivered event is still suppressed"
        );
        assert_eq!(
            brain
                .stats
                .rings_by_class
                .get("watch_dedup")
                .copied()
                .unwrap_or_default(),
            1,
            "the suppression stays counted, never silent"
        );
    }

    #[tokio::test]
    async fn same_msg_log_same_effects_determinism() {
        use crate::host::CoreReducer;
        let log = [
            BrainMsg::Watch("{\"kind\":9,\"tags\":[[\"p\",\"x\"]]}".into()),
            BrainMsg::PlaneStatus {
                pin: "p".into(),
                status: "idle".into(),
                now_us: 1_700_000_000_000_000,
            },
            BrainMsg::AckSlaTick { now: 2_000_000 },
        ];
        let mut runs = Vec::new();
        for _ in 0..2 {
            let mut reducer = CoreReducer::default();
            let seq: Vec<String> = log
                .iter()
                .map(|m| format!("{:?}", reducer.tick_effects(m)))
                .collect();
            runs.push(seq.join("\n"));
        }
        assert_eq!(runs[0], runs[1]);
    }

    #[tokio::test]
    async fn degraded_is_journaled_and_counted() {
        let (mut brain, _rx, _tx) = test_brain("degraded", vec![]);
        brain
            .dispatch(BrainMsg::Degraded {
                source: "bus-watch".into(),
                reason: "producer closed".into(),
            })
            .await;
        assert_eq!(brain.stats.degraded, 1);
        let journal = std::fs::read_to_string(brain.store.journal_file("w")).unwrap();
        assert!(journal.contains("bus-watch"), "{journal}");
    }
    #[tokio::test]
    async fn hear_stamps_on_delivered_not_enqueue() {
        let (mut brain, _rx, _tx) = test_brain("hear", vec![]);
        let (sink, _sent) = MockSink::new();
        brain.sinks.add_sink("hc", Box::new(sink));
        let queued = brain
            .deliver_prompts(vec![("p".into(), "[doorbell] x".into())])
            .await;
        assert_eq!(queued, vec!["p".to_string()]);
        assert!(
            brain
                .hear
                .expire(1_000_000 + 200, doorbell_core::UNANSWERED_SECS)
                .is_empty(),
            "enqueue must not stamp hear"
        );
        brain
            .dispatch(BrainMsg::Delivered {
                pin: "p".into(),
                event_id: None,
            })
            .await;
        let expired = brain
            .hear
            .expire(1_000_000 + 121, doorbell_core::UNANSWERED_SECS);
        assert!(expired.contains(&"p".to_string()), "Delivered stamps hear");
    }

    #[tokio::test]
    async fn budget_cuts_fourth_prompt_in_window() {
        let prompts = (0..4)
            .map(|i| Effect::Prompt {
                event_id: None,
                pin: "p".into(),
                line: format!("m{i}"),
            })
            .collect::<Vec<_>>();
        let (mut brain, _rx, tx) = test_brain("budget", vec![prompts]);
        let (sink, sent) = MockSink::new();
        brain.sinks.add_sink("hc", Box::new(sink));
        brain
            .dispatch(BrainMsg::Fact {
                summary: "x".into(),
            })
            .await;
        drop(tx);
        assert_eq!(brain.stats.injects, 3);
        assert_eq!(brain.stats.drops, 1);
        let sent_n = async {
            let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
            loop {
                let n = sent.lock().unwrap_or_else(|e| e.into_inner()).len();
                if n >= 3 || tokio::time::Instant::now() >= deadline {
                    return n;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        }
        .await;
        assert_eq!(sent_n, 3);
    }

    /// Live S4/S16: the per-pin prompt budget (3 per 30 min) dropped a board
    /// @mention job (`gated: 1`) after the captain's earlier rings, so a direct
    /// address was lost. Urgent wakes and job-assignment wakes (a plain
    /// assignment never reaches here: edge triage digests it) bypass the budget;
    /// ordinary wakes stay capped.
    #[tokio::test]
    async fn the_budget_never_drops_an_urgent_or_mention_wake() {
        let line = |class, hint: &str| doorbell_core::doorbell_line_for(class, hint, "proj", "p");
        let mut prompts: Vec<Effect> = (0..3)
            .map(|i| Effect::Prompt {
                event_id: None,
                pin: "p".into(),
                line: format!("m{i}"),
            })
            .collect();
        prompts.push(Effect::Prompt {
            event_id: None,
            pin: "p".into(),
            line: "m-capped".into(),
        });
        prompts.push(Effect::Prompt {
            event_id: None,
            pin: "p".into(),
            line: line(doorbell_core::EventClass::PlanePUrgent, "toron next"),
        });
        prompts.push(Effect::Prompt {
            event_id: None,
            pin: "p".into(),
            line: line(doorbell_core::EventClass::Job, "toron job list"),
        });
        let (mut brain, _rx, _tx) = test_brain("budget-bypass", vec![prompts]);
        let (sink, _sent) = MockSink::new();
        brain.sinks.add_sink("hc", Box::new(sink));
        brain
            .dispatch(BrainMsg::Fact {
                summary: "x".into(),
            })
            .await;
        assert_eq!(brain.stats.drops, 1, "only the ordinary fourth is capped");
        assert_eq!(
            brain.stats.injects, 5,
            "three budgeted plus urgent plus job"
        );
    }

    /// S4 parity gate at the rt level: the same Msg log through two Brains
    /// yields byte-identical journals modulo `ts` (the normalize rule the
    /// Phase-1 harness pins: strip `ts` fields only).
    #[tokio::test]
    async fn parity_same_log_same_journal_modulo_ts() {
        async fn run_once(tag: &str) -> String {
            let prompt = Effect::Prompt {
                event_id: None,
                pin: "p".into(),
                line: "[doorbell] ring".into(),
            };
            let (mut brain, _rx, _tx) = test_brain(
                tag,
                vec![
                    vec![prompt.clone()],
                    vec![],
                    vec![prompt.clone()],
                    vec![],
                    vec![],
                ],
            );
            let (sink, _sent) = MockSink::new();
            brain.sinks.add_sink("hc", Box::new(sink));
            for msg in [
                BrainMsg::Watch("{\"kind\":9}".into()),
                BrainMsg::Sweep { now: 1_000_100 },
                BrainMsg::PlaneStatus {
                    pin: "p".into(),
                    status: "idle".into(),
                    now_us: 1_700_000_000_000_000,
                },
                BrainMsg::AckSlaTick { now: 1_000_200 },
                BrainMsg::Fact {
                    summary: "s".into(),
                },
            ] {
                brain.dispatch(msg).await;
            }
            let raw = std::fs::read_to_string(brain.store.journal_file("w")).unwrap();
            raw.lines()
                .map(|l| {
                    let mut v: serde_json::Value = serde_json::from_str(l).unwrap();
                    v.as_object_mut().unwrap().remove("ts");
                    serde_json::to_string(&v).unwrap()
                })
                .collect::<Vec<_>>()
                .join("\n")
        }
        let a = run_once("parity-a").await;
        let b = run_once("parity-b").await;
        assert_eq!(a, b, "same Msg log must journal identically modulo ts");
        assert!(a.contains("\"stage\":\"decided\""), "{a}");
    }

    /// E12 crash harness (process-crash model): task abort (no graceful
    /// shutdown — the async equivalent of SIGKILL for journal semantics:
    /// bd-watch-restart-metric-8dvf: `RestartWatch` must mean a restart
    /// HAPPENED. `restart_wake` is single-flight, so a burst of deaths
    /// collapses to ONE restart; journaling every death as a restart is what
    /// made `/health` count ~40x the truth (1,412 rows inside one 300s window
    /// against 35 real watch cycles) and made `restarted: true` a lie for
    /// every coalesced death.
    #[tokio::test]
    async fn a_burst_of_deaths_leaves_one_restart_row() {
        let (mut brain, _rx, _tx) =
            test_brain("restart-burst", vec![vec![Effect::RestartWatch]; 50]);
        for _ in 0..50 {
            brain.dispatch(BrainMsg::Died).await;
        }
        assert_eq!(
            brain.host.restarts, 1,
            "50 deaths, one restart: the single-flight gate must coalesce the burst"
        );
        let journal = std::fs::read_to_string(brain.store.journal_file("w")).unwrap();
        let rows = journal.matches("\"RestartWatch\"").count();
        assert_eq!(
            rows, 1,
            "the journal carries one RestartWatch row per ACTUAL restart; counting deaths \
             instead is the defect. got {rows} rows:\n{journal}"
        );
        let inert_rows = journal.matches("\"restarted\":false").count();
        assert!(
            inert_rows <= 8,
            "49 coalesced deaths wrote {inert_rows} rows; they are counted, not logged: {journal}"
        );
        assert!(
            journal.contains("\"coalesced_deaths\":32"),
            "a coalesced death must say it did not restart AND how many deaths it stands \
             for, or the count is lost: {journal}"
        );
    }

    /// The other half of the same defect: the metric was fixed, the AMPLIFIER
    /// was not. A `Died` that decided nothing still wrote a full row, so a
    /// storm of coalesced deaths cost one row each. Measured live on
    /// 2026-09-28 (04:32Z): one minute wrote 2,120 rows for 8 real restarts,
    /// 2,112 of them `restarted: false` with `actions: []` — 265 rows of noise
    /// per restart of truth. A journal that grows with the storm cannot be used
    /// to measure the storm.
    ///
    /// An inert death is a COUNT, not a row: it is journaled at 1, 2, 4, 8 ...
    /// so the cost is log2(deaths), and the row states how many deaths it
    /// stands for, so nothing is silent. The trade is a bounded count
    /// (a row stands for at most 2x the deaths since the previous row), which
    /// is the price of keeping the journal readable during the incident it
    /// is supposed to describe.
    #[tokio::test]
    async fn inert_deaths_are_counted_not_journaled_one_row_each() {
        const DEATHS: usize = 4096;
        let (mut brain, _rx, _tx) = test_brain("inert-died", vec![vec![]; DEATHS]);
        for _ in 0..DEATHS {
            brain.dispatch(BrainMsg::Died).await;
        }
        let journal = std::fs::read_to_string(brain.store.journal_file("w")).unwrap();
        let rows = journal.matches("\"rt_kind\":\"Died\"").count();
        assert!(
            rows <= 16,
            "{DEATHS} inert deaths wrote {rows} rows; the geometric count caps at \
             log2({DEATHS}) = 12. One row per death is the amplifier that made a \
             2,120-row minute out of 8 restarts"
        );
        let covered: usize = journal
            .lines()
            .filter_map(|l| l.split("\"coalesced_deaths\":").nth(1))
            .filter_map(|rest| {
                let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
                digits.parse::<usize>().ok()
            })
            .sum();
        assert!(
            covered >= DEATHS / 2,
            "the rows must account for the deaths they stand for: {covered} of {DEATHS}
             (a geometric cap can undershoot by at most one doubling)"
        );
    }

    /// flushed bytes survive, in-flight vanishes) then rebuild on the same
    /// store. Acceptance: 3 prompts fill the window, restart, 0 further
    /// prompts in the window; refold reproduces budget state exactly; every
    /// delivered intent was journaled first; resume logs its redelivery row.
    /// ADR-0012 D4.5: refold reproduces the window exactly. Urgent wakes
    /// skip the budget live, so the budget row must not list them, or a
    /// restart charges them and starves the pin's next plain mail.
    #[tokio::test]
    async fn urgent_wakes_are_not_charged_to_the_budget_after_a_restart() {
        let dir = std::env::temp_dir().join(format!("dbrt-urgent-budget-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mail = "[wake] new mail for p in project demo. Read it with: toron next";
        let urgent = "[wake] urgent mail for p in project demo. Read it with: toron next";
        assert!(doorbell_core::is_urgent_line(urgent) && !doorbell_core::is_urgent_line(mail));
        let mk = |script: Vec<Vec<Effect>>| {
            let (tx, rx) = tokio::sync::mpsc::channel(crate::BRAIN_CAP);
            let mut host = MockHost::new(1_000_000);
            host.script = VecDeque::from(script);
            let sinks = SinkManager::new(tx.clone());
            let brain = Brain::new(BrainConfig::new("w"), host, FileStore::new(&dir), sinks);
            (brain, rx, tx)
        };
        let prompt = |line: &str| {
            vec![Effect::Prompt {
                event_id: None,
                pin: "p".into(),
                line: line.into(),
            }]
        };
        let (mut a, _rx, _tx) = mk(vec![
            prompt(urgent),
            prompt(urgent),
            prompt(urgent),
            prompt(urgent),
            prompt(mail),
        ]);
        let (sink, _sent) = MockSink::new();
        a.sinks.add_sink("hc", Box::new(sink));
        a.dispatch(BrainMsg::Watch("{\"kind\":9}".into())).await;
        for s in ["x", "y", "z", "u"] {
            a.dispatch(BrainMsg::Fact { summary: s.into() }).await;
        }
        assert_eq!(a.stats.injects, 5, "four urgent and one mail wake all pass");
        assert_eq!(a.budgets.get("p").map(|b| b.prompts.len()), Some(1));
        drop(a);
        let (b, _rx2, _tx2) = mk(Vec::new());
        assert_eq!(
            b.budgets.get("p").map(|b| b.prompts.len()),
            Some(1),
            "a restart charges only the one plain mail the live brain charged"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn crash_abort_restart_grants_zero_further_in_window() {
        let dir = std::env::temp_dir().join(format!("dbrt-crash-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mk = || {
            let (tx, rx) = tokio::sync::mpsc::channel(crate::BRAIN_CAP);
            let mut host = MockHost::new(1_000_000);
            host.script = VecDeque::from(vec![
                vec![Effect::Prompt {
                    event_id: None,
                    pin: "p".into(),
                    line: "m1".into(),
                }],
                vec![Effect::Prompt {
                    event_id: None,
                    pin: "p".into(),
                    line: "m2".into(),
                }],
                vec![Effect::Prompt {
                    event_id: None,
                    pin: "p".into(),
                    line: "m3".into(),
                }],
                vec![Effect::Prompt {
                    event_id: None,
                    pin: "p".into(),
                    line: "m4".into(),
                }],
            ]);
            let sinks = SinkManager::new(tx.clone());
            let brain = Brain::new(BrainConfig::new("w"), host, FileStore::new(&dir), sinks);
            (brain, rx, tx)
        };
        let (mut a, _rx, _tx) = mk();
        let (sink, _sent) = MockSink::new();
        a.sinks.add_sink("hc", Box::new(sink));
        a.dispatch(BrainMsg::Watch("{\"kind\":9}".into())).await;
        a.dispatch(BrainMsg::Fact {
            summary: "x".into(),
        })
        .await;
        a.dispatch(BrainMsg::Fact {
            summary: "y".into(),
        })
        .await;
        assert_eq!(a.stats.injects, 3);
        drop(a);
        let (mut b, _rx2, _tx2) = mk();
        let budget = b.budgets.get("p").expect("refolded budget row");
        assert_eq!(budget.prompts.len(), 3, "all three grants refolded");
        let (sink_b, _sent_b) = MockSink::new();
        b.sinks.add_sink("hc", Box::new(sink_b));
        let journal = std::fs::read_to_string(b.store.journal_file("w")).unwrap();
        assert!(
            journal.contains("\"stage\":\"resume\"") && journal.contains("\"redelivered\":3"),
            "resume logs its redelivery set: {journal}"
        );
        let before = b.store.last_seq("w");
        b.dispatch(BrainMsg::Fact {
            summary: "z".into(),
        })
        .await;
        assert!(b.store.last_seq("w") > before, "seq advances past resume");
        assert_eq!(b.stats.injects, 0, "window stays shut after restart");
        assert_eq!(b.stats.drops, 1, "fourth prompt drops loudly");
        for line in ["m1", "m2", "m3"] {
            assert!(journal.contains(line), "delivered intent journaled: {line}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Clock-jump: an NTP step mid-run never reorders the journal; seq
    /// stays monotonic and the sweep cadence re-stabilizes.
    #[tokio::test]
    async fn clock_jump_keeps_order_and_restabilizes() {
        let decided = vec![Effect::Audit {
            kind: "k".into(),
            pin: "p".into(),
            detail: serde_json::json!({}),
        }];
        let (mut brain, _rx, _tx) = test_brain("clock", vec![vec![], decided, vec![]]);
        brain.dispatch(BrainMsg::Watch("{\"kind\":9}".into())).await;
        brain.host.now = 1_000_000 + 86_400;
        brain
            .dispatch(BrainMsg::Sweep {
                now: 1_000_000 + 86_400,
            })
            .await;
        brain.dispatch(BrainMsg::Watch("{\"kind\":9}".into())).await;
        let raw = std::fs::read_to_string(brain.store.journal_file("w")).unwrap();
        let mut seqs = Vec::new();
        for line in raw.lines() {
            let v: serde_json::Value = serde_json::from_str(line).unwrap();
            if let Some(s) = v.get("seq").and_then(|s| s.as_u64()) {
                seqs.push(s);
            }
        }
        assert!(seqs.len() >= 3, "rows journaled across the jump");
        assert!(
            seqs.windows(2).all(|w| w[1] == w[0] + 1),
            "seq strictly consecutive across the clock jump: {seqs:?}"
        );
        assert!(brain.sweep_last.is_some(), "sweep re-stabilizes after jump");
    }

    /// Clock-jump, the hard direction (bd-d60u, ADR-0012 §8 Phase 4): an NTP
    /// step BACKWARDS mid-run must not buy extra prompts, rewind liveness, or
    /// reorder the journal, and the deadline state must re-stabilize once the
    /// clock settles forward again. The forward-only case above misses the
    /// direction that can actually mis-grant a budget.
    #[tokio::test]
    async fn clock_step_backwards_buys_nothing_and_re_stabilizes() {
        let t = 1_700_000_000u64;
        let one = |line: &str| {
            vec![Effect::Prompt {
                event_id: None,
                pin: "p".into(),
                line: line.into(),
            }]
        };
        let burn_window: Vec<Effect> = (0..4)
            .map(|i| Effect::Prompt {
                event_id: None,
                pin: "p".into(),
                line: format!("m{i}"),
            })
            .collect();
        let (mut brain, _rx, _tx) = test_brain(
            "clock-step",
            vec![burn_window, vec![], vec![], vec![], one("forward")],
        );
        let (sink, _sent) = MockSink::new();
        brain.sinks.add_sink("hc", Box::new(sink));
        brain.host.now = t;
        brain
            .dispatch(BrainMsg::Fact {
                summary: "x".into(),
            })
            .await;
        assert_eq!((brain.stats.injects, brain.stats.drops), (3, 1));
        brain
            .dispatch(BrainMsg::PlaneStatus {
                pin: "p".into(),
                status: "idle".into(),
                now_us: 1_700_000_000_000_000,
            })
            .await;
        assert_eq!(brain.wake.last_wake_unix, Some(t), "liveness stamped at T");

        brain.host.now = t - 3_600;
        brain
            .dispatch(BrainMsg::PlaneStatus {
                pin: "p".into(),
                status: "done".into(),
                now_us: 1_700_000_000_000_000,
            })
            .await;
        assert_eq!(
            brain.stats.injects, 3,
            "a backwards step must never refill the budget window"
        );
        assert_eq!(
            brain.wake.last_wake_unix,
            Some(t),
            "the liveness ratchet refuses a behind stamp (bd-7qg6)"
        );

        brain.host.now = t + 7_200;
        brain
            .dispatch(BrainMsg::PlaneStatus {
                pin: "p".into(),
                status: "idle".into(),
                now_us: 1_700_000_000_000_000,
            })
            .await;
        assert_eq!(brain.wake.last_wake_unix, Some(t + 7_200));
        brain
            .dispatch(BrainMsg::Fact {
                summary: "x".into(),
            })
            .await;
        assert_eq!(brain.stats.injects, 4, "budget window rolled forward");

        let raw = std::fs::read_to_string(brain.store.journal_file("w")).unwrap();
        let seqs: Vec<u64> = raw
            .lines()
            .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
            .filter_map(|v| v.get("seq").and_then(|s| s.as_u64()))
            .collect();
        assert!(seqs.len() >= 4, "every step journaled: {seqs:?}");
        assert!(
            seqs.windows(2).all(|w| w[1] == w[0] + 1),
            "seq stays consecutive and increasing across both steps: {seqs:?}"
        );
    }

    #[tokio::test]
    async fn cursorless_pin_sweeps_from_redelivery_floor() {
        let now = 1_700_000_000u64;
        let floor = doorbell_core::redelivery_floor_rfc3339(now);
        let row_us = now as i64 * 1_000_000;
        let (mut brain, _rx, _tx) = test_brain("floor", vec![vec![Effect::FetchInbox], vec![]]);
        brain.host.now = now;
        brain.host.pin_list = vec!["p".into()];
        brain.host.inbox.insert(
            ("p".into(), floor.clone()),
            // A genuinely non-wake row: an ack-only delivery. Routine mail is
            // a wake since bd-0uzrq.8 (dropping it lost a captain brief), so
            // only ack-only rows are free to advance the cursor.
            vec![serde_json::json!({
                "ack_only": true,
                "importance": "normal",
                "created_ts_us": row_us,
                "body_md": "hi",
            })],
        );
        assert!(!brain.wake.since_by_pin.contains_key("p"));
        brain.dispatch(BrainMsg::Sweep { now }).await;
        let hw = brain
            .wake
            .since_by_pin
            .get("p")
            .expect("cursor initializes from the floor backfill");
        assert_eq!(
            doorbell_core::parse_rfc3339_micros(hw).expect("cursor parses"),
            row_us,
            "high-water follows the row's rumor time, not wall-clock now"
        );
    }

    /// wave17-b: a wake row that produced NO decision must NOT advance the
    /// cursor. The queued line lives only in the fold's model; a host restart
    /// used to lose it after the cursor had moved past it (live: every
    /// done-mail eaten, `rings=0`).
    #[tokio::test]
    async fn undecided_wake_row_does_not_advance_the_cursor() {
        let now = 1_700_000_000u64;
        let floor = doorbell_core::redelivery_floor_rfc3339(now);
        let row_us = now as i64 * 1_000_000;
        let (mut brain, _rx, _tx) = test_brain("keep", vec![vec![Effect::FetchInbox], vec![]]);
        brain.host.now = now;
        brain.host.pin_list = vec!["p".into()];
        brain.host.inbox.insert(
            ("p".into(), floor.clone()),
            vec![serde_json::json!({
                "importance": "urgent",
                "created_ts_us": row_us,
                "body_md": "hi",
            })],
        );
        brain.dispatch(BrainMsg::Sweep { now }).await;
        assert!(
            !brain.wake.since_by_pin.contains_key("p"),
            "an undecided wake must stay behind the cursor (no silent eat)"
        );
    }

    /// Standing determinism fuzz (no new deps: xorshift64): the same seeded
    /// random Msg log through two reducers yields identical effect traces.
    /// Runs in unit CI from Phase 0 onward per section 8.
    #[test]
    fn determinism_fuzz_seeded_log_same_effects() {
        use crate::host::CoreReducer;
        fn next_rand(state: &mut u64) -> u64 {
            let mut x = *state;
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            *state = x;
            x
        }
        fn gen_msg(rng: &mut u64) -> BrainMsg {
            let kinds = [9u16, 14, 20001, 30013, 43001, 30031, 39002, 7];
            match next_rand(rng) % 9 {
                0 => BrainMsg::Watch(format!(
                    "{{\"kind\":{},\"tags\":[[\"p\",\"t\"]]}}",
                    kinds[(next_rand(rng) % 8) as usize]
                )),
                1 => BrainMsg::PlaneStatus {
                    pin: ["p", "q"][(next_rand(rng) % 2) as usize].into(),
                    status: ["idle", "working", "done", "blocked", "mystery"]
                        [(next_rand(rng) % 5) as usize]
                        .into(),
                    now_us: 1_700_000_000_000_000,
                },
                2 => BrainMsg::Died,
                3 => BrainMsg::Sweep {
                    now: 1_000_000 + next_rand(rng) % 100_000,
                },
                4 => BrainMsg::RoleBound {
                    role: "coder".into(),
                    pin: "p".into(),
                },
                5 => BrainMsg::Fact {
                    summary: format!("f{}", next_rand(rng) % 10),
                },
                6 => BrainMsg::AckSlaTick {
                    now: 1_000_000 + next_rand(rng) % 100_000,
                },
                7 => BrainMsg::Presence {
                    pin: "p".into(),
                    state: "idle".into(),
                },
                _ => BrainMsg::SlaFired { posts: vec![] },
            }
        }
        for seed in [1u64, 42, 0xDEAD_BEEF] {
            let mut traces = Vec::new();
            for _ in 0..2 {
                let mut rng = seed;
                let mut reducer = CoreReducer::default();
                let mut trace = Vec::new();
                for _ in 0..300 {
                    let m = gen_msg(&mut rng);
                    trace.push(format!("{:?}", reducer.tick_effects(&m)));
                }
                traces.push(trace.join("\n"));
            }
            assert_eq!(traces[0], traces[1], "seed {seed} must replay identically");
        }
    }

    /// S3 deaf-service digest: an unanswered pin batches a line naming
    /// subscriber + attempts (corr binds in bd-asr2.11 with receipts).
    #[tokio::test]
    async fn deaf_digest_names_subscriber_and_attempts() {
        let (mut brain, _rx, _tx) = test_brain("deaf", vec![vec![]]);
        brain.cfg.digest_threshold = 1;
        let (sink, sent) = MockSink::new();
        brain.sinks.add_sink("hc", Box::new(sink));
        brain.hear.note_inject("svc", None, 1_000_000);
        brain
            .dispatch(BrainMsg::Sweep {
                now: 1_000_000 + 120,
            })
            .await;
        assert_eq!(brain.hear.unanswered_pins(), vec!["svc".to_string()]);
        brain.digest_push("svc".into(), "queued".into());
        brain.maybe_flush_digest().await;
        let body = async {
            let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
            loop {
                let text = {
                    let s = sent.lock().unwrap_or_else(|e| e.into_inner());
                    s.iter()
                        .map(|(_, l)| l.clone())
                        .collect::<Vec<_>>()
                        .join("\n")
                };
                if text.contains("[deaf]") || tokio::time::Instant::now() >= deadline {
                    return text;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        }
        .await;
        assert!(
            body.contains("[deaf] subscriber=workspace:w attempts=1"),
            "deaf digest names subscriber+attempts: {body}"
        );
    }

    /// bd-bk9t: a pane-less subscribed pin's wake has no prompt route, so the
    /// `Watch` arm must fold it into the digest batch. Regression: that arm
    /// collected prompts only, so a `Digest` effect was silently dropped —
    /// the exact failure mode this bead exists to remove.
    #[tokio::test]
    async fn digest_bound_wake_from_watch_reaches_the_batch() {
        let line = "[doorbell] plane-P urgent. Pull: toron mail inbox --since t";
        let (mut brain, _rx, _tx) = test_brain(
            "bk9t-watch",
            vec![vec![Effect::Digest {
                pin: "OperatorPin".into(),
                line: line.into(),
                why: "no_route".into(),
            }]],
        );
        brain
            .dispatch(BrainMsg::Watch("{\"kind\":9,\"created_at\":2}".into()))
            .await;
        let journal = std::fs::read_to_string(brain.store.journal_file("w")).unwrap();
        assert!(
            journal.contains("\"why\":\"no_route\""),
            "the watch row must carry the digest reason: {journal}"
        );
        let (tx, rx) = tokio::sync::oneshot::channel();
        brain
            .dispatch(BrainMsg::Ask {
                kind: AskKind::Digest,
                reply: tx,
            })
            .await;
        match rx.await.expect("digest reply") {
            AskReply::Digest(batch) => assert!(
                batch.iter().any(|(p, l)| p == "OperatorPin" && l == line),
                "the pane-less pin's wake must be in the digest: {batch:?}"
            ),
            other => panic!("expected Digest reply, got {other:?}"),
        }
        assert_eq!(brain.stats.injects, 0, "no prompt route exists");
    }

    /// bd-bk9t: a digest batch for a pin with no route must NOT be shipped
    /// to a sink. The hc sink misses an unknown pin and returns `Ok`, so
    /// shipping would stamp a `Delivered` receipt (and a hear stamp) for a
    /// wake nobody received. The journal row is the durable record.
    #[tokio::test]
    async fn digest_batch_for_a_pane_less_pin_is_not_shipped_to_a_sink() {
        let (mut brain, _rx, _tx) = test_brain(
            "bk9t-skip",
            vec![vec![Effect::Digest {
                pin: "OperatorPin".into(),
                line: "[doorbell] plane-P urgent".into(),
                why: "no_route".into(),
            }]],
        );
        brain.cfg.digest_threshold = 1;
        let (sink, sent) = MockSink::new();
        brain.sinks.add_sink("hc", Box::new(sink));
        brain.host.unroutable.insert("OperatorPin".into());
        assert!(!brain.host.has_route("OperatorPin"));
        brain
            .dispatch(BrainMsg::Watch("{\"kind\":9,\"created_at\":2}".into()))
            .await;
        assert!(
            sent.lock().expect("sent log").is_empty(),
            "a batch with no destination must not be shipped: {:?}",
            sent.lock().expect("sent log")
        );
        assert_eq!(
            brain.stats.injects, 0,
            "nothing was delivered, so no inject intent may be counted"
        );
        let journal = std::fs::read_to_string(brain.store.journal_file("w")).unwrap();
        assert!(
            journal.contains("\"why\":\"no_route\""),
            "the wake stays journal-recorded: {journal}"
        );
    }

    /// Second consumer (bd-asr2.11): a subscribed human identity receives
    /// a wake with zero swarm alive — no panes, no processes, no dispatcher
    /// beyond this Brain. The journal row carries the subscriber tag so
    /// `why --subscriber` replays it.
    #[tokio::test]
    async fn human_subscription_wake_needs_no_swarm() {
        use crate::subscribe::*;
        let dir = std::env::temp_dir().join(format!("dbrt-human-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut store = SubscriptionStore::open(&dir);
        let sub = Subscription {
            id: "human-1".into(),
            identity: Identity::Npub("npub1human".into()),
            scope: Scope::One("w".into()),
            filter: Filter::default(),
            sink: SinkKind::Hc,
            budget: Budget::default_530(),
            project: Some("proj".into()),
            endpoint: None,
        };
        let sub = store
            .subscribe(Actor::operator(), sub, "w")
            .expect("operator subscribes human");
        let (tx, _rx) = tokio::sync::mpsc::channel(crate::BRAIN_CAP);
        let mut host = MockHost::new(1_000_000);
        host.script = VecDeque::from(vec![vec![Effect::Prompt {
            event_id: None,
            pin: "human".into(),
            line: "[doorbell] hold expired".into(),
        }]]);
        let sinks = SinkManager::new(tx.clone());
        let mut cfg = BrainConfig::new("w");
        cfg.subscriber = sub.identity.tag();
        cfg.budget = sub.budget;
        let mut brain = Brain::new(cfg, host, FileStore::new(&dir), sinks);
        let (sink, sent) = MockSink::new();
        brain.sinks.add_sink("hc", Box::new(sink));
        brain.dispatch(BrainMsg::Watch("{\"kind\":9}".into())).await;
        assert_eq!(brain.stats.injects, 1, "human wake delivers");
        let journal = std::fs::read_to_string(brain.store.journal_file("w")).unwrap();
        assert!(
            journal.contains("\"subscriber\":\"npub:npub1human\""),
            "wake row tagged: {journal}"
        );
        drop(tx);
        let _ = std::fs::remove_dir_all(&dir);
        let _ = sent;
    }

    #[tokio::test]
    async fn status_transition_gate_sees_pre_tick_status() {
        let (mut brain, _rx, _tx) = test_brain("statusgate", vec![]);
        brain
            .dispatch(BrainMsg::PlaneStatus {
                pin: "p".into(),
                status: "working".into(),
                now_us: 1_700_000_000_000_000,
            })
            .await;
        let first = brain.wake.last_wake_unix;
        brain
            .dispatch(BrainMsg::PlaneStatus {
                pin: "p".into(),
                status: "idle".into(),
                now_us: 1_700_000_000_000_000,
            })
            .await;
        let second = brain.wake.last_wake_unix;
        assert!(
            second.is_some(),
            "working -> idle transition must ratchet last_wake (prev status = working)"
        );
        brain
            .dispatch(BrainMsg::PlaneStatus {
                pin: "p".into(),
                status: "idle".into(),
                now_us: 1_700_000_000_000_000,
            })
            .await;
        assert_eq!(
            brain.wake.last_wake_unix, second,
            "already-idle repeats must not advance liveness"
        );
        assert!(first.is_none() || first == second);
        assert!(second.is_some());
    }

    #[tokio::test]
    async fn status_wake_row_names_the_status_for_replay() {
        let (mut brain, _rx, _tx) = test_brain("statuswhy", vec![]);
        brain
            .dispatch(BrainMsg::PlaneStatus {
                pin: "p".into(),
                status: "idle".into(),
                now_us: 1_700_000_000_000_000,
            })
            .await;
        let raw = std::fs::read_to_string(brain.store.journal_file("w")).unwrap();
        let row = raw
            .lines()
            .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
            .find(|v| v["msg"]["rt_kind"] == "PlaneStatus")
            .expect("status transition must be journaled");
        assert_eq!(row["msg"]["pin"], "p");
        assert_eq!(
            row["msg"]["status"], "idle",
            "why must replay the status, not just the pin"
        );
        assert!(
            brain.wake.last_wake_unix.is_some(),
            "the same observed transition stamps last_wake"
        );
    }

    #[tokio::test]
    async fn digest_ask_resets_interval_clock() {
        let (mut brain, _rx, _tx) = test_brain("digestask", vec![]);
        brain.digest_push("p".into(), "[doorbell] one".into());
        assert!(brain.digest_since.is_some());
        let (rtx, rrx) = tokio::sync::oneshot::channel();
        brain
            .dispatch(BrainMsg::Ask {
                kind: AskKind::Digest,
                reply: rtx,
            })
            .await;
        let AskReply::Digest(lines) = rrx.await.unwrap() else {
            panic!("digest reply");
        };
        assert_eq!(lines.len(), 1);
        assert!(
            brain.digest_since.is_none(),
            "taking the batch must reset the interval clock"
        );
    }

    #[tokio::test]
    async fn sink_degrade_restarts_and_requeues_with_factory() {
        let (deg_tx, mut deg_rx) = tokio::sync::mpsc::channel::<BrainMsg>(16);
        let (mut brain, _rx, _tx2) = test_brain("sinkrestart", vec![]);
        brain.sinks = SinkManager::new(deg_tx);
        let n = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        struct FailingThenOk {
            n: std::sync::Arc<std::sync::atomic::AtomicUsize>,
            fail: bool,
        }
        impl crate::sinks::PromptSink for FailingThenOk {
            fn send(&mut self, _pin: &str, _line: &str) -> Result<(), crate::error::RtError> {
                if self.fail {
                    return Err(crate::error::RtError::EndpointDown);
                }
                self.n.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Ok(())
            }
            fn name(&self) -> &str {
                "failing-then-ok"
            }
        }
        let n2 = n.clone();
        brain.sinks.add_sink_with_factory(
            "hc",
            Box::new(FailingThenOk {
                n: n.clone(),
                fail: true,
            }),
            move || {
                Box::new(FailingThenOk {
                    n: n2.clone(),
                    fail: false,
                })
            },
        );
        brain
            .deliver_prompts(vec![("p".into(), "[doorbell] wake".into())])
            .await;
        tokio::time::sleep(std::time::Duration::from_millis(150)).await;
        assert!(brain.sinks.parked("hc").await, "failed adapter parks");
        assert!(
            matches!(
                brain.sinks.send("hc", "p", "[doorbell] two").await,
                SendOutcome::Shed { .. }
            ),
            "parked sink sheds"
        );
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        while let Ok(m) = deg_rx.try_recv() {
            brain.dispatch(m).await;
        }
        tokio::time::sleep(std::time::Duration::from_millis(150)).await;
        assert!(
            n.load(std::sync::atomic::Ordering::SeqCst) >= 1,
            "restarted adapter delivered the requeued intent, got {}",
            n.load(std::sync::atomic::Ordering::SeqCst)
        );
        assert!(!brain.sinks.parked("hc").await, "sink revived");
        assert!(
            matches!(
                brain.sinks.send("hc", "p", "[doorbell] three").await,
                SendOutcome::Queued
            ),
            "revived sink queues"
        );
    }

    #[tokio::test]
    async fn sink_degrade_without_factory_sheds_to_digest() {
        let (deg_tx, _deg_rx) = tokio::sync::mpsc::channel::<BrainMsg>(16);
        let (mut brain, _rx, _tx2) = test_brain("sinknofactory", vec![]);
        brain.sinks = SinkManager::new(deg_tx);
        let (mut sink, _sent) = MockSink::new();
        sink.fail_after = Some(0);
        brain.sinks.add_sink("hc", Box::new(sink));
        brain
            .deliver_prompts(vec![("p".into(), "[doorbell] wake".into())])
            .await;
        tokio::time::sleep(std::time::Duration::from_millis(150)).await;
        assert!(brain.sinks.parked("hc").await);
        brain
            .dispatch(BrainMsg::Degraded {
                source: "sink:hc".into(),
                reason: "delivery failed: endpoint down".into(),
            })
            .await;
        assert!(brain.sinks.parked("hc").await, "no factory: stays parked");
    }
}

#[derive(Debug, Clone)]
struct PendingRing {
    npub: String,
    injected_unix: u64,
}

/// Heard-or-deaf: a ring that is not heard is a conflict-shaped event.
#[derive(Debug, Default, Clone)]
pub struct HearTracker {
    pending: BTreeMap<String, PendingRing>,
    unanswered: BTreeSet<String>,
    /// pin → npub, kept after expire so a late post still clears deaf.
    npubs: BTreeMap<String, String>,
}

impl HearTracker {
    pub fn note_inject(&mut self, pin: &str, npub: Option<&str>, now: u64) {
        self.unanswered.remove(pin);
        let npub = npub.unwrap_or("").to_lowercase();
        if !npub.is_empty() {
            self.npubs.insert(pin.to_string(), npub.clone());
        }
        self.pending.insert(
            pin.to_string(),
            PendingRing {
                npub,
                injected_unix: now,
            },
        );
    }

    /// Fill npubs learned later (whois on the 1s tick).
    pub fn remember_npub(&mut self, pin: &str, npub: Option<&str>) {
        let Some(n) = npub.filter(|s| !s.is_empty()) else {
            return;
        };
        let n = n.to_lowercase();
        self.npubs.insert(pin.to_string(), n.clone());
        if let Some(ring) = self.pending.get_mut(pin) {
            ring.npub = n;
        }
    }

    pub fn note_heard_pin(&mut self, pin: &str) {
        self.pending.remove(pin);
        self.unanswered.remove(pin);
    }

    pub fn note_heard_pubkey(&mut self, pubkey: &str) {
        let key = pubkey.to_lowercase();
        let mut pins: Vec<String> = self
            .pending
            .iter()
            .filter(|(_, r)| !r.npub.is_empty() && r.npub == key)
            .map(|(p, _)| p.clone())
            .collect();
        pins.extend(
            self.npubs
                .iter()
                .filter(|(_, n)| *n == &key)
                .map(|(p, _)| p.clone()),
        );
        pins.sort();
        pins.dedup();
        for pin in pins {
            self.note_heard_pin(&pin);
        }
    }

    /// Move timed-out pending pins to unanswered. Returns newly expired pins.
    pub fn expire(&mut self, now: u64, timeout_secs: u64) -> Vec<String> {
        let mut expired = Vec::new();
        self.pending.retain(|pin, ring| {
            if now.saturating_sub(ring.injected_unix) >= timeout_secs {
                expired.push(pin.clone());
                false
            } else {
                true
            }
        });
        for pin in &expired {
            self.unanswered.insert(pin.clone());
        }
        expired
    }

    pub fn unanswered_pins(&self) -> Vec<String> {
        self.unanswered.iter().cloned().collect()
    }

    pub fn has_rings(&self) -> bool {
        !self.pending.is_empty() || !self.unanswered.is_empty()
    }

    /// Resolve every ring for a pin that has no live pane: "no pane, nothing
    /// to ring". A gone or retired pin can never answer, so its ring must not
    /// sit in `unanswered` forever and page the captain every digest
    /// (bd-3vkpe). Returns the pins it resolved (sorted).
    pub fn retain_live(&mut self, live: &[String]) -> Vec<String> {
        let live: BTreeSet<&String> = live.iter().collect();
        let gone: Vec<String> = self
            .pending
            .keys()
            .chain(self.unanswered.iter())
            .filter(|pin| !live.contains(pin))
            .cloned()
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        for pin in &gone {
            self.pending.remove(pin);
            self.unanswered.remove(pin);
        }
        gone
    }

    pub fn seed_unanswered(&mut self, pins: impl IntoIterator<Item = String>) {
        self.unanswered.extend(pins);
    }
}

#[cfg(test)]
mod hear_tests {
    use super::*;

    /// bd-3vkpe: a pin with no pane can never answer, so its ring is resolved
    /// as "no pane, nothing to ring" — never an unanswered conflict that pages
    /// the captain every digest. A live pin keeps its ring.
    #[test]
    fn a_gone_pins_ring_is_resolved_not_unanswered() {
        let mut h = HearTracker::default();
        h.note_inject("SunnyMarsh", None, 100);
        h.note_inject("BoldBay", None, 100);
        h.note_inject("CyanCove", None, 100);
        assert_eq!(h.expire(100 + 120, 120).len(), 3, "all three aged out");
        assert_eq!(h.unanswered_pins().len(), 3);

        // Only CyanCove has a pane now; the other two are gone/retired.
        let resolved = h.retain_live(&["CyanCove".to_string()]);
        assert_eq!(
            resolved,
            vec!["BoldBay".to_string(), "SunnyMarsh".to_string()],
            "both pin-less rings are resolved"
        );
        assert_eq!(
            h.unanswered_pins(),
            vec!["CyanCove".to_string()],
            "the live pin keeps its ring: it can still answer"
        );
    }

    /// The same rule applies to a ring still PENDING: a pin whose pane vanished
    /// between inject and expiry is resolved at once, not left to age.
    #[test]
    fn a_pending_ring_for_a_gone_pin_is_resolved_early() {
        let mut h = HearTracker::default();
        h.note_inject("MistyMarsh", None, 100);
        let resolved = h.retain_live(&["CyanCove".to_string()]);
        assert_eq!(resolved, vec!["MistyMarsh".to_string()]);
        assert!(h.unanswered_pins().is_empty(), "it never aged into deaf");
        assert_eq!(
            h.expire(100 + 120, 120),
            Vec::<String>::new(),
            "nothing left to expire"
        );
    }

    #[test]
    fn heard_clears_and_late_pubkey_clears_deaf() {
        let mut h = HearTracker::default();
        h.note_inject("p", Some("NPUB"), 100);
        h.note_heard_pin("p");
        assert!(h.unanswered_pins().is_empty());
        h.note_inject("q", Some("npub"), 100);
        assert_eq!(h.expire(100 + 120, 120), vec!["q".to_string()]);
        h.note_heard_pubkey("NPUB-x");
        h.note_heard_pubkey("npub");
        assert!(h.unanswered_pins().is_empty());
    }
}
