// governed-by: ADR-0012
//! Embedded host binding (bd-asr2.5): [`RtHost`] implements
//! `doorbell_rt::Host` over the live flywheel machinery — `workspace::tick`
//! as the decider, `handle_workspace_cmds` as the effect layer, the spawn
//! registry / mailbox / hc shims as producers. [`run_embedded`] wires
//! sensors around a `doorbell_rt::Brain` and runs it to shutdown.
//!
//! One implementation: every arm below mirrors `cmd_internal_doorbell`
//! (removed); behavioral deltas are marked DELTA with their reason.

#[path = "reservation_digest.rs"]
mod reservation_digest;

use crate::config::Config;
use crate::hc::{Client, StreamOutcome, Subscription};
use crate::{config, doorbell, state, workspace};
use doorbell_rt::{BrainMsg, Effect, FileStore, Host};

#[cfg(test)]
fn fixed_clock() -> Arc<dyn crate::authority::Clock> {
    Arc::new(crate::authority::FixedClock { now: 1_700_000_000 })
}
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::mpsc;

/// The one live wake-socket consumer slot: the abort handle of the running
/// consumer plus its stop flag. Named so the field does not read as a tower of
/// generics (clippy::type_complexity).
type WakeTaskSlot =
    Arc<Mutex<Option<(tokio::task::AbortHandle, Arc<std::sync::atomic::AtomicBool>)>>>;

/// Longest the brain waits on one provider call that runs inline. The caller
/// treats no answer as "unknown" and fails toward delivery.
const PROVIDER_CALL_LIMIT: Duration = Duration::from_secs(5);

/// Run `cmd` and return its output, or `None` when it fails to start or
/// outlives `limit` (then it is killed).
pub(crate) fn output_within(
    cmd: &mut std::process::Command,
    limit: Duration,
) -> Option<std::process::Output> {
    let child = cmd
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .ok()?;
    let pid = child.id();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(child.wait_with_output());
    });
    match rx.recv_timeout(limit) {
        Ok(out) => out.ok(),
        Err(_) => {
            let _ = std::process::Command::new("kill")
                .args(["-9", &pid.to_string()])
                .output();
            None
        }
    }
}

/// Mail older than a seat's pane cannot be addressed to that seat's work: a
/// reused pin keeps its old unread inbox, and the 24 h redelivery floor would
/// wake the new pane for it. Panes created by rex carry a UUIDv7 block id, so
/// the id holds the creation time.
const PANE_BIRTH_MARGIN_SECS: i64 = 300;

pub(crate) fn pane_birth_ms(pane_id: &str) -> Option<i64> {
    let uuid = pane_id.rsplit(':').next()?;
    let hex: String = uuid.chars().filter(|c| *c != '-').collect();
    if hex.len() != 32 || !hex.chars().all(|c| c.is_ascii_hexdigit()) || hex.as_bytes()[12] != b'7'
    {
        return None;
    }
    i64::from_str_radix(&hex[..12], 16).ok()
}

/// `since`, raised to just before the newest pane of `pin` was born.
pub(crate) fn since_after_pane_birth(since: &str, newest_birth_ms: Option<i64>) -> String {
    let Some(birth_ms) = newest_birth_ms else {
        return since.to_string();
    };
    let floor = birth_ms / 1000 - PANE_BIRTH_MARGIN_SECS;
    let current = chrono::DateTime::parse_from_rfc3339(since).map(|t| t.timestamp());
    match (current, chrono::DateTime::from_timestamp(floor, 0)) {
        (Ok(at), Some(floor_dt)) if at < floor => {
            floor_dt.to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
        }
        _ => since.to_string(),
    }
}

fn newest_pane_birth_ms(project: &str, pin: &str) -> Option<i64> {
    state::load_spawn_registry(project)
        .iter()
        .filter(|e| e.mail_identity.as_deref() == Some(pin))
        .filter_map(|e| pane_birth_ms(&e.pane_id))
        .max()
}

/// bd-8uozb: backoff between push re-arm attempts (2/4/8/16/32 s, capped).
pub(crate) fn push_rearm_backoff(failures: u32) -> Duration {
    Duration::from_secs(2u64 << failures.min(4))
}

/// Backstop poll cadence. Foreign-session panes are not on the push stream,
/// so their transitions ride this poll alone; a slow cadence delays their
/// idle drain by up to the interval (gate #5 S8).
pub(crate) fn presence_poll_secs(push_enabled: bool, push_alive: bool) -> u64 {
    let _ = (push_enabled, push_alive);
    3
}

/// Drive one push subscription to its end, then re-arm with backoff. Everything
/// touching the plane is injected so a test can hand out a finite stream and
/// prove the re-arm. `on_event` returns false to end the loop (shutdown).
/// `on_lost` fires once per outage, when a live stream stops being live, so
/// the fallback to polling is audited instead of silent.
pub(crate) fn run_push_with_rearm(
    mut subscribe: impl FnMut() -> Result<Box<dyn toron_plane::backend::EventStream>, String>,
    mut on_event: impl FnMut(toron_plane::backend::BackendEvent) -> bool,
    mut sleep: impl FnMut(Duration),
    alive: &std::sync::atomic::AtomicBool,
    mut on_lost: impl FnMut(&str),
) {
    use std::sync::atomic::Ordering;
    let mut failures = 0u32;
    loop {
        let lost = match subscribe() {
            Ok(mut stream) => {
                failures = 0;
                alive.store(true, Ordering::Relaxed);
                let lost = loop {
                    match stream.read_event() {
                        Ok(Some(ev)) => {
                            if !on_event(ev) {
                                return;
                            }
                        }
                        Ok(None) => break "stream ended; re-arming".to_string(),
                        Err(e) => {
                            eprintln!("flywheel doorbell: rex status stream error ({e:#})");
                            break format!("stream error: {e:#}");
                        }
                    }
                };
                Some(lost)
            }
            Err(e) => {
                eprintln!("flywheel doorbell: rex status subscribe failed ({e:#})");
                Some(format!("subscribe failed: {e}"))
            }
        };
        if alive.swap(false, Ordering::Relaxed)
            && let Some(reason) = lost
        {
            on_lost(&reason);
        }
        sleep(push_rearm_backoff(failures));
        failures = failures.saturating_add(1);
    }
}

/// bd-gefp: how often the embedded host asks the plane whether its workspace
/// still resolves. The 1s liveness poll decides; this only paces the probe.
const WORKSPACE_PROBE_SECS: u64 = 30;

// ---- bd-l5vb2 U8: toron events as a wake source for no-door harnesses ----
// The PURE mapper/fold lives in `events_source.rs`; this file is the effect
// layer: journal before invoke, stream/poll transport, cursor persistence.

/// Hook-reported turn state beats the plane's screen-derived status while it
/// is fresh; a stale/missing report leaves the status untouched.
fn apply_hook_turn_state(
    project: &str,
    updates: &mut [BrainMsg],
    clock: &Arc<dyn crate::authority::Clock>,
) {
    let state_dir = config::state_dir();
    let now = clock.now_micros();
    for msg in updates.iter_mut() {
        if let BrainMsg::PlaneStatus { pin, status, .. } = msg
            && let Some(turn) = crate::turn_hooks::read_turn(&state_dir, project, pin)
        {
            *status = crate::turn_state::status_from_turn(status, Some(&turn), now);
        }
    }
}

/// Expands reclassify commands against a world snapshot that `snapshot`
/// reads. The read assembles the whole fleet view, so it runs only when a
/// command asks to reclassify.
fn expand_reclassify_with_snapshot(
    model: &mut workspace::WorkspaceModel,
    cmds: Vec<workspace::Cmd>,
    project: &str,
    authority: &crate::authority::RuntimeAuthority,
    snapshot: impl Fn() -> crate::decide::Snapshot,
) -> Vec<workspace::Cmd> {
    let snap = std::cell::OnceCell::new();
    workspace::expand_reclassify_cmds(model, cmds, project, authority, &|goal| {
        let d = crate::decide::decide(goal, snap.get_or_init(&snapshot));
        (
            d.primitive.to_string(),
            d.topology.to_string(),
            d.argv,
            d.reason,
        )
    })
}

pub struct RtHost {
    cfg: Config,
    /// The one state dir used by wake claims and sweeps.
    state_dir: PathBuf,
    project: String,
    workspace: String,
    model: workspace::WorkspaceModel,
    /// Last plane status per pin: the brain reads it before folding a new
    /// status, to see the transition.
    statuses: HashMap<String, String>,
    /// Reservation-conflict notes waiting for the next sweep.
    pending_conflict_notes: Vec<(String, String)>,
    generation: Option<doorbell::WatcherGen>,
    exe_path: PathBuf,
    /// Toron CLI binary for cursor/inbox reads. `"toron"` in production;
    /// tests point it at a stub so both parity hosts answer identically.
    toron_bin: String,
    brain_tx: mpsc::Sender<BrainMsg>,
    /// bd-0uzrq.17: the status-only lane. When set, the plane poll sends
    /// PlaneStatus here instead of the mail lane, so a status cannot queue
    /// behind a mail-bound dispatch (live: 76-155s).
    status_tx: Option<mpsc::Sender<BrainMsg>>,
    /// Panes with an active multiplexed events.subscribe forwarder.
    /// Shared with the reader thread so stream death can clear coverage and
    /// the next sweep re-arms (hc/tuios: stream death must not leave a
    /// pane stuck "covered" forever).
    covered_panes: Arc<Mutex<HashSet<String>>>,
    /// One rex presence poller per host (wave17-b): the boot seed is applied
    /// directly, and ongoing status changes ride a dedicated poll thread so
    /// no blocking plane call ever runs inside the brain's async tick.
    presence_armed: bool,
    /// Advisory reservation-conflict digest (bd-coordination-awareness):
    /// one notice per overlap episode, pushed to the holders and the captain.
    conflict_seen: std::collections::BTreeSet<String>,
    /// Test-visible count of plane reads made to resolve live pins.
    plane_reads: Arc<std::sync::atomic::AtomicUsize>,
    /// Test-only plane override: the sandbox has no multiplexer, so a replay
    /// can name the seat that still has a pane after its events client dies.
    #[cfg(test)]
    live_pins_override: Option<Vec<String>>,
    conflict_checked_at: u64,
    /// Shared with the delivery path. bd-kz54 follow-up: `WatchRetry::reset()`
    /// had exactly one caller in the whole tree — its own unit test — so four
    /// failures anywhere in a host's life latched the 16s gate permanently and
    /// the transport never regained a fast first retry.
    retry: std::sync::Arc<std::sync::Mutex<doorbell_rt::WatchRetry>>,
    authority: crate::authority::RuntimeAuthority,
    clock: Arc<dyn crate::authority::Clock>,
    index_refreshed_at: u64,
    index_pins: Vec<String>,
    /// The one live wake-socket consumer. Shared with the restart task so a
    /// replacement aborts its predecessor instead of littering watchers.
    wake_task: WakeTaskSlot,
    /// mcc9: exact wake → brain counters for this workspace, shared by every
    /// watch source this host arms (bus watch and each wake-sock consumer).
    wake_counters: Arc<doorbell_rt::wake_brain::WakeBrainCounters>,
    /// mcc9: the last line the brain accepted; a replacement consumer resumes
    /// there instead of replaying from origin.
    wake_resume: Arc<Mutex<Option<String>>>,
    /// Same bell the embedded brain selects on. A replacement consumer rings
    /// this instead of queueing `Died` behind a full watch channel.
    died_bell: std::sync::Arc<doorbell_rt::DiedBell>,
    /// bd-b2b3: the run-state recorder, `None` unless explicitly attached.
    /// The recorder is an EFFECT-layer component (it owns a store handle and a
    /// clock) and is therefore held HERE, beside the model, and never touched
    /// from a reducer. `None` means "no recorder", which is visible rather than
    /// mistaken for "no boundaries recorded yet".
    state_log: Option<crate::run_state_recorder::RunStateRecorder>,
    /// The writer thread draining `state_log`. Held so the handle is not
    /// dropped; the thread runs for the process lifetime.
    #[allow(dead_code)]
    state_log_writer: Option<std::thread::JoinHandle<()>>,
    /// T3 (bd-ma3y): services for durable interpret, built once per process
    /// (see durable_services). Borrowed, never owned: owning a
    /// ManagedRuntime here would drop a tokio Runtime inside the async
    /// Brain. One arm today (Audit); later arms share this runtime.
    durable_services: &'static ManagedRuntime,
}

/// Map one wake-sock outcome onto `BrainMsg`. Single owner for the twin
/// sites (restart + initial fallback): Watch lines and heartbeats stamp the
/// watchbeat, transport death re-enters as `Died`.
fn wake_outcome_to_brain(
    out: doorbell_rt::wake_sock::WakeOutcome,
    fw: &doorbell_rt::wake_brain::WatchForwarder,
    tx: &mpsc::Sender<BrainMsg>,
    workspace: &str,
    retry: &std::sync::Mutex<doorbell_rt::WatchRetry>,
    retired: &std::sync::atomic::AtomicBool,
    died_bell: &doorbell_rt::DiedBell,
) {
    use doorbell_rt::wake_brain::Forwarded;
    use doorbell_rt::wake_sock::WakeOutcome;
    match out {
        WakeOutcome::Watch(l) => match fw.forward(l) {
            f if f.reached_brain() => {
                doorbell_rt::watchbeat::touch_event(&config::state_dir(), workspace);
                if let Some(cursor) = fw.resume_cursor() {
                    doorbell_rt::wake_brain::write_cursor(&config::state_dir(), workspace, &cursor);
                }
                if let Ok(mut r) = retry.lock() {
                    r.reset();
                }
            }
            Forwarded::Dropped {
                report_death: true, ..
            } => {
                retired.store(true, std::sync::atomic::Ordering::SeqCst);
                doorbell_rt::msg::deliver_died(tx, Some(died_bell));
            }
            _ => {}
        },
        WakeOutcome::Heartbeat => {
            doorbell_rt::watchbeat::touch_heartbeat(&config::state_dir(), workspace);
        }
        WakeOutcome::EventsLost { .. } => {
            fw.note_events_lost();
        }
        WakeOutcome::Died => {
            retired.store(true, std::sync::atomic::Ordering::SeqCst);
            doorbell_rt::msg::deliver_died(tx, Some(died_bell));
        }
    }
}

/// mcc9: one forwarder per watch source, sharing the host's counters and
/// resume cursor; sampled audit rows land in the workspace audit and the
/// snapshot under `<state>/doorbell/<ws>.wake-brain.json`.
fn wake_forwarder(
    tx: &mpsc::Sender<BrainMsg>,
    workspace: &str,
    counters: Arc<doorbell_rt::wake_brain::WakeBrainCounters>,
    resume: Arc<Mutex<Option<String>>>,
) -> doorbell_rt::wake_brain::WatchForwarder {
    let state = config::state_dir();
    let ws = workspace.to_string();
    doorbell_rt::wake_brain::WatchForwarder::new(tx.clone(), counters, resume)
        .with_audit(Arc::new(move |kind, detail| {
            doorbell::audit_append(
                &state,
                &ws,
                serde_json::json!({ "kind": kind, "detail": detail }),
            );
        }))
        .persist_to(doorbell_rt::wake_brain::snapshot_path(
            &config::state_dir(),
            workspace,
        ))
}

impl RtHost {
    /// Inject the clock used for host decisions (tests pin it to a fixed instant).
    pub fn with_clock(mut self, clock: Arc<dyn crate::authority::Clock>) -> Self {
        self.clock = clock;
        self
    }

    /// Inject the state dir used by wake claims and sweeps (tests use a temp dir).
    #[cfg(test)]
    pub fn with_state_dir(mut self, state_dir: PathBuf) -> Self {
        self.state_dir = state_dir;
        self
    }

    pub fn new(
        cfg: Config,
        project: &str,
        workspace: &str,
        brain_tx: mpsc::Sender<BrainMsg>,
    ) -> anyhow::Result<Self> {
        Self::new_with_clock(
            cfg,
            project,
            workspace,
            brain_tx,
            Arc::new(crate::authority::SystemClock),
        )
    }

    fn new_with_clock(
        cfg: Config,
        project: &str,
        workspace: &str,
        brain_tx: mpsc::Sender<BrainMsg>,
        clock: Arc<dyn crate::authority::Clock>,
    ) -> anyhow::Result<Self> {
        let now = clock.now_unix();
        let mut model = workspace::WorkspaceModel::from_environment();
        model.project = Some(project.to_string());
        if let Some(pin) = state::load_captain_alias(project) {
            model.roles.insert("captain".into(), pin);
        }
        if let Some(topo) = state::load_session_topology(project) {
            model.session_topology = Some(topo);
        }
        crate::backend::run_mail_off_runtime_sync(|| -> anyhow::Result<()> {
            crate::durable::seed_workspace_from_active_loop(&mut model, project)?;
            crate::seed_roles_from_binds(&mut model, project)?;
            crate::cmd::doorbell::rebuild_assignment_from_receipts(&mut model);
            Ok(())
        })?;
        model.last_now = now;
        let state_log = match std::env::var("FLYWHEEL_RUN_STATE_LOG") {
            Ok(v) if v.trim() == "1" || v.trim().eq_ignore_ascii_case("true") => {
                crate::run_state_recorder::RunStateRecorder::attach(&format!("flywheel/{project}"))
            }
            _ => None,
        };
        let state_log_writer = state_log
            .clone()
            .map(crate::run_state_recorder::spawn_writer);
        let exe_path = crate::self_exe().unwrap_or_else(|_| PathBuf::from("flywheel"));
        let rich_index = build_index(&cfg, project);
        merge_index(&mut model.index, &rich_index);
        // bd-jxjbr (bd-cak3 port): the registry only knows spawned crews.
        // Union subscription-row pins so a subscribed-but-never-spawned pin
        // is swept and addressable.
        union_subscription_pins(
            &mut model.index,
            &doorbell_rt::subscribe::SubscriptionStore::open(&config::state_dir()).list(),
            workspace,
        );
        let index_pins = state::load_spawn_registry(project)
            .iter()
            .filter_map(|e| e.mail_identity.clone())
            .collect();
        Ok(Self {
            cfg,
            state_dir: config::state_dir(),
            project: project.to_string(),
            workspace: workspace.to_string(),
            model,
            statuses: HashMap::new(),
            pending_conflict_notes: Vec::new(),
            generation: None,
            exe_path,
            toron_bin: "toron".to_string(),
            brain_tx,
            status_tx: None,
            covered_panes: Arc::new(Mutex::new(HashSet::new())),
            presence_armed: false,
            conflict_seen: std::collections::BTreeSet::new(),
            plane_reads: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            #[cfg(test)]
            live_pins_override: None,
            conflict_checked_at: 0,
            retry: std::sync::Arc::new(std::sync::Mutex::new(doorbell_rt::WatchRetry::default())),
            authority: crate::authority::RuntimeAuthority::resolve(),
            clock,
            index_refreshed_at: now,
            index_pins,
            wake_task: std::sync::Arc::new(std::sync::Mutex::new(None)),
            wake_counters: doorbell_rt::wake_brain::counters_for(workspace),
            wake_resume: Arc::new(Mutex::new(None)),
            died_bell: doorbell_rt::DiedBell::new(),
            state_log,
            state_log_writer,
            durable_services: durable_services(),
        })
    }

    pub fn set_generation(&mut self, generation: Option<doorbell::WatcherGen>) {
        self.generation = generation;
    }

    /// T3 arm 1 (bd-ma3y): run Audit cmds through the boot-built edge and
    /// fold their outcomes. Returns the cmds the rt effect layer still owns.
    /// Outcomes fold quiet (sentinel), so the model only gains ambient
    /// per-message bookkeeping. FactMiss keeps today's path: the final match
    /// in tick still renders it as Effect::Audit for the rt journal.
    ///
    /// Every audit stays on the rt journal: `doorbell why` folds those rows to
    /// explain a wake that did not ring now. An audit the journal never saw is
    /// a silent enqueue or a silent drop (bd-2l90d live: the deferral trail was
    /// missing because only three audit kinds survived this filter).
    fn run_durable_audit(&mut self, cmds: Vec<workspace::Cmd>) -> Vec<workspace::Cmd> {
        let mut rest = Vec::with_capacity(cmds.len());
        for cmd in cmds {
            if !matches!(cmd, workspace::Cmd::Audit { .. }) {
                rest.push(cmd);
                continue;
            }
            let exit = self
                .durable_services
                .run(DurableInterpret::interpret_in_env(
                    &cmd,
                    self.durable_services.context(),
                ));
            let (next, _) = match exit {
                Exit::Success(msg) => workspace::tick(&self.model, &msg),
                Exit::Failure(cause) => workspace::tick(
                    &self.model,
                    &workspace::WorkspaceProgram::failure(&Failure::of_cause(cause)),
                ),
            };
            self.model = next;
            rest.push(cmd);
        }
        rest
    }

    /// Share the brain's death bell. Call before the first wake arms.
    pub fn set_died_bell(&mut self, bell: std::sync::Arc<doorbell_rt::DiedBell>) {
        self.died_bell = bell;
    }

    fn registry_pins(&self) -> Vec<String> {
        // Deduped: duplicate rows for one pane must not double the fetch.
        state::load_spawn_registry(&self.project)
            .iter()
            .filter_map(|e| e.mail_identity.clone())
            .collect::<std::collections::BTreeSet<_>>()
            .into_iter()
            .collect()
    }

    /// Registry pins whose pane is still on the plane (bd-3vkpe). Pure, so the
    /// fixture tests pin the rule: a retired/gone pin has no pane and no ring.
    #[cfg(test)]
    pub(crate) fn live_pins_from(
        registry: &[state::SpawnEntry],
        live_panes: &[String],
    ) -> Vec<String> {
        Self::live_pins_with(registry, live_panes, |_| None)
    }

    /// bd-2l90d: pane -> pin from the spawn registry first, then from a
    /// resolver (toron's pane identity bridge) for panes the registry does not
    /// know. Pure, so the live mismatch is testable without a plane.
    pub(crate) fn live_pins_with(
        registry: &[state::SpawnEntry],
        live_panes: &[String],
        resolve: impl Fn(&str) -> Option<String>,
    ) -> Vec<String> {
        let live: std::collections::BTreeSet<&String> = live_panes.iter().collect();
        let mut pin_by_pane: HashMap<String, String> = registry
            .iter()
            .filter(|e| live.contains(&e.pane_id))
            .filter_map(|e| e.mail_identity.clone().map(|pin| (e.pane_id.clone(), pin)))
            .collect();
        for pane in live_panes {
            if !pin_by_pane.contains_key(pane)
                && let Some(pin) = resolve(pane)
                && !pin.is_empty()
            {
                pin_by_pane.insert(pane.clone(), pin);
            }
        }
        pin_by_pane
            .into_values()
            .collect::<std::collections::BTreeSet<_>>()
            .into_iter()
            .collect()
    }

    pub(crate) fn set_status_tx(&mut self, tx: mpsc::Sender<BrainMsg>) {
        self.status_tx = Some(tx);
    }

    /// The lane a plane status belongs on: its own when the entry point
    /// provided one, else the mail lane (tests and hosts without a runner).
    fn status_lane(&self) -> mpsc::Sender<BrainMsg> {
        match &self.status_tx {
            Some(tx) => tx.clone(),
            None => self.brain_tx.clone(),
        }
    }

    /// Where wake lines go. Watch lines share the priority lane with plane
    /// statuses: the brain polls it before mail, so a ring candidate is folded
    /// between dispatches, not behind a queue of fetch results.
    pub(crate) fn watch_sender(&self) -> mpsc::Sender<BrainMsg> {
        self.status_lane()
    }

    fn cover_rex_panes(&mut self) {
        let registry = state::load_spawn_registry(&self.project);
        let covered = self.covered_panes.lock().unwrap_or_else(|e| e.into_inner());
        let pane_ids: Vec<(String, String)> = registry
            .iter()
            .filter(|e| !e.pane_id.is_empty())
            .filter(|e| !covered.contains(&e.pane_id))
            .filter_map(|e| e.mail_identity.clone().map(|pin| (e.pane_id.clone(), pin)))
            .collect();
        drop(covered);
        if pane_ids.is_empty() {
            return;
        }
        if self.presence_armed {
            return;
        }
        let mut pin_by_pane: HashMap<String, String> = pane_ids.iter().cloned().collect();
        // Seed: one bounded agent_list before the loop, so idle panes are
        // injectable without waiting for a status change.
        let backend = match crate::backend::factory::multiplexer_backend(&self.cfg) {
            Ok(b) => b,
            Err(e) => {
                eprintln!("flywheel doorbell: rex backend unavailable ({e:#}) — no push status");
                return;
            }
        };
        // Seed: apply the statuses to the model DIRECTLY. They must not ride
        // the brain channel: it is drained only after `drive`, and a seed
        // routed through it was observed lost before the first tick (live:
        // no PlaneStatus row ever reached the fold, so every wake queued
        // forever). Direct application is deterministic.
        match backend.agent_list() {
            Ok(agents) => {
                let pane_ids: Vec<String> = agents.iter().map(|a| a.pane_id.clone()).collect();
                Self::extend_with_pane_bindings(
                    &self.cfg,
                    &self.project,
                    &mut pin_by_pane,
                    &pane_ids,
                );
                let (updates, unmapped) =
                    Self::presence_updates_for(&agents, &pin_by_pane, &self.clock);
                let mut updates = updates;
                apply_hook_turn_state(&self.project, &mut updates, &self.clock);
                let live_pins: HashSet<String> = agents
                    .iter()
                    .filter_map(|a| pin_by_pane.get(&a.pane_id).cloned())
                    .collect();
                let mut applied = 0usize;
                for update in updates {
                    if let BrainMsg::PlaneStatus {
                        pin,
                        status,
                        now_us,
                        ..
                    } = update
                        && live_pins.contains(&pin)
                    {
                        let (next, _) = workspace::tick(
                            &self.model,
                            &crate::workspace::Msg::PlaneStatus {
                                pin,
                                status,
                                now_us,
                            },
                        );
                        self.model = next;
                        applied += 1;
                    }
                }
                if applied > 0 {
                    eprintln!(
                        "flywheel doorbell: {} seeded {applied} plane status(es)",
                        self.workspace
                    );
                }
                Self::audit_unmapped_panes(&self.workspace, &unmapped);
            }
            Err(e) => {
                eprintln!("flywheel doorbell: rex agent_list failed ({e:#}) — no seed statuses");
            }
        }
        // Ongoing: one bounded poll thread, NOT a blocking plane call inside
        // the async tick. `rex events` subscribe rejects the whole stream on
        // one dead pane id, and calling the plane from the sweep path stalled
        // the brain; a 3s agent_list poll is bounded, cheap, and reconnects
        // by construction.
        self.presence_armed = true;
        // bd-0uzrq.17: statuses get their own lane when the entry point
        // provided one; the mail lane stays for everything else.
        let tx = self.status_lane();
        let cfg = self.cfg.clone();
        let project = self.project.clone();
        let poll_clock = Arc::clone(&self.clock);
        // bd-sfxu1: push `program_status_changed` is authoritative when the
        // flag is on. The poll below stays as a slow reconciliation fallback;
        // with the flag off nothing here changes (byte-identical).
        let push_enabled = cfg.doorbell_program_status_push();
        let push_alive = Arc::new(std::sync::atomic::AtomicBool::new(false));
        if push_enabled {
            let push_tx = tx.clone();
            let push_cfg = cfg.clone();
            let push_project = project.clone();
            let push_panes = pane_ids.clone();
            let push_workspace = self.workspace.clone();
            let alive = push_alive.clone();
            let push_clock = Arc::clone(&self.clock);
            std::thread::spawn(move || {
                let subscribe = || -> Result<Box<dyn toron_plane::backend::EventStream>, String> {
                    let panes: Vec<_> = {
                        let mut seen: Vec<String> =
                            push_panes.iter().map(|(p, _)| p.clone()).collect();
                        seen.extend(
                            state::load_spawn_registry(&push_project)
                                .iter()
                                .filter(|e| !e.pane_id.is_empty())
                                .map(|e| e.pane_id.clone()),
                        );
                        seen.sort();
                        seen.dedup();
                        seen
                    };
                    let backend = crate::backend::factory::multiplexer_backend(&push_cfg)
                        .map_err(|e| format!("rex status push unavailable ({e:#})"))?;
                    let panes = match backend.agent_list() {
                        Ok(agents) => panes_in_session(panes, &agents, &push_workspace),
                        Err(_) => panes,
                    };
                    let filters: Vec<_> = panes
                        .iter()
                        .map(|pane| {
                            toron_plane::backend::types::Subscription::agent_status_changed(
                                pane.clone(),
                            )
                        })
                        .collect();
                    backend
                        .subscribe(&filters)
                        .map_err(|e| format!("rex status subscribe failed ({e:#})"))
                };
                let on_event = |ev: toron_plane::backend::BackendEvent| {
                    let pin_by_pane: HashMap<String, String> =
                        state::load_spawn_registry(&push_project)
                            .iter()
                            .filter(|e| !e.pane_id.is_empty())
                            .filter_map(|e| {
                                e.mail_identity.clone().map(|pin| (e.pane_id.clone(), pin))
                            })
                            .collect();
                    match RtHost::program_status_to_brain(&ev, &pin_by_pane, &push_clock) {
                        Some(msg) => push_tx.blocking_send(msg).is_ok(),
                        None => true,
                    }
                };
                run_push_with_rearm(subscribe, on_event, std::thread::sleep, &alive, |reason| {
                    let _ = push_tx.blocking_send(BrainMsg::Degraded {
                        source: "rex-status-push".into(),
                        reason: reason.to_string(),
                    });
                });
            });
        }
        std::thread::spawn(move || {
            // Transitions only: the brain channel is bounded and every repeated
            // row is one more stale status the fold must chew through. Live
            // (bd-0uzrq.17, 14:49-14:52Z) the unconditional republication kept
            // an idle pane reported `working` for minutes, so its queued wake
            // never drained.
            let mut last: HashMap<String, String> = HashMap::new();
            loop {
                let alive = push_alive.load(std::sync::atomic::Ordering::Relaxed);
                let interval = Duration::from_secs(presence_poll_secs(push_enabled, alive));
                std::thread::sleep(interval);
                let observed = crate::backend::factory::multiplexer_backend(&cfg)
                    .ok()
                    .and_then(|backend| backend.agent_list().ok());
                let Some(agents) = observed else {
                    continue;
                };
                // Re-read the registry every cycle: `flywheel add` panes are
                // only in the registry after the host started, and a map
                // frozen at boot would leave them on the old unknown path.
                let mut pin_by_pane: HashMap<String, String> = state::load_spawn_registry(&project)
                    .iter()
                    .filter(|e| !e.pane_id.is_empty())
                    .filter_map(|e| e.mail_identity.clone().map(|pin| (e.pane_id.clone(), pin)))
                    .collect();
                let pane_ids: Vec<String> = agents.iter().map(|a| a.pane_id.clone()).collect();
                RtHost::extend_with_pane_bindings(&cfg, &project, &mut pin_by_pane, &pane_ids);
                let (mut updates, _) =
                    RtHost::presence_updates_for(&agents, &pin_by_pane, &poll_clock);
                apply_hook_turn_state(&project, &mut updates, &poll_clock);
                for msg in RtHost::changed_statuses(&mut last, updates) {
                    if tx.blocking_send(msg).is_err() {
                        return;
                    }
                }
            }
        });
    }

    /// bd-sfxu1: one rex push event -> one typed status message. No poll, no
    /// screen scrape. OSC `error` is reported as an error status (never done
    /// or idle) so the fold cannot inject into that pane. `kind` is carried
    /// in the event and is what gates blocked typing. A child exit or a
    /// closed block reports `unknown`: never injectable, and the poll
    /// reconciles what comes next.
    pub(crate) fn program_status_to_brain(
        ev: &toron_plane::backend::BackendEvent,
        pin_by_pane: &HashMap<String, String>,
        clock: &Arc<dyn crate::authority::Clock>,
    ) -> Option<BrainMsg> {
        match ev {
            toron_plane::backend::BackendEvent::ProgramStatusChanged {
                pane,
                status,
                state,
                ..
            } => {
                let pin = pin_by_pane.get(pane.as_str())?.clone();
                let status = match state.as_deref() {
                    Some("error") => "error".to_string(),
                    _ => status.as_str().to_string(),
                };
                Some(BrainMsg::PlaneStatus {
                    pin,
                    status,
                    now_us: clock.now_micros() as u64,
                })
            }
            toron_plane::backend::BackendEvent::AgentStatusChanged { pane, status, .. } => {
                let pin = pin_by_pane.get(pane.as_str())?.clone();
                Some(BrainMsg::PlaneStatus {
                    pin,
                    status: status.as_str().to_string(),
                    now_us: clock.now_micros() as u64,
                })
            }
            toron_plane::backend::BackendEvent::PaneExited { pane } => {
                let pin = pin_by_pane.get(pane.as_str())?.clone();
                Some(BrainMsg::PlaneStatus {
                    pin,
                    status: "unknown".into(),
                    now_us: clock.now_micros() as u64,
                })
            }
            _ => None,
        }
    }

    /// Keep only the statuses that differ from the last cycle's, recording the
    /// new ones. The plane source is already the one detector `block_state`;
    /// what the fold must not receive is the same answer again and again.
    fn changed_statuses(
        last: &mut HashMap<String, String>,
        updates: Vec<BrainMsg>,
    ) -> Vec<BrainMsg> {
        updates
            .into_iter()
            .filter(|msg| match msg {
                BrainMsg::PlaneStatus { pin, status, .. } => match last.get(pin) {
                    Some(prev) if prev == status => false,
                    _ => {
                        last.insert(pin.clone(), status.clone());
                        true
                    }
                },
                _ => true,
            })
            .collect()
    }

    /// Advisory reservation-conflict digest: read the same board the reserve
    /// CLI exposes; on the FIRST sweep an overlap episode appears, queue one
    /// prompt per holder and one captain fact, and audit the episode. It is
    /// advisory by design: it never blocks a write, and the 180 s lease
    /// heartbeat frees a dead holder on its own.
    fn check_reservation_conflicts(&mut self, now_unix: u64) {
        let Ok(key) = crate::project_dir_str(&self.cfg, &self.project) else {
            return;
        };
        // The board through the SAME mail backend the host uses (remote MCP or
        // in-process). `try_mailbox()` is in-process-only and is None in the
        // remote mode the live host runs, which made the first digest silent.
        let Ok(Some(mail)) = crate::mail::Mail::from_config(Some(&self.cfg.toron_mail_config()))
        else {
            return;
        };
        // `list_active` blocks on the shared mail runtime in-process; the
        // sweep runs on the async host task, so the whole read goes off that
        // runtime (the off_runtime tests caught the nested block_on).
        let Ok(board) =
            crate::backend::run_mail_off_runtime_sync(|| mail.list_active(&key, None, None))
        else {
            return;
        };
        let rows: Vec<reservation_digest::Lease> = board
            .get("reservations")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|r| {
                        Some(reservation_digest::Lease {
                            holder: r.get("holder")?.as_str()?.to_string(),
                            path: r.get("path")?.as_str()?.to_string(),
                            exclusive: r.get("exclusive")?.as_bool()?,
                            expires_us: r.get("expires_ts_us").and_then(|v| v.as_i64()),
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();
        let now_us = i64::try_from(now_unix)
            .unwrap_or(i64::MAX)
            .saturating_mul(1_000_000);
        let conflicts = reservation_digest::live_conflicts(&rows, now_us);
        let current: std::collections::BTreeSet<String> =
            conflicts.iter().map(|c| c.key.clone()).collect();
        for conflict in &conflicts {
            if !self.conflict_seen.insert(conflict.key.clone()) {
                continue;
            }
            for holder in [&conflict.holder_a, &conflict.holder_b] {
                self.pending_conflict_notes
                    .push((holder.clone(), conflict.line_for(holder)));
            }
            let summary = format!(
                "[reserve] {} and {} hold overlapping exclusive leases ({} / {}) — advisory: re-plan or request-release; leases self-free in 180 s",
                conflict.holder_a, conflict.holder_b, conflict.path_a, conflict.path_b
            );
            let _ = self.brain_tx.try_send(BrainMsg::Fact {
                summary: summary.clone(),
            });
            doorbell::audit_append(
                &config::state_dir(),
                &self.workspace,
                serde_json::json!({
                    "kind": "reservation_conflict",
                    "holders": [conflict.holder_a, conflict.holder_b],
                    "paths": [conflict.path_a, conflict.path_b],
                }),
            );
        }
        // Episode reset: an overlap that clears may ring again if it recurs.
        self.conflict_seen = current;
    }

    /// Map backend agent rows onto PlaneStatus sends (wave17-b: the SAME
    /// source `flywheel status` trusts). Returns the messages plus any pane
    /// ids the registry could not map to a pin — the caller audits those
    /// loudly instead of silently skipping a covered pane.
    fn presence_updates_for(
        agents: &[toron_core::pane_types::AgentInfo],
        pin_by_pane: &HashMap<String, String>,
        clock: &Arc<dyn crate::authority::Clock>,
    ) -> (Vec<BrainMsg>, Vec<String>) {
        let mut updates = Vec::new();
        let mut unmapped = Vec::new();
        for ag in agents {
            match pin_by_pane.get(&ag.pane_id) {
                Some(pin) => updates.push(BrainMsg::PlaneStatus {
                    pin: pin.clone(),
                    status: ag.agent_status.as_str().to_string(),
                    now_us: clock.now_micros() as u64,
                }),
                None => unmapped.push(ag.pane_id.clone()),
            }
        }
        updates.sort_by(|a, b| format!("{a:?}").cmp(&format!("{b:?}")));
        unmapped.sort();
        unmapped.dedup();
        (updates, unmapped)
    }

    /// Extend the registry's pane→pin map with the pane-identity bridge:
    /// `flywheel arrive` binds a pane (often a rex block in ANOTHER session)
    /// to a pin without a spawn-registry row, so a registry-only map reports
    /// that pane as unmapped and its at-prompt transition never fires — the
    /// deferred wake then never drains (bd-346jl). Pure over the resolver.
    fn bindings_for_unmapped(
        map: &HashMap<String, String>,
        pane_ids: &[String],
        resolve: impl Fn(&str) -> Option<String>,
    ) -> Vec<(String, String)> {
        pane_ids
            .iter()
            .filter(|pane| !map.contains_key(*pane))
            .filter_map(|pane| resolve(pane).map(|pin| (pane.clone(), pin)))
            .collect()
    }

    /// Live wrapper over [`Self::bindings_for_unmapped`]: same mail surface
    /// and project key the identity bridge was written with.
    fn extend_with_pane_bindings(
        cfg: &Config,
        project: &str,
        map: &mut HashMap<String, String>,
        pane_ids: &[String],
    ) {
        let Ok(key) = crate::project_dir_str(cfg, project) else {
            return;
        };
        let Ok(mail) = crate::cmd::mail::mail_or_die(cfg) else {
            return;
        };
        for (pane, pin) in Self::bindings_for_unmapped(map, pane_ids, |pane| {
            mail.resolve_pane_identity(&key, pane)
                .get("agent_name")
                .and_then(serde_json::Value::as_str)
                .filter(|p| !p.is_empty())
                .map(str::to_string)
        }) {
            map.insert(pane, pin);
        }
    }

    /// Loud audit for panes no pin resolves (wave17-b: never silently skip
    /// a covered pane). Best-effort file append like the other host audits.
    fn audit_unmapped_panes(workspace: &str, panes: &[String]) {
        if panes.is_empty() {
            return;
        }
        let detail = serde_json::json!({
            "kind": "presence_unmapped_pane",
            "workspace": workspace,
            "panes": panes,
        });
        eprintln!(
            "flywheel doorbell: {workspace} has status for unmapped panes {panes:?} — no pin to wake; audit recorded"
        );
        doorbell::audit_append(&crate::config::state_dir(), workspace, detail);
    }

    /// Spawn push forwarders for registry panes without coverage (bd-8hv0):
    /// late crew panes get push coverage instead of the polling fallback.
    ///
    /// Hc only: when another backend is selected there is no hc terminal
    /// to subscribe, and the level-triggered ticks decide without hints
    /// (bd-g5zs). A backend-native subscribe is a follow-up, not a silent
    /// hc attempt that fails every sweep.
    ///
    /// Multiplex: one `events.subscribe` covering all uncovered crew panes
    /// (hc/tuios per-caller stream cap). On stream death, clear covered
    /// so the next sweep re-arms. If subscribe rejects because a listed pane
    /// died, refresh the pane list and retry. `events_lost` stays TODO until
    /// toron-core surfaces it as a typed signal (see hook below).
    fn cover_new_panes(&mut self) {
        if crate::pane::rex_door_selected(&self.cfg) {
            self.cover_rex_panes();
            return;
        }
        // The RESOLVED plane, not the configured name: `auto` is not an hc
        // verdict, and `auto` that really serves hc still needs coverage.
        if crate::backend::resolve_plane(&self.cfg).serving() != "hc" {
            return;
        }
        let registry = state::load_spawn_registry(&self.project);
        let covered = self.covered_panes.lock().unwrap_or_else(|e| e.into_inner());
        let pane_ids: Vec<(String, String)> = registry
            .iter()
            .filter(|e| !e.pane_id.is_empty())
            .filter(|e| !covered.contains(&e.pane_id))
            .filter_map(|e| e.mail_identity.clone().map(|pin| (e.pane_id.clone(), pin)))
            .collect();
        drop(covered);
        if pane_ids.is_empty() {
            return;
        }
        let tx = self.brain_tx.clone();
        let socket = self.cfg.socket_path();
        let pin_by_pane: HashMap<String, String> = pane_ids.iter().cloned().collect();
        let mut attempt_ids: Vec<String> = pane_ids.iter().map(|(p, _)| p.clone()).collect();

        let mut stream = None;
        for _round in 0..3 {
            let Ok(sub_client) = Client::connect(Some(&socket)) else {
                return;
            };
            let subs = Subscription::agent_status_changed_many(attempt_ids.iter().cloned());
            match crate::hc::subscribe(&sub_client, &subs) {
                Ok(s) => {
                    stream = Some(s);
                    break;
                }
                Err(e) => {
                    eprintln!(
                        "flywheel doorbell: multiplex subscribe rejected ({e:#}) — refreshing pane list"
                    );
                    let live: HashSet<String> = Client::connect(Some(&socket))
                        .ok()
                        .and_then(|c| c.pane_list().ok())
                        .map(|panes| panes.into_iter().map(|p| p.pane_id).collect())
                        .unwrap_or_default();
                    attempt_ids.retain(|id| live.contains(id));
                    if attempt_ids.is_empty() {
                        return;
                    }
                }
            }
        }
        let Some(mut stream) = stream else {
            return;
        };

        {
            let mut covered = self.covered_panes.lock().unwrap_or_else(|e| e.into_inner());
            covered.extend(attempt_ids.iter().cloned());
        }

        let covered_shared = Arc::clone(&self.covered_panes);
        let clear_ids = attempt_ids.clone();
        let socket_for_reconcile = socket.clone();
        let status_clock = Arc::clone(&self.clock);
        std::thread::spawn(move || {
            loop {
                match stream.read_outcome() {
                    Ok(StreamOutcome::Event(ev)) => {
                        let ev = *ev;
                        if let crate::hc::TerminalEventData::PaneAgentStatusChanged(change)
                        | crate::hc::TerminalEventData::PaneAgentStatusChangedSub(change) =
                            ev.data
                        {
                            let pin = pin_by_pane
                                .get(&change.pane_id)
                                .cloned()
                                .unwrap_or_else(|| change.pane_id.clone());
                            let msg = BrainMsg::PlaneStatus {
                                pin,
                                status: change.agent_status.as_str().to_string(),
                                now_us: status_clock.now_micros() as u64,
                            };
                            if tx.blocking_send(msg).is_err() {
                                break;
                            }
                        }
                    }
                    Ok(StreamOutcome::EventsLost) => {
                        eprintln!(
                            "flywheel doorbell: events_lost — reconciling status via session.snapshot"
                        );
                        reconcile_status_after_events_lost(
                            &socket_for_reconcile,
                            &pin_by_pane,
                            &tx,
                            &status_clock,
                        );
                    }
                    Ok(StreamOutcome::Closed) | Err(_) => {
                        clear_covered(&covered_shared, &clear_ids);
                        break;
                    }
                }
            }
        });
    }
}

fn clear_covered(covered: &Mutex<HashSet<String>>, ids: &[String]) {
    if let Ok(mut g) = covered.lock() {
        for id in ids {
            g.remove(id);
        }
    }
}

/// After `events_lost`: pull authoritative status via `session.snapshot`
/// (fall back to `agent.list`) and re-enter as PlaneStatus Msgs. Does not
/// invent delivery — only status facts for covered pins.
fn reconcile_status_after_events_lost(
    socket: &str,
    pin_by_pane: &HashMap<String, String>,
    tx: &mpsc::Sender<BrainMsg>,
    clock: &Arc<dyn crate::authority::Clock>,
) {
    let Ok(c) = Client::connect(Some(socket)) else {
        eprintln!("flywheel doorbell: events_lost reconcile — connect failed");
        return;
    };
    let agents = match c.call("session.snapshot", serde_json::json!({})) {
        Ok(snap) => agents_from_session_snapshot(&snap)
            .unwrap_or_else(|| c.agent_list().unwrap_or_default()),
        Err(e) => {
            eprintln!(
                "flywheel doorbell: session.snapshot failed ({e:#}) — falling back to agent.list"
            );
            c.agent_list().unwrap_or_default()
        }
    };
    for ag in agents {
        let Some(pin) = pin_by_pane.get(&ag.pane_id) else {
            continue;
        };
        let msg = BrainMsg::PlaneStatus {
            pin: pin.clone(),
            status: ag.agent_status.as_str().to_string(),
            now_us: clock.now_micros() as u64,
        };
        if tx.blocking_send(msg).is_err() {
            break;
        }
    }
}

/// Pull AgentInfo rows out of a session.snapshot payload when present.
fn agents_from_session_snapshot(snap: &serde_json::Value) -> Option<Vec<crate::hc::AgentInfo>> {
    if let Some(arr) = snap.get("agents").and_then(|v| v.as_array()) {
        let parsed: Result<Vec<_>, _> = arr.iter().cloned().map(serde_json::from_value).collect();
        return parsed.ok();
    }
    if let Some(arr) = snap.get("panes").and_then(|v| v.as_array()) {
        let parsed: Result<Vec<_>, _> = arr.iter().cloned().map(serde_json::from_value).collect();
        return parsed.ok();
    }
    None
}

fn build_index(cfg: &Config, project: &str) -> doorbell::SelfIndex {
    let pins: Vec<String> = state::load_spawn_registry(project)
        .iter()
        .filter_map(|e| e.mail_identity.clone())
        .collect();
    crate::backend::run_mail_off_runtime_sync(|| {
        crate::cmd::doorbell::doorbell_self_index(cfg, project, &pins)
    })
}

/// Union, never replace: the watcher must keep resolving every pin pane status
/// already taught it (a manual attach may never reach the spawn registry), and
/// the registry pass adds the npubs that kind-9 `p` tags carry.
fn merge_index(into: &mut doorbell::SelfIndex, from: &doorbell::SelfIndex) {
    for pin in from.pin_names() {
        into.insert_pin(pin.to_string(), from.npub(pin).map(str::to_string));
    }
}

fn cmds_to_effects(cmds: Vec<workspace::Cmd>) -> Vec<Effect> {
    cmds.into_iter()
        .filter_map(|c| match c {
            workspace::Cmd::Notify { pin, line } => Some(Effect::Notify { pin, line }),
            workspace::Cmd::FactMiss { why } => Some(Effect::Audit {
                kind: "fact_miss".into(),
                pin: String::new(),
                detail: serde_json::json!({ "why": why }),
            }),
            workspace::Cmd::Audit { kind, pin, detail } => Some(Effect::Audit {
                kind,
                pin,
                detail: serde_json::json!(detail),
            }),
            _ => None,
        })
        .collect()
}

impl Host for RtHost {
    /// bd-3vkpe: only pins that still HAVE a pane can hear a ring. A gone or
    /// retired pin's row stays in the registry, so `pins()` is the wrong
    /// question for a wake — the plane holds the truth.
    /// bd-jhz8x.2: observe escalations go to the captain. Same fold the guard
    /// and `retire` use, never a name literal.
    fn captain_pin(&self) -> Option<String> {
        state::captain_pin(&self.project, &self.project)
    }

    fn live_pins(&self) -> Option<Vec<String>> {
        #[cfg(test)]
        if let Some(pins) = &self.live_pins_override {
            return Some(pins.clone());
        }
        self.plane_reads
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let backend = crate::backend::multiplexer_backend(&self.cfg).ok()?;
        // A plane we cannot read is not evidence that every pin is gone.
        let agents = backend.agent_list().ok()?;
        let panes: Vec<String> = agents.into_iter().map(|a| a.pane_id).collect();
        // The spawn registry can be retired or keyed to a gone workspace
        // while the seats are live (bd-2l90d). Resolve pane -> pin through
        // toron's pane identity bridge first; the registry is only a fallback.
        let registry = state::load_spawn_registry(&self.project);
        let mut bridged: HashMap<String, String> = HashMap::new();
        Self::extend_with_pane_bindings(&self.cfg, &self.project, &mut bridged, &panes);
        Some(Self::live_pins_with(&registry, &panes, |pane| {
            bridged.get(pane).cloned()
        }))
    }

    fn tick(&mut self, msg: &BrainMsg) -> Vec<Effect> {
        let (wmsg, drain_waits) = match msg {
            BrainMsg::Watch(line) => {
                // bd-jxjbr: wakes addressed ONLY to webhook-subscribed pins
                // need no pane: fold them straight to Digest effects (the
                // Brain batches and ships them to the row's endpoint).
                let store = doorbell_rt::subscribe::SubscriptionStore::open(&self.state_dir);
                let allowlist = doorbell_rt::sinks::EgressAllowlist::from_env();
                if let Some(digests) = webhook_watch_digests_for(
                    line,
                    &self.model.index,
                    &self.project,
                    &store.list(),
                    &self.workspace,
                    &allowlist,
                ) {
                    return digests
                        .into_iter()
                        .map(|(pin, line)| Effect::Digest {
                            pin,
                            line,
                            why: "subscribed webhook route".to_string(),
                        })
                        .collect();
                }
                (workspace::Msg::WatchNdjson { line: line.clone() }, true)
            }
            BrainMsg::PlaneStatus {
                pin,
                status,
                now_us,
            } => {
                self.statuses.insert(pin.clone(), status.clone());
                (
                    workspace::Msg::PlaneStatus {
                        pin: pin.clone(),
                        status: status.clone(),
                        now_us: *now_us,
                    },
                    false,
                )
            }
            BrainMsg::Sweep { now } => (workspace::Msg::Sweep { now: *now }, true),
            BrainMsg::RoleBound { role, pin } => (
                workspace::Msg::RoleBound {
                    role: role.clone(),
                    pin: pin.clone(),
                },
                false,
            ),
            BrainMsg::Fact { summary } => match workspace::material_context_reason(summary) {
                Some(reason) => (workspace::material_context_msg(summary, reason), false),
                None => (
                    workspace::Msg::Fact {
                        summary: summary.clone(),
                    },
                    false,
                ),
            },
            BrainMsg::Presence { pin, state } => (
                workspace::Msg::Presence {
                    pin: pin.clone(),
                    state: state.clone(),
                },
                false,
            ),
            BrainMsg::Died
            | BrainMsg::Observed { .. }
            | BrainMsg::Degraded { .. }
            | BrainMsg::Delivered { .. }
            | BrainMsg::Ask { .. }
            | BrainMsg::Shutdown => return Vec::new(),
        };
        let (next, cmds) = workspace::tick(&self.model, &wmsg);
        self.model = next;
        let cmds = expand_reclassify_with_snapshot(
            &mut self.model,
            cmds,
            &self.project,
            &self.authority,
            || {
                crate::backend::run_mail_off_runtime_sync(|| {
                    crate::live_decide_snapshot(&self.cfg, &self.project)
                })
            },
        );
        if let Some(topo) = self.model.session_topology.as_deref() {
            let _ = crate::state::save_session_topology(&self.project, topo);
        }
        let cmds = self.run_durable_audit(cmds);
        // The durable edge above already wrote every Audit row; handing them
        // to the workspace drain too printed each audit line twice.
        crate::cmd::doorbell::handle_workspace_cmds(
            &mut self.model,
            &without_audits(&cmds),
            &self.project,
            &self.cfg,
            drain_waits,
        );
        // bd-6qae0: a held item must reach the CAPTAIN as a plain-language
        // fact, not only as an audit row the human never reads.
        for cmd in &cmds {
            if let workspace::Cmd::Audit { kind, detail, .. } = cmd
                && crate::doorbell::should_notify_captain(kind)
            {
                let _ = self.brain_tx.try_send(BrainMsg::Fact {
                    summary: crate::doorbell::captain_fact_for_blocked(detail),
                });
            }
        }
        if let Some(recorder) = self.state_log.as_ref()
            && let Err(refusal) = recorder.enqueue(&self.model, &[])
        {
            eprintln!("flywheel: run-state boundary not recorded: {refusal}");
        }
        let mut effects = cmds_to_effects(cmds);
        if matches!(msg, BrainMsg::Sweep { .. }) {
            effects.extend(
                self.pending_conflict_notes
                    .drain(..)
                    .map(|(pin, line)| Effect::Notify { pin, line }),
            );
        }
        effects
    }

    fn now_unix(&self) -> u64 {
        self.clock.now_unix()
    }

    fn doorbell_index(&self) -> Option<&doorbell_core::SelfIndex> {
        Some(&self.model.index)
    }

    /// GS-039 transition gate: the brain reads this BEFORE it folds the new
    /// status, so it is the previous status. Unknown pins report None.
    fn prev_status(&self, pin: &str) -> Option<String> {
        self.statuses.get(pin).cloned()
    }

    /// The self index resolves the pin's npub (`whois` at build time), so a
    /// reply authored by that npub clears the unanswered ring.
    fn pin_npub(&self, pin: &str) -> Option<String> {
        self.model.index.npub(pin).map(str::to_string)
    }

    /// Read-only inbox peek for the observe arms (forks, unanswered release
    /// requests). It never rings: toron serve is the only wake source. The
    /// peek runs on a blocking worker and answers as `Observed`; with no
    /// async runtime (unit tests, one-shots) it runs inline.
    fn observe_inbox(
        &mut self,
        targets: Vec<(String, String)>,
    ) -> Vec<(String, Vec<serde_json::Value>)> {
        if targets.is_empty() {
            return Vec::new();
        }
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            return targets
                .into_iter()
                .map(|(pin, since)| {
                    let rows = self.fetch_inbox(&pin, &since);
                    (pin, rows)
                })
                .filter(|(_, rows)| !rows.is_empty())
                .collect();
        };
        let tx = self.brain_tx.clone();
        let cfg = self.cfg.clone();
        let toron_bin = self.toron_bin.clone();
        let project = self.project.clone();
        let workspace = self.workspace.clone();
        handle.spawn_blocking(move || {
            for (pin, since) in targets {
                let since = since_after_pane_birth(&since, newest_pane_birth_ms(&project, &pin));
                let rows =
                    fetch_inbox_via_process(&cfg, &project, &pin, &since).unwrap_or_else(|| {
                        fetch_inbox_via_cli(&toron_bin, &project, &workspace, &pin, &since)
                    });
                if !rows.is_empty() && tx.try_send(BrainMsg::Observed { pin, rows }).is_err() {
                    break;
                }
            }
        });
        Vec::new()
    }
    fn inject_allowed(&self, _pin: &str) -> bool {
        match &self.generation {
            Some(record) => doorbell::inject_allowed(record, &self.exe_path),
            None => true,
        }
    }

    /// bd-jxjbr: the sink a wake for `pin` must go to. The first honored
    /// webhook row whose scope names this workspace and whose identity names
    /// the pin; `None` falls back to `main_sink` ("hc").
    fn sink_for(&self, pin: &str) -> Option<String> {
        let store = doorbell_rt::subscribe::SubscriptionStore::open(&self.state_dir);
        webhook_route_for_pin(
            &store.list(),
            &self.workspace,
            pin,
            &doorbell_rt::sinks::EgressAllowlist::from_env(),
        )
    }

    fn pins(&self) -> Vec<String> {
        let registry = state::load_spawn_registry(&self.project);
        let unpinned: Vec<String> = registry
            .iter()
            .filter(|e| e.mail_identity.as_deref().is_none_or(str::is_empty))
            .map(|e| e.pane_id.clone())
            .collect();
        if !unpinned.is_empty() {
            eprintln!(
                "flywheel: warn: doorbell sweep skipping {} unpinned pane(s) with no mail identity ({}); re-register with a mail identity to restore inbox checks",
                unpinned.len(),
                unpinned.join(", ")
            );
        }
        // One pin per identity: `flywheel add` can leave a kind-name row and
        // the pin row for the SAME pane, which doubled every inbox fetch for
        // that pin (and its prompts) each cycle. BTreeSet keeps it sorted.
        registry
            .iter()
            .filter_map(|e| e.mail_identity.clone())
            .collect::<std::collections::BTreeSet<_>>()
            .into_iter()
            .collect()
    }

    fn sweep_maintenance(&mut self) -> Vec<(String, String)> {
        let pins_now: Vec<String> = self.registry_pins();
        let now = self.now_unix();
        if pins_now != self.index_pins || now.saturating_sub(self.index_refreshed_at) >= 60 {
            let rich_index = build_index(&self.cfg, &self.project);
            merge_index(&mut self.model.index, &rich_index);
            // bd-jxjbr (bd-cak3 port): keep runtime-added rows addressable.
            union_subscription_pins(
                &mut self.model.index,
                &doorbell_rt::subscribe::SubscriptionStore::open(&config::state_dir()).list(),
                &self.workspace,
            );
            self.index_pins = pins_now;
            self.index_refreshed_at = now;
        }
        self.cover_new_panes();
        if now.saturating_sub(self.conflict_checked_at) >= 30 {
            self.conflict_checked_at = now;
            self.check_reservation_conflicts(now);
        }
        let path = crate::mail::presence_path();
        let Ok(body) = std::fs::read_to_string(&path) else {
            return Vec::new();
        };
        let pins: Vec<String> = self.registry_pins();
        crate::cmd::doorbell::timeout_presence_rows(&body, self.now_unix())
            .into_iter()
            .filter(|(pin, _)| pins.contains(pin))
            .collect()
    }

    fn drain_role_bounds(&mut self) -> Vec<(String, String)> {
        crate::drain_pending_role_bounds(&self.project).unwrap_or_else(|e| {
            eprintln!(
                "flywheel doorbell: drain_pending_role_bounds failed (refusing silent skip): {e:#}"
            );
            Vec::new()
        })
    }

    fn drain_facts(&mut self) -> Vec<String> {
        crate::drain_pending_facts(&crate::config::state_dir(), &self.project)
    }

    /// Always `true`: this host has no single-flight gate (it spawns a task per
    /// call and spaces them with the retry backoff), so every death really does
    /// schedule its own restart, and the journal row the brain writes for it is
    /// honest about that. The counts on the daemon path come from `FileHost`,
    /// which does coalesce (bd-watch-restart-metric-8dvf).
    fn restart_wake(&mut self) -> bool {
        let backoff = self.retry.lock().map(|mut r| r.record_fail()).unwrap_or(16);
        let tx = self.watch_sender();
        let project = self.project.clone();
        let workspace = self.workspace.clone();
        let slot = self.wake_task.clone();
        let retry = self.retry.clone();
        let counters = self.wake_counters.clone();
        let resume = self.wake_resume.clone();
        let died_bell = std::sync::Arc::clone(&self.died_bell);
        let clock = Arc::clone(&self.clock);
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(backoff)).await;
            if let Ok(mut g) = slot.lock()
                && let Some((h, retire)) = g.take()
            {
                retire.store(true, std::sync::atomic::Ordering::SeqCst);
                h.abort();
            }
            let tx_g = tx.clone();
            let beat_workspace = workspace.clone();
            let retry = retry.clone();
            let resume_from = Some(doorbell_rt::wake_brain::start_cursor(
                resume.lock().ok().and_then(|g| g.clone()),
                clock.now_unix(),
            ));
            if let Some(from) = &resume_from {
                counters.note_resume();
                doorbell::audit_append(
                    &config::state_dir(),
                    &workspace,
                    serde_json::json!({
                        "kind": doorbell_rt::wake_brain::AUDIT_WAKE_RESUMED,
                        "detail": { "resume_from": from },
                    }),
                );
            }
            let fw = wake_forwarder(&tx_g, &workspace, counters.clone(), resume.clone());
            let retired = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
            let retired_cb = std::sync::Arc::clone(&retired);
            let wake_bell = std::sync::Arc::clone(&died_bell);
            let handle = crate::cmd::doorbell::spawn_wake_consumer(
                &project,
                &workspace,
                &config::state_dir(),
                resume_from,
                retired,
                move |out| {
                    wake_outcome_to_brain(
                        out,
                        &fw,
                        &tx_g,
                        &beat_workspace,
                        &retry,
                        &retired_cb,
                        &wake_bell,
                    );
                },
            );
            if let Ok(mut g) = slot.lock() {
                *g = Some(handle);
            }
            doorbell::audit_append(
                &config::state_dir(),
                "",
                serde_json::json!({ "kind": "watch_restart" }),
            );
        });
        true
    }
}

impl RtHost {
    /// One inbox peek for `pin` since `since`: the process mailbox first,
    /// the toron CLI second.
    fn fetch_inbox(&self, pin: &str, since: &str) -> Vec<serde_json::Value> {
        let since = &since_after_pane_birth(since, newest_pane_birth_ms(&self.project, pin));
        if let Some(rows) = self.fetch_inbox_process(pin, since) {
            return rows;
        }
        self.fetch_inbox_cli(pin, since)
    }

    fn fetch_inbox_process(&self, pin: &str, since: &str) -> Option<Vec<serde_json::Value>> {
        fetch_inbox_via_process(&self.cfg, &self.project, pin, since)
    }

    fn fetch_inbox_cli(&self, pin: &str, since: &str) -> Vec<serde_json::Value> {
        fetch_inbox_via_cli(&self.toron_bin, &self.project, &self.workspace, pin, since)
    }
}

fn fetch_inbox_via_process(
    cfg: &Config,
    project: &str,
    pin: &str,
    since: &str,
) -> Option<Vec<serde_json::Value>> {
    crate::backend::run_mail_off_runtime_sync(|| {
        let mail = crate::mail::Mail::from_config(Some(&cfg.toron_mail_config()))
            .ok()
            .flatten()?;
        let filter = crate::mail::MailInboxFilter {
            since_ts: Some(since.to_string()),
            limit: 50,
            include_bodies: true,
            ..Default::default()
        };
        let v = mail.inbox_filtered(project, pin, &filter).ok()?;
        v.as_array().cloned()
    })
}

fn fetch_inbox_via_cli(
    toron_bin: &str,
    project: &str,
    workspace: &str,
    pin: &str,
    since: &str,
) -> Vec<serde_json::Value> {
    // bd-851g2: bounded like every provider call — an unbounded wait
    // here wedged the pin's fetch lane for minutes (gate #11 S21).
    let output = output_within(
        std::process::Command::new(toron_bin).args(crate::cmd::internal::mail_inbox_fallback_argv(
            pin, project, since,
        )),
        PROVIDER_CALL_LIMIT,
    );
    let Some(output) = output else {
        doorbell::audit_append(
            &config::state_dir(),
            workspace,
            serde_json::json!({
                "ts": chrono::Utc::now().to_rfc3339(),
                "workspace": workspace,
                "kind": "inbox_error",
                "pin": pin,
                "error": "toron fetch timed out",
            }),
        );
        return Vec::new();
    };
    if !output.status.success() {
        doorbell::audit_append(
            &config::state_dir(),
            workspace,
            serde_json::json!({
                "ts": chrono::Utc::now().to_rfc3339(),
                "workspace": workspace,
                "kind": "inbox_error",
                "pin": pin,
                "error": String::from_utf8_lossy(&output.stderr).to_string(),
            }),
        );
        return Vec::new();
    }
    let raw = String::from_utf8_lossy(&output.stdout);
    let parsed: serde_json::Value = serde_json::from_str(&raw).unwrap_or(serde_json::Value::Null);
    match &parsed {
        serde_json::Value::Array(arr) => arr.clone(),
        v if v.get("messages").is_some() => v
            .get("messages")
            .and_then(|m| m.as_array())
            .cloned()
            .unwrap_or_default(),
        other if other.is_object() => vec![other.clone()],
        _ => vec![],
    }
}

pub fn run_embedded(cfg: &Config, project: &str, workspace: &str) -> anyhow::Result<()> {
    use anyhow::Context;
    let _ = doorbell::cleanup_legacy_sidecars(&config::state_dir());
    let clock: Arc<dyn crate::authority::Clock> = Arc::new(crate::authority::SystemClock);
    let now = clock.now_unix();
    let lease = match doorbell_rt::lease::acquire_lease(&config::state_dir(), workspace, now) {
        Ok(l) => l,
        Err(e) => {
            return Err(anyhow::Error::new(HostExit::LeaseHeld).context(format!(
                "flywheel doorbell: embedded refuse double-run (live lease): {e:?}"
            )));
        }
    };
    let exe_path = crate::self_exe().unwrap_or_else(|_| PathBuf::from("flywheel"));
    // Always capture THIS host's binary. Reusing a gen left by a pre-install
    // spawn made the liveness check see a stale binary and exit-loop under
    // launchd (the host itself is the current binary).
    let generation = doorbell::WatcherGen::capture(&exe_path, clock.now_unix());
    doorbell::write_state(
        &doorbell::state_file(&config::state_dir(), workspace),
        &doorbell::DoorbellState {
            pid: Some(std::process::id()),
            project: Some(project.to_string()),
            generation: generation.clone(),
        },
    )?;
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .context("doorbell rt runtime")?;
    let res = rt.block_on(run_embedded_async(
        cfg.clone(),
        project,
        workspace,
        generation,
        clock,
    ));
    doorbell_rt::lease::release_lease(&config::state_dir(), workspace, &lease);
    res
}

/// One webhook adapter the embedded host must register (bd-jxjbr).
///
/// Ported from the retired `doorbell-cli` serve loop (`webhook_registrations`,
/// bd-8ulu): the subscription row's endpoint is the delivery destination, so
/// the pane-less pin's digest batch finally has a route.
#[derive(Debug, Clone, PartialEq, Eq)]
struct WebhookReg {
    /// Adapter name the wake routes to (`webhook:<url>`).
    route: String,
    url: String,
}

/// bd-jxjbr: which webhook adapters this workspace's subscription rows
/// justify. Pure over `(rows, workspace, allowlist)` so the decision is
/// testable without a runtime, a socket, or a host.
///
/// Returns `(registrations, refusals)`. `refusals` are operator-facing lines,
/// not errors: a row that cannot be honoured registers NOTHING and its wake
/// stays digest-visible.
fn webhook_registrations_for(
    subs: &[doorbell_rt::subscribe::Subscription],
    workspace: &str,
    allowlist: &doorbell_rt::sinks::EgressAllowlist,
) -> (Vec<WebhookReg>, Vec<String>) {
    use doorbell_rt::subscribe::{Identity, SinkKind};
    let mut regs: Vec<WebhookReg> = Vec::new();
    let mut refused: Vec<String> = Vec::new();
    for sub in subs {
        if sub.sink != SinkKind::Webhook || !sub.scope.workspaces().iter().any(|w| w == workspace) {
            continue;
        }
        let who = match &sub.identity {
            Identity::Pin(p) => p.clone(),
            other => other.tag(),
        };
        let Some(url) = sub
            .endpoint
            .as_deref()
            .map(str::trim)
            .filter(|u| !u.is_empty())
        else {
            refused.push(format!(
                "webhook subscription {} ({who}) names no --url: nothing registered, \
                 its wakes stay digest-visible",
                sub.id
            ));
            continue;
        };
        if !allowlist.allows(url) {
            refused.push(format!(
                "webhook subscription {} ({who}) host not on {}: refused (D6 egress), \
                 its wakes stay digest-visible",
                sub.id,
                doorbell_rt::sinks::EGRESS_ALLOWLIST_ENV
            ));
            continue;
        }
        let route = sub.route_name();
        if !regs.iter().any(|r| r.route == route) {
            regs.push(WebhookReg {
                route,
                url: url.to_string(),
            });
        }
    }
    (regs, refused)
}

/// bd-jxjbr: the sink a wake for `pin` must go to. First honored webhook row
/// whose scope names this workspace and whose identity names the pin; `None`
/// means the Brain falls back to `main_sink`.
fn webhook_route_for_pin(
    subs: &[doorbell_rt::subscribe::Subscription],
    workspace: &str,
    pin: &str,
    allowlist: &doorbell_rt::sinks::EgressAllowlist,
) -> Option<String> {
    use doorbell_rt::subscribe::{Identity, SinkKind};
    subs.iter().find_map(|sub| {
        if sub.sink != SinkKind::Webhook || !sub.scope.workspaces().iter().any(|w| w == workspace) {
            return None;
        }
        if !matches!(&sub.identity, Identity::Pin(p) if p == pin) {
            return None;
        }
        let url = sub
            .endpoint
            .as_deref()
            .map(str::trim)
            .filter(|u| !u.is_empty())?;
        if !allowlist.allows(url) {
            return None;
        }
        Some(sub.route_name())
    })
}

#[cfg(test)]
pub mod webhook_sink_reg_tests {
    use super::{webhook_registrations_for, webhook_route_for_pin};
    use doorbell_rt::sinks::EgressAllowlist;
    use doorbell_rt::subscribe::Subscription;
    pub fn row(id: &str, pin: &str, ws: &str, sink: &str, url: Option<&str>) -> Subscription {
        serde_json::from_value(serde_json::json!({
            "id": id,
            "identity": {"Pin": pin},
            "scope": {"One": ws},
            "filter": {"classes": [], "kinds": []},
            "sink": sink,
            "budget": {"window_minutes": 30, "max_prompts": 3},
            "project": "e2e",
            "endpoint": url,
        }))
        .expect("test subscription row")
    }

    pub fn allow(hosts: &[&str]) -> EgressAllowlist {
        EgressAllowlist::new(hosts.iter().map(|h| h.to_string()))
    }

    #[test]
    fn allowlisted_webhook_row_registers_its_own_route() {
        let subs = vec![row(
            "r1",
            "WakeProbe",
            "w1",
            "Webhook",
            Some("http://127.0.0.1:18999/wake"),
        )];
        let (regs, refused) = webhook_registrations_for(&subs, "w1", &allow(&["127.0.0.1"]));
        assert!(refused.is_empty(), "nothing refused: {refused:?}");
        assert_eq!(regs.len(), 1);
        assert_eq!(regs[0].route, "webhook:http://127.0.0.1:18999/wake");
        assert_eq!(regs[0].url, "http://127.0.0.1:18999/wake");
    }

    #[test]
    fn off_allowlist_row_registers_nothing_and_is_refused_loudly() {
        let subs = vec![row(
            "r1",
            "WakeProbe",
            "w1",
            "Webhook",
            Some("http://evil.example/wake"),
        )];
        let (regs, refused) = webhook_registrations_for(&subs, "w1", &allow(&["127.0.0.1"]));
        assert!(regs.is_empty(), "fail-closed: no adapter: {regs:?}");
        assert_eq!(refused.len(), 1);
        assert!(
            refused[0].contains("refused (D6 egress)"),
            "loud: {}",
            refused[0]
        );
    }

    #[test]
    fn url_less_and_foreign_rows_are_skipped() {
        let subs = vec![
            row("r1", "WakeProbe", "w1", "Webhook", None),
            row("r2", "WakeProbe", "w1", "Hc", None),
            row(
                "r3",
                "WakeProbe",
                "other",
                "Webhook",
                Some("http://127.0.0.1:18999/wake"),
            ),
        ];
        let (regs, refused) = webhook_registrations_for(&subs, "w1", &allow(&["127.0.0.1"]));
        assert!(regs.is_empty(), "{regs:?}");
        assert_eq!(
            refused.len(),
            1,
            "only the URL-less row is refused: {refused:?}"
        );
    }

    #[test]
    fn pin_route_follows_the_honored_row() {
        let subs = vec![
            row(
                "r1",
                "WakeProbe",
                "w1",
                "Webhook",
                Some("http://127.0.0.1:18999/wake"),
            ),
            row(
                "r2",
                "Other",
                "w1",
                "Webhook",
                Some("http://127.0.0.1:18998/wake"),
            ),
        ];
        let a = allow(&["127.0.0.1"]);
        assert_eq!(
            webhook_route_for_pin(&subs, "w1", "WakeProbe", &a),
            Some("webhook:http://127.0.0.1:18999/wake".to_string())
        );
        assert_eq!(webhook_route_for_pin(&subs, "w1", "Nobody", &a), None);
        let tight = allow(&["elsewhere.example"]);
        assert_eq!(
            webhook_route_for_pin(&subs, "w1", "WakeProbe", &tight),
            None
        );
    }
}

/// bd-jxjbr: pins named by this workspace's subscription rows (bd-cak3 port).
/// The registry only knows SPAWNED crews, so a subscribed identity that was
/// never spawned here has no index entry and its wake never materialises.
/// Unioning these in makes it swept and addressable. Read live (not cached):
/// rows are added and dropped while the host runs.
fn union_subscription_pins(
    into: &mut doorbell::SelfIndex,
    subs: &[doorbell_rt::subscribe::Subscription],
    workspace: &str,
) {
    use doorbell_rt::subscribe::Identity;
    for sub in subs {
        if !sub.scope.workspaces().iter().any(|w| w == workspace) {
            continue;
        }
        if let Identity::Pin(p) = &sub.identity
            && !p.is_empty()
        {
            into.insert_pin(p.clone(), into.npub(p).map(str::to_string));
        }
    }
}

/// The commands the workspace drain still has to run once the durable audit
/// edge has written the Audit rows (each row is written exactly once).
fn without_audits(cmds: &[workspace::Cmd]) -> Vec<workspace::Cmd> {
    cmds.iter()
        .filter(|cmd| !matches!(cmd, workspace::Cmd::Audit { .. }))
        .cloned()
        .collect()
}

#[cfg(test)]
mod audit_once_tests {
    use crate::workspace::Cmd;

    #[test]
    fn the_drain_never_sees_an_audit_the_durable_edge_wrote() {
        let cmds = vec![
            Cmd::Audit {
                kind: "already_rung".into(),
                pin: "P".into(),
                detail: "x".into(),
            },
            Cmd::LoudMiss { why: "y".into() },
        ];
        let rest = super::without_audits(&cmds);
        assert_eq!(rest, vec![Cmd::LoudMiss { why: "y".into() }]);
    }

    #[test]
    fn the_host_step_hands_the_drain_the_audit_free_list() {
        let src = include_str!("doorbell_host.rs");
        let at = src
            .find("let cmds = self.run_durable_audit(cmds);")
            .expect("step");
        let tail = &src[at..at + 600];
        assert!(
            tail.contains("without_audits(&cmds)"),
            "audits must not reach the drain twice"
        );
    }
}

#[cfg(test)]
mod subscription_pin_tests {
    use super::union_subscription_pins;
    use super::webhook_sink_reg_tests::row;
    use crate::doorbell::SelfIndex;

    #[test]
    fn subscribed_pin_becomes_addressable() {
        let subs = vec![row(
            "r1",
            "WakeProbe",
            "w1",
            "Webhook",
            Some("http://127.0.0.1:18999/wake"),
        )];
        let mut index = SelfIndex::default();
        assert_eq!(index.resolve("WakeProbe"), None);
        union_subscription_pins(&mut index, &subs, "w1");
        assert_eq!(index.resolve("WakeProbe"), Some("WakeProbe".to_string()));
    }

    #[test]
    fn foreign_rows_and_non_pin_identities_stay_out() {
        let subs = vec![
            row(
                "r1",
                "WakeProbe",
                "other",
                "Webhook",
                Some("http://127.0.0.1:1/w"),
            ),
            row("r2", "HcPin", "w1", "Hc", None),
        ];
        let mut index = SelfIndex::default();
        union_subscription_pins(&mut index, &subs, "w1");
        assert_eq!(index.resolve("WakeProbe"), None);
        assert_eq!(index.resolve("HcPin"), Some("HcPin".to_string()));
    }
}

/// bd-jxjbr: register one webhook adapter per honored subscription row, so
/// a pane-less subscribed pin's digest batch has a route: the row's own
/// endpoint. Called from `run_embedded_async` (kept tiny there: a proximity
/// test pins the entry sequence shape).
fn register_webhook_sinks(sinks: &mut doorbell_rt::SinkManager, project: &str, workspace: &str) {
    let allowlist = doorbell_rt::sinks::EgressAllowlist::from_env();
    let (hook_regs, refused) = webhook_registrations_for(
        &doorbell_rt::subscribe::SubscriptionStore::open(&config::state_dir()).list(),
        workspace,
        &allowlist,
    );
    for line in &refused {
        eprintln!("flywheel __doorbell: {project}/{workspace} — {line}");
    }
    for reg in hook_regs {
        match doorbell_rt::sinks::WebhookSink::new(reg.url.clone(), &allowlist, false) {
            Ok(hook) => {
                eprintln!(
                    "flywheel __doorbell: hosted {project}/{workspace} — registered {} (endpoint {})",
                    reg.route, reg.url
                );
                sinks.add_sink(reg.route.clone(), Box::new(hook));
            }
            Err(e) => eprintln!(
                "flywheel __doorbell: {project}/{workspace} — {} NOT registered: {e}; its wakes \
                 stay digest-visible",
                reg.route
            ),
        }
    }
}

/// bd-jxjbr: fold a watch line addressed ONLY to webhook-subscribed pins
/// straight to digest entries. Those wakes need no pane, so the hold queue
/// would park them forever; the Brain batches Digest effects and ships them
/// to the row's endpoint at threshold. Pure over the parsed line + rows so
/// the decision is testable without a host.
///
/// Returns `None` when the pane path owns the line: unaddressed lines,
/// lines with any non-webhook target (mixed lines still take the pane
/// path), or pins with no honored row.
fn webhook_watch_digests_for(
    line: &str,
    index: &doorbell::SelfIndex,
    project: &str,
    subs: &[doorbell_rt::subscribe::Subscription],
    workspace: &str,
    allowlist: &doorbell_rt::sinks::EgressAllowlist,
) -> Option<Vec<(String, String)>> {
    let (class, hint) = doorbell_core::parse_watch_ndjson(line, index)?;
    let targets = doorbell_core::watch_targets(line, index);
    if targets.is_empty() {
        return None;
    }
    let mut out = Vec::new();
    for pin in &targets {
        webhook_route_for_pin(subs, workspace, pin, allowlist)?;
        out.push((
            pin.clone(),
            doorbell_core::doorbell_line_for(class, &hint, project, pin),
        ));
    }
    Some(out)
}

#[cfg(test)]
mod webhook_digest_tests {
    use super::webhook_sink_reg_tests::{allow, row};
    use super::webhook_watch_digests_for;
    use crate::doorbell::SelfIndex;

    fn line(id: &str) -> String {
        serde_json::json!({
            "kind": 9, "id": id,
            "tags": [["p", "WakeProbe"], ["h", "ch-1"]],
            "content": "@WakeProbe hold expired",
        })
        .to_string()
    }

    fn indexed() -> SelfIndex {
        let mut index = SelfIndex::default();
        index.insert_pin("WakeProbe".to_string(), None);
        index
    }

    fn subs() -> Vec<doorbell_rt::subscribe::Subscription> {
        vec![row(
            "r1",
            "WakeProbe",
            "w1",
            "Webhook",
            Some("http://127.0.0.1:18999/wake"),
        )]
    }

    #[test]
    fn webhook_only_line_folds_to_digest() {
        let got = webhook_watch_digests_for(
            &line("ab1"),
            &indexed(),
            "proj",
            &subs(),
            "w1",
            &allow(&["127.0.0.1"]),
        );
        let got = got.expect("subscribed pin's wake must digest");
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].0, "WakeProbe");
        assert!(
            got[0].1.contains("WakeProbe"),
            "rendered line names the pin: {}",
            got[0].1
        );
    }

    #[test]
    fn unaddressed_and_unrouted_lines_stay_on_the_pane_path() {
        let index = indexed();
        let a = allow(&["127.0.0.1"]);
        // unknown pin: no targets at all
        let strange = serde_json::json!({
            "kind": 9, "id": "ab9",
            "tags": [["p", "Stranger"], ["h", "ch-1"]],
            "content": "hello",
        })
        .to_string();
        assert_eq!(
            webhook_watch_digests_for(&strange, &index, "proj", &subs(), "w1", &a),
            None
        );
        // honored row in another workspace: no route here
        assert_eq!(
            webhook_watch_digests_for(&line("ab2"), &index, "proj", &subs(), "w2", &a),
            None
        );
        // allowlist tightened after subscribing: route gone
        assert_eq!(
            webhook_watch_digests_for(
                &line("ab3"),
                &index,
                "proj",
                &subs(),
                "w1",
                &allow(&["elsewhere.example"])
            ),
            None
        );
    }

    #[test]
    fn mixed_targets_stay_on_the_pane_path() {
        let mut index = indexed();
        index.insert_pin("Crewed".to_string(), None);
        let mixed = serde_json::json!({
            "kind": 9, "id": "ab4",
            "tags": [["p", "WakeProbe"], ["p", "Crewed"], ["h", "ch-1"]],
            "content": "@WakeProbe @Crewed look",
        })
        .to_string();
        assert_eq!(
            webhook_watch_digests_for(
                &mixed,
                &index,
                "proj",
                &subs(),
                "w1",
                &allow(&["127.0.0.1"])
            ),
            None,
            "a pane-owned target keeps the whole line on the pane path"
        );
    }
}

async fn run_embedded_async(
    cfg: Config,
    project: &str,
    workspace: &str,
    generation: Option<doorbell::WatcherGen>,
    clock: Arc<dyn crate::authority::Clock>,
) -> anyhow::Result<()> {
    use doorbell_rt::SinkManager;
    // wave7-a2: the loop (channel, tickers, beads, brain drive) is the one
    // runner; this entry point only configures in-process transport/sinks.
    let mut runner = doorbell_rt::HostRunner::start(doorbell_rt::RunnerConfig::standard(workspace));
    let tx = runner.sender();
    let died_bell = runner.died_bell();
    let mut host =
        RtHost::new(cfg.clone(), project, workspace, tx.clone())?.with_clock(clock.clone());
    host.set_died_bell(std::sync::Arc::clone(&died_bell));
    // bd-0uzrq.17: plane statuses ride their own lane, polled by the brain
    // before mail, so a status cannot queue behind a mail-bound dispatch.
    host.set_status_tx(runner.status_sender());
    host.set_generation(generation.clone());
    let mut sinks = SinkManager::new(tx.clone());
    // The embedded host exists to TYPE. NoTextSink was the honest answer
    // while the plane could not inject; on rex it silently dropped every
    // wake (`injects=0 sheds=N`). The sink now types through the one
    // selected plane, resolving pin -> pane through the spawn registry.
    let sink_project = project.to_string();
    sinks.add_sink_with_factory("hc", Box::new(ToronMailSink::new(project)), move || {
        Box::new(ToronMailSink::new(&sink_project))
    });
    // ADR-0049: toron serve alone wakes a seat for mail.
    // bd-jxjbr: serve webhook subscription rows (ported from the retired
    // doorbell-cli serve loop). A pane-less subscribed pin's digest batch
    // finally has a route: the row's own endpoint. Sits after the inbox and
    // mail wake arms so the entry sequence the proximity test pins
    // (typer, then inbox) is untouched.
    register_webhook_sinks(&mut sinks, project, workspace);
    let store = FileStore::new(config::state_dir());
    let watch_slot = host.wake_task.clone();
    {
        let tx_w = tx.clone();
        let project = project.to_string();
        let beat_workspace = workspace.to_string();
        let retry_w = host.retry.clone();
        let fw = wake_forwarder(
            &host.watch_sender(),
            workspace,
            host.wake_counters.clone(),
            host.wake_resume.clone(),
        );
        let retired = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let retired_cb = std::sync::Arc::clone(&retired);
        let wake_bell = std::sync::Arc::clone(&died_bell);
        let handle = crate::cmd::doorbell::spawn_wake_consumer(
            &project,
            workspace,
            &config::state_dir(),
            Some(doorbell_rt::wake_brain::start_cursor(
                doorbell_rt::wake_brain::read_cursor(&config::state_dir(), workspace),
                clock.now_unix(),
            )),
            retired,
            move |out| {
                wake_outcome_to_brain(
                    out,
                    &fw,
                    &tx_w,
                    &beat_workspace,
                    &retry_w,
                    &retired_cb,
                    &wake_bell,
                );
            },
        );
        if let Ok(mut g) = watch_slot.lock() {
            *g = Some(handle);
        }
    }
    host.cover_new_panes();
    if cfg.doorbell_beads_poller() {
        let repo = crate::project_dir(&cfg, project);
        runner.spawn_beads_poller(repo);
    }
    let beat_ws = workspace.to_string();
    let beat_clock = clock.clone();
    let _lease_beat = tokio::spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_secs(30));
        loop {
            tick.tick().await;
            let sd = config::state_dir();
            let now = beat_clock.now_unix();
            if let Some(mut cur) = doorbell_rt::lease::read_lease(&sd, &beat_ws) {
                doorbell_rt::lease::refresh_lease(&sd, &beat_ws, &mut cur, now);
            }
        }
    });
    // (sweep + ack-sla tickers and the beads poller live in the runner now.)
    if crate::timer_watch::host_enabled(&cfg) {
        crate::timer_watch::spawn_sweep(project);
    }
    let _external_rering = (cfg.doorbell_cross_workspace()
        && !cfg.doorbell_external_projects().is_empty())
    .then(|| {
        let repo = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        let foreign: Vec<(String, PathBuf)> = cfg
            .doorbell_external_projects()
            .into_iter()
            .map(|(k, v)| (k, PathBuf::from(v)))
            .collect();
        doorbell_rt::pollers::spawn_external_rering(tx.clone(), repo, foreign)
    });
    let state_path = doorbell::state_file(&config::state_dir(), workspace);
    let exe = crate::self_exe().unwrap_or_else(|_| PathBuf::from("flywheel"));
    let probe_cfg = cfg.clone();
    let probe_project = project.to_string();
    let probe_ws = workspace.to_string();
    let probe_dir = config::state_dir();
    let shutdown_tx = tx.clone();
    let liveness_workspace = workspace.to_string();
    // wave15-b: only a stale binary restarts the host. The flag rides out
    // of the liveness task; `run_embedded_async` turns it into a
    // restartable (nonzero) exit instead of the silent exit 0 that used to
    // strand supervised hosts on the old binary. Deliberate retires (pid
    // gone, workspace gone, daemon stop) stay exit 0 and are never
    // restarted.
    let stale_binary = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stale_binary_cb = std::sync::Arc::clone(&stale_binary);
    let workspace_gone = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let workspace_gone_cb = std::sync::Arc::clone(&workspace_gone);
    let mut liveness = tokio::spawn(async move {
        let mut gone_streak = 0u32;
        let mut ticks = 0u64;
        loop {
            tokio::time::sleep(Duration::from_secs(1)).await;
            if !state_path.exists() {
                break;
            }
            if let Some(record) =
                doorbell::dispatcher_generation(&config::state_dir(), &liveness_workspace)
                && !doorbell::inject_allowed(&record, &exe)
            {
                eprintln!(
                    "flywheel doorbell: binary changed since watcher start; retiring for supervised restart"
                );
                stale_binary_cb.store(true, std::sync::atomic::Ordering::SeqCst);
                break;
            }
            ticks += 1;
            if ticks.is_multiple_of(WORKSPACE_PROBE_SECS) {
                let probe_clock = clock.clone();
                let owner_live = tokio::task::spawn_blocking(move || {
                    doorbell::owner_lease_live(&config::state_dir(), probe_clock.now_unix())
                })
                .await
                .unwrap_or(false);
                if owner_live {
                    gone_streak = 0;
                    continue;
                }
                let (cfg_p, project_p, ws_p) =
                    (probe_cfg.clone(), probe_project.clone(), probe_ws.clone());
                let mut presence = tokio::task::spawn_blocking(move || {
                    doorbell::probe_workspace_presence(&cfg_p, &project_p, &ws_p)
                })
                .await
                .unwrap_or(doorbell::WorkspacePresence::Unreadable);
                if presence == doorbell::WorkspacePresence::Gone {
                    for _ in 0..2 {
                        tokio::time::sleep(Duration::from_secs(5)).await;
                        let (cfg_q, project_q, ws_q) =
                            (probe_cfg.clone(), probe_project.clone(), probe_ws.clone());
                        let relist = tokio::task::spawn_blocking(move || {
                            doorbell::probe_workspace_presence(&cfg_q, &project_q, &ws_q)
                        })
                        .await
                        .unwrap_or(doorbell::WorkspacePresence::Unreadable);
                        if relist != doorbell::WorkspacePresence::Gone {
                            presence = relist;
                            break;
                        }
                    }
                }
                if let Some(reason) =
                    doorbell::host_exit_check(&probe_dir, &probe_ws, &mut gone_streak, presence)
                {
                    eprintln!(
                        "flywheel doorbell: workspace {probe_ws} no longer resolves on the plane; retiring ({reason})"
                    );
                    workspace_gone_cb.store(true, std::sync::atomic::Ordering::SeqCst);
                    break;
                }
            }
        }
        let _ = shutdown_tx.send(BrainMsg::Shutdown).await;
    });
    // wave7-a2: the one runner drives the brain; producers above only send.
    // bd-r07zr: a liveness exit must end the process now. A BrainMsg::Shutdown
    // rides the same FIFO as mail and can sit behind minutes of queued
    // dispatches, so completion of the liveness task wins the race directly.
    let drive = runner.drive(host, sinks, store, std::future::pending());
    tokio::pin!(drive);
    let report = tokio::select! {
        report = &mut drive => Some(report),
        exited = &mut liveness => {
            let _ = exited;
            None
        }
    };
    if stale_binary.load(std::sync::atomic::Ordering::SeqCst) {
        return stale_binary_exit();
    }
    if workspace_gone.load(std::sync::atomic::Ordering::SeqCst) {
        doorbell::retire_workspace(&config::state_dir(), workspace, std::process::id());
    }
    _lease_beat.abort();
    if let Ok(mut g) = watch_slot.lock() {
        let _ = g.take();
    }
    if let Some(report) = &report {
        eprintln!(
            "flywheel doorbell: embedded loop exited (injects={} sheds={} degraded={})",
            report.stats.injects, report.stats.sheds, report.stats.degraded
        );
    } else {
        eprintln!("flywheel doorbell: embedded loop exited on liveness decision");
    }
    Ok(())
}

/// Restartable exit for a stale binary (wave15-b): the supervisor only
/// restarts on a nonzero exit, so a replaced binary must NOT retire 0
/// (that strands the host on dead code). Deliberate retires — pid file
/// gone, workspace gone, daemon stop — return `Ok` and stay dead.
fn stale_binary_exit() -> anyhow::Result<()> {
    Err(HostExit::StaleBinary.into())
}

/// Process exit code of a retired host (0 on `Ok`).
pub const EXIT_RETIRED: i32 = 0;
/// Another host holds the workspace lease.
pub const EXIT_LEASE_HELD: i32 = 75;
/// The binary on disk changed since this host started.
pub const EXIT_STALE_BINARY: i32 = 76;

/// Why a host child stopped other than a deliberate retire. Any other error
/// is a crash and exits 1.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostExit {
    LeaseHeld,
    StaleBinary,
}

impl HostExit {
    pub fn code(self) -> i32 {
        match self {
            Self::LeaseHeld => EXIT_LEASE_HELD,
            Self::StaleBinary => EXIT_STALE_BINARY,
        }
    }
}

impl std::fmt::Display for HostExit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::LeaseHeld => {
                f.write_str("flywheel doorbell: another host holds the workspace lease")
            }
            Self::StaleBinary => f.write_str(
                "flywheel doorbell: replaced binary detected — exiting nonzero so the \
                 supervisor restarts this host on the new binary (re-run the command \
                 to retire quietly instead of supervising it)",
            ),
        }
    }
}

impl std::error::Error for HostExit {}

/// The exit code a `__doorbell` child reports for `result`.
pub fn host_exit_code(result: &anyhow::Result<()>) -> i32 {
    match result {
        Ok(()) => EXIT_RETIRED,
        Err(err) => err.downcast_ref::<HostExit>().map_or(1, |exit| exit.code()),
    }
}

#[cfg(test)]
mod stale_retire_tests {
    //! wave15-b: a replaced binary must exit nonzero (supervisor restarts
    //! it on the new code); deliberate retires stay silent exit 0.

    #[test]
    fn lease_decision_uses_the_held_clock() {
        let _home = crate::config::test_state_home();
        use doorbell_rt::Host;
        let clock: std::sync::Arc<dyn crate::authority::Clock> =
            std::sync::Arc::new(crate::authority::FixedClock { now: 1_700_000_000 });
        let dir = std::env::temp_dir().join(format!("fa5-lease-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let lease = doorbell_rt::lease::acquire_lease(&dir, "fa5-ws", clock.now_unix())
            .expect("lease acquired at the injected instant");
        assert_eq!(lease.heartbeat_unix, 1_700_000_000);
        assert!(!doorbell_rt::lease::lease_stale(&lease, clock.now_unix()));

        let (tx, _rx) = tokio::sync::mpsc::channel(8);
        let host = super::RtHost::new(crate::Config::default(), "fa5", "fa5-ws", tx)
            .expect("host")
            .with_clock(clock.clone());
        assert_eq!(
            host.now_unix(),
            1_700_000_000,
            "the host seam reads the injected clock"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn exit_codes_are_explicit() {
        assert_eq!(super::host_exit_code(&Ok(())), 0);
        assert_eq!(
            super::host_exit_code(&super::stale_binary_exit()),
            super::EXIT_STALE_BINARY
        );
        assert_eq!(
            super::host_exit_code(&Err(anyhow::anyhow!("boom"))),
            1,
            "any other error is a crash"
        );
    }

    #[test]
    fn a_live_lease_elsewhere_exits_75() {
        let _home = crate::config::test_state_home();
        let ws = "exit-code-lease-held";
        let now = doorbell_rt::lease::unix_now();
        let _held = doorbell_rt::lease::acquire_lease(&crate::config::state_dir(), ws, now)
            .expect("first claim");
        let res = super::run_embedded(&crate::config::Config::default(), ws, ws);
        assert_eq!(
            super::host_exit_code(&res),
            super::EXIT_LEASE_HELD,
            "{res:?}"
        );
    }

    #[test]
    fn the_liveness_probe_yields_to_a_live_owner_lease() {
        let src = include_str!("doorbell_host.rs");
        let a = src.find("async fn run_embedded_async(").unwrap();
        let tail = &src[a..a + 12000];
        assert!(
            tail.contains("owner_lease_live"),
            "the child probes the plane only while the owner lease is stale"
        );
    }

    #[test]
    fn stale_binary_retire_is_a_restartable_error() {
        let err = super::stale_binary_exit().expect_err("stale binary must not exit 0");
        let msg = format!("{err:?}");
        assert!(
            msg.contains("supervisor restarts"),
            "the error must name the restart contract: {msg}"
        );
    }
}

#[cfg(test)]
mod presence_producer_tests {
    //! wave17-b: PlantStatus comes from the SAME rows `flywheel status`
    //! reads. Fake agent rows (no backend) pin the mapping: an idle pin
    //! emits an injectable PlaneStatus, a working pin emits working
    //! (queued, never dropped), and an unmapped pane is reported for
    //! loud audit instead of silently skipped.
    use super::*;
    use toron_core::pane_types::{AgentInfo, AgentStatus};

    #[test]
    fn bd_y5dvc8_lanea_program_status_stamp_uses_the_held_clock() {
        let line = r#"{"type":"session_event","payload":{"event":{"type":"program_status_changed","payload":{"block_id":"block:seat","label":"BoldCliff","record":{"state":"blocked","kind":"permission","id":"opencode-1"}}}}}"#;
        let ev = toron_plane::backend::rex_cli::rex_map::event_from_line(line);
        let mut panes = HashMap::new();
        panes.insert("block:seat".to_string(), "BoldCliff".to_string());
        let clock: Arc<dyn crate::authority::Clock> =
            Arc::new(crate::authority::FixedClock { now: 1_700_000_000 });
        let msg = RtHost::program_status_to_brain(&ev, &panes, &clock).expect("mapped");
        match msg {
            BrainMsg::PlaneStatus { now_us, .. } => {
                assert_eq!(now_us, 1_700_000_000_000_000);
            }
            other => panic!("expected a status, got {other:?}"),
        }
    }

    #[test]
    fn bd_y5dvc8_lanea_presence_stamp_uses_the_held_clock() {
        let clock: Arc<dyn crate::authority::Clock> =
            Arc::new(crate::authority::FixedClock { now: 1_700_000_000 });
        let (updates, _) = RtHost::presence_updates_for(
            &[row("pane-idle", AgentStatus::Idle)],
            &pin_map(),
            &clock,
        );
        assert_eq!(updates.len(), 1);
        match &updates[0] {
            BrainMsg::PlaneStatus { now_us, .. } => {
                assert_eq!(*now_us, 1_700_000_000_000_000);
            }
            other => panic!("expected a status, got {other:?}"),
        }
    }

    #[test]
    fn bd_y5dvc8_lanea_new_uses_the_held_clock() {
        let (tx, _rx) = mpsc::channel(8);
        let host = RtHost::new_with_clock(
            Config::default(),
            "clock-seed",
            "clock-seed",
            tx,
            Arc::new(crate::authority::FixedClock { now: 1_700_000_000 }),
        )
        .expect("host");
        assert_eq!(host.model.last_now, 1_700_000_000);
    }

    #[test]
    fn an_osc_error_event_is_reported_as_error_never_idle_or_done() {
        let line = r#"{"type":"session_event","payload":{"event":{"type":"program_status_changed","payload":{"block_id":"block:seat","label":"BoldCliff","record":{"state":"error","id":"opencode-1"}}}}}"#;
        let ev = toron_plane::backend::rex_cli::rex_map::event_from_line(line);
        let mut panes = HashMap::new();
        panes.insert("block:seat".to_string(), "BoldCliff".to_string());
        let msg = RtHost::program_status_to_brain(&ev, &panes, &fixed_clock())
            .expect("mapped error event");
        match msg {
            BrainMsg::PlaneStatus { status, .. } => {
                assert_eq!(status, "error", "an OSC error is never done or idle");
            }
            other => panic!("expected a typed status, got {other:?}"),
        }
    }

    /// bd-0jaqn: liveness comes from the event stream and the process, never
    /// a screen read: a child exit reports unknown, a running command in
    /// front reports working.
    #[test]
    fn exit_and_process_events_map_without_a_screen() {
        let mut panes = HashMap::new();
        panes.insert("block:seat".to_string(), "BoldCliff".to_string());
        let exited = r#"{"type":"session_event","payload":{"event":{"type":"block_event","payload":{"block_id":"block:seat","name":"child_exited","payload":{"exit_code":7}}}}}"#;
        let ev = toron_plane::backend::rex_cli::rex_map::event_from_line(exited);
        match RtHost::program_status_to_brain(&ev, &panes, &fixed_clock()).expect("an exit maps") {
            BrainMsg::PlaneStatus { pin, status, .. } => {
                assert_eq!(pin, "BoldCliff");
                assert_eq!(status, "unknown");
            }
            other => panic!("expected unknown for an exit, got {other:?}"),
        }
        let changed = r#"{"type":"session_event","payload":{"event":{"type":"process_changed","payload":{"block_id":"block:seat","foreground":{"name":"sleep"}}}}}"#;
        let ev = toron_plane::backend::rex_cli::rex_map::event_from_line(changed);
        match RtHost::program_status_to_brain(&ev, &panes, &fixed_clock())
            .expect("a process change maps")
        {
            BrainMsg::PlaneStatus { status, .. } => {
                assert_eq!(status, "working", "a running command is busy");
            }
            other => panic!("expected working, got {other:?}"),
        }
    }

    fn row(pane: &str, status: AgentStatus) -> AgentInfo {
        AgentInfo {
            agent: Some("agent".into()),
            agent_status: status,
            cwd: None,
            display_agent: None,
            focused: false,
            foreground_cwd: None,
            interactive_ready: false,
            launch_pending: false,
            name: Some("agent".into()),
            pane_id: pane.into(),
            revision: 0,
            state_change_seq: 0,
            completion_seq: None,
            state_labels: serde_json::Map::new(),
            tab_id: String::new(),
            terminal_id: String::new(),
            terminal_title: None,
            workspace_id: "ws".into(),
        }
    }

    fn pin_map() -> HashMap<String, String> {
        HashMap::from([
            ("pane-idle".to_string(), "PinA".to_string()),
            ("pane-working".to_string(), "PinB".to_string()),
        ])
    }

    /// bd-0uzrq.17: statuses ride their own lane when the entry point
    /// provides one. The poll must not put them on the mail lane, or a
    /// mail-bound dispatch ahead of them delays every idle edge — live
    /// 16:16-16:19Z that was 76-155s between a rex record change and the
    /// journaled PlaneStatus, and the deferred wake waited with it.
    #[test]
    fn a_plane_status_rides_the_status_lane_when_one_is_set() {
        let (mail_tx, mut mail_rx) = mpsc::channel(8);
        let (status_tx, mut status_rx) = mpsc::channel(8);
        let mut host =
            RtHost::new(Config::default(), "lane-routing", "lane-routing", mail_tx).expect("host");
        host.set_status_tx(status_tx);

        let updates = RtHost::presence_updates_for(
            &[row("pane-idle", AgentStatus::Idle)],
            &pin_map(),
            &fixed_clock(),
        )
        .0;
        assert_eq!(updates.len(), 1, "one mapped pin: {updates:?}");
        // The same send the poll thread performs, through the same choice.
        let tx = host.status_lane();
        for msg in updates {
            tx.try_send(msg).expect("status lane accepts");
        }
        assert!(
            status_rx.try_recv().is_ok(),
            "the status landed on its own lane"
        );
        assert!(
            mail_rx.try_recv().is_err(),
            "and NOT on the mail lane, where it would queue behind mail"
        );
    }

    #[test]
    fn an_unmapped_pane_is_reported_never_silently_skipped() {
        let agents = vec![
            row("pane-idle", AgentStatus::Idle),
            row("pane-ghost", AgentStatus::Idle),
        ];
        let (updates, unmapped) = RtHost::presence_updates_for(&agents, &pin_map(), &fixed_clock());
        assert_eq!(updates.len(), 1, "only the mapped pin emits");
        assert_eq!(unmapped, vec!["pane-ghost".to_string()]);
    }
}

#[cfg(test)]
mod events_lost_tests {
    //! toron#17: an `events_lost` outcome reaches the host's exact counters
    //! (no silent loss) and is never a death or a delivery.
    use super::*;
    use doorbell_rt::wake_sock::WakeOutcome;

    #[test]
    fn an_events_lost_outcome_is_counted_not_dropped_on_the_floor() {
        let (tx, mut rx) = mpsc::channel(4);
        let counters = std::sync::Arc::new(doorbell_rt::wake_brain::WakeBrainCounters::default());
        let fw = doorbell_rt::wake_brain::WatchForwarder::new(
            tx.clone(),
            counters.clone(),
            std::sync::Arc::new(std::sync::Mutex::new(None)),
        );
        let retry = std::sync::Mutex::new(doorbell_rt::WatchRetry::default());
        for _ in 0..2 {
            wake_outcome_to_brain(
                WakeOutcome::EventsLost {
                    from: "seq:1".into(),
                    through: "seq:9".into(),
                },
                &fw,
                &tx,
                "ws",
                &retry,
                &std::sync::atomic::AtomicBool::new(false),
                &doorbell_rt::DiedBell::new(),
            );
        }
        let s = counters.snapshot();
        assert_eq!(s.events_lost, 2, "exact");
        assert_eq!(
            (s.dropped, s.forwarded),
            (0, 0),
            "not a drop, not a delivery"
        );
        for _ in 0..2 {
            assert!(
                matches!(rx.try_recv(), Ok(doorbell_rt::BrainMsg::Sweep { .. })),
                "each loss asks the brain for a catch-up sweep, nothing else"
            );
        }
        assert!(rx.try_recv().is_err(), "no death, no forwarded watch line");
    }
}

#[cfg(test)]
mod inbox_flag_tests {
    /// The embedded host never types (ADR-0049): its notes go out as toron
    /// mail, so toron serve stays the only wake source and a seat without a
    /// plugin never gets two notes.
    #[test]
    fn the_embedded_host_sends_its_notes_as_toron_mail() {
        let src = include_str!("doorbell_host.rs");
        let a = src.find("fn run_embedded_async(").unwrap();
        let tail = &src[a..a + 2500];
        assert!(
            tail.contains("ToronMailSink::new("),
            "the embedded host must register the toron mail sink"
        );
    }
}

/// bd-3vkpe: the fixture that reproduces the digest conflict — six gone pins
/// and one live one. Only the live pin is a wake target, so only it can ever be
/// "unanswered".
#[cfg(test)]
mod reclassify_snapshot_tests {
    use super::expand_reclassify_with_snapshot;
    use crate::workspace::{Cmd, WorkspaceModel};
    use std::cell::Cell;

    #[test]
    fn a_tick_with_no_reclassify_never_reads_the_world_snapshot() {
        let mut model = WorkspaceModel::from_environment();
        let reads = Cell::new(0u32);
        let cmds = vec![Cmd::LoudMiss { why: "x".into() }];
        let out = expand_reclassify_with_snapshot(
            &mut model,
            cmds.clone(),
            "proj",
            &crate::authority::RuntimeAuthority::resolve(),
            || {
                reads.set(reads.get() + 1);
                crate::decide::Snapshot::default()
            },
        );
        assert_eq!(out, cmds);
        assert_eq!(
            reads.get(),
            0,
            "plain status ticks must not assemble the fleet view"
        );
    }
}

#[cfg(test)]
mod live_pins_tests {
    use super::RtHost;
    use crate::state::SpawnEntry;

    fn row(pane: &str, pin: &str) -> SpawnEntry {
        SpawnEntry::with_mail_identity(pane, format!("pane-{pane}"), pin)
    }

    fn agent_in(pane: &str, session: &str) -> toron_core::pane_types::AgentInfo {
        toron_core::pane_types::AgentInfo {
            agent: None,
            agent_status: toron_core::pane_types::AgentStatus::Idle,
            cwd: None,
            display_agent: None,
            focused: false,
            foreground_cwd: None,
            interactive_ready: false,
            launch_pending: false,
            name: None,
            pane_id: pane.to_string(),
            revision: 0,
            state_change_seq: 0,
            completion_seq: None,
            state_labels: serde_json::Map::new(),
            tab_id: String::new(),
            terminal_id: String::new(),
            terminal_title: None,
            workspace_id: session.to_string(),
        }
    }

    #[test]
    fn push_subscribes_only_to_panes_in_the_host_session() {
        let agents = [
            agent_in("block:crew", "session:swarm"),
            agent_in("block:cap", "session:other"),
        ];
        let panes = vec![
            "block:cap".to_string(),
            "block:crew".to_string(),
            "block:gone".to_string(),
        ];
        assert_eq!(
            super::panes_in_session(panes, &agents, "session:swarm"),
            vec!["block:crew".to_string(), "block:gone".to_string()]
        );
    }

    #[test]
    fn a_gone_pins_pane_is_not_a_wake_target() {
        let registry = vec![
            row("block:01a1e1c0-a", "SunnyMarsh"),
            row("block:01a1e1c0-b", "BoldBay"),
            row("block:01a1e1c0-c", "MistyMarsh"),
            row("block:01a1e1c0-d", "CyanCove"),
        ];
        // The plane holds exactly one of those panes.
        let live = RtHost::live_pins_from(&registry, &["block:01a1e1c0-d".to_string()]);
        assert_eq!(live, vec!["CyanCove".to_string()]);

        // Nothing live: every pin resolves as "no pane, nothing to ring" —
        // which is what the brain then does with its rings.
        assert!(
            RtHost::live_pins_from(&registry, &[]).is_empty(),
            "no pane means no wake target"
        );
    }

    #[test]
    fn a_retired_row_is_not_a_wake_target_even_if_its_pane_is_listed() {
        // A retired pin's row is gone; a stale plane row alone does not make it
        // addressable.
        let registry = vec![row("block:01a1e1c0-a", "SunnyMarsh")];
        let live = RtHost::live_pins_from(&registry, &["block:01a1e1c0-f".to_string()]);
        assert!(live.is_empty(), "{live:?}");
    }
}

#[cfg(test)]
mod off_runtime_tests {
    use super::*;

    /// bd-0uzrq.18: the watcher index is the union of the pins pane status
    /// already taught the model and the npub-rich registry build. Replacing it
    /// would forget an attached pin; skipping the merge would leave the hex
    /// `p` tag of every mail-delivered wake unresolved.
    #[test]
    fn merge_index_keeps_status_pins_and_adds_registry_npubs() {
        let mut into = doorbell::SelfIndex::from_pins(["AttachedPin"]);
        let mut from = doorbell::SelfIndex::default();
        from.insert_pin("RegistryPin".into(), Some("AB12".into()));
        from.insert_pin("AttachedPin".into(), Some("cd34".into()));
        merge_index(&mut into, &from);
        assert_eq!(into.resolve("ab12").as_deref(), Some("RegistryPin"));
        assert_eq!(into.resolve("cd34").as_deref(), Some("AttachedPin"));
        assert!(into.resolve("AttachedPin").is_some());
    }

    /// Remote-daemon mail: the index build asks `whois` per registered pin
    /// through `backend::run_mail` (a `block_on`). Inline inside a runtime
    /// that panics, so it must go off the runtime. (The daemon is
    /// unreachable here; the failure is swallowed, only the nesting matters.)
    #[test]
    fn build_index_with_remote_mail_does_not_nest_block_on_inside_a_runtime() {
        let _home = crate::config::test_state_home();
        let proj_dir = std::env::temp_dir().join(format!("offrt-idx-{}", std::process::id()));
        std::fs::create_dir_all(&proj_dir).unwrap();
        let project = proj_dir.to_string_lossy().into_owned();
        let key = crate::state::spawn_registry_key(&project);
        let agents = config::state_dir().join("agents");
        std::fs::create_dir_all(&agents).unwrap();
        std::fs::write(
            agents.join(format!("{key}.json")),
            serde_json::json!([{"pane_id": "p1", "name": "h1", "mail_identity": "PinA"}])
                .to_string(),
        )
        .unwrap();
        let cfg = Config {
            toron_url: Some("http://127.0.0.1:9/mcp".into()),
            ..Default::default()
        };
        let _mail = crate::mail::Mail::from_config(Some(&cfg.toron_mail_config()));
        let rt = tokio::runtime::Runtime::new().expect("rt");
        rt.block_on(async {
            let _ = build_index(&cfg, &project);
        });
    }

    /// The whole embedded loop starts with in-process mail and stays up:
    /// host construction (index), bus watch arming and the brain run all
    /// happen inside its runtime. A crash at start ends the thread.
    #[test]
    fn the_embedded_doorbell_starts_and_stays_up_with_in_process_mail() {
        let _home = crate::config::test_state_home();
        let _mail = crate::mail::Mail::from_config(None)
            .expect("in-process mail")
            .expect("some");
        let ws = "offrt-embedded";
        let cfg = Config::default();
        let h = std::thread::spawn(move || run_embedded(&cfg, "offrt-embedded", ws));
        std::thread::sleep(Duration::from_secs(4));
        let died_early = h.is_finished();
        let _ = std::fs::remove_file(doorbell::state_file(&config::state_dir(), ws));
        let deadline = std::time::Instant::now() + Duration::from_secs(20);
        while !h.is_finished() && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(100));
        }
        assert!(
            !died_early,
            "the embedded doorbell exited within 4s of starting: {:?}",
            h.join().map(|r| r.map_err(|e| e.to_string()))
        );
    }

    /// bd-r07zr: the liveness task's exit decision ends the real loop, rather
    /// than waiting for a FIFO BrainMsg::Shutdown behind queued mail.
    #[test]
    fn a_liveness_exit_ends_the_embedded_loop_promptly() {
        let _home = crate::config::test_state_home();
        let _mail = crate::mail::Mail::from_config(None)
            .expect("in-process mail")
            .expect("some");
        let ws = "offrt-liveness-exit";
        let cfg = Config::default();
        let h = std::thread::spawn(move || run_embedded(&cfg, ws, ws));
        std::thread::sleep(Duration::from_secs(4));
        assert!(
            !h.is_finished(),
            "the loop must be up before the exit decision"
        );
        let _ = std::fs::remove_file(doorbell::state_file(&config::state_dir(), ws));
        let deadline = std::time::Instant::now() + Duration::from_secs(12);
        while !h.is_finished() && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(
            h.is_finished(),
            "a liveness exit must end the loop within 12s, not wait on the brain FIFO"
        );
    }

    #[test]
    fn liveness_exit_wins_over_the_brain_fifo() {
        let src = include_str!("doorbell_host.rs");
        let a = src
            .find("async fn run_embedded_async(")
            .expect("the embedded loop");
        let window = &src[a..a + 12_000];
        assert!(
            window.contains("exited = &mut liveness =>"),
            "the liveness task's completion must win the race against drive"
        );
        assert!(window.contains("tokio::pin!(drive)"));
    }
}

use toron_core::kernel::{
    BuiltServices, Effect as FxEffect, Exit, Failure, Interpret, Layer, ManagedRuntime, Program,
    ServiceTag, use_service,
};

/// The Audit arm's edge: what actually records the row. The fold never
/// touches the world; this is the only place the arm does.
pub trait AuditEdge: Send + Sync {
    fn append(&self, kind: &str, pin: &str, detail: &str) -> Result<(), String>;
}

pub struct AuditEdgeTag;

impl ServiceTag for AuditEdgeTag {
    type Service = Arc<dyn AuditEdge>;
    const ID: &'static str = "flywheel-durable-audit-edge";
}

/// Production edge: the identical stderr line handle_workspace_cmds writes
/// today (twin: src/main.rs Cmd::Audit arm). Best-effort like the original.
pub struct StderrAuditEdge;

impl AuditEdge for StderrAuditEdge {
    fn append(&self, kind: &str, pin: &str, detail: &str) -> Result<(), String> {
        eprintln!("flywheel: [Audit {kind}] {pin}: {detail}");
        Ok(())
    }
}

/// bd-bm6v: Prompt is Brain-gated (budgets, inject_allowed, sinks, digest).
/// Interpret never budgets/sinks/digests; the edge is a handle into the
/// Brain's OWN gated queue. Refusal is data (typed fail), never a drop.
pub trait PromptEdge: Send + Sync {
    fn enqueue(&self, pin: &str, line: &str) -> Result<(), String>;
}

pub struct PromptEdgeTag;

impl ServiceTag for PromptEdgeTag {
    type Service = Arc<dyn PromptEdge>;
    const ID: &'static str = "flywheel-durable-prompt-edge";
}

/// Shadow-first production: record beside the live Effect::Prompt path.
/// Cut over only when shadow enqueue set == live deliver set over the replay
/// corpus. Never duplicates delivery: the live path still owns the Brain.
/// The embedded host's terminal writer: types through the ONE selected plane
/// (rex today), resolving the pin to its pane through the spawn registry.
/// A pin with no pane is `UndeliveredPin` (loud shed), never a silent drop.
/// A rex status subscribe rejects a set that spans sessions, so push covers
/// only this host's session; a captain pane elsewhere (FW-23) rides the poll.
fn panes_in_session(
    panes: Vec<String>,
    agents: &[toron_core::pane_types::AgentInfo],
    workspace: &str,
) -> Vec<String> {
    panes
        .into_iter()
        .filter(|p| {
            agents
                .iter()
                .find(|a| &a.pane_id == p)
                .is_none_or(|a| a.workspace_id == workspace)
        })
        .collect()
}

/// ADR-0049: the doorbell's own notes (facts, observe escalations, lease
/// conflicts) go out as toron mail. toron serve is the only wake source, so a
/// seat hears each note once, through its adapter or the serve's fallback.
pub struct ToronMailSink {
    project: String,
    toron_bin: String,
}

impl ToronMailSink {
    pub fn new(project: &str) -> Self {
        Self {
            project: project.to_string(),
            toron_bin: "toron".to_string(),
        }
    }

    /// The `toron mail send` argv for one note. The captain sends it when one
    /// is bound; otherwise the note is the pin's own mail.
    fn argv(&self, pin: &str, line: &str) -> Vec<std::ffi::OsString> {
        let from =
            state::captain_pin(&self.project, &self.project).unwrap_or_else(|| pin.to_string());
        let subject: String = line.chars().take(120).collect();
        crate::toron_argv::mail_send(
            &self.project,
            &from,
            pin,
            &subject,
            line,
            &crate::toron_argv::MailOpts {
                importance: doorbell_core::is_urgent_line(line).then_some("urgent"),
                ..Default::default()
            },
        )
    }
}

impl doorbell_rt::PromptSink for ToronMailSink {
    fn send(&mut self, pin: &str, line: &str) -> Result<(), doorbell_rt::RtError> {
        let out = output_within(
            std::process::Command::new(&self.toron_bin).args(self.argv(pin, line)),
            PROVIDER_CALL_LIMIT,
        )
        .ok_or_else(|| {
            doorbell_rt::RtError::PromptFailed(format!("toron mail send to {pin} timed out"))
        })?;
        if out.status.success() {
            Ok(())
        } else {
            Err(doorbell_rt::RtError::PromptFailed(format!(
                "toron mail send to {pin}: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            )))
        }
    }

    fn name(&self) -> &str {
        "toron-mail"
    }
}

pub struct ShadowPromptEdge;

impl PromptEdge for ShadowPromptEdge {
    fn enqueue(&self, pin: &str, line: &str) -> Result<(), String> {
        eprintln!("flywheel: [Prompt shadow] {pin}: {line}");
        Ok(())
    }
}

/// Services for durable interpret (T3), built once per PROCESS, never
/// dropped: the host lives inside the async Brain, and dropping a
/// ManagedRuntime there panics (its TokioExecutor owns a tokio Runtime).
/// A process-wide static is never dropped, so the async-owned host can
/// safely borrow it. Audit + Prompt (Brain-gated).
fn durable_services() -> &'static ManagedRuntime {
    static SERVICES: std::sync::OnceLock<ManagedRuntime> = std::sync::OnceLock::new();
    SERVICES.get_or_init(|| {
        let audit = Layer::<AuditEdgeTag, std::convert::Infallible, ()>::from_value(Arc::new(
            StderrAuditEdge,
        )
            as Arc<dyn AuditEdge>);
        let prompt = Layer::<PromptEdgeTag, std::convert::Infallible, ()>::from_value(Arc::new(
            ShadowPromptEdge,
        )
            as Arc<dyn PromptEdge>);
        let layer = audit.merge(prompt).expect("audit+prompt layers merge");
        ManagedRuntime::make(&layer).expect("durable services build")
    })
}

pub struct DurableInterpret;

impl Interpret<crate::workspace::WorkspaceProgram> for DurableInterpret {
    fn interpret(cmd: &crate::workspace::Cmd) -> FxEffect<crate::workspace::Msg, String> {
        FxEffect::fail(format!(
            "no edge in hand for {cmd:?}: boot the host with durable services"
        ))
    }

    fn interpret_in_env(
        cmd: &crate::workspace::Cmd,
        services: Option<&BuiltServices>,
    ) -> FxEffect<crate::workspace::Msg, String> {
        let quiet = || crate::workspace::Msg::DiagnoseFailed {
            name: crate::workspace::SHADOW_FAILURE_NAME.into(),
        };
        match cmd {
            crate::workspace::Cmd::Audit { kind, pin, detail } => {
                let Some(services) = services else {
                    return Self::interpret(cmd);
                };
                let (kind, pin, detail) = (kind.clone(), pin.clone(), detail.clone());
                let q = quiet();
                use_service::<AuditEdgeTag>()
                    .map_err(|_: std::convert::Infallible| String::from("unreachable"))
                    .flat_map(move |edge| match edge.append(&kind, &pin, &detail) {
                        Ok(()) => FxEffect::succeed(q.clone()),
                        Err(detail) => FxEffect::fail(detail),
                    })
                    .provide_from(services)
            }
            crate::workspace::Cmd::Notify { pin, line, .. } => {
                let Some(services) = services else {
                    return Self::interpret(cmd);
                };
                let (pin, line) = (pin.clone(), line.clone());
                let q = quiet();
                use_service::<PromptEdgeTag>()
                    .map_err(|_: std::convert::Infallible| String::from("unreachable"))
                    .flat_map(move |edge| match edge.enqueue(&pin, &line) {
                        Ok(()) => FxEffect::succeed(q.clone()),
                        Err(refused) => FxEffect::fail(refused),
                    })
                    .provide_from(services)
            }
            _ => Self::interpret(cmd),
        }
    }
}

#[cfg(test)]
mod durable_tests {
    use super::*;
    use toron_core::kernel::{Exit, Runtime};
    use workspace::{Msg, SHADOW_FAILURE_NAME};

    struct Recorder {
        ran: std::sync::Mutex<Vec<(String, String, String)>>,
        refuse: bool,
    }

    impl AuditEdge for Recorder {
        fn append(&self, kind: &str, pin: &str, detail: &str) -> Result<(), String> {
            self.ran
                .lock()
                .unwrap()
                .push((kind.into(), pin.into(), detail.into()));
            if self.refuse {
                Err("the edge refused".into())
            } else {
                Ok(())
            }
        }
    }

    struct PromptRecorder {
        ran: std::sync::Mutex<Vec<(String, String)>>,
        refuse: bool,
    }

    impl PromptEdge for PromptRecorder {
        fn enqueue(&self, pin: &str, line: &str) -> Result<(), String> {
            self.ran.lock().unwrap().push((pin.into(), line.into()));
            if self.refuse {
                Err("prompt gate refused".into())
            } else {
                Ok(())
            }
        }
    }

    fn services_with(refuse: bool) -> (ManagedRuntime, Arc<Recorder>, Arc<PromptRecorder>) {
        let rec = Arc::new(Recorder {
            ran: std::sync::Mutex::new(vec![]),
            refuse,
        });
        let prompt = Arc::new(PromptRecorder {
            ran: std::sync::Mutex::new(vec![]),
            refuse,
        });
        let audit_layer = Layer::<AuditEdgeTag, std::convert::Infallible, ()>::from_value(
            rec.clone() as Arc<dyn AuditEdge>,
        );
        let prompt_layer = Layer::<PromptEdgeTag, std::convert::Infallible, ()>::from_value(
            prompt.clone() as Arc<dyn PromptEdge>,
        );
        let layer = audit_layer
            .merge(prompt_layer)
            .expect("test audit+prompt merge");
        let rt = ManagedRuntime::make(&layer).expect("value layer builds");
        assert!(rt.context().is_some());
        (rt, rec, prompt)
    }

    fn audit_cmd() -> workspace::Cmd {
        workspace::Cmd::Audit {
            kind: "k".into(),
            pin: "p".into(),
            detail: "d".into(),
        }
    }

    #[test]
    fn audit_arm_runs_through_the_edge() {
        let (rt, rec, _) = services_with(false);
        let exit = Runtime::run(DurableInterpret::interpret_in_env(
            &audit_cmd(),
            rt.context(),
        ));
        let Exit::Success(msg) = exit else {
            panic!("edge success must complete quiet");
        };
        assert_eq!(
            rec.ran.lock().unwrap().as_slice(),
            &[("k".to_string(), "p".to_string(), "d".to_string())]
        );
        assert!(matches!(msg, Msg::DiagnoseFailed { .. }));
        let mut model = workspace::WorkspaceModel::default();
        model.swarm.heal_states.insert(
            "probe".into(),
            crate::durable::HealState {
                awaiting_clear: true,
                ..Default::default()
            },
        );
        let (next, cmds) = workspace::tick(&model, &msg);
        assert!(cmds.is_empty());
        assert!(
            next.swarm
                .heal_states
                .get("probe")
                .expect("kept")
                .awaiting_clear,
            "a quiet fold preserves the model"
        );
    }

    #[test]
    fn edge_refusal_surfaces_typed_failure_named_by_the_fold() {
        let (rt, rec, _) = services_with(true);
        let exit = Runtime::run(DurableInterpret::interpret_in_env(
            &audit_cmd(),
            rt.context(),
        ));
        let Exit::Failure(cause) = exit else {
            panic!("edge refusal must fail typed, never succeed");
        };
        assert_eq!(rec.ran.lock().unwrap().len(), 1);
        let msg = workspace::WorkspaceProgram::failure(&Failure::of_cause(cause));
        assert!(matches!(msg, Msg::DiagnoseFailed { ref name } if name == SHADOW_FAILURE_NAME));
        let mut model = workspace::WorkspaceModel::default();
        model.swarm.heal_states.insert(
            "probe".into(),
            crate::durable::HealState {
                awaiting_clear: true,
                ..Default::default()
            },
        );
        let (next, cmds) = workspace::tick(&model, &msg);
        assert!(cmds.is_empty());
        assert!(
            next.swarm
                .heal_states
                .get("probe")
                .expect("kept")
                .awaiting_clear,
            "a quiet fold preserves the model"
        );
    }

    #[test]
    fn no_edge_in_hand_fails_typed_never_drops() {
        let exit = Runtime::run(DurableInterpret::interpret(&audit_cmd()));
        assert!(
            !exit.is_success(),
            "no edge in hand must fail typed, never drop"
        );
        let exit = Runtime::run(DurableInterpret::interpret_in_env(&audit_cmd(), None));
        assert!(!exit.is_success());
    }

    #[test]
    fn non_audit_commands_are_not_owned_by_this_arm() {
        let (rt, rec, prompt_rec) = services_with(false);
        let other = workspace::Cmd::Send {
            name: "n".into(),
            text: "t".into(),
        };
        let exit = Runtime::run(DurableInterpret::interpret_in_env(&other, rt.context()));
        assert!(!exit.is_success(), "unowned arms fail typed, never run");
        assert!(rec.ran.lock().unwrap().is_empty());
        assert!(prompt_rec.ran.lock().unwrap().is_empty());
    }

    #[test]
    fn services_builder_builds_once_and_carries_the_edge() {
        let a = durable_services();
        let b = durable_services();
        assert!(std::ptr::eq(a, b), "one runtime per process, never rebuilt");
        assert!(a.context().is_some());
    }
}

#[cfg(test)]
mod bd_346jl_binding_tests {
    use super::*;

    /// A cross-session rex block bound by `flywheel arrive` has no spawn row;
    /// the identity bridge is the only thing that names its pin, and without
    /// it the pane is "unmapped" and its at-prompt transition never fires.
    #[test]
    fn a_bound_block_without_a_spawn_row_still_maps_to_its_pin() {
        let mut map: HashMap<String, String> = HashMap::new();
        map.insert("block:crew".into(), "CrewPin".into());
        let panes = vec![
            "block:crew".to_string(),
            "block:01a1c323-captain".to_string(),
            "block:unknown".to_string(),
        ];
        let extra = RtHost::bindings_for_unmapped(&map, &panes, |pane| {
            (pane == "block:01a1c323-captain").then(|| "SlateHarbor".to_string())
        });
        assert_eq!(
            extra,
            vec![(
                "block:01a1c323-captain".to_string(),
                "SlateHarbor".to_string()
            )],
            "the bridge maps the foreign block; the unbound one stays unmapped"
        );
        for (pane, pin) in extra {
            map.insert(pane, pin);
        }
        let agents = vec![
            site_agent_for("block:01a1c323-captain", "idle"),
            site_agent_for("block:unknown", "idle"),
        ];
        let (updates, unmapped) = RtHost::presence_updates_for(&agents, &map, &fixed_clock());
        assert_eq!(
            updates.len(),
            1,
            "the captain block is observed: {updates:?}"
        );
        assert_eq!(unmapped, vec!["block:unknown".to_string()]);
    }

    fn site_agent_for(pane: &str, status: &str) -> toron_core::pane_types::AgentInfo {
        let mut row = toron_core::pane_types::AgentInfo {
            agent: None,
            agent_status: toron_core::pane_types::AgentStatus::Idle,
            cwd: None,
            display_agent: None,
            focused: false,
            foreground_cwd: None,
            interactive_ready: false,
            launch_pending: false,
            name: None,
            pane_id: pane.to_string(),
            revision: 0,
            state_change_seq: 0,
            completion_seq: None,
            state_labels: serde_json::Map::new(),
            tab_id: String::new(),
            terminal_id: String::new(),
            terminal_title: None,
            workspace_id: String::new(),
        };
        row.agent_status = status.parse().expect("status");
        row
    }
}

#[cfg(test)]
mod bd_8uozb_rearm_tests {
    use super::*;
    use std::cell::RefCell;
    use std::collections::VecDeque;
    use std::sync::atomic::{AtomicBool, Ordering};
    use toron_plane::backend::{BackendError, EventStream};

    struct FakeStream {
        events: VecDeque<toron_plane::backend::BackendEvent>,
    }
    impl EventStream for FakeStream {
        fn read_event(
            &mut self,
        ) -> Result<Option<toron_plane::backend::BackendEvent>, BackendError> {
            Ok(self.events.pop_front())
        }
    }

    fn status_event() -> toron_plane::backend::BackendEvent {
        toron_plane::backend::BackendEvent::ProgramStatusChanged {
            pane: "block:probe".into(),
            agent: None,
            status: toron_core::pane_types::AgentStatus::Idle,
            state: Some("idle".into()),
            kind: None,
            id: None,
        }
    }

    #[test]
    fn a_push_stream_that_ends_rearms_and_restores_the_fast_poll() {
        let alive = AtomicBool::new(false);
        let subscribes = RefCell::new(0u32);
        let sleeps: RefCell<Vec<Duration>> = RefCell::new(Vec::new());
        let delivered = RefCell::new(0u32);
        let losses: RefCell<Vec<String>> = RefCell::new(Vec::new());

        run_push_with_rearm(
            || {
                *subscribes.borrow_mut() += 1;
                match *subscribes.borrow() {
                    1 => Ok(Box::new(FakeStream {
                        events: VecDeque::new(),
                    }) as Box<dyn EventStream>), // ends immediately
                    2 => Ok(Box::new(FakeStream {
                        events: VecDeque::from([status_event()]),
                    })),
                    n => Err(format!("unexpected subscribe #{n}")),
                }
            },
            |_ev| {
                *delivered.borrow_mut() += 1;
                false // stop after the first delivered event
            },
            |d| sleeps.borrow_mut().push(d),
            &alive,
            |reason| losses.borrow_mut().push(reason.to_string()),
        );

        assert_eq!(*subscribes.borrow(), 2, "a dead stream must re-subscribe");
        assert_eq!(*delivered.borrow(), 1, "the re-armed stream delivers");
        assert!(!sleeps.borrow().is_empty(), "re-arm backs off");
        assert_eq!(sleeps.borrow()[0], push_rearm_backoff(0));
        assert_eq!(
            losses.borrow().len(),
            1,
            "the fallback to polling is audited once: {:?}",
            losses.borrow()
        );
        assert!(
            losses.borrow()[0].contains("stream ended"),
            "{:?}",
            losses.borrow()
        );
        assert_eq!(presence_poll_secs(true, false), 3, "dead push -> fast poll");
        assert_eq!(
            presence_poll_secs(true, true),
            3,
            "live push -> fast backstop poll"
        );
        assert_eq!(
            presence_poll_secs(false, true),
            3,
            "push disabled -> fast poll"
        );
        assert!(alive.load(Ordering::Relaxed));
    }

    #[test]
    fn rearm_backoff_is_bounded() {
        assert_eq!(push_rearm_backoff(0), Duration::from_secs(2));
        assert_eq!(push_rearm_backoff(3), Duration::from_secs(16));
        assert_eq!(push_rearm_backoff(99), Duration::from_secs(32));
    }
}

#[cfg(test)]
mod events_pump_arming_tests {

    fn ack_host() -> (super::RtHost, tempfile::TempDir) {
        let _home = crate::config::test_state_home();
        let tmp = tempfile::tempdir().expect("temp state dir");
        let (tx, _rx) = tokio::sync::mpsc::channel(64);
        let host = super::RtHost::new(crate::Config::default(), "ack-expiry", "ack-expiry-ws", tx)
            .expect("host")
            .with_clock(super::fixed_clock())
            .with_state_dir(tmp.path().to_path_buf());
        (host, tmp)
    }

    #[test]
    fn an_empty_registry_still_maps_a_pane_through_the_identity_bridge() {
        let panes = vec!["block:goldbluff".to_string()];
        let pins = super::RtHost::live_pins_with(&[], &panes, |pane| {
            (pane == "block:goldbluff").then(|| "GoldBluff".to_string())
        });
        assert_eq!(
            pins,
            vec!["GoldBluff"],
            "a live pane with no registry row is still a seat"
        );
    }

    /// Live S4 (child eac3): `toron inbox cursor` took 30-90 s per call under
    /// load, and the brain made one inline per fetched pin, so a mention
    /// queued behind them never folded inside S4's 120 s. A provider call is
    /// bounded and fails open.
    #[test]
    fn a_provider_call_is_bounded_and_fails_open() {
        let started = std::time::Instant::now();
        let slow = crate::doorbell_host::output_within(
            std::process::Command::new("sleep").arg("30"),
            std::time::Duration::from_millis(300),
        );
        assert!(slow.is_none(), "a hung provider yields no answer");
        assert!(
            started.elapsed() < std::time::Duration::from_secs(5),
            "the hung call was cut off, took {:?}",
            started.elapsed()
        );
        let fast = crate::doorbell_host::output_within(
            std::process::Command::new("echo").arg("hi"),
            std::time::Duration::from_secs(5),
        )
        .expect("a quick call answers");
        assert_eq!(String::from_utf8_lossy(&fast.stdout).trim(), "hi");
    }

    /// bd-851g2: the CLI inbox fetch rode the same unbounded `.output()`
    /// wait the cursor read used to — one hung toron CLI (daemon
    /// mid-restart) wedged that pin's fetch lane past every retry
    /// window (gate #11 S21 journal silence). It must fail open at the
    /// provider limit like every other provider call.
    #[test]
    fn a_hung_inbox_cli_fetch_fails_open_at_the_provider_limit() {
        let dir = tempfile::tempdir().expect("temp dir");
        let script = dir.path().join("slow-toroner");
        std::fs::write(&script, "#!/bin/sh\nsleep 15\necho '[]'\n").expect("script");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = std::fs::metadata(&script).expect("meta").permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(&script, perms).expect("chmod");
        }
        let started = std::time::Instant::now();
        let rows = crate::doorbell_host::fetch_inbox_via_cli(
            script.to_string_lossy().as_ref(),
            "proj",
            "ws",
            "Pin",
            "2026-01-01T00:00:00Z",
        );
        assert!(rows.is_empty(), "a timed-out fetch yields no rows");
        assert!(
            started.elapsed() < std::time::Duration::from_secs(10),
            "the hung fetch was cut off, took {:?}",
            started.elapsed()
        );
    }

    /// Watch lines ride the priority lane the brain polls before mail, so a
    /// ring candidate is folded between dispatches, not behind them.
    #[tokio::test]
    async fn watch_lines_take_the_priority_lane() {
        let (lane_tx, mut lane_rx) = tokio::sync::mpsc::channel(4);
        let (mail_tx, mut mail_rx) = tokio::sync::mpsc::channel(4);
        let (mut host, _tmp) = ack_host();
        host.brain_tx = mail_tx;
        host.set_status_tx(lane_tx);
        host.watch_sender()
            .try_send(doorbell_rt::BrainMsg::Watch("{}".into()))
            .expect("lane has room");
        assert!(
            matches!(lane_rx.try_recv(), Ok(doorbell_rt::BrainMsg::Watch(_))),
            "the watch line is on the priority lane"
        );
        assert!(mail_rx.try_recv().is_err(), "and not queued behind mail");
    }

    #[test]
    fn a_new_pane_ignores_mail_older_than_itself() {
        // Live row: a reused pin held a 19.5 h old unread mail; its pane was born 03:01:47Z.
        let pane = "block:01a24426-8f03-7119-9c62-38e381653761";
        let born = crate::doorbell_host::pane_birth_ms(pane).expect("uuid v7 block id");
        assert_eq!(born, 1_796_439_707_395);
        let floor24h = "2026-12-04T03:03:00Z";
        assert_eq!(
            crate::doorbell_host::since_after_pane_birth(floor24h, Some(born)),
            "2026-12-05T02:56:47Z",
            "the 24 h floor rises to five minutes before the pane"
        );
        let recent = "2026-12-05T03:02:00Z";
        assert_eq!(
            crate::doorbell_host::since_after_pane_birth(recent, Some(born)),
            recent
        );
        assert_eq!(
            crate::doorbell_host::since_after_pane_birth(floor24h, None),
            floor24h
        );
        assert_eq!(
            crate::doorbell_host::pane_birth_ms("block:not-a-uuid"),
            None
        );
        assert_eq!(crate::doorbell_host::pane_birth_ms("%12"), None);
    }

    /// The deferral trail must reach the journal even when its audit kind is
    /// not one of the three the durable edge used to let through.
    #[test]
    fn events_deferred_audit_reaches_the_rt_journal() {
        let (mut host, _tmp) = ack_host();
        let kept = host.run_durable_audit(vec![crate::workspace::Cmd::Audit {
            kind: "events_deferred".into(),
            pin: "MagentaBluff".into(),
            detail: "mid=abcdef".into(),
        }]);
        assert_eq!(kept.len(), 1, "every audit must stay for the journal");
    }
}
