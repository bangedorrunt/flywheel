// governed-by: ADR-0012
//! Brain — the single writer. Owns budgets, hear, cursors, digest, stats,
//! journal, and sinks. Loop: recv → [`Host::tick`] → journal(decided)
//! → execute effects → journal(out). File I/O is local and brief; the
//! brain never awaits a sink endpoint (shed, don't block) or the network
//! (sensors fetch off-loop and deliver results as messages).

use crate::api::Stats;
use crate::audit::should_audit_count;
use crate::host::{Effect, Host};
use crate::msg::{AskKind, AskReply, BrainMsg};
use crate::sinks::{SendOutcome, SinkManager, Undelivered};
use crate::store::FileStore;
use bbtree::unsync::{BBTreeMap as BTreeMap, BBTreeSet as BTreeSet};
use doorbell_core::{PinBudget, take_allowed_like};

/// bd-5qyt: a journal append that failed. The row carries the seq the write
/// could not take and the running count, so a lost row NAMES itself instead of
/// surfacing later as an unattributable hole in the seq stream.
pub(crate) const AUDIT_JOURNAL_WRITE_FAILED: &str = "journal_write_failed";

/// bd-jcys: the D4.2 write-ahead flush failed. The decided row is IN the
/// journal but not on disk, so the prompt it describes can reach a sink with
/// nothing durable to explain it. Delivery is NOT withheld (see
/// `Brain::flush_journal`), so this row is the only trace — it cannot be
/// silent.
pub(crate) const AUDIT_JOURNAL_SYNC_FAILED: &str = "journal_sync_failed";

/// bd-jcys: a wake-state write failed. `persist_wake` already warned on its own
/// path; the two direct `save_wake` call sites discarded the error. One helper
/// now names all three, with the same sampled-row shape as the other repeats.
pub(crate) const AUDIT_WAKE_SAVE_FAILED: &str = "wake_save_failed";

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

/// How often the sweep peeks each seat's inbox for the observe arms (forks
/// and unanswered release requests). A peek reads; it never rings: toron
/// serve is the only wake source (ADR-0049).
pub(crate) const OBSERVE_EVERY_SECS: u64 = 30;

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
}

impl Default for BrainLiveness {
    fn default() -> Self {
        Self::new()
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

pub(crate) const LIVE_PINS_EVERY_SECS: u64 = 30;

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
    /// Forks seen in peeked inbox rows since the last sweep (`[fork] <bead>: <q>`).
    pending_forks: Vec<doorbell_core::observe::ObserveEscalation>,
    /// bd-jhz8x.2 arm (b): unanswered peer request-release asks.
    release_waits: doorbell_core::observe::ReleaseWaits,
    wake: doorbell_core::WakeState,
    digest: Vec<(String, String)>,
    digest_since: Option<tokio::time::Instant>,
    stats: Stats,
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
    /// bd-y40k: the shared probe the drain reads at its deadline — the
    /// brain touches it on every select wake, the drain classifies
    /// starve/churn/lost-wake from age + wake growth.
    liveness: std::sync::Arc<BrainLiveness>,
    /// Side signal for [`crate::msg::BrainMsg::Died`]. `None` keeps the
    /// channel-only path (tests that enqueue Died).
    died_bell: Option<std::sync::Arc<crate::msg::DiedBell>>,
    /// Last unix second the sweep handed out the observe peek.
    observe_at: Option<u64>,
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
        Self {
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
            liveness: std::sync::Arc::new(BrainLiveness::new()),
            died_bell: None,
            observe_at: None,
        }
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
            BrainMsg::Observed { pin, rows } => self.on_observed(pin, rows),
            BrainMsg::Presence { pin, state } => {
                let effects = self.host.tick(&BrainMsg::Presence {
                    pin: pin.clone(),
                    state: state.clone(),
                });
                self.deliver(effects, "presence").await;
            }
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
            BrainMsg::Delivered { pin } => {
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
        self.absorb_digests(&effects);
        let raw = self.prompts_of(&effects);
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
        if crate::audit::should_audit_count(self.watch_audits as usize) {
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
        let delivered = self.deliver_prompts(injects).await;
        let woke = delivered.first().cloned();
        self.persist_wake(woke.as_deref(), "watch");
    }

    async fn on_status(&mut self, pin: String, status: String, now_us: u64) {
        let from = self.host.prev_status(&pin).map(|f| f.to_ascii_lowercase());
        let effects = self.host.tick(&BrainMsg::PlaneStatus {
            pin: pin.clone(),
            status: status.clone(),
            now_us,
        });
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
        let delivered = self.deliver_prompts(injects).await;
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
        let decided = if restarted { effects } else { Vec::new() };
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
        // sweep_lag_s) from a fast-but-undecided one.
        let sweep_lag_s = self
            .sweep_last
            .map(|last| now.saturating_sub(last))
            .unwrap_or(0);
        self.sweep_last = Some(now);
        let effects = self.host.tick(&BrainMsg::Sweep { now });
        if !effects.is_empty() {
            self.journal(
                &serde_json::json!({"rt_kind": "Sweep"}),
                &effects,
                serde_json::json!({"stage": "sweep", "sweep_lag_s": sweep_lag_s}),
                &[],
            );
        }
        let _ = self.store.touch_sweep(&self.cfg.workspace, now);
        self.deliver(effects, "sweep").await;
        let targets = self.observe_targets(now);
        for (pin, rows) in self.host.observe_inbox(targets) {
            self.on_observed(pin, rows);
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
                Some(pin) => effects.push(Effect::Notify {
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

    /// The observe arms' half of a peeked inbox batch: forks and release
    /// asks/answers park for the next sweep's escalation. Only the peek's
    /// high-water moves; nothing here rings.
    fn on_observed(&mut self, pin: String, rows: Vec<serde_json::Value>) {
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
        // release-response lands in the REQUESTER's inbox, so the peeked pin
        // is the requester the answer clears).
        for row in &rows {
            if let Some(wait) = doorbell_core::observe::release_request(row, &pin) {
                self.release_waits.note_request(wait);
            } else if let Some(path) = doorbell_core::observe::release_answer(row) {
                self.release_waits.note_answered(&path, &pin);
            }
        }
        if let Some(hw) = doorbell_core::inbox_high_water_from_values(rows.iter().collect()) {
            self.wake.since_by_pin.insert(pin, hw);
            self.flush_wake("observe-cursor");
        }
    }

    /// Every pin's peek window, at most once per [`OBSERVE_EVERY_SECS`].
    fn observe_targets(&mut self, now: u64) -> Vec<(String, String)> {
        if self
            .observe_at
            .is_some_and(|at| now.saturating_sub(at) < OBSERVE_EVERY_SECS)
        {
            return Vec::new();
        }
        self.observe_at = Some(now);
        let floor = doorbell_core::redelivery_floor_rfc3339(now);
        self.host
            .pins()
            .into_iter()
            .map(|pin| {
                let since = self
                    .wake
                    .since_by_pin
                    .get(&pin)
                    .cloned()
                    .unwrap_or_else(|| floor.clone());
                (pin, since)
            })
            .collect()
    }

    /// Budget gate + sink delivery shared by every arm. Returns delivered pins.
    /// Audit/FactMiss/LoudMiss/Digest effects are recorded by the Host layer
    /// (single ownership); the journal row above already carries them as data.
    async fn deliver(&mut self, effects: Vec<Effect>, _stage: &str) -> Vec<String> {
        self.absorb_digests(&effects);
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
        self.deliver_prompts(injects).await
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

    async fn deliver_prompts(&mut self, injects: Vec<(String, String)>) -> Vec<String> {
        let mut queued = Vec::new();
        for (pin, line) in injects {
            if !self.host.inject_allowed(&pin) {
                continue;
            }
            let sink = self.sink_for(&pin);
            match self.sinks.send(&sink, &pin, &line).await {
                crate::sinks::SendOutcome::Queued => {
                    self.stats.injects += 1;
                    queued.push(pin);
                }
                crate::sinks::SendOutcome::Shed { pin, line } => {
                    self.stats.sheds += 1;
                    self.digest_push(pin, line);
                }
                crate::sinks::SendOutcome::Absent => {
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
                    Effect::Notify { pin, line } => {
                        serde_json::json!({"Notify": {"pin": pin, "line": line}})
                    }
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
                Effect::Notify { pin, line } => Some((pin.clone(), line.clone())),
                _ => None,
            })
            .collect()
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
        BrainMsg::Observed { .. } => "observed",
        BrainMsg::Presence { .. } => "presence",
        BrainMsg::Degraded { .. } => "degraded",
        BrainMsg::Delivered { .. } => "delivered",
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
            vec![Effect::Audit {
                kind: "probe".into(),
                pin: "p".into(),
                detail: serde_json::json!({}),
            }]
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
            .dispatch(BrainMsg::Observed {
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
            .dispatch(BrainMsg::Observed {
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
            .dispatch(BrainMsg::Observed {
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
            .dispatch(BrainMsg::Observed {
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
        fn restart_wake(&mut self) -> bool {
            self.order.lock().expect("order").push("restart".into());
            true
        }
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
        let (mut brain, _rx, _tx) = test_brain(name, vec![vec![], vec![], vec![audit]]);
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
    async fn graceful_shutdown_boot_refolds_the_budget() {
        use std::collections::VecDeque;
        let dir = std::env::temp_dir().join(format!("dbrt-graceful-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mk = || {
            let (tx, rx) = tokio::sync::mpsc::channel(crate::BRAIN_CAP);
            let mut host = MockHost::new(1_000_000);
            host.script = VecDeque::from(vec![
                vec![Effect::Notify {
                    pin: "p".into(),
                    line: "m1".into(),
                }],
                vec![Effect::Notify {
                    pin: "p".into(),
                    line: "m2".into(),
                }],
                vec![Effect::Notify {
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

    #[tokio::test]
    async fn decided_before_delivery_write_ahead() {
        let prompt = Effect::Notify {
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
        let prompt = Effect::Notify {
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
                vec![Effect::Notify {
                    pin: "p".into(),
                    line: "first".into(),
                }],
                vec![Effect::Notify {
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
            .dispatch(BrainMsg::Delivered { pin: "p".into() })
            .await;
        let expired = brain
            .hear
            .expire(1_000_000 + 121, doorbell_core::UNANSWERED_SECS);
        assert!(expired.iter().any(|p| p == "p"), "Delivered stamps hear");
    }

    #[tokio::test]
    async fn budget_cuts_fourth_prompt_in_window() {
        let prompts = (0..4)
            .map(|i| Effect::Notify {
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
            .map(|i| Effect::Notify {
                pin: "p".into(),
                line: format!("m{i}"),
            })
            .collect();
        prompts.push(Effect::Notify {
            pin: "p".into(),
            line: "m-capped".into(),
        });
        prompts.push(Effect::Notify {
            pin: "p".into(),
            line: line(doorbell_core::EventClass::PlanePUrgent, "toron next"),
        });
        prompts.push(Effect::Notify {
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
            let prompt = Effect::Notify {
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
        let (mut brain, _rx, _tx) = test_brain("restart-burst", vec![vec![]; 50]);
        for _ in 0..50 {
            brain.dispatch(BrainMsg::Died).await;
        }
        assert_eq!(
            brain.host.restarts, 1,
            "50 deaths, one restart: the single-flight gate must coalesce the burst"
        );
        let journal = std::fs::read_to_string(brain.store.journal_file("w")).unwrap();
        let rows = journal.matches("\"restarted\":true").count();
        assert_eq!(
            rows, 1,
            "the journal carries one restarted row per ACTUAL restart; counting deaths \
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
            vec![Effect::Notify {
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
                vec![Effect::Notify {
                    pin: "p".into(),
                    line: "m1".into(),
                }],
                vec![Effect::Notify {
                    pin: "p".into(),
                    line: "m2".into(),
                }],
                vec![Effect::Notify {
                    pin: "p".into(),
                    line: "m3".into(),
                }],
                vec![Effect::Notify {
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
        let before = b.store.last_seq("w");
        b.dispatch(BrainMsg::Fact {
            summary: "z".into(),
        })
        .await;
        assert!(b.store.last_seq("w") > before, "seq advances past resume");
        assert_eq!(b.stats.injects, 0, "window stays shut after restart");
        assert_eq!(b.stats.drops, 1, "fourth prompt drops loudly");
        let journal = std::fs::read_to_string(b.store.journal_file("w")).unwrap();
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
            vec![Effect::Notify {
                pin: "p".into(),
                line: line.into(),
            }]
        };
        let burn_window: Vec<Effect> = (0..4)
            .map(|i| Effect::Notify {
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
        host.script = VecDeque::from(vec![vec![Effect::Notify {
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
