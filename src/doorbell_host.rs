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
use doorbell_core::EVENTS_ACK_BOUND_US;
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

/// bd-2l90d: how long an expiry cursor answer may be absent before the wait
/// fails toward ringing. A lost wake is worse than a duplicate, so the timeout
/// rings and journals the reason instead of silently dropping the wake.
const EXPIRY_CURSOR_TIMEOUT_US: i64 = 10 * 1_000_000;

/// One due wake taken out of the model queue at expiry. The decision waits for
/// a fresh `ToronCursor` answer — a cached read from an earlier beat must never
/// decide it (bd-2l90d).
struct PendingExpiryWake {
    wake: doorbell_core::QueuedWake,
    age_us: i64,
    clock_source: &'static str,
}

/// The pending cursor read for one pin. At most one per pin: a second deadline
/// cannot stack another ask while this one is unanswered.
struct PendingExpiryRead {
    asked_us: i64,
    /// Plane state at ask time: a pin with no pane escalates when the fresh
    /// answer says the mail is unread.
    has_pane: bool,
}

/// `toron inbox cursor` for one pin, bounded; no answer is "unknown".
fn read_toron_cursor_via(toron_bin: &str, project: &str, pin: &str) -> (Option<i64>, Vec<String>) {
    let output = output_within(
        std::process::Command::new(toron_bin).args(crate::toron_argv::inbox_cursor(project, pin)),
        PROVIDER_CALL_LIMIT,
    );
    let Some(output) = output else {
        return (None, Vec::new());
    };
    if !output.status.success() {
        return (None, Vec::new());
    }
    parse_toron_cursor(&output.stdout)
}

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

/// A pane that is not idle holds its due wake this long. A pane whose status
/// never reaches idle or done (a shell with no program signal) then expires
/// like any other, toward delivery.
const BUSY_HOLD_CAP_US: i64 = 10 * 60 * 1_000_000;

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

/// Every identity one mail can carry: the bus event id, the mail id the watch
/// tag names and the inbox row key. The inbox row and a bus event for the same
/// mail differ in event id, so expiry must remember all of them.
fn wake_identities(wake: &doorbell_core::QueuedWake) -> Vec<String> {
    [
        wake.event_id.as_deref(),
        wake.mid.as_deref(),
        Some(wake.key.as_str()),
    ]
    .into_iter()
    .flatten()
    .filter(|id| !id.is_empty())
    .map(str::to_string)
    .collect()
}

fn wake_already_expired(
    expired: &std::collections::BTreeSet<String>,
    pin: &str,
    wake: &doorbell_core::QueuedWake,
) -> bool {
    expired.contains(&expiry_key(pin, wake))
        || wake_identities(wake).iter().any(|id| expired.contains(id))
}

/// One wake per expiry decision. An id-less wake must NOT collapse onto the
/// generic line core: two mails render the same line, so mail2 after mail1's
/// read verdict would be swallowed by the empty-key dedupe (bd-2l90d live).
fn expiry_key(pin: &str, wake: &doorbell_core::QueuedWake) -> String {
    // bd-gobor: the mail id is the one identity across watch hint, inbox
    // row, delivery log, rung and expiry — event ids differ per producer
    // for the same mail, so mid outranks event_id here.
    if let Some(mid) = wake.mid.as_deref().filter(|mid| !mid.is_empty()) {
        return mid.to_string();
    }
    if let Some(id) = wake.event_id.as_deref().filter(|id| !id.is_empty()) {
        return id.to_string();
    }
    if !wake.key.is_empty() {
        return wake.key.clone();
    }
    format!("{pin}|{}|{}", wake.core, wake.created_us.unwrap_or(0))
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

/// bd-0jaqn: a forced re-observation answers even when the status did not
/// change - the brain is waiting on it to drain a held wake. A pin the plane
/// no longer lists answers unknown, so the wait ends instead of hanging.
fn merge_forced_statuses(
    last: &mut HashMap<String, String>,
    updates: &mut Vec<BrainMsg>,
    forced: HashSet<String>,
    now_us: u64,
) {
    for pin in forced {
        last.remove(&pin);
        if !updates
            .iter()
            .any(|u| matches!(u, BrainMsg::PlaneStatus { pin: p, .. } if *p == pin))
        {
            updates.push(BrainMsg::PlaneStatus {
                pin,
                status: "unknown".into(),
                now_us,
            });
        }
    }
}

/// Whether a cursor answer must wait for a fresh status: the status it will be
/// judged against is injectable (so a wake could be typed now) but was
/// observed before the answer. A stable idle status is naturally old, so the
/// answer asks the plane once more instead of deciding on it (bd-0jaqn).
fn cursor_answer_needs_fresh_status(
    status: Option<&str>,
    status_seen_us: Option<u64>,
    read_at_secs: u64,
) -> bool {
    matches!(status, Some("idle" | "done"))
        && status_seen_us.is_none_or(|seen| seen < read_at_secs.saturating_mul(1_000_000))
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

/// Journal row for an events-source effect. No payload/token ever rides it.
#[derive(Clone, Debug, PartialEq, Eq)]
enum EventsJournalOp {
    Subscribe,
    Fetch,
    Cursor(String),
}

fn events_journal_path(state_dir: &std::path::Path, pin: &str) -> PathBuf {
    state_dir
        .join("doorbell")
        .join(format!("events-{pin}.jsonl"))
}

fn events_cursor_path(state_dir: &std::path::Path, pin: &str) -> PathBuf {
    state_dir
        .join("doorbell")
        .join(format!("events-{pin}.cursor"))
}

fn read_events_cursor(state_dir: &std::path::Path, pin: &str) -> String {
    std::fs::read_to_string(events_cursor_path(state_dir, pin))
        .unwrap_or_default()
        .trim()
        .to_string()
}

fn write_events_cursor(state_dir: &std::path::Path, pin: &str, cursor: &str) {
    let path = events_cursor_path(state_dir, pin);
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let _ = std::fs::write(path, cursor);
}

/// Journal-before-invoke: append the row BEFORE the RPC runs so a crash can
/// replay from the last cursor; the bus id deduper absorbs the duplicate.
fn append_events_journal(
    state_dir: &std::path::Path,
    pin: &str,
    op: &EventsJournalOp,
    now_us: i64,
) {
    use std::io::Write as _;
    let path = events_journal_path(state_dir, pin);
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let row = match op {
        EventsJournalOp::Subscribe => {
            serde_json::json!({"op":"subscribe","pin":pin,"ts_us":now_us})
        }
        EventsJournalOp::Fetch => serde_json::json!({"op":"fetch","pin":pin,"ts_us":now_us}),
        EventsJournalOp::Cursor(c) => {
            serde_json::json!({"op":"cursor","pin":pin,"cursor":c,"ts_us":now_us})
        }
    };
    if let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
    {
        let _ = writeln!(file, "{row}");
    }
}

struct FileEventsJournal<'a> {
    state_dir: &'a std::path::Path,
    pin: &'a str,
}

impl crate::events_source::PumpJournal for FileEventsJournal<'_> {
    fn row(&mut self, op: &str, cursor: Option<&str>) {
        let op = match op {
            "fetch" => EventsJournalOp::Fetch,
            "cursor" => {
                let c = cursor.unwrap_or("").to_string();
                write_events_cursor(self.state_dir, self.pin, &c);
                EventsJournalOp::Cursor(c)
            }
            other => EventsJournalOp::Cursor(other.to_string()),
        };
        append_events_journal(self.state_dir, self.pin, &op, now_us());
    }
}

struct BrainEventsSink<'a> {
    tx: &'a mpsc::Sender<BrainMsg>,
}

impl crate::events_source::PumpSink for BrainEventsSink<'_> {
    fn send(&mut self, msg: BrainMsg) {
        let _ = self.tx.blocking_send(msg);
    }
}

fn now_us() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_micros() as i64)
        .unwrap_or(0)
}

/// Parse `toron inbox cursor` stdout into rumor-time micros (bd-yc6jf).
/// None on any shape failure — the caller rings anyway (fail-open), so a
/// broken read degrades to the old behavior, never to a dropped wake.
fn parse_toron_cursor(raw: &[u8]) -> (Option<i64>, Vec<String>) {
    let value: serde_json::Value = match serde_json::from_slice(raw) {
        Ok(value) => value,
        Err(_) => return (None, Vec::new()),
    };
    let cursor_us = value.get("cursor_us").and_then(|v| v.as_i64());
    let cursor_ids = value
        .get("cursor_ids")
        .and_then(|v| v.as_array())
        .map(|ids| {
            ids.iter()
                .filter_map(|id| id.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    (cursor_us, cursor_ids)
}

/// Stop flag shared by every events pump; set on graceful shutdown.
static EVENTS_STOP: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// One seat's pump. `subscribe` once, then stream with a poll fallback, fold
/// every page through the pure kernel, emit msgs BEFORE journaling the cursor.
fn run_events_pump(tx: mpsc::Sender<BrainMsg>, project: String, pin: String, url: String) {
    let state_dir = config::state_dir();
    let token_path = crate::events_tokens::token_path(&state_dir, &project, &pin);
    let name = format!("flywheel-doorbell-{project}-{pin}");
    let mut client = crate::events_client::ToronEventsClient::new(
        crate::events_client::UreqRpc::new(&url, &token_path.to_string_lossy()),
        &name,
        3_600,
    );
    let stopped = || EVENTS_STOP.load(std::sync::atomic::Ordering::Relaxed);
    while !stopped() {
        append_events_journal(&state_dir, &pin, &EventsJournalOp::Subscribe, now_us());
        match client.subscribe() {
            Ok(_) => break,
            Err(_) => std::thread::sleep(Duration::from_secs(5)),
        }
    }
    let mut cursor = read_events_cursor(&state_dir, &pin);
    let mut deduper = crate::events_bridge::Deduper::new(1024);
    let mut journal = FileEventsJournal {
        state_dir: &state_dir,
        pin: &pin,
    };
    let mut sink = BrainEventsSink { tx: &tx };
    while !stopped() {
        if crate::events_source::pump_once(
            &client,
            &mut cursor,
            &mut deduper,
            &project,
            &pin,
            &mut journal,
            &mut sink,
        )
        .is_err()
        {
            let _ = tx.blocking_send(BrainMsg::Degraded {
                source: format!("events:{pin}"),
                reason: "events fetch failed; will retry".into(),
            });
        }
        std::thread::sleep(Duration::from_secs(2));
    }
}

/// Arm one events pump per no-door seat that has a provisioned token. Opt-in
/// only: with the flag off this spawns nothing, so behaviour is byte-identical.
fn spawn_events_pumps(cfg: &Config, project: &str, tx: &mpsc::Sender<BrainMsg>) {
    if !cfg.doorbell_toron_events() {
        return;
    }
    let url = std::env::var("FLYWHEEL_TORON_URL")
        .unwrap_or_else(|_| "http://127.0.0.1:18080".to_string());
    let state_dir = config::state_dir();
    EVENTS_STOP.store(false, std::sync::atomic::Ordering::Relaxed);
    let seats: Vec<(String, Option<String>, bool)> = state::load_spawn_registry(project)
        .into_iter()
        .map(|seat| {
            let pin = seat.mail_identity.clone();
            let has_token = pin.as_ref().is_some_and(|pin| {
                crate::events_tokens::token_path(&state_dir, project, pin).is_file()
            });
            (seat.harness.clone().unwrap_or_default(), pin, has_token)
        })
        .collect();
    for pin in crate::events_source::seats_to_pump(cfg.doorbell_toron_events(), &seats) {
        let tx = tx.clone();
        let project = project.to_string();
        let url = url.clone();
        let pin = pin.clone();
        std::thread::spawn(move || run_events_pump(tx, project, pin, url));
    }
}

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

/// The embedded host: owns the reducer model and every flywheel-shaped
/// capability the brain orchestrates.
type PullCursorReader = Arc<dyn Fn(&str) -> Option<crate::doorbell::PullCursor> + Send + Sync>;

pub struct RtHost {
    cfg: Config,
    /// The one state dir used by wake claims and sweeps.
    state_dir: PathBuf,
    project: String,
    workspace: String,
    model: workspace::WorkspaceModel,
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
    /// bd-0jaqn: the rex status poll's refresh door. A cursor answer held
    /// behind a stale status sends its pin here; the poll observes now and
    /// answers on the status lane. None until the poll thread is armed.
    status_refresh: Option<std::sync::mpsc::Sender<String>>,
    /// When each pin's status was last folded, in unix micros (bd-0jaqn).
    status_seen: std::collections::BTreeMap<String, u64>,
    /// Cursor answers held until a fresh status answers for their pin
    /// (bd-0jaqn). Replayed in order when the PlaneStatus folds.
    parked_cursor: std::collections::BTreeMap<String, Vec<ParkedCursor>>,
    /// Pins whose parked answer is being folded right now: a re-fold never
    /// parks twice, even under a skewed clock (bd-0jaqn).
    replaying: std::collections::BTreeSet<String>,
    /// Pins with a detached toron cursor read in flight.
    cursor_reads: Arc<Mutex<std::collections::BTreeSet<String>>>,
    /// Run cursor reads on a blocking worker (the live loop). Scripted runs
    /// keep them inline so their journals stay ordered.
    detach_cursor: bool,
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
    /// Deferrals whose ack window expired and were already rung or escalated.
    deferred_expired: std::collections::BTreeSet<String>,
    /// First sweep that saw a queued wake with no created stamp.
    deferred_seen: std::collections::BTreeMap<String, i64>,
    /// bd-2l90d: due wakes parked on a journaled ReadToronCursor. Decided only
    /// by the fresh answer (or the timeout), never by a synchronous cache read.
    pending_expiry_reads: std::collections::BTreeMap<String, PendingExpiryRead>,
    /// Test-visible count of plane reads made to resolve live pins.
    plane_reads: Arc<std::sync::atomic::AtomicUsize>,
    /// Test-only plane override: the sandbox has no multiplexer, so a replay
    /// can name the seat that still has a pane after its events client dies.
    #[cfg(test)]
    live_pins_override: Option<Vec<String>>,
    /// Pins already audited as unclassifiable (one loud row per pin).
    unclassified_events_pins: std::collections::BTreeSet<String>,
    /// bd-2l90d: earliest pending events-ack deadline. Shared with the runner
    /// so it can fire at the bound instead of at the next coarse sweep.
    ack_deadline: Arc<Mutex<Option<i64>>>,
    ack_deadline_notify: Arc<tokio::sync::Notify>,
    /// bd-pbng7: the boot refold of journaled-but-unrung handoff rows runs
    /// once, on the first sweep, after the seed has told us which pins this
    /// host owns.
    boot_refolded: bool,
    conflict_checked_at: u64,
    pending_conflict_prompts: Vec<(String, String, Option<String>)>,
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
    /// bd-doorbell-deferred-highwater-1yzgl: injected for tests. The live path
    /// reads `toron inbox cursor --json` once per pin per sweep.
    pull_cursor: Option<PullCursorReader>,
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
            crate::inbox_host::signal_invalidate(toron_core::inbox_program::Invalidate::EventsLost);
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

/// A cursor answer held until its pin's status is re-observed (bd-0jaqn).
struct ParkedCursor {
    cursor_us: Option<i64>,
    cursor_ids: Vec<String>,
    read_at_secs: u64,
}

impl RtHost {
    /// Inject the clock used for host decisions (tests pin it to a fixed instant).
    pub fn with_clock(mut self, clock: Arc<dyn crate::authority::Clock>) -> Self {
        self.clock = clock;
        self
    }

    /// Override the toron CLI binary (tests stub it so both parity hosts
    /// answer cursor reads identically).
    #[cfg(test)]
    pub fn with_toron_bin(mut self, bin: &str) -> Self {
        self.toron_bin = bin.to_string();
        self
    }

    /// Inject the state dir used by wake claims and sweeps (tests use a temp dir).
    #[cfg(test)]
    pub fn with_state_dir(mut self, state_dir: PathBuf) -> Self {
        self.state_dir = state_dir;
        self
    }

    #[cfg(test)]
    pub(crate) fn plane_reads(&self) -> usize {
        self.plane_reads.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Pins whose harness has an in-seat events client (`Plugin`).
    pub(crate) fn events_door_pins_from_registry(
        entries: &[crate::state::SpawnEntry],
    ) -> std::collections::BTreeSet<String> {
        entries
            .iter()
            .filter_map(|entry| {
                let pin = entry.mail_identity.clone()?;
                let harness = entry.harness.as_deref().unwrap_or("");
                crate::harness_registry::is_events_door_pin(harness).then_some(pin)
            })
            .collect()
    }

    /// Events-door pins beyond the spawn registry: panes named by toron's
    /// identity bridge, with the harness read from the registry or the
    /// project's agent-names file. A bridge-only seat still gets its stamp.
    pub(crate) fn events_door_pins_for(
        registry: &[state::SpawnEntry],
        named: &[state::SpawnEntry],
        bridged_pins: &[String],
        program_for_pin: impl Fn(&str) -> Option<String>,
    ) -> std::collections::BTreeSet<String> {
        let mut out = Self::events_door_pins_from_registry(registry);
        for pin in bridged_pins {
            let harness = registry
                .iter()
                .chain(named.iter())
                .find(|entry| entry.mail_identity.as_deref() == Some(pin.as_str()))
                .and_then(|entry| entry.harness.clone())
                .or_else(|| program_for_pin(pin));
            if harness
                .as_deref()
                .is_some_and(crate::harness_registry::is_events_door_pin)
            {
                out.insert(pin.clone());
            }
        }
        out
    }

    /// Resolve events-door membership only for pins that actually need a
    /// stamp. The plane read and both file reads happen only then.
    fn events_door_pins(
        &self,
        candidates: &std::collections::BTreeSet<String>,
    ) -> std::collections::BTreeSet<String> {
        let mut out: std::collections::BTreeSet<String> = self
            .model
            .doorbell
            .events_door_pins
            .iter()
            .filter(|pin| candidates.contains(*pin))
            .cloned()
            .collect();
        let registry = state::load_spawn_registry(&self.project);
        let named = state::load_agent_names(&crate::project_dir(&self.cfg, &self.project));
        let bridged: Vec<String> = self
            .live_pins()
            .unwrap_or_default()
            .into_iter()
            .filter(|pin| candidates.contains(pin))
            .collect();
        // The harness may exist only in toron's agent profile for a live seat.
        let program = |pin: &str| -> Option<String> {
            let key = crate::project_dir_str(&self.cfg, &self.project).ok()?;
            let mail = crate::cmd::mail::mail_or_die(&self.cfg).ok()?;
            let profile = mail.whois(&key, pin).ok()?;
            profile
                .get("program")
                .and_then(serde_json::Value::as_str)
                .filter(|value| !value.is_empty())
                .map(str::to_string)
        };
        out.extend(
            Self::events_door_pins_for(&registry, &named, &bridged, program)
                .into_iter()
                .filter(|pin| candidates.contains(pin)),
        );
        out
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
        // bd-slt2n: an events-door plugin can move toron's read cursor without
        // showing the mail to the agent. Record those pins so the fold rings
        // an idle pane even when the cursor has passed the mail.
        model.doorbell.events_door_pins =
            Self::events_door_pins_from_registry(&state::load_spawn_registry(project));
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
        merge_index(&mut model.doorbell.index, &rich_index);
        // bd-jxjbr (bd-cak3 port): the registry only knows spawned crews.
        // Union subscription-row pins so a subscribed-but-never-spawned pin
        // is swept and addressable.
        union_subscription_pins(
            &mut model.doorbell.index,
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
            generation: None,
            exe_path,
            toron_bin: "toron".to_string(),
            brain_tx,
            status_tx: None,
            status_refresh: None,
            status_seen: std::collections::BTreeMap::new(),
            parked_cursor: std::collections::BTreeMap::new(),
            replaying: std::collections::BTreeSet::new(),
            cursor_reads: Arc::new(Mutex::new(std::collections::BTreeSet::new())),
            detach_cursor: false,
            covered_panes: Arc::new(Mutex::new(HashSet::new())),
            presence_armed: false,
            conflict_seen: std::collections::BTreeSet::new(),
            deferred_expired: std::collections::BTreeSet::new(),
            deferred_seen: std::collections::BTreeMap::new(),
            pending_expiry_reads: std::collections::BTreeMap::new(),
            plane_reads: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            #[cfg(test)]
            live_pins_override: None,
            unclassified_events_pins: std::collections::BTreeSet::new(),
            ack_deadline: Arc::new(Mutex::new(None)),
            ack_deadline_notify: Arc::new(tokio::sync::Notify::new()),
            boot_refolded: false,
            conflict_checked_at: 0,
            pending_conflict_prompts: Vec::new(),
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
            pull_cursor: None,
        })
    }

    #[cfg(test)]
    pub fn with_pull_cursor(
        mut self,
        reader: impl Fn(&str) -> Option<crate::doorbell::PullCursor> + Send + Sync + 'static,
    ) -> Self {
        self.pull_cursor = Some(Arc::new(reader));
        self
    }

    #[cfg(test)]
    pub fn with_live_pins(mut self, pins: &[&str]) -> Self {
        self.live_pins_override = Some(pins.iter().map(|p| p.to_string()).collect());
        self
    }

    /// bd-doorbell-deferred-highwater-1yzgl: the full pull position, including
    /// the ids consumed at the cursor's own second. One process per pin per
    /// decision; the caller caches the answer across one sweep. None on any
    /// failure, so a broken read always fails toward delivery.
    fn read_toron_pull_cursor(&self, pin: &str) -> Option<crate::doorbell::PullCursor> {
        if let Some(reader) = &self.pull_cursor {
            return reader(pin);
        }
        // Bounded like every provider call: an unbounded wait here could
        // stop the host ticking at boot refold (bd-851g2).
        let (cursor_us, cursor_ids) = read_toron_cursor_via(&self.toron_bin, &self.project, pin);
        cursor_us.map(|cursor_us| crate::doorbell::PullCursor {
            cursor_us,
            cursor_ids,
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

    /// Rex presence producer (wave17-b): the SAME source `flywheel status`
    /// trusts. Seeds one `agent_list()` (so a host that starts while panes
    /// are idle is injectable at once), then streams `rex events` scoped to
    /// the covered panes and folds every status change into a PlaneStatus.
    /// Pane ids the registry cannot map to a pin are audited loudly once —
    /// a covered pane is never silently skipped.
    /// bd-0uzrq.17: point the plane poll at the status lane.
    pub(crate) fn detach_cursor_reads(&mut self) {
        self.detach_cursor = true;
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
        let (refresh_tx, refresh_rx) = std::sync::mpsc::channel::<String>();
        self.status_refresh = Some(refresh_tx);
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
                // bd-0jaqn: a wake held behind a stale status asks for one
                // observation now. Every request queued behind it rides the
                // same cycle, and its answer is sent even when unchanged -
                // the brain is waiting on it to drain.
                let mut forced: HashSet<String> = HashSet::new();
                match refresh_rx.recv_timeout(interval) {
                    Ok(pin) => {
                        forced.insert(pin);
                        while let Ok(pin) = refresh_rx.try_recv() {
                            forced.insert(pin);
                        }
                    }
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                    Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => return,
                }
                let observed = crate::backend::factory::multiplexer_backend(&cfg)
                    .ok()
                    .and_then(|backend| backend.agent_list().ok());
                let Some(agents) = observed else {
                    // A forced pin still gets an answer when the plane cannot
                    // be read: unknown ends the wait instead of hanging it.
                    for pin in forced {
                        if tx
                            .blocking_send(BrainMsg::PlaneStatus {
                                pin,
                                status: "unknown".into(),
                                now_us: poll_clock.now_micros() as u64,
                            })
                            .is_err()
                        {
                            return;
                        }
                    }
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
                merge_forced_statuses(
                    &mut last,
                    &mut updates,
                    forced,
                    poll_clock.now_micros() as u64,
                );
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
                self.pending_conflict_prompts.push((
                    holder.clone(),
                    conflict.line_for(holder),
                    None,
                ));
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
                        crate::inbox_host::signal_invalidate(
                            toron_core::inbox_program::Invalidate::EventsLost,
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

/// bd-tdpix: a LOST atomic claim emits no Prompt. Pure over the effect list so
/// the ordering (claim before ring) is witnessable without a live host.
#[cfg(test)]
pub(crate) fn gate_prompt_on_claim(claimed: bool, effects: Vec<Effect>) -> Vec<Effect> {
    if claimed {
        effects
    } else {
        effects
            .into_iter()
            .filter(|effect| !matches!(effect, Effect::Prompt { .. }))
            .collect()
    }
}

/// A Watch line spends a claim ONLY when this tick is about to emit that
/// line's Prompt. A deferred-but-gated line leaves the marker free for the
/// native path to ring; when the deferral later rings, the same line arrives
/// with a Prompt and claims then (bd-tdpix review).
#[cfg(test)]
pub(crate) fn claim_and_gate(
    state_dir: &std::path::Path,
    _line: &str,
    effects: Vec<Effect>,
) -> Vec<Effect> {
    claim_all_prompts(state_dir, effects)
}

/// Every Prompt that carries a bus event id claims before delivery —
/// immediate, deferred, stalled or boot-drained. A lost claim drops only that
/// Prompt; other effects and id-less Prompts pass through (bd-tdpix).
/// The live path is `RtHost::claim_wake`; this pure form stays for its tests.
#[cfg(test)]
pub(crate) fn claim_all_prompts(state_dir: &std::path::Path, effects: Vec<Effect>) -> Vec<Effect> {
    effects
        .into_iter()
        .filter(|effect| match effect {
            Effect::Prompt {
                event_id: Some(id), ..
            } => crate::wake_rung::claim(state_dir, id),
            _ => true,
        })
        .collect()
}

fn cmds_to_effects(cmds: Vec<workspace::Cmd>) -> Vec<Effect> {
    cmds.into_iter()
        .filter_map(|c| match c {
            workspace::Cmd::Prompt {
                pin,
                line,
                event_id,
            } => Some(Effect::Prompt {
                // bd-ofa1s/bd-tdpix: the id is typed data carried from the
                // Watch line, never parsed from plain-language wake text.
                event_id,
                pin,
                line,
            }),
            workspace::Cmd::FetchInbox => Some(Effect::FetchInbox),
            workspace::Cmd::ReadToronCursor { pin } => Some(Effect::ReadToronCursor { pin }),
            workspace::Cmd::CheckAckSla => Some(Effect::CheckAckSla),
            workspace::Cmd::RestartWatch => Some(Effect::RestartWatch),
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

impl RtHost {
    /// bd-2l90d: stamp an enqueue time once, from the injected clock. The
    /// pure core cannot read a clock, and an inbox row may carry no stamp.
    fn stamp_enqueued(&mut self) -> Vec<Effect> {
        let unstamped: std::collections::BTreeSet<String> = self
            .model
            .doorbell
            .queues
            .iter()
            .filter(|(_, wakes)| wakes.iter().any(|wake| wake.created_us.unwrap_or(0) == 0))
            .map(|(pin, _)| pin.clone())
            .collect();
        if unstamped.is_empty() {
            return Vec::new();
        }
        let now_us = self.clock.now_micros();
        let events_pins = self.events_door_pins(&unstamped);
        let mut out = Vec::new();
        for pin in &unstamped {
            if !events_pins.contains(pin) && self.unclassified_events_pins.insert(pin.clone()) {
                out.push(Effect::Audit {
                    kind: "events_door_unclassified".into(),
                    pin: pin.clone(),
                    detail: serde_json::json!({
                        "why": "queued wake has no events-door classification; not stamped for ack expiry"
                    }),
                });
            }
        }
        for (pin, wakes) in self.model.doorbell.queues.iter_mut() {
            if !events_pins.contains(pin) {
                continue;
            }
            for wake in wakes {
                if wake.created_us.unwrap_or(0) == 0 {
                    wake.created_us = Some(now_us);
                }
            }
        }
        out
    }

    fn mark_wake_expired(&mut self, pin: &str, wake: &doorbell_core::QueuedWake) {
        let key = expiry_key(pin, wake);
        self.deferred_seen.remove(&key);
        self.deferred_expired.insert(key);
        self.deferred_expired.extend(wake_identities(wake));
    }

    /// Earliest absolute deadline among queued events deferrals that have a
    /// stamp and have not already expired. Pure read of the model.
    pub(crate) fn next_events_ack_deadline_us(&self) -> Option<i64> {
        let mut earliest: Option<i64> = None;
        for (pin, wake) in self
            .model
            .doorbell
            .queues
            .iter()
            .flat_map(|(pin, wakes)| wakes.iter().map(move |wake| (pin.clone(), wake.clone())))
        {
            let id = wake.event_id.clone().unwrap_or_default();
            let key = if id.is_empty() {
                format!("{pin}|{}", wake.core)
            } else {
                id
            };
            if wake_already_expired(&self.deferred_expired, &pin, &wake) {
                continue;
            }
            let created = wake
                .created_us
                .filter(|v| *v > 0)
                .or_else(|| self.deferred_seen.get(&key).copied());
            if let Some(created) = created {
                let deadline = created.saturating_add(EVENTS_ACK_BOUND_US as i64);
                earliest = Some(earliest.map_or(deadline, |old| old.min(deadline)));
            }
        }
        earliest
    }

    pub fn ack_deadline_slot(&self) -> Arc<Mutex<Option<i64>>> {
        Arc::clone(&self.ack_deadline)
    }

    pub fn ack_deadline_notify(&self) -> Arc<tokio::sync::Notify> {
        Arc::clone(&self.ack_deadline_notify)
    }

    fn refresh_ack_deadline(&self) {
        let next = self.next_events_ack_deadline_us();
        *self.ack_deadline.lock().expect("ack deadline slot") = next;
        self.ack_deadline_notify.notify_one();
    }

    /// bd-2l90d: a handoff row carries the rumor id and stamp separately from
    /// the bus event id. Restore both on the queued wake so the fresh-cursor
    /// read can match the mid and age uses mail time, not local enqueue time.
    fn stamp_deferred_mail(
        &mut self,
        pin: &str,
        line: &str,
        mail: &crate::doorbell::DeferredMailRef,
    ) {
        let core = doorbell_core::wake_key(line);
        if let Some(wake) = self.model.doorbell.queues.get_mut(pin).and_then(|queue| {
            queue
                .iter_mut()
                .rev()
                .find(|w| w.core == core || (!w.key.is_empty() && w.key == mail.id))
        }) {
            if !mail.id.is_empty() {
                wake.mid = Some(mail.id.clone());
            }
            if wake.created_us.is_none() {
                wake.created_us = mail.created_us;
            }
        }
    }

    /// bd-2l90d: a due deferral no longer decides from a synchronous cursor
    /// read. Ask through the journaled ReadToronCursor effect and park the
    /// wakes; only resolve_expiry_cursor (the fresh answer) or the answer
    /// timeout may ring them. A cached read from an earlier beat cannot make a
    /// mail the seat pulled with `toron next` look unread.
    fn expire_ack_deferrals(&mut self, live: Option<Vec<String>>) -> Vec<Effect> {
        self.expire_ack_deferrals_except(live, &std::collections::BTreeSet::new())
    }

    /// bd-i80dj: `fresh` holds expiry keys this sweep just folded from
    /// unpulled handoffs. They keep their first idle chance: the sweep's
    /// pull gate already proved them unpulled, and parking them would steal
    /// the synchronous ring the next idle edge owes them. Still queued on
    /// later sweeps, they park normally if unringable.
    fn expire_ack_deferrals_except(
        &mut self,
        live: Option<Vec<String>>,
        fresh: &std::collections::BTreeSet<String>,
    ) -> Vec<Effect> {
        let now_us = self.clock.now_micros();
        let mut out = Vec::new();

        // An answer that never re-enters fails toward ringing, loudly: a lost
        // wake is worse than a duplicate. The reason rides in the journal row.
        let timed_out: Vec<String> = self
            .pending_expiry_reads
            .iter()
            .filter(|(_, pending)| {
                now_us.saturating_sub(pending.asked_us) >= EXPIRY_CURSOR_TIMEOUT_US
            })
            .map(|(pin, _)| pin.clone())
            .collect();
        for pin in timed_out {
            let Some(_pending) = self.pending_expiry_reads.remove(&pin) else {
                continue;
            };
            let has_pane = live.as_ref().is_none_or(|pins| pins.contains(&pin));
            let due = self.due_expiry_wakes(&pin, now_us, fresh);
            self.feed_ack_expired_batch(
                &pin,
                due,
                false,
                None,
                &[],
                has_pane,
                "cursor-answer-timeout",
                &mut out,
            );
        }

        // Take due wakes out of the model queue, one pending read per pin. The
        // answer path resolves plane state when the answer arrives; `live` is
        // used only by the timeout path above.
        let mut due_by_pin: std::collections::BTreeMap<String, Vec<PendingExpiryWake>> =
            std::collections::BTreeMap::new();
        let pins: Vec<String> = self.model.doorbell.queues.keys().cloned().collect();
        for pin in &pins {
            if self.pending_expiry_reads.contains_key(pin) {
                continue;
            }
            let busy =
                self.model.doorbell.statuses.get(pin).is_some_and(|status| {
                    status != "idle" && status != "done" && status != "unknown"
                });
            let wakes = self
                .model
                .doorbell
                .queues
                .get(pin)
                .cloned()
                .unwrap_or_default();
            let mut drop_keys: Vec<String> = Vec::new();
            for wake in wakes {
                let key = expiry_key(pin, &wake);
                if wake_already_expired(&self.deferred_expired, pin, &wake) {
                    out.push(Effect::Audit {
                        kind: "deferred_ack_expired_dropped".into(),
                        pin: pin.clone(),
                        detail: serde_json::json!({
                            "id": wake.event_id,
                            "mid": wake.mid,
                            "why": "wake was already expired; not re-ringed"
                        }),
                    });
                    drop_keys.push(key);
                    continue;
                }
                if let Some(parked) = self.expiry_due(pin, &wake, now_us, busy, fresh) {
                    due_by_pin.entry(pin.clone()).or_default().push(parked);
                }
            }
            if !drop_keys.is_empty()
                && let Some(queue) = self.model.doorbell.queues.get_mut(pin)
            {
                queue.retain(|w| !drop_keys.contains(&expiry_key(pin, w)));
            }
        }

        for (pin, wakes) in due_by_pin {
            if wakes.is_empty() || self.pending_expiry_reads.contains_key(&pin) {
                continue;
            }
            let has_pane = live.as_ref().is_none_or(|pins| pins.contains(&pin));
            self.pending_expiry_reads.insert(
                pin.clone(),
                PendingExpiryRead {
                    asked_us: now_us,
                    has_pane,
                },
            );
            out.push(Effect::ReadToronCursor { pin });
        }
        out
    }

    /// Due check shared by the scan, the answer arm and the timeout arm:
    /// a wake with a mail identity older than the ack bound (and past the
    /// busy hold cap when the pane is busy), not folded fresh this sweep.
    fn expiry_due(
        &mut self,
        pin: &str,
        wake: &doorbell_core::QueuedWake,
        now_us: i64,
        busy: bool,
        fresh: &std::collections::BTreeSet<String>,
    ) -> Option<PendingExpiryWake> {
        // bd-cy1b0: a wake with no mail identity (a crew-done
        // busy-deferral carries an empty ref) can never be decided
        // by a cursor read — the answer path proves neither pull
        // nor unread. Parking it only steals the idle ring (and a
        // mid-work answer Prompt), so it stays queued for the
        // synchronous idle drain, however old it gets.
        let has_mail_identity = wake.event_id.as_deref().is_some_and(|s| !s.is_empty())
            || wake.mid.as_deref().is_some_and(|s| !s.is_empty())
            || !wake.key.is_empty()
            || wake.created_us.is_some_and(|us| us > 0);
        if !has_mail_identity {
            return None;
        }
        let key = expiry_key(pin, wake);
        let (age_us, clock_source) = match wake.created_us.filter(|v| *v > 0) {
            Some(created) => (now_us.saturating_sub(created), "created_us"),
            None => {
                let first = *self.deferred_seen.entry(key.clone()).or_insert(now_us);
                (now_us.saturating_sub(first), "first_seen")
            }
        };
        if age_us < EVENTS_ACK_BOUND_US as i64 {
            return None;
        }
        if busy && age_us < BUSY_HOLD_CAP_US {
            return None;
        }
        if fresh.contains(&key) {
            return None;
        }
        Some(PendingExpiryWake {
            wake: wake.clone(),
            age_us,
            clock_source,
        })
    }

    fn pin_busy(&self, pin: &str) -> bool {
        self.model
            .doorbell
            .statuses
            .get(pin)
            .is_some_and(|status| status != "idle" && status != "done" && status != "unknown")
    }

    /// Every wake of `pin` due for an expiry decision right now. Wakes
    /// stay in the core queue; the scan, the answer arm and the timeout
    /// arm all read the same due set.
    fn due_expiry_wakes(
        &mut self,
        pin: &str,
        now_us: i64,
        fresh: &std::collections::BTreeSet<String>,
    ) -> Vec<PendingExpiryWake> {
        let busy = self.pin_busy(pin);
        let wakes = self
            .model
            .doorbell
            .queues
            .get(pin)
            .cloned()
            .unwrap_or_default();
        let mut due = Vec::new();
        for wake in &wakes {
            if wake_already_expired(&self.deferred_expired, pin, wake) {
                continue;
            }
            if let Some(parked) = self.expiry_due(pin, wake, now_us, busy, fresh) {
                due.push(parked);
            }
        }
        due
    }

    /// bd-fkwqk: the host reads the clock, the cursor and the plugin
    /// delivery log, then feeds one `AckExpired` per due wake into the
    /// workspace fold. The ring/drop/requeue decision is the core's
    /// (doorbell-core::tick, behind the rung check); this fn only maps
    /// the returned cmds to effects and escalates when the core says so.
    #[allow(clippy::too_many_arguments)]
    fn feed_ack_expired_batch(
        &mut self,
        pin: &str,
        due: Vec<PendingExpiryWake>,
        answered: bool,
        cursor_us: Option<i64>,
        cursor_ids: &[String],
        has_pane: bool,
        reason: &str,
        out: &mut Vec<Effect>,
    ) {
        let state_dir = self.state_dir.clone();
        // Plugin deliveries never advance the toron pull cursor. The
        // plugin logs the mail id it delivered and claims its rung
        // marker; either settles the matching wake and no other.
        let delivery_mail_ids = Self::plugin_delivery_mail_ids(&state_dir, &self.project, pin);
        for parked in due {
            let wake = &parked.wake;
            let identities = wake_identities(wake);
            let plugin_delivered = identities.iter().any(|id| {
                crate::wake_rung::is_rung(&state_dir, id)
                    || delivery_mail_ids.iter().any(|mail_id| mail_id == id)
            });
            let id = wake.event_id.clone().unwrap_or_default();
            let msg = workspace::Msg::AckExpired {
                pin: pin.to_string(),
                key: expiry_key(pin, wake),
                event_id: wake.event_id.clone(),
                mid: wake.mid.clone(),
                line: wake.line.clone(),
                created_us: wake.created_us,
                age_us: parked.age_us,
                clock_source: parked.clock_source.to_string(),
                reason: reason.to_string(),
                answered,
                cursor_us,
                cursor_ids: cursor_ids.to_vec(),
                plugin_delivered,
                has_pane,
                thread: wake.thread.clone(),
                kind: wake.kind,
            };
            let (next, cmds) = workspace::tick(&self.model, &msg);
            self.model = next;
            if cmds.iter().any(|c| {
                matches!(c, workspace::Cmd::Audit { kind, .. } if kind == "deferred_ack_expired_escalated")
            }) {
                self.escalate_captain(pin, &id, parked.age_us);
            }
            // bd-fkwqk audit shape: expiry audits journaled a JSON object
            // detail before the decision moved into the core (whose Audit
            // detail is a string). Unwrap JSON-object strings here so the
            // journaled row keeps its pre-move shape; plain text stays text.
            for cmd in cmds {
                match cmd {
                    workspace::Cmd::Audit { kind, pin, detail } => {
                        let detail = match serde_json::from_str::<serde_json::Value>(&detail) {
                            Ok(v) if v.is_object() => v,
                            _ => serde_json::json!(detail),
                        };
                        out.push(Effect::Audit { kind, pin, detail });
                    }
                    other => out.extend(cmds_to_effects(vec![other])),
                }
            }
            // The core took the wake out of its queue exactly when it
            // dropped or rang it; a busy requeue leaves it queued and
            // unmarked, so the idle drain still owes it a ring.
            let still_queued = self.model.doorbell.queues.get(pin).is_some_and(|queue| {
                queue.iter().any(|w| {
                    identities.iter().any(|ident| {
                        ident == &w.key
                            || w.event_id.as_deref() == Some(ident.as_str())
                            || w.mid.as_deref() == Some(ident.as_str())
                    })
                })
            });
            if !still_queued {
                self.mark_wake_expired(pin, wake);
            }
        }
    }

    /// The fresh `ToronCursor` answer decides every wake due at expiry.
    /// Either identity on the wake (event id or mail key) in `cursor_ids`, or a
    /// `created_us` older than the committed cursor, means the seat pulled it —
    /// the core makes that call.
    fn resolve_expiry_cursor(
        &mut self,
        pin: &str,
        cursor_us: Option<i64>,
        cursor_ids: &[String],
    ) -> Vec<Effect> {
        let Some(pending) = self.pending_expiry_reads.remove(pin) else {
            return Vec::new();
        };
        let now_us = self.clock.now_micros();
        let due = self.due_expiry_wakes(pin, now_us, &std::collections::BTreeSet::new());
        let mut out = Vec::new();
        self.feed_ack_expired_batch(
            pin,
            due,
            true,
            cursor_us,
            cursor_ids,
            pending.has_pane,
            "fresh-cursor-unread",
            &mut out,
        );
        out
    }

    /// Mail ids one pin's plugin logged as delivered. The log lives beside
    /// the seat state the spawn edge named; no file (no delivery-log env
    /// on this seat) reads as no deliveries.
    fn plugin_delivery_mail_ids(
        state_dir: &std::path::Path,
        project: &str,
        pin: &str,
    ) -> Vec<String> {
        let path = state_dir.join("delivery-logs").join(format!(
            "{}-{}.jsonl",
            crate::cmd::spawn::sanitize_seat_segment(project),
            crate::cmd::spawn::sanitize_seat_segment(pin)
        ));
        let Ok(body) = std::fs::read_to_string(path) else {
            return Vec::new();
        };
        body.lines()
            .filter_map(|line| {
                let doc = serde_json::from_str::<serde_json::Value>(line).ok()?;
                doc.get("mail_id")?.as_str().map(str::to_string)
            })
            .collect()
    }

    fn escalate_captain(&self, pin: &str, id: &str, age_us: i64) {
        let Some(captain) = self.captain_pin() else {
            return;
        };
        let Some(mb) = crate::mail::try_mailbox() else {
            return;
        };
        let args = toron_core::mailbox::messaging::SendMessage {
            project_slug: self.project.clone(),
            sender_name: captain.clone(),
            to: vec![captain],
            subject: format!("[escalate] deferred wake for {pin}"),
            body_md: format!(
                "deferred wake for {pin} in {} has no live pane after {age_us}us; event {id}",
                self.project
            ),
            importance: Some("urgent".into()),
            ..Default::default()
        };
        // This model runs on the dispatcher's async brain task: a raw
        // block_on nests inside that runtime and panics ("cannot start a
        // runtime from within a runtime"), crash-looping the dispatcher
        // until the owner parks it. Off the runtime like scan_ack_sla.
        if let Err(e) = crate::backend::run_mail_off_runtime_sync(|| {
            crate::mail::block_on(mb.send_message(&args))
        }) {
            eprintln!("flywheel: deferred escalation mail failed: {e:#}");
        }
    }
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

    /// bd-qcnuo: delivery-log mail ids for this pin, read through the
    /// same seam expiry resolution uses (plugin_delivery_mail_ids).
    fn plugin_deliveries(&self, pin: &str) -> Vec<String> {
        Self::plugin_delivery_mail_ids(&self.state_dir, &self.project, pin)
    }

    fn claim_wake(&self, id: Option<&str>) -> bool {
        match id {
            Some(id) => crate::wake_rung::claim(&self.state_dir, id),
            None => true,
        }
    }

    fn mark_wake_owner(&mut self, id: &str) {
        let _ = crate::wake_rung::write_owner(&self.state_dir, id, &self.workspace);
    }

    fn wake_marker_owner(&self, id: &str) -> Option<String> {
        crate::wake_rung::owner_of(&self.state_dir, id)
    }

    fn sweep_wake_rungs(&self, now_secs: u64) -> usize {
        crate::wake_rung::sweep(
            &self.state_dir,
            crate::wake_rung::WAKE_RUNG_TTL_SECS,
            now_secs,
        )
    }

    fn tick(&mut self, msg: &BrainMsg) -> Vec<Effect> {
        // bd-2l90d: the host-armed deadline must act now, not at the next
        // sweep. The sweep arm below stays only as a backstop.
        if let BrainMsg::EventsAckDeadline { .. } = msg {
            let expired = self.expire_ack_deferrals(self.live_pins());
            self.refresh_ack_deadline();
            return expired;
        }
        // bd-0jaqn: a cursor answer decides a wake against the pane status.
        // When the status we hold predates the answer, ask the plane for one
        // fresh observation and fold the answer after it - never decide on a
        // status older than the latest observation.
        if let BrainMsg::ToronCursor {
            pin,
            cursor_us,
            cursor_ids,
            read_at_secs,
        } = msg
        {
            let status = self.model.doorbell.statuses.get(pin).map(String::as_str);
            let seen = self.status_seen.get(pin).copied();
            if !self.replaying.contains(pin)
                && cursor_answer_needs_fresh_status(status, seen, *read_at_secs)
                && self
                    .status_refresh
                    .as_ref()
                    .is_some_and(|tx| tx.send(pin.clone()).is_ok())
            {
                self.parked_cursor
                    .entry(pin.clone())
                    .or_default()
                    .push(ParkedCursor {
                        cursor_us: *cursor_us,
                        cursor_ids: cursor_ids.clone(),
                        read_at_secs: *read_at_secs,
                    });
                // The answer is held, not lost: say so, and it replays inside
                // the next status fold for this pin.
                return vec![Effect::Audit {
                    kind: "cursor_answer_parked".into(),
                    pin: pin.clone(),
                    detail: serde_json::json!({
                        "read_at_secs": read_at_secs,
                        "why": "status predates the answer; one fresh observation asked",
                    }),
                }];
            }
        }
        if let BrainMsg::PlaneStatus { pin, now_us, .. } = msg {
            self.status_seen.insert(pin.clone(), *now_us);
        }
        let mut boot_drain_effects: Vec<Effect> = Vec::new();
        // bd-cy1b0: this sweep's refold drain (filled below, joined with the
        // boot drain at the end of tick).
        let mut refold_drain_effects: Vec<Effect> = Vec::new();
        let (wmsg, drain_waits) = match msg {
            BrainMsg::Watch(line) => {
                // bd-jxjbr: wakes addressed ONLY to webhook-subscribed pins
                // need no pane; the hold queue would park them forever, so
                // fold them straight to Digest effects (the Brain batches and
                // ships them to the row's endpoint at threshold). Mixed lines
                // still take the pane path.
                let store = doorbell_rt::subscribe::SubscriptionStore::open(&self.state_dir);
                let allowlist = doorbell_rt::sinks::EgressAllowlist::from_env();
                if let Some(digests) = webhook_watch_digests_for(
                    line,
                    &self.model.doorbell.index,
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
                ..
            } => (
                workspace::Msg::PlaneStatus {
                    pin: pin.clone(),
                    status: status.clone(),
                    now_us: *now_us,
                },
                false,
            ),
            BrainMsg::Died => (workspace::Msg::WatchDied, false),
            BrainMsg::Sweep { now } => (workspace::Msg::Sweep { now: *now }, true),
            BrainMsg::EventsAckDeadline { now_us } => (
                workspace::Msg::AckSlaTick {
                    now: now_us.saturating_div(1_000_000),
                },
                false,
            ),
            BrainMsg::RoleBound { role, pin } => (
                workspace::Msg::RoleBound {
                    role: role.clone(),
                    pin: pin.clone(),
                },
                false,
            ),
            BrainMsg::Fact { summary } => {
                if let Some(reason) = workspace::material_context_reason(summary) {
                    (workspace::material_context_msg(summary, reason), false)
                } else {
                    (
                        workspace::Msg::Fact {
                            summary: summary.clone(),
                        },
                        false,
                    )
                }
            }
            BrainMsg::AckSlaTick { now } => (workspace::Msg::AckSlaTick { now: *now }, false),
            BrainMsg::ToronCursor {
                pin,
                cursor_us,
                cursor_ids,
                read_at_secs,
            } => (
                workspace::Msg::ToronCursor {
                    pin: pin.clone(),
                    cursor_us: *cursor_us,
                    cursor_ids: cursor_ids.clone(),
                    read_at_secs: *read_at_secs,
                },
                false,
            ),
            BrainMsg::Presence { pin, state } => (
                workspace::Msg::Presence {
                    pin: pin.clone(),
                    state: state.clone(),
                },
                false,
            ),
            BrainMsg::InboxFetched { pin, rows } => (
                workspace::Msg::InboxRows {
                    rows: rows.clone(),
                    pin: pin.clone(),
                },
                false,
            ),
            BrainMsg::SlaFired { posts } => (
                workspace::Msg::SlaFired {
                    posts: posts.clone(),
                },
                false,
            ),
            BrainMsg::PromptRefused {
                pin,
                line,
                event_id,
            } => (
                workspace::Msg::PromptRefused {
                    pin: pin.clone(),
                    line: line.clone(),
                    event_id: event_id.clone(),
                },
                false,
            ),
            BrainMsg::EventsHint {
                event_id,
                pin,
                line,
                mid,
            } => (
                workspace::Msg::EventsHint {
                    event_id: event_id.clone(),
                    pin: pin.clone(),
                    line: line.clone(),
                    mid: mid.clone(),
                },
                false,
            ),
            BrainMsg::EventsGap { pin } => (workspace::Msg::EventsGap { pin: pin.clone() }, false),
            BrainMsg::PluginDelivered { pin, mid } => (
                workspace::Msg::PluginDelivered {
                    pin: pin.clone(),
                    mid: mid.clone(),
                },
                false,
            ),
            BrainMsg::Degraded { .. }
            | BrainMsg::Delivered { .. }
            | BrainMsg::Ask { .. }
            | BrainMsg::Shutdown => return Vec::new(),
        };
        // bd-i80dj: wakes this sweep folds from unpulled handoffs keep
        // their first idle chance (see expire_ack_deferrals_except).
        let mut sweep_fresh: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
        if matches!(msg, BrainMsg::Sweep { .. }) {
            let hosted: std::collections::BTreeSet<String> =
                self.model.presence.keys().cloned().collect();
            // bd-i80dj: keys queued before this sweep's handoff folds, so a
            // wake the pull gate just proved unpulled keeps its first idle
            // chance instead of being parked by this sweep's expiry.
            let queued_before: std::collections::BTreeSet<String> = self
                .model
                .doorbell
                .queues
                .iter()
                .flat_map(|(pin, wakes)| wakes.iter().map(move |w| expiry_key(pin, w)))
                .collect();
            // bd-gtj47: the sweep read every hosted pin's toron pull cursor
            // up front — one CLI per pin per second — even when no handoff
            // row names the pin. Read lazily per row pin instead: pins with
            // no rows cost nothing, pins with rows read exactly as before.
            // Non-hosted rows still resolve to no cursor, as before.
            let state_dir = crate::config::state_dir();
            if !self.boot_refolded {
                self.boot_refolded = true;
                let mut idle_pins: std::collections::BTreeSet<String> =
                    std::collections::BTreeSet::new();
                for (pin, line, mail) in crate::doorbell::unrung_deferrals_after(
                    &state_dir,
                    std::iter::once(self.workspace.clone()),
                    &|pin| {
                        hosted
                            .contains(pin)
                            .then(|| self.read_toron_pull_cursor(pin))
                            .flatten()
                    },
                ) {
                    // bd-evuag: a pin already idle during the restart gap never
                    // produces the working->idle edge the drain relies on. Feed
                    // the deferral as PromptRefused (queues + status working),
                    // then synthesize ONE idle edge below so it rings through
                    // the normal budget and guard.
                    let idle_at_boot = matches!(
                        self.model.presence.get(&pin),
                        Some(workspace::Presence::Idle { .. })
                    );
                    let (next, cmds) = workspace::tick(
                        &self.model,
                        &workspace::Msg::PromptRefused {
                            pin: pin.clone(),
                            line: line.clone(),
                            event_id: None,
                        },
                    );
                    self.model = next;
                    self.stamp_deferred_mail(&pin, &line, &mail);
                    if let Err(e) = crate::doorbell::journal_deferred_wake_mail(
                        &state_dir,
                        &self.workspace,
                        &pin,
                        &line,
                        &cmds,
                        &mail,
                    ) {
                        eprintln!("flywheel: boot refold journal failed: {e}");
                    }
                    if idle_at_boot {
                        idle_pins.insert(pin);
                    }
                }
                for pin in idle_pins {
                    let (next, drain_cmds) = workspace::tick(
                        &self.model,
                        &crate::workspace::Msg::PlaneStatus {
                            pin: pin.clone(),
                            status: "idle".into(),
                            now_us: self.clock.now_micros() as u64,
                        },
                    );
                    self.model = next;
                    boot_drain_effects.extend(cmds_to_effects(drain_cmds));
                }
            }
            let mut journaled = true;
            // bd-cy1b0: pins taken this sweep whose last observed plane state
            // is already injectable (idle/done both read as Idle) get the
            // boot-drain treatment below. The refold above marks them working,
            // and with push filtered to this session (`panes_in_session`) plus
            // a transitions-only poll, a steady pin may never emit the second
            // edge the drain needs — the queue would wait forever.
            let mut refold_taken: Vec<String> = Vec::new();
            for (pin, line, event_id, mail, _verb) in crate::doorbell::take_deferred_wakes_after(
                &state_dir,
                &self.project,
                &hosted,
                &|pin| {
                    hosted
                        .contains(pin)
                        .then(|| self.read_toron_pull_cursor(pin))
                        .flatten()
                },
            ) {
                refold_taken.push(pin.clone());
                let (next, cmds) = workspace::tick(
                    &self.model,
                    &workspace::Msg::PromptRefused {
                        pin: pin.clone(),
                        line: line.clone(),
                        event_id: event_id.clone(),
                    },
                );
                self.model = next;
                self.stamp_deferred_mail(&pin, &line, &mail);
                if let Err(e) = crate::doorbell::journal_deferred_wake_mail(
                    &state_dir,
                    &self.workspace,
                    &pin,
                    &line,
                    &cmds,
                    &mail,
                ) {
                    eprintln!("flywheel: deferred wake journal failed: {e}");
                    journaled = false;
                }
            }
            if journaled {
                crate::doorbell::commit_deferred_wakes(&state_dir, &self.project);
            }
            // bd-cy1b0: finish the boot-drain trick for this sweep's taken
            // pins. A pin the plane already reports idle/done gets one
            // synthesized idle edge so the just-queued wake drains through
            // the normal budget and guard instead of waiting on an edge that
            // only a transition would produce. Pins the plane reports
            // working keep waiting — their edge arrives with the transition.
            for pin in refold_taken {
                if !matches!(
                    self.model.presence.get(&pin),
                    Some(workspace::Presence::Idle { .. })
                ) {
                    continue;
                }
                let (next, drain_cmds) = workspace::tick(
                    &self.model,
                    &crate::workspace::Msg::PlaneStatus {
                        pin: pin.clone(),
                        status: "idle".into(),
                        now_us: self.clock.now_micros() as u64,
                    },
                );
                self.model = next;
                refold_drain_effects.extend(cmds_to_effects(drain_cmds));
            }
            // bd-fqzxg gate 10: never synthesize an idle edge for an
            // unknown-presence pin. The fold would ring into a pane rex
            // reports as not-at-a-prompt — the journaled Prompt counts as
            // a ring the seat never saw, so a held wake must stay held
            // until a REAL injectable edge arrives (unknown->idle is a
            // drain transition like working->idle).
            sweep_fresh.extend(
                self.model
                    .doorbell
                    .queues
                    .iter()
                    .flat_map(|(pin, wakes)| wakes.iter().map(move |w| expiry_key(pin, w)))
                    .filter(|key| !queued_before.contains(key)),
            );
        }
        let (next, cmds) = workspace::tick(&self.model, &wmsg);
        self.model = next;
        let stamp_effects = self.stamp_enqueued();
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
        let drain_cmds_now = without_audits(&cmds);
        crate::cmd::doorbell::handle_workspace_cmds(
            &mut self.model,
            &drain_cmds_now,
            &self.project,
            &self.cfg,
            drain_waits,
        );
        // bd-6qae0: a held mail must reach the CAPTAIN as a plain-language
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
        effects.extend(stamp_effects);
        // bd-tdpix: the boot drain carries no event id and joins the list as
        // it did before; claims now happen in the rt delivery path.
        effects.extend(boot_drain_effects);
        // bd-cy1b0: same join for this sweep's refold drain.
        effects.extend(refold_drain_effects);
        if matches!(msg, BrainMsg::Sweep { .. }) {
            // A conflict Prompt can carry a bus event id, so it must join the
            // list before the rt claim step or it would bypass the gate.
            effects.extend(
                self.pending_conflict_prompts
                    .drain(..)
                    .map(|(pin, line, event_id)| Effect::Prompt {
                        event_id,
                        pin,
                        line,
                    }),
            );
            effects.extend(self.expire_ack_deferrals_except(self.live_pins(), &sweep_fresh));
        }
        // bd-2l90d: the expiry ask is answered here, on the fresh cursor row.
        // Nothing that expired may have rung before this answer arrived.
        if let BrainMsg::ToronCursor {
            pin,
            cursor_us,
            cursor_ids,
            ..
        } = msg
        {
            effects.extend(self.resolve_expiry_cursor(pin, *cursor_us, cursor_ids));
        }
        self.refresh_ack_deadline();
        // bd-0jaqn: the fresh status is in the model now; fold the cursor
        // answers that were waiting on it. A full lane folds them here
        // instead of losing them.
        if let BrainMsg::PlaneStatus { pin, .. } = msg
            && let Some(parked) = self.parked_cursor.remove(pin)
        {
            for parked in parked {
                let answer = BrainMsg::ToronCursor {
                    pin: pin.clone(),
                    cursor_us: parked.cursor_us,
                    cursor_ids: parked.cursor_ids,
                    read_at_secs: parked.read_at_secs,
                };
                // Fold it here, in the same tick: the status is fresh now, and
                // a hand-off through the brain lane can be lost behind a
                // restart or a full channel (gate 36).
                effects.push(Effect::Audit {
                    kind: "cursor_answer_replayed".into(),
                    pin: pin.clone(),
                    detail: serde_json::json!({
                        "read_at_secs": parked.read_at_secs,
                        "status": self.model.doorbell.statuses.get(pin),
                    }),
                });
                effects.extend({
                    self.replaying.insert(pin.clone());
                    let folded = self.tick(&answer);
                    self.replaying.remove(pin);
                    folded
                });
            }
        }
        effects
    }

    fn now_unix(&self) -> u64 {
        self.clock.now_unix()
    }

    fn doorbell_index(&self) -> Option<&doorbell_core::SelfIndex> {
        Some(&self.model.doorbell.index)
    }

    /// GS-039 transition gate (audit P1): the reducer model owns the
    /// last-known status — `tick` ran `workspace::tick` before the brain
    /// reads this, so it must return the PREVIOUS tick's value. Untrained
    /// pins (not in the map) report None (unknown → transitioned).
    fn prev_status(&self, pin: &str) -> Option<String> {
        self.model.doorbell.statuses.get(pin).cloned()
    }

    /// The self index resolves the pin's npub (`whois` at build time), so a
    /// reply authored by that npub clears the unanswered ring. Without it
    /// the hear tracker treats the ring as npub-less and an agent that
    /// answers is still reported unanswered forever.
    fn pin_npub(&self, pin: &str) -> Option<String> {
        self.model.doorbell.index.npub(pin).map(str::to_string)
    }

    /// The pin's committed toron pull cursor (bd-yc6jf): fail-open None on
    /// any spawn, exit, or shape failure — the fold rings anyway and audits
    /// the miss, so a broken read degrades to the old behavior, never to
    /// a dropped wake.
    /// The cursor read runs on a blocking worker and answers through the
    /// priority lane as a `ToronCursor` message, so the brain's loop never
    /// waits on the toron process. One read per pin is in flight at a time;
    /// a read that fails or times out answers "unknown".
    fn read_toron_cursor_detached(&mut self, pin: &str) -> bool {
        if !self.detach_cursor {
            return false;
        }
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            return false;
        };
        let fresh = self
            .cursor_reads
            .lock()
            .map(|mut set| set.insert(pin.to_string()))
            .unwrap_or(false);
        if !fresh {
            return true;
        }
        let (lane, inflight, pin) = (
            self.watch_sender(),
            self.cursor_reads.clone(),
            pin.to_string(),
        );
        let (toron_bin, project) = (self.toron_bin.clone(), self.project.clone());
        let now = self.now_unix();
        handle.spawn_blocking(move || {
            let (cursor_us, cursor_ids) = read_toron_cursor_via(&toron_bin, &project, &pin);
            if let Ok(mut set) = inflight.lock() {
                set.remove(&pin);
            }
            let _ = lane.blocking_send(BrainMsg::ToronCursor {
                pin,
                cursor_us,
                cursor_ids,
                read_at_secs: now,
            });
        });
        true
    }

    fn read_toron_cursor(&self, pin: &str) -> (Option<i64>, Vec<String>) {
        read_toron_cursor_via(&self.toron_bin, &self.project, pin)
    }

    /// Fetch-only slice of the old sweep arm (classify + prompt moved to
    /// tick via InboxRows — the bd-9hco pipe, unchanged semantics).
    /// F6: shared borrow (no mutation; enables future off-loop pipe).
    fn fetch_inbox(&self, pin: &str, since: &str) -> Vec<serde_json::Value> {
        let since = &since_after_pane_birth(since, newest_pane_birth_ms(&self.project, pin));
        if let Some(rows) = self.fetch_inbox_process(pin, since) {
            return rows;
        }
        self.fetch_inbox_cli(pin, since)
    }

    /// bd-gtj47: DETACH the fetch — the daemon's bd-1i8c lane already did.
    /// The sweep drives a fetch per pin per cycle; running the toron scan
    /// inline parked the brain for the whole scan (gate 9 measured ~5s
    /// spawns against a 1s ticker), so sweeps ran minutes behind and held
    /// wakes missed their windows. Rows come back as InboxFetched messages.
    /// With no async runtime (unit tests, CLI one-shots) the fetch stays
    /// inline, exactly as before.
    fn fetch_inbox_detached(
        &mut self,
        pins: Vec<(String, String)>,
    ) -> Vec<(String, Vec<serde_json::Value>)> {
        if pins.is_empty() {
            return Vec::new();
        }
        let Some(handle) = tokio::runtime::Handle::try_current().ok() else {
            return pins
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
            for (pin, since) in pins {
                let since = since_after_pane_birth(&since, newest_pane_birth_ms(&project, &pin));
                let rows = fetch_inbox_owned(&cfg, &toron_bin, &project, &workspace, &pin, &since);
                if tx.try_send(BrainMsg::InboxFetched { pin, rows }).is_err() {
                    break;
                }
            }
        });
        Vec::new()
    }
    fn scan_ack_sla(&mut self) -> Vec<String> {
        let Some(mb) = crate::mail::try_mailbox() else {
            return Vec::new();
        };
        match crate::backend::run_mail_off_runtime_sync(|| {
            crate::mail::block_on(mb.check_ack_sla_expired(&self.project, None))
        }) {
            Ok(emitted) if emitted.is_empty() => Vec::new(),
            Ok(emitted) => {
                doorbell::audit_append(
                    &config::state_dir(),
                    &self.workspace,
                    serde_json::json!({
                        "ts": chrono::Utc::now().to_rfc3339(),
                        "workspace": self.workspace,
                        "kind": "ack_sla_fired",
                        "count": emitted.len(),
                        "posts": emitted.iter().take(10).collect::<Vec<_>>(),
                    }),
                );
                emitted
            }
            Err(e) => {
                eprintln!("flywheel doorbell: ack-sla scan failed: {e:#}");
                Vec::new()
            }
        }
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
            merge_index(&mut self.model.doorbell.index, &rich_index);
            // bd-jxjbr (bd-cak3 port): keep runtime-added rows addressable.
            union_subscription_pins(
                &mut self.model.doorbell.index,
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
    fn fetch_inbox_process(&self, pin: &str, since: &str) -> Option<Vec<serde_json::Value>> {
        fetch_inbox_via_process(&self.cfg, &self.project, pin, since)
    }

    fn fetch_inbox_cli(&self, pin: &str, since: &str) -> Vec<serde_json::Value> {
        fetch_inbox_via_cli(&self.toron_bin, &self.project, &self.workspace, pin, since)
    }
}

/// bd-gtj47: the owned half of the inbox fetch (see
/// `RtHost::fetch_inbox_detached`). Same sources in the same order as the
/// tick path: the process mailbox first, the toron CLI fallback second.
fn fetch_inbox_owned(
    cfg: &Config,
    toron_bin: &str,
    project: &str,
    workspace: &str,
    pin: &str,
    since: &str,
) -> Vec<serde_json::Value> {
    if let Some(rows) = fetch_inbox_via_process(cfg, project, pin, since) {
        return rows;
    }
    fetch_inbox_via_cli(toron_bin, project, workspace, pin, since)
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
        Err(doorbell_rt::lease::LeaseDenied::Held(h))
            if crate::comms_send::enabled(cfg) && !doorbell_rt::lease::is_ringer(&h) =>
        {
            return Err(anyhow::anyhow!(
                "flywheel doorbell: no-text host holds {project}/{workspace} but serve never hosts and the inbox host cannot ring NIP-17 (head=0) — clear the leftover lease for {workspace} and retry; refusing to silently host nothing"
            ));
        }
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

/// One timer for the earliest pending events-ack deadline. The host publishes
/// the absolute deadline (from its injected clock); this task only converts
/// the remaining distance into a tokio sleep and sends the brain message.
fn arm_events_ack_deadline(
    tx: mpsc::Sender<BrainMsg>,
    slot: Arc<Mutex<Option<i64>>>,
    notify: Arc<tokio::sync::Notify>,
    clock: Arc<dyn crate::authority::Clock>,
) {
    tokio::spawn(async move {
        loop {
            let at = *slot.lock().expect("ack deadline slot");
            let Some(at) = at else {
                notify.notified().await;
                continue;
            };
            let now = clock.now_micros();
            if at <= now {
                *slot.lock().expect("ack deadline slot") = None;
                if tx
                    .send(BrainMsg::EventsAckDeadline { now_us: now as u64 })
                    .await
                    .is_err()
                {
                    return;
                }
                continue;
            }
            let sleep = tokio::time::sleep(std::time::Duration::from_micros((at - now) as u64));
            tokio::select! {
                _ = notify.notified() => {}
                _ = sleep => {
                    let now = clock.now_micros();
                    *slot.lock().expect("ack deadline slot") = None;
                    if tx
                        .send(BrainMsg::EventsAckDeadline { now_us: now as u64 })
                        .await
                        .is_err()
                    {
                        return;
                    }
                }
            }
        }
    });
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

    pub fn allow(hosts: &[&str]) -> EgressAllowlist {
        EgressAllowlist::new(hosts.iter().map(|h| h.to_string()))
    }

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
    arm_events_ack_deadline(
        tx.clone(),
        host.ack_deadline_slot(),
        host.ack_deadline_notify(),
        clock.clone(),
    );
    host.set_died_bell(std::sync::Arc::clone(&died_bell));
    // bd-0uzrq.17: plane statuses ride their own lane, polled by the brain
    // before mail, so a status cannot queue behind a mail-bound dispatch.
    host.set_status_tx(runner.status_sender());
    host.detach_cursor_reads();
    host.set_generation(generation.clone());
    let mut sinks = SinkManager::new(tx.clone());
    let mut _inbox_guard: Option<crate::inbox_host::InboxHost> = None;
    // The embedded host exists to TYPE. NoTextSink was the honest answer
    // while the plane could not inject; on rex it silently dropped every
    // wake (`injects=0 sheds=N`). The sink now types through the one
    // selected plane, resolving pin -> pane through the spawn registry.
    let sink_cfg = cfg.clone();
    let sink_project = project.to_string();
    let sink_workspace = workspace.to_string();
    sinks.add_sink_with_factory(
        "hc",
        Box::new(PlanePromptSink::new(cfg.clone(), project, workspace)),
        move || {
            Box::new(PlanePromptSink::new(
                sink_cfg.clone(),
                &sink_project,
                &sink_workspace,
            ))
        },
    );
    if crate::comms_send::enabled(&cfg) {
        _inbox_guard = Some(crate::inbox_host::InboxHost::spawn(
            crate::inbox_ports::FlywheelPorts::new(&cfg, project, workspace),
            crate::inbox_host::HostCfg::try_from_env()?,
        ));
    }
    // ADR-0041: ONE wake door. The comms envelope host rings while comms is
    // enabled; the NIP-17 mail wake is the door only when it is not, because
    // the one-turn peer handler stops when a pane finishes and a `done` pane
    // still needs a DM wake.
    let _mail_wake =
        crate::mail_wake::mail_wake_owns(crate::comms_send::enabled(&cfg)).then(|| {
            crate::mail_wake::MailWakeHost::spawn(
                cfg.clone(),
                project.to_string(),
                workspace.to_string(),
            )
        });
    // bd-jxjbr: serve webhook subscription rows (ported from the retired
    // doorbell-cli serve loop). A pane-less subscribed pin's digest batch
    // finally has a route: the row's own endpoint. Sits after the inbox and
    // mail wake arms so the entry sequence the proximity test pins
    // (typer, then inbox) is untouched.
    register_webhook_sinks(&mut sinks, project, workspace);
    let store = FileStore::new(config::state_dir());
    // bd-l5vb2: arm the opt-in toron events source alongside wake.sock.
    // bd-rrlo2: the pump arms from the SPAWN REGISTRY, which is keyed by
    // project — passing the workspace (session id) found no seats and left
    // the events path inert even after the token mint was fixed.
    spawn_events_pumps(&cfg, project, &tx);
    let watch_slot = host.wake_task.clone();
    let bus_fw = wake_forwarder(
        &host.watch_sender(),
        workspace,
        host.wake_counters.clone(),
        host.wake_resume.clone(),
    );
    let bus_armed = if arm_in_process_bus(&doorbell_rt::wake_sock::wake_sock_path()) {
        let (cfg_b, project_b, workspace_b, tx_b) = (
            cfg.clone(),
            project.to_string(),
            workspace.to_string(),
            tx.clone(),
        );
        let bus_bell = std::sync::Arc::clone(&died_bell);
        let inbox_hint = _inbox_guard.as_ref().map(|h| h.hint_sender());
        crate::backend::run_mail_off_runtime(move || {
            Ok(spawn_bus_watch(
                &cfg_b,
                &project_b,
                &workspace_b,
                tx_b,
                bus_fw,
                bus_bell,
                inbox_hint,
            ))
        })
        .await?
    } else {
        false
    };
    if !bus_armed {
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
    EVENTS_STOP.store(true, std::sync::atomic::Ordering::Relaxed);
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

/// The in-process bus only fans out events published by THIS process. A toron
/// daemon publishes mail in its own process and streams it through the wake
/// socket, so arming the bus while that socket exists would shadow the only
/// live source with a subscription that never sees a mail event.
fn arm_in_process_bus(wake_socket: &std::path::Path) -> bool {
    !wake_socket.exists()
}

/// In-process bus watch (zero fork): kinds mirror the CLI fallback filter.
fn spawn_bus_watch(
    cfg: &Config,
    project: &str,
    workspace: &str,
    tx: mpsc::Sender<BrainMsg>,
    fw: doorbell_rt::wake_brain::WatchForwarder,
    died_bell: std::sync::Arc<doorbell_rt::DiedBell>,
    inbox_hint: Option<std::sync::mpsc::SyncSender<crate::inbox_host::Input>>,
) -> bool {
    (|| -> Option<()> {
        let _mail = crate::mail::Mail::from_config(Some(&cfg.toron_mail_config()))
            .ok()
            .flatten()?;
        let mb = crate::mail::try_mailbox()?;
        let bus = crate::mail::block_on(async {
            Ok::<std::sync::Arc<dyn toron_core::bus::Bus>, anyhow::Error>(mb.bus().clone())
        })
        .ok()?;
        let filter = {
            use toron_core::bus::Filter;
            use toron_core::nostr::kinds::toron_kind;
            Filter::new()
                .kinds([
                    toron_kind(9),
                    toron_kind(14),
                    toron_kind(20001),
                    toron_kind(30013),
                    toron_kind(43001),
                    toron_kind(30031),
                    toron_kind(39002),
                ])
                .hashtag(project)
        };
        let mut sub = crate::mail::block_on(bus.subscribe_trusted(filter)).ok()?;
        let mut stamps =
            doorbell_rt::watchbeat::spawn_stamp_threads(config::state_dir(), workspace.to_string());
        std::thread::spawn(move || {
            loop {
                let ev_opt = crate::mail::block_on(sub.next());
                match ev_opt {
                    Some(toron_core::bus::SubscriptionEvent::Event(e)) => {
                        if let Some(h) = &inbox_hint {
                            let _ = h.try_send(crate::inbox_host::Input::Hint(String::new()));
                        }
                        let tags: Vec<Vec<String>> =
                            e.tags.iter().map(|t| t.clone().to_vec()).collect();
                        let v = serde_json::json!({
                            "kind": e.kind.as_u16(),
                            "id": e.id.to_hex(),
                            "pubkey": e.pubkey.to_hex(),
                            "content": e.content,
                            "tags": tags,
                            "created_at": e.created_at.as_secs(),
                        });
                        if let Ok(line) = serde_json::to_string(&v) {
                            if fw.forward(line).reached_brain() {
                                stamps.on_event();
                            } else {
                                stamps.stop();
                                doorbell_rt::msg::deliver_died(&tx, Some(&died_bell));
                                break;
                            }
                        }
                    }
                    Some(toron_core::bus::SubscriptionEvent::Eose) => continue,
                    Some(toron_core::bus::SubscriptionEvent::Closed(_)) | None => {
                        stamps.stop();
                        doorbell_rt::msg::deliver_died(&tx, Some(&died_bell));
                        break;
                    }
                }
            }
        });
        Some(())
    })()
    .is_some()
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
mod toron_cursor_parse_tests {
    //! bd-yc6jf: the cursor parse is total — any shape failure is None
    //! (fail-open: ring anyway), never a panic, never a wrong number.

    #[test]
    fn valid_cursor_parses_to_micros() {
        assert_eq!(
            super::parse_toron_cursor(
                br#"{"project":"flywheel","agent":"BlueRidge","cursor_us":1700000000000000}"#
            ),
            (Some(1_700_000_000_000_000), Vec::new())
        );
    }

    #[test]
    fn cursor_ids_parse_from_the_toron_answer() {
        assert_eq!(
            super::parse_toron_cursor(br#"{"cursor_us":42,"cursor_ids":["bbbb","aaaa"]}"#),
            (Some(42), vec!["bbbb".to_string(), "aaaa".to_string()])
        );
    }

    #[test]
    fn any_shape_failure_is_none() {
        for raw in [
            &b""[..],
            b"not json",
            br#"{"cursor_us": "a lot"}"#,
            br#"{"cursor_us": 1.5}"#,
            br#"{"other": 1}"#,
        ] {
            assert_eq!(
                super::parse_toron_cursor(raw),
                (None, Vec::new()),
                "fail-open"
            );
        }
    }
}

#[cfg(test)]
mod parity_tests {
    //! bd-ene2 Phase 3 parity gate: the same scripted [`BrainMsg`]log
    //! through `Brain` + embedded `RtHost` vs `Brain` + daemon `FileHost`
    //! yields byte-identical journals modulo `ts` (the bead verify).
    //!
    //! Parity surface (scripted below; divergences outside it are
    //! documented, not silent): idle/working statuses, heard presence,
    //! addressed channel/job/request-release rings, urgent breakthrough,
    //! queue/drain, role binds (classification-neutral), facts, inbox
    //! rows, sweep/ack beats. Excluded: multi-urgent replays (workspace
    //! presented ledger), ack-SLA publish (G1, no toron CLI verb),
    //! Receipt/Publish/Invoke inputs.
    use super::*;
    use doorbell_rt::{
        Brain, BrainConfig, BrainMsg, FileHost, FileHostConfig, MockSink, SinkManager,
    };

    fn strip_ts(v: &mut serde_json::Value) {
        match v {
            serde_json::Value::Object(m) => {
                m.remove("ts");
                for v in m.values_mut() {
                    strip_ts(v);
                }
            }
            serde_json::Value::Array(a) => {
                for v in a.iter_mut() {
                    strip_ts(v);
                }
            }
            _ => {}
        }
    }

    fn read_journal(dir: &std::path::Path, ws: &str) -> Vec<serde_json::Value> {
        let raw = std::fs::read_to_string(
            dir.join("journals")
                .join(format!("doorbell-journal-{ws}.jsonl")),
        )
        .unwrap_or_default();
        raw.lines()
            .filter_map(|l| {
                let mut v: serde_json::Value = serde_json::from_str(l).ok()?;
                strip_ts(&mut v);
                Some(v)
            })
            .collect()
    }

    fn watch(kind: u16, tags: serde_json::Value, id: &str, ts: u64) -> String {
        serde_json::json!({
            "kind": kind, "id": id, "pubkey": "ab",
            "tags": tags, "content": "hello", "created_at": ts
        })
        .to_string()
    }

    #[test]
    fn a_real_watch_line_through_the_fold_carries_and_claims_its_event_id() {
        let dir = tempfile::tempdir().expect("tempdir");
        let line = serde_json::json!({
            "kind": 9,
            "id": "bus-fold-42",
            "tags": [["p", "PinA"], ["toron-kind", "ack-sla-expired"], ["mid", "msg-fold-42"]],
            "content": "sealed"
        })
        .to_string();
        let mut model = crate::workspace::WorkspaceModel::default();
        model.doorbell.index.insert_pin("PinA".into(), None);
        model.roles.insert("captain".into(), "PinA".into());
        let (mut model, _) = crate::workspace::tick(
            &model,
            &crate::workspace::Msg::PlaneStatus {
                pin: "PinA".into(),
                status: "idle".into(),
                now_us: 1_700_000_000_000_000,
            },
        );
        model
            .presence
            .insert("PinA".into(), crate::workspace::Presence::from_str("idle"));
        let (_, cmds) = crate::workspace::tick(
            &model,
            &crate::workspace::Msg::WatchNdjson { line: line.clone() },
        );
        let effects = super::cmds_to_effects(cmds);
        let carried = effects.iter().find_map(|effect| match effect {
            Effect::Prompt { event_id, .. } => event_id.clone(),
            _ => None,
        });
        assert_eq!(
            carried.as_deref(),
            Some("bus-fold-42"),
            "the fold carries the bus id; effects={effects:?}"
        );
        // Native already claimed: the doorbell must stay silent for this event.
        assert!(crate::wake_rung::claim(dir.path(), "bus-fold-42"));
        let silent = super::claim_all_prompts(dir.path(), effects.clone());
        assert!(!silent.iter().any(|e| matches!(e, Effect::Prompt { .. })));
        // With a free marker, the same folded effects ring exactly once.
        let free = tempfile::tempdir().expect("tempdir");
        let rang = super::claim_all_prompts(free.path(), effects);
        assert_eq!(
            rang.iter()
                .filter(|e| matches!(e, Effect::Prompt { .. }))
                .count(),
            1,
            "one event -> one ring"
        );
    }

    /// Both hooks use the injected state dir, so a test can count markers
    /// and sweeps without touching the live directory.
    #[test]
    fn bd_y5dvc9_hooks_use_the_injected_state_dir() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (tx, _rx) = mpsc::channel(8);
        let host = RtHost::new(Config::default(), "claim-hooks", "claim-hooks", tx)
            .expect("host")
            .with_state_dir(dir.path().to_path_buf());

        assert!(
            host.claim_wake(Some("free-id")),
            "a free marker must allow the prompt"
        );
        assert!(crate::wake_rung::claim(dir.path(), "taken-id"));
        assert!(
            !host.claim_wake(Some("taken-id")),
            "a lost claim must yield no prompt"
        );
        assert!(
            host.claim_wake(None),
            "an id-less boot drain keeps today's pass-through"
        );
        assert!(
            dir.path().join("wake-rung").join("free-id.rung").exists(),
            "a won claim writes its marker into the injected dir"
        );

        let stale = dir.path().join("wake-rung").join("stale.rung");
        std::fs::create_dir_all(stale.parent().expect("parent")).expect("dir");
        let file = std::fs::File::create(&stale).expect("stale marker");
        let old = 1_700_000_000u64;
        file.set_modified(std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(old))
            .expect("stale mtime");
        let removed = host.sweep_wake_rungs(old + crate::wake_rung::WAKE_RUNG_TTL_SECS + 10);
        assert_eq!(removed, 1, "the sweep must use the injected dir once");
        assert!(!stale.exists());
    }

    /// The sweep hook is driven from the brain's Sweep arm, not from
    /// RtHost::tick, and still bounds the claim store once per sweep.
    #[tokio::test]
    async fn bd_y5dvc9_sweep_hook_runs_from_on_sweep() {
        let state = tempfile::tempdir().expect("tempdir");
        let stale = state.path().join("wake-rung").join("stale.rung");
        std::fs::create_dir_all(stale.parent().expect("parent")).expect("dir");
        let file = std::fs::File::create(&stale).expect("stale marker");
        let old = 1_700_000_000u64;
        file.set_modified(std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(old))
            .expect("stale mtime");

        let (tx, rx) = mpsc::channel(8);
        let host = RtHost::new(Config::default(), "sweep-hook", "sweep-hook", tx.clone())
            .expect("host")
            .with_state_dir(state.path().to_path_buf());
        let (sink, _sent) = MockSink::new();
        let mut sinks = SinkManager::new(tx.clone());
        sinks.add_sink("hc", Box::new(sink));
        let journal = tempfile::tempdir().expect("journal dir");
        let brain = Brain::new(
            BrainConfig::new("sweep-hook"),
            host,
            FileStore::new(journal.path()),
            sinks,
        );
        let run = tokio::spawn(brain.run(rx));
        tx.send(BrainMsg::Sweep {
            now: old + crate::wake_rung::WAKE_RUNG_TTL_SECS + 10,
        })
        .await
        .unwrap();
        tx.send(BrainMsg::Shutdown).await.unwrap();
        let _ = tokio::time::timeout(std::time::Duration::from_secs(2), run).await;
        assert!(!stale.exists(), "on_sweep must bound the claim store");
    }

    #[test]
    fn an_interleaved_b_watch_does_not_restamp_deferred_a() {
        // bd-ofa1s review: a wake deferred while the seat works must keep ITS
        // id even when another event's Watch arrives before the drain.
        let watch = |id: &str| {
            serde_json::json!({
                "kind": 9, "id": id,
                "tags": [["p", "PinA"], ["toron-kind", "mail-delivered"], ["mid", format!("m-{id}")]],
                "content": "sealed"
            })
            .to_string()
        };
        let mut model = crate::workspace::WorkspaceModel::default();
        model.doorbell.index.insert_pin("PinA".into(), None);
        model
            .doorbell
            .statuses
            .insert("PinA".into(), "working".into());
        model.presence.insert(
            "PinA".into(),
            crate::workspace::Presence::from_str("working"),
        );
        // A is deferred while PinA works.
        let (model, _) = crate::workspace::tick(
            &model,
            &crate::workspace::Msg::WatchNdjson {
                line: watch("evt-A"),
            },
        );
        // B's Watch arrives while A is still queued.
        let (model, _) = crate::workspace::tick(
            &model,
            &crate::workspace::Msg::WatchNdjson {
                line: watch("evt-B"),
            },
        );
        assert!(
            model
                .doorbell
                .queues
                .get("PinA")
                .map(|q| q.iter().any(|w| w.event_id.as_deref() == Some("evt-A")))
                .unwrap_or(false),
            "A keeps its own id in the queue after B arrived"
        );
        // Seat goes idle: the deferred A drains with A's id, never B's.
        let (_, cmds) = crate::workspace::tick(
            &model,
            &crate::workspace::Msg::PlaneStatus {
                pin: "PinA".into(),
                status: "idle".into(),
                now_us: 1_700_000_000_000_000,
            },
        );
        let ids: Vec<Option<String>> = super::cmds_to_effects(cmds)
            .into_iter()
            .filter_map(|e| match e {
                Effect::Prompt { event_id, .. } => Some(event_id),
                _ => None,
            })
            .collect();
        assert_eq!(
            ids,
            vec![Some("evt-A".into())],
            "A drains with A's id: {ids:?}"
        );
        // B's own Watch at idle rings with B's id.
        let (_, cmds) = crate::workspace::tick(
            &model,
            &crate::workspace::Msg::WatchNdjson {
                line: watch("evt-B"),
            },
        );
        let ids: Vec<Option<String>> = super::cmds_to_effects(cmds)
            .into_iter()
            .filter_map(|e| match e {
                Effect::Prompt { event_id, .. } => Some(event_id),
                _ => None,
            })
            .collect();
        // B folded into the same queue class; the invariant is that A's ring
        // kept A's id and was never restamped with B's.
        assert!(ids.iter().all(|id| id.as_deref() != Some("evt-B")));
    }

    #[test]
    fn a_deferred_ring_carries_the_id_through_the_queue_drain_and_claims() {
        // bd-ofa1s: a wake deferred while the seat is working must carry its
        // event id through the in-memory queue to the drain at idle, so the
        // claim gate sees it (free marker rings once; taken marker stays quiet).
        let line = serde_json::json!({
            "kind": 9,
            "id": "evt-def-claim",
            "tags": [["p", "PinA"], ["toron-kind", "mail-delivered"], ["mid", "msg-def"]],
            "content": "sealed"
        })
        .to_string();
        let mut model = crate::workspace::WorkspaceModel::default();
        model.doorbell.index.insert_pin("PinA".into(), None);
        model
            .doorbell
            .statuses
            .insert("PinA".into(), "working".into());
        model.presence.insert(
            "PinA".into(),
            crate::workspace::Presence::from_str("working"),
        );
        // Working seat: the wake is held in the queue with its typed id.
        let (mut model, _) = crate::workspace::tick(
            &model,
            &crate::workspace::Msg::WatchNdjson { line: line.clone() },
        );
        let held = model
            .doorbell
            .queues
            .get("PinA")
            .expect("the working seat holds the wake");
        assert!(
            held.iter()
                .any(|w| w.event_id.as_deref() == Some("evt-def-claim")),
            "the typed id rides in the queue entry: {held:?}"
        );
        // Idle: the queued wake drains into a Prompt carrying the same id.
        model
            .presence
            .insert("PinA".into(), crate::workspace::Presence::from_str("idle"));
        let (_, cmds) = crate::workspace::tick(
            &model,
            &crate::workspace::Msg::PlaneStatus {
                pin: "PinA".into(),
                status: "idle".into(),
                now_us: 1_700_000_000_000_000,
            },
        );
        let effects = super::cmds_to_effects(cmds);
        let carried = effects.iter().find_map(|e| match e {
            Effect::Prompt { event_id, .. } => event_id.clone(),
            _ => None,
        });
        assert_eq!(
            carried.as_deref(),
            Some("evt-def-claim"),
            "the drain carries the typed id: {effects:?}"
        );
        let free = tempfile::tempdir().expect("tempdir");
        let rang = super::claim_all_prompts(free.path(), effects.clone());
        assert_eq!(
            rang.iter()
                .filter(|e| matches!(e, Effect::Prompt { .. }))
                .count(),
            1,
            "a free marker rings exactly once"
        );
        let taken = tempfile::tempdir().expect("tempdir");
        assert!(crate::wake_rung::claim(taken.path(), "evt-def-claim"));
        let silent = super::claim_all_prompts(taken.path(), effects);
        assert!(
            !silent.iter().any(|e| matches!(e, Effect::Prompt { .. })),
            "a marker the native path already claimed stays silent"
        );
    }

    #[test]
    fn a_watch_line_without_a_prompt_leaves_the_claim_free() {
        let dir = tempfile::tempdir().expect("tempdir");
        let line =
            doorbell_core::doorbell_line(doorbell_core::EventClass::PlanePMail, "toron next");
        let effects = vec![Effect::FetchInbox];
        let kept = super::claim_and_gate(dir.path(), &line, effects);
        assert!(!kept.iter().any(|e| matches!(e, Effect::Prompt { .. })));
        assert!(
            crate::wake_rung::claim(dir.path(), "evt-gated"),
            "a deferred/gated line must not spend the marker"
        );
    }

    #[test]
    fn a_deferred_wake_claims_when_it_rings_and_is_silent_if_native_won() {
        let dir = tempfile::tempdir().expect("tempdir");
        let line =
            doorbell_core::doorbell_line(doorbell_core::EventClass::PlanePMail, "toron next");
        let effects = vec![Effect::Prompt {
            // bd-ofa1s: typed id, never parsed from the plain-language line.
            event_id: Some("evt-deferred".into()),
            pin: "ScarletCove".into(),
            line: line.clone(),
        }];
        // The native path claimed first: the deferred ring must stay silent.
        assert!(crate::wake_rung::claim(dir.path(), "evt-deferred"));
        let kept = super::claim_and_gate(dir.path(), &line, effects.clone());
        assert!(!kept.iter().any(|e| matches!(e, Effect::Prompt { .. })));
        // With the marker free, the same deferred ring wins and emits Prompt.
        let other = tempfile::tempdir().expect("tempdir");
        let won = super::claim_and_gate(other.path(), &line, effects);
        assert!(won.iter().any(|e| matches!(e, Effect::Prompt { .. })));
    }

    #[test]
    fn a_lost_claim_emits_no_prompt() {
        let effects = vec![
            Effect::Prompt {
                event_id: None,
                pin: "ScarletCove".into(),
                line: "wake".into(),
            },
            Effect::FetchInbox,
        ];
        let kept = super::gate_prompt_on_claim(false, effects.clone());
        assert!(!kept.iter().any(|e| matches!(e, Effect::Prompt { .. })));
        assert!(kept.iter().any(|e| matches!(e, Effect::FetchInbox)));
        let won = super::gate_prompt_on_claim(true, effects);
        assert_eq!(won.len(), 2, "a won claim keeps the Prompt");
    }

    #[test]
    fn registry_key_mirrors_state_key() {
        for proj in ["proj", "/tmp/x/proj", "a/b/c"] {
            assert_eq!(
                doorbell_rt::registry_key(proj),
                crate::state::state_key(proj),
                "key mirror for {proj:?}"
            );
        }
    }
    #[test]
    fn embedded_vs_daemon_journal_parity() {
        let _home = crate::config::test_state_home();
        let toron_dir = std::env::temp_dir().join(format!("parity-toron-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&toron_dir);
        std::fs::create_dir_all(&toron_dir).unwrap();
        // SAFETY: under ENV_LOCK via _home; restored below.
        let prev_toron_data = std::env::var_os("TORON_DATA_DIR");
        let prev_mcp_data_dir = std::env::var_os("TORON_MCP_DATA_DIR");
        unsafe {
            std::env::set_var("TORON_DATA_DIR", &toron_dir);
            std::env::remove_var("TORON_MCP_DATA_DIR");
        }
        let proj_dir = std::env::temp_dir().join(format!("parity-proj-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&proj_dir);
        std::fs::create_dir_all(&proj_dir).unwrap();
        let project = proj_dir.to_string_lossy().into_owned();
        let ws = "pw";
        let key = crate::state::spawn_registry_key(&project);
        let role_key = crate::state::state_key(&project);
        let now = 1_700_000_000u64;
        std::fs::write(
            toron_dir.join("presence.jsonl"),
            format!(
                "{}\n{}\n",
                serde_json::json!({"name": "PinA", "state": "idle", "ts": now}),
                serde_json::json!({"name": "PinB", "state": "idle", "ts": now}),
            ),
        )
        .unwrap();

        fn write_fixture(state: &std::path::Path, key: &str, role_key: &str) {
            let agents = state.join("agents");
            std::fs::create_dir_all(&agents).unwrap();
            std::fs::write(
                agents.join(format!("{key}.json")),
                serde_json::json!([
                    {"pane_id": "pane-a", "name": "hc-a", "mail_identity": "PinA"},
                    {"pane_id": "pane-b", "name": "hc-b", "mail_identity": "PinB"}
                ])
                .to_string(),
            )
            .unwrap();
            let roles = state.join("roles");
            let facts = state.join("facts");
            std::fs::create_dir_all(&roles).unwrap();
            std::fs::create_dir_all(&facts).unwrap();
            std::fs::write(
                roles.join(format!("{role_key}-pending.jsonl")),
                "{\"role\":\"coder\",\"pin\":\"PinA\"}\n",
            )
            .unwrap();
            std::fs::write(
                facts.join(format!("{role_key}-pending.jsonl")),
                "\"deploy\"\n",
            )
            .unwrap();
        }

        // SAFETY: under ENV_LOCK; the guard restores nothing — XDG is
        fn set_xdg(state: &std::path::Path) {
            unsafe {
                std::env::set_var("XDG_STATE_HOME", state);
            }
        }

        let inbox_row =
            |ts: &str| serde_json::json!({"importance": "urgent", "created_ts": ts, "tags": []});
        let mk_script = || {
            vec![
                BrainMsg::PlaneStatus {
                    pin: "PinA".into(),
                    status: "idle".into(),
                    now_us: 1_700_000_000_000_000,
                },
                BrainMsg::PlaneStatus {
                    pin: "PinB".into(),
                    status: "working".into(),
                    now_us: 1_700_000_000_000_000,
                },
                BrainMsg::Presence {
                    pin: "PinA".into(),
                    state: "idle".into(),
                },
                BrainMsg::Presence {
                    pin: "PinB".into(),
                    state: "idle".into(),
                },
                BrainMsg::Watch(watch(9, serde_json::json!([["p", "PinA"]]), "e1", 1)),
                BrainMsg::Watch(watch(9, serde_json::json!([["p", "PinB"]]), "e2", 2)),
                BrainMsg::Watch(watch(
                    43001,
                    serde_json::json!([["assignee", "PinA"]]),
                    "e3",
                    3,
                )),
                BrainMsg::PlaneStatus {
                    pin: "PinB".into(),
                    status: "idle".into(),
                    now_us: 1_700_000_000_000_000,
                },
                BrainMsg::InboxFetched {
                    pin: "PinA".into(),
                    rows: vec![inbox_row("2026-09-10T08:00:01Z")],
                },
                BrainMsg::RoleBound {
                    role: "coder".into(),
                    pin: "PinA".into(),
                },
                BrainMsg::Fact {
                    summary: "deploy".into(),
                },
                BrainMsg::Sweep { now: 1_700_000_000 },
                BrainMsg::Presence {
                    pin: "PinA".into(),
                    state: "working".into(),
                },
                BrainMsg::PlaneStatus {
                    pin: "PinA".into(),
                    status: "working".into(),
                    now_us: 1_700_000_000_000_000,
                },
                BrainMsg::Watch(watch(9, serde_json::json!([["p", "PinA"]]), "e4", 4)),
                BrainMsg::Watch(watch(
                    14,
                    serde_json::json!([["p", "PinA"], ["toron-kind", "request-release"]]),
                    "e5",
                    5,
                )),
                BrainMsg::PlaneStatus {
                    pin: "PinA".into(),
                    status: "idle".into(),
                    now_us: 1_700_000_000_000_000,
                },
            ]
        };

        async fn run_script<H: doorbell_rt::Host + Send + 'static>(
            brain: Brain<H>,
            tx: tokio::sync::mpsc::Sender<BrainMsg>,
            rx: tokio::sync::mpsc::Receiver<BrainMsg>,
            script: Vec<BrainMsg>,
        ) -> doorbell_rt::RunReport {
            let handle = tokio::spawn(async move { brain.run(rx).await });
            for msg in script {
                tx.send(msg).await.unwrap();
            }
            tx.send(BrainMsg::Shutdown).await.unwrap();
            drop(tx);
            handle.await.unwrap()
        }

        fn remote_cfg() -> crate::config::Config {
            crate::config::Config {
                mail: Some(crate::config::MailSections {
                    toron: Some(crate::config::MailServerConfig {
                        url: Some("http://127.0.0.1:9/mcp".into()),
                        token: None,
                    }),
                }),
                ..Default::default()
            }
        }

        let state_a = std::env::temp_dir().join(format!("parity-state-a-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&state_a);
        set_xdg(&state_a);
        write_fixture(&state_a, &key, &role_key);
        let dir_a = std::env::temp_dir().join(format!("parity-a-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir_a);
        let (tx_a, rx_a) = tokio::sync::mpsc::channel(doorbell_rt::BRAIN_CAP);
        // bd-ob3hd: parity needs the same toron stub and the same frozen
        // clock on both hosts. The real `toron inbox cursor` answers 0 for
        // a fresh reader while the `true` stub yields no cursor (null),
        // and wall-clock `read_at_secs` drifts between the two runs.
        let rt_host = RtHost::new(remote_cfg(), &project, ws, tx_a.clone())
            .expect("rthost builds in sandbox")
            .with_toron_bin("true")
            .with_clock(fixed_clock());
        {
            use doorbell_rt::Host;
            let mut rt =
                RtHost::new(remote_cfg(), &project, ws, tx_a.clone()).expect("throwaway rthost");
            let mut fh = FileHost::new(FileHostConfig::new(
                crate::config::state_dir(),
                project.clone(),
                ws.to_string(),
            ));
            let a = rt.tick(&BrainMsg::AckSlaTick { now: 1_700_000_000 });
            let b = fh.tick(&BrainMsg::AckSlaTick { now: 1_700_000_000 });
            assert_eq!(format!("{a:?}"), format!("{b:?}"), "acksla tick parity");
        }
        let rt = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap();
        let rep_a = rt.block_on(async {
            let mut sinks_a = SinkManager::new(tx_a.clone());
            sinks_a.add_sink("hc", Box::new(MockSink::new().0));
            let brain_a = Brain::new(
                BrainConfig::new(ws),
                rt_host,
                doorbell_rt::FileStore::new(&dir_a),
                sinks_a,
            );
            run_script(brain_a, tx_a, rx_a, mk_script()).await
        });
        drop(rt);

        let state_b = std::env::temp_dir().join(format!("parity-state-b-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&state_b);
        set_xdg(&state_b);
        write_fixture(&state_b, &key, &role_key);
        let dir_b = std::env::temp_dir().join(format!("parity-b-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir_b);
        let (tx_b, rx_b) = tokio::sync::mpsc::channel(doorbell_rt::BRAIN_CAP);
        let mut fcfg = FileHostConfig::new(crate::config::state_dir(), project, ws.to_string());
        fcfg.toron_bin = "true".into();
        fcfg.plane_bin = "true".into();
        let file_host = FileHost::new(fcfg)
            .with_now_unix(1_700_000_000)
            .with_tx(tx_b.clone());
        let rt = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap();
        let rep_b = rt.block_on(async {
            let mut sinks_b = SinkManager::new(tx_b.clone());
            sinks_b.add_sink("hc", Box::new(MockSink::new().0));
            let brain_b = Brain::new(
                BrainConfig::new(ws),
                file_host,
                doorbell_rt::FileStore::new(&dir_b),
                sinks_b,
            );
            run_script(brain_b, tx_b, rx_b, mk_script()).await
        });
        drop(rt);

        assert_eq!(rep_a.stats.injects, rep_b.stats.injects, "injects");
        assert_eq!(rep_a.stats.sheds, rep_b.stats.sheds, "sheds");
        assert_eq!(rep_a.stats.degraded, rep_b.stats.degraded, "degraded");
        assert_eq!(
            rep_a.stats.digest_batches, rep_b.stats.digest_batches,
            "digests"
        );
        let a = read_journal(&dir_a, ws);
        let b = read_journal(&dir_b, ws);
        assert_eq!(a.len(), b.len(), "journal row counts differ");
        for (i, (ra, rb)) in a.iter().zip(b.iter()).enumerate() {
            assert_eq!(ra, rb, "journal row {i} differs:\n{ra:?}\n{rb:?}");
        }
        unsafe {
            match prev_toron_data {
                Some(v) => std::env::set_var("TORON_DATA_DIR", v),
                None => std::env::remove_var("TORON_DATA_DIR"),
            }
            match prev_mcp_data_dir {
                Some(v) => std::env::set_var("TORON_MCP_DATA_DIR", v),
                None => std::env::remove_var("TORON_MCP_DATA_DIR"),
            }
        }
        let _ = std::fs::remove_dir_all(&dir_a);
        let _ = std::fs::remove_dir_all(&dir_b);
        let _ = std::fs::remove_dir_all(&state_a);
        let _ = std::fs::remove_dir_all(&state_b);
        let _ = std::fs::remove_dir_all(&toron_dir);
        let _ = std::fs::remove_dir_all(&proj_dir);
    }

    /// bd-lxwg6 S7: one observe fork line per episode across restarts. The
    /// first brain pages the captain and persists the dedup set; a second
    /// brain over the same store dir (the daemon restart) replays the same
    /// inbox fork and must stay silent.
    #[tokio::test]
    async fn observe_once_across_restart() {
        struct ForkHost;
        impl Host for ForkHost {
            fn tick(&mut self, _msg: &BrainMsg) -> Vec<doorbell_rt::Effect> {
                Vec::new()
            }
            fn now_unix(&self) -> u64 {
                1_700_000_000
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
        async fn run_once(dir: &std::path::Path, ws: &str) -> Vec<String> {
            let (tx, rx) = tokio::sync::mpsc::channel(doorbell_rt::BRAIN_CAP);
            let mut sinks = SinkManager::new(tx.clone());
            let (sink, sent) = MockSink::new();
            sinks.add_sink("hc", Box::new(sink));
            let brain = Brain::new(
                BrainConfig::new(ws),
                ForkHost,
                FileStore::new(dir.to_path_buf()),
                sinks,
            );
            let handle = tokio::spawn(async move { brain.run(rx).await });
            tx.send(BrainMsg::InboxFetched {
                pin: "CyanCove".into(),
                rows: vec![
                    serde_json::json!({"subject": "[fork] bd-once: fix here or hand over?"}),
                ],
            })
            .await
            .unwrap();
            tx.send(BrainMsg::Sweep { now: 1_700_000_010 })
                .await
                .unwrap();
            tokio::time::timeout(std::time::Duration::from_secs(5), async {
                loop {
                    if !sent.lock().unwrap_or_else(|e| e.into_inner()).is_empty() {
                        return;
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
                }
            })
            .await
            .ok();
            tx.send(BrainMsg::Shutdown).await.unwrap();
            drop(tx);
            handle.await.unwrap();
            sent.lock()
                .unwrap_or_else(|e| e.into_inner())
                .iter()
                .map(|(pin, line)| format!("{pin}|{line}"))
                .collect()
        }
        let dir = std::env::temp_dir().join(format!("observe-once-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let ws = "observe-once";
        let first = run_once(&dir, ws).await;
        let journal =
            std::fs::read_to_string(dir.join(format!("journals/doorbell-journal-{ws}.jsonl")))
                .unwrap_or_default();
        let escalates = journal.lines().filter(|l| l.contains("escalate")).count();
        assert_eq!(
            first.len(),
            1,
            "the fork pages once: {first:?}\njournal:\n{journal}"
        );
        assert!(escalates >= 1, "the escalate row is journaled: {journal:?}");
        assert!(
            first[0].starts_with("SlateHarbor|[observe] fork bd-once:"),
            "{first:?}"
        );
        let escalated = std::fs::read_to_string(dir.join(format!("doorbell/{ws}.escalated.json")))
            .unwrap_or_default();
        assert!(
            escalated.contains("bd-once"),
            "the persisted set names the episode: {escalated}"
        );
        let second = run_once(&dir, ws).await;
        assert!(
            second.is_empty(),
            "the restarted brain must not re-page an open episode: {second:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn died_tick_parity() {
        let mut core = doorbell_rt::CoreReducer::default();
        let fx = core.tick_effects(&BrainMsg::Died);
        assert!(
            fx.iter()
                .any(|e| matches!(e, doorbell_rt::Effect::RestartWatch))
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
    fn a_program_status_changed_event_flips_status_without_a_poll_and_gates_blocked_typing() {
        let line = r#"{"type":"session_event","payload":{"event":{"type":"program_status_changed","payload":{"block_id":"block:seat","label":"BoldCliff","record":{"state":"blocked","kind":"permission","id":"opencode-1"}}}}}"#;
        let ev = toron_plane::backend::rex_cli::rex_map::event_from_line(line);
        let mut panes = HashMap::new();
        panes.insert("block:seat".to_string(), "BoldCliff".to_string());
        let msg = RtHost::program_status_to_brain(&ev, &panes, &fixed_clock())
            .expect("mapped push event");
        match &msg {
            BrainMsg::PlaneStatus { pin, status, .. } => {
                assert_eq!(pin, "BoldCliff");
                assert_eq!(status, "blocked");
            }
            other => panic!("expected a typed status, got {other:?}"),
        }
        // The blocked status gates typing: the fold emits no Prompt for an
        // urgent wake while the seat is blocked.
        let mut model = crate::workspace::WorkspaceModel::default();
        model.doorbell.index.insert_pin("BoldCliff".into(), None);
        model
            .doorbell
            .statuses
            .insert("BoldCliff".into(), "blocked".into());
        let (_, cmds) = crate::workspace::tick(
            &model,
            &crate::workspace::Msg::PlaneStatus {
                pin: "BoldCliff".into(),
                status: "blocked".into(),
                now_us: 1_700_000_000_000_000,
            },
        );
        assert!(
            !cmds
                .iter()
                .any(|c| matches!(c, crate::workspace::Cmd::Prompt { .. })),
            "blocked+kind from the push event must gate typing"
        );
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

    #[test]
    fn idle_maps_to_an_injectable_plane_status() {
        let agents = vec![row("pane-idle", AgentStatus::Idle)];
        let (updates, unmapped) = RtHost::presence_updates_for(&agents, &pin_map(), &fixed_clock());
        assert!(unmapped.is_empty(), "mapped pins never audit: {unmapped:?}");
        assert_eq!(updates.len(), 1, "one row in, one PlaneStatus out");
        match &updates[0] {
            BrainMsg::PlaneStatus { pin, status, .. } => {
                assert_eq!(pin, "PinA");
                assert_eq!(status, "idle");
                assert!(
                    doorbell_core::should_inject(status),
                    "idle must be injectable or the wake queues forever: {status}"
                );
            }
            other => panic!("expected PlaneStatus, got {other:?}"),
        }
    }

    #[test]
    fn working_maps_to_a_queued_not_dropped_status() {
        let agents = vec![row("pane-working", AgentStatus::Working)];
        let (updates, unmapped) = RtHost::presence_updates_for(&agents, &pin_map(), &fixed_clock());
        assert!(unmapped.is_empty());
        match &updates[0] {
            BrainMsg::PlaneStatus { pin, status, .. } => {
                assert_eq!(pin, "PinB");
                assert_eq!(status, "working");
                assert!(
                    !doorbell_core::should_inject(status),
                    "working queues; it must not read as idle: {status}"
                );
            }
            other => panic!("expected PlaneStatus, got {other:?}"),
        }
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

    /// bd-0uzrq.17: the poll used to forward every pin every cycle, so a
    /// bounded brain channel carried a backlog of stale statuses — an idle pane
    /// was rung as `working` for minutes and its deferred wake never drained
    /// (live 14:49-14:52Z). Transitions only: the first answer, the idle flip,
    /// and nothing in between. The drain on that one idle flip is fenced by
    /// `a_busy_crew_prompt_rings_once_at_the_next_prompt`.
    #[test]
    fn only_a_status_change_reaches_the_brain() {
        let mut last = HashMap::new();
        let status = |st: AgentStatus| {
            RtHost::presence_updates_for(&[row("pane-idle", st)], &pin_map(), &fixed_clock()).0
        };

        let first = RtHost::changed_statuses(&mut last, status(AgentStatus::Working));
        assert_eq!(first.len(), 1, "the first answer is news: {first:?}");

        for _ in 0..3 {
            let repeat = RtHost::changed_statuses(&mut last, status(AgentStatus::Working));
            assert!(
                repeat.is_empty(),
                "a repeated working row is a stale row: {repeat:?}"
            );
        }

        let idle = RtHost::changed_statuses(&mut last, status(AgentStatus::Idle));
        assert_eq!(idle.len(), 1, "the idle flip must reach the fold: {idle:?}");
        match &idle[0] {
            BrainMsg::PlaneStatus { pin, status, .. } => {
                assert_eq!(pin, "PinA");
                assert_eq!(status, "idle");
                assert!(
                    doorbell_core::should_inject(status),
                    "an idle transition that is not injectable never drains the queue"
                );
            }
            other => panic!("expected PlaneStatus, got {other:?}"),
        }
        assert!(
            RtHost::changed_statuses(&mut last, status(AgentStatus::Idle)).is_empty(),
            "the idle itself does not repeat either"
        );

        // …and that ONE idle transition is what drains a wake queued while the
        // pane was working. The producer and the reducer are judged together:
        // a dedup that swallows the idle leaves the queue parked (bd-0uzrq.17).
        let mut model = crate::workspace::WorkspaceModel::default();
        model.doorbell.index.insert_pin("PinA".into(), None);
        model
            .doorbell
            .statuses
            .insert("PinA".into(), "working".into());
        let line = r#"{"kind":9,"id":"ev-17","tags":[["p","PinA"],["toron-kind","mail-delivered"],["mid","msg-17"]],"content":"sealed"}"#;
        let (queued, qcmds) = crate::workspace::tick(
            &model,
            &crate::workspace::Msg::WatchNdjson {
                line: line.to_string(),
            },
        );
        assert!(
            !qcmds
                .iter()
                .any(|c| matches!(c, crate::workspace::Cmd::Prompt { .. })),
            "a working pane queues, never prompts: {qcmds:?}"
        );
        let BrainMsg::PlaneStatus { pin, status, .. } = &idle[0] else {
            unreachable!()
        };
        let (_, drained) = crate::workspace::tick(
            &queued,
            &crate::workspace::Msg::PlaneStatus {
                pin: pin.clone(),
                status: status.clone(),
                now_us: 1_700_000_000_000_000,
            },
        );
        assert!(
            drained
                .iter()
                .any(|c| matches!(c, crate::workspace::Cmd::Prompt { pin, .. } if pin == "PinA")),
            "the one idle transition drains the queued wake: {drained:?}"
        );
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
    /// bd-inbox-only-dead-path-0dt46: the inbox-only path is gone. Serve
    /// never hosts, and an inbox host beside a no-text daemon cannot ring
    /// NIP-17 (head=0) — running one anyway hosts nothing, silently. The
    /// no-text case refuses LOUD; a stale no-text lease folds into the full
    /// loop (acquire succeeds), which owns the timer sweep.
    #[test]
    fn no_text_holder_refuses_loud_instead_of_hosting_nothing() {
        let src = include_str!("doorbell_host.rs");
        let needle = ["fn run", "_inbox_only("].concat();
        assert!(
            !src.contains(&needle),
            "the unrunnable inbox-only path must not exist"
        );
        let a = src.find("pub fn run_embedded(").unwrap();
        let head = &src[a..a + 2500];
        assert!(
            head.contains("is_ringer(&h)"),
            "the no-text case is still distinguished from a live ringer"
        );
        assert!(
            head.contains("serve never hosts") && head.contains("leftover"),
            "the no-text refuse must name the cause and the remedy"
        );
        assert!(
            head.contains("embedded refuse double-run"),
            "other live leases still refuse"
        );
        let b = src.find("fn run_embedded_async(").unwrap();
        let tail = &src[b..(b + 15000).min(src.len())];
        assert!(
            tail.contains("spawn_sweep"),
            "the timer sweep stays with the full loop"
        );
    }

    /// The embedded host must TYPE (wave17-b): a no-text sink silently shed
    /// every wake (`injects=0 sheds=N`) while the pane was woken by nothing.
    /// The registered sink resolves pin -> pane and prompts the one plane.
    #[test]
    fn the_embedded_host_registers_the_plane_typer_and_starts_the_inbox_host() {
        let src = include_str!("doorbell_host.rs");
        let a = src.find("fn run_embedded_async(").unwrap();
        let tail = &src[a..a + 2500];
        assert!(
            tail.contains("PlanePromptSink::new("),
            "the embedded host must register the plane typer, not a no-text sink"
        );
        assert!(tail.contains("InboxHost::spawn("));
    }

    /// bd-3v182: the registry is per-project, so a test pin can resolve to a
    /// live pane from another session (AmberProbe -> SteadyHarbor's pane).
    /// The sink must refuse panes outside its own workspace session.
    #[test]
    fn the_plane_typer_refuses_panes_outside_its_session() {
        let src = include_str!("doorbell_host.rs");
        // rfind: the search string itself appears in this test body, so a
        // forward find would match here and make the guard vacuous (bd-9w95).
        let b = src
            .rfind("impl doorbell_rt::PromptSink for PlanePromptSink")
            .unwrap();
        let tail = &src[b..b + 3000];
        assert!(tail.contains("fn send("), "guard must cover send()");
        assert!(
            tail.contains("route_pin_to_pane("),
            "PlanePromptSink::send must filter registry panes by workspace session"
        );
    }

    fn row(pane: &str, pin: &str) -> crate::state::SpawnEntry {
        crate::state::SpawnEntry::with_mail_identity(pane, format!("seat-{pin}"), pin)
    }

    /// The live respawn finding: a pane split three minutes after its
    /// session has a different UUIDv7 time prefix, so the id compare called
    /// it foreign and every wake for the respawned pin was shed as
    /// "delivered nowhere". The plane's own session list routes it.
    #[test]
    fn a_late_pane_in_this_session_is_routable() {
        let ws = "session:01a26cef-3630-7e30-9851-1df3666784e2";
        let pane = "block:01a26cf2-64c1-7df0-80a6-cc8f1dcc6376";
        let reg = vec![row(pane, "RusticShore")];
        let live = vec![(pane.to_string(), ws.to_string())];
        assert_eq!(
            super::route_pin_to_pane(&reg, "RusticShore", ws, Some(&live)),
            Some(pane.to_string())
        );
    }

    /// bd-3v182 still holds with the live list: a pane the plane places in
    /// another session is never typed into, whatever its id prefix says.
    #[test]
    fn a_pane_in_another_session_stays_undelivered() {
        let ws = "session:01a23ffd-278b-754f-ba86-6c399f0c90cf";
        let pane = "block:01a23ffd-ccc3-7860-b76d-8136b11eac04";
        let reg = vec![row(pane, "AmberProbe")];
        let live = vec![(
            pane.to_string(),
            "session:01a20fdb-0000-7000-8000-000000000000".to_string(),
        )];
        assert_eq!(
            super::route_pin_to_pane(&reg, "AmberProbe", ws, Some(&live)),
            None
        );
        // A pane the plane no longer lists is gone: nothing to type into.
        assert_eq!(
            super::route_pin_to_pane(&reg, "AmberProbe", ws, Some(&[])),
            None
        );
    }

    /// Plane unreachable: the id-prefix heuristic is the fallback.
    #[test]
    fn without_a_live_list_the_prefix_check_decides() {
        let ws = "session:01a23ffd-278b-754f-ba86-6c399f0c90cf";
        let near = "block:01a23ffd-4a45-73f7-a8db-cadaca012986";
        let far = "block:01a20fdb-ccc3-7860-b76d-8136b11eac04";
        let reg = vec![row(far, "P"), row(near, "P")];
        assert_eq!(
            super::route_pin_to_pane(&reg, "P", ws, None),
            Some(near.to_string())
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
    use doorbell_rt::Host;

    /// Every mail-touching sync host method, called the way the brain calls
    /// them: from inside a running runtime, with IN-PROCESS mail. Inline,
    /// each of these panics "Cannot start a runtime from within a runtime".
    #[test]
    fn host_mail_methods_do_not_nest_block_on_inside_a_runtime() {
        let _home = crate::config::test_state_home();
        let _mail = crate::mail::Mail::from_config(None)
            .expect("in-process mail")
            .expect("some");
        let (tx, _rx) = mpsc::channel(8);
        let mut host = RtHost::new(Config::default(), "offrt-methods", "offrt", tx).expect("host");
        let rt = tokio::runtime::Runtime::new().expect("rt");
        rt.block_on(async {
            let _ = host.sweep_maintenance();
            let _ = host.scan_ack_sla();
            let _ = host.fetch_inbox_process("SomePin", "last");
            let _ = host.tick(&BrainMsg::Watch(String::new()));
        });
    }

    /// bd-fwt8r: a ring queued before the recipient pulled the mail must be
    /// dropped at the idle transition, with a durable already-pulled audit.
    #[test]
    fn a_pulled_deferral_does_not_ring_at_idle() {
        let _home = crate::config::test_state_home();
        let project = format!("pulled-host-{}", std::process::id());
        let workspace = format!("session:pulled-{}", std::process::id());
        let state_dir = crate::config::state_dir();
        let pin = "BlueRidge";
        let wm = 1_700_000_000_000_000i64;
        crate::doorbell::append_deferred_wake_with_mail(
            &state_dir,
            &project,
            pin,
            &crate::doorbell::deferred_wake_line(),
            &crate::doorbell::DeferredMailRef {
                created_us: Some(wm),
                id: "rumor-a".into(),
            },
            None,
        )
        .expect("queue the deferral");
        // The doorbell's own fetch has passed the mail. That is NOT a read:
        // only the injected toron pull cursor decides the ring.
        let mut st = crate::doorbell::WakeState::default();
        st.since_by_pin
            .insert(pin.to_string(), "2033-11-14T22:14:00.000000Z".to_string());
        crate::doorbell::save_wake_state(
            &crate::doorbell::wake_state_file(&state_dir, &workspace),
            &st,
        )
        .expect("save fetch high-water");

        let (tx, _rx) = mpsc::channel(8);
        let mut host = RtHost::new(Config::default(), &project, &workspace, tx)
            .expect("host")
            .with_pull_cursor(move |_pin| {
                Some(crate::doorbell::PullCursor {
                    cursor_us: wm + 1,
                    cursor_ids: Vec::new(),
                })
            });
        host.tick(&BrainMsg::PlaneStatus {
            pin: pin.to_string(),
            status: "working".into(),
            now_us: 1_700_000_000_000_000,
        });
        host.tick(&BrainMsg::Sweep { now: 1 });
        let effects = host.tick(&BrainMsg::PlaneStatus {
            pin: pin.to_string(),
            status: "idle".into(),
            now_us: 1_700_000_000_000_001,
        });
        assert!(
            !effects
                .iter()
                .any(|e| matches!(e, Effect::Prompt { pin: p, .. } if p == pin)),
            "a pulled ring must not prompt: {effects:?}"
        );
        let audit = state_dir.join(format!(
            "doorbell-already-pulled-{}.jsonl",
            crate::state::state_key(&project)
        ));
        let raw = std::fs::read_to_string(audit).expect("already-pulled journal");
        assert!(raw.contains(pin) && raw.contains("already-pulled"), "{raw}");
    }

    /// bd-doorbell-deferred-highwater-1yzgl: a foreign id in the cursor's own
    /// second is not a pull of this mail, so the idle edge still rings.
    /// bd-ba4nl: the idle edge parks mail wakes and asks for a drain-time
    /// read instead of ringing blindly, so the ring lands on the fresh
    /// answer. bd-i80dj: the sweep must not park a handoff it just folded —
    /// the sweep's pull gate already proved it unpulled, and parking would
    /// steal this first idle chance.
    #[test]
    fn a_same_second_foreign_cursor_id_still_rings() {
        let _home = crate::config::test_state_home();
        let project = format!("same-second-host-{}", std::process::id());
        let workspace = format!("session:same-second-{}", std::process::id());
        let state_dir = crate::config::state_dir();
        let pin = "BlueRidge";
        let created = 1_700_000_000_000_000i64;
        crate::doorbell::journal_deferred_wake_mail(
            &state_dir,
            &workspace,
            pin,
            &crate::doorbell::deferred_wake_line(),
            &[],
            &crate::doorbell::DeferredMailRef {
                created_us: Some(created),
                id: "rumor-a".into(),
            },
        )
        .expect("journal the deferral");
        let (tx, _rx) = mpsc::channel(8);
        let mut host = RtHost::new(Config::default(), &project, &workspace, tx)
            .expect("host")
            .with_pull_cursor(move |_pin| {
                Some(crate::doorbell::PullCursor {
                    cursor_us: created,
                    cursor_ids: vec!["rumor-b".into()],
                })
            });
        host.tick(&BrainMsg::PlaneStatus {
            pin: pin.to_string(),
            status: "working".into(),
            now_us: created as u64,
        });
        let sweep_effects = host.tick(&BrainMsg::Sweep { now: 1 });
        assert!(
            !sweep_effects.iter().any(|e| matches!(
                e,
                Effect::ReadToronCursor { pin: p } if p == pin
            )),
            "a handoff the sweep just folded keeps its first idle chance: {sweep_effects:?}"
        );
        let effects = host.tick(&BrainMsg::PlaneStatus {
            pin: pin.to_string(),
            status: "idle".into(),
            now_us: created as u64 + 1,
        });
        assert!(
            effects.iter().any(|e| matches!(
                e,
                Effect::ReadToronCursor { pin: p } if p == pin
            )),
            "the idle edge asks for a drain-time read: {effects:?}"
        );
        assert!(
            !effects
                .iter()
                .any(|e| matches!(e, Effect::Prompt { pin: p, .. } if p == pin)),
            "no ring before the fresh answer: {effects:?}"
        );
        // The fresh answer proves the foreign id is not a pull of this mail.
        let decided = host.tick(&BrainMsg::ToronCursor {
            pin: pin.to_string(),
            cursor_us: Some(created),
            cursor_ids: vec!["rumor-b".into()],
            read_at_secs: (created as u64 + 1) / 1_000_000,
        });
        assert!(
            decided
                .iter()
                .any(|e| matches!(e, Effect::Prompt { pin: p, .. } if p == pin)),
            "a different mail in the cursor's own second must ring: {decided:?}"
        );
    }

    /// bd-cy1b0: a handoff with no mail identity (a crew-done busy-deferral
    /// carries an empty ref) can never be decided by a cursor read — parking
    /// it only steals the idle ring. Even past the ack bound it stays queued
    /// until the idle edge rings it.
    #[test]
    fn an_identity_less_handoff_is_never_parked_for_expiry() {
        use std::sync::Arc;
        struct MovingClock {
            now_us: std::sync::atomic::AtomicI64,
        }
        impl crate::authority::Clock for MovingClock {
            fn now_unix(&self) -> u64 {
                self.now_us.load(std::sync::atomic::Ordering::SeqCst).max(0) as u64 / 1_000_000
            }
            fn now_micros(&self) -> i64 {
                self.now_us.load(std::sync::atomic::Ordering::SeqCst)
            }
        }
        let _home = crate::config::test_state_home();
        let project = format!("noid-host-{}", std::process::id());
        let workspace = format!("session:noid-{}", std::process::id());
        let state_dir = crate::config::state_dir();
        let pin = "BlueRidge";
        crate::doorbell::append_deferred_wake_with_mail(
            &state_dir,
            &project,
            pin,
            &crate::doorbell::deferred_wake_line(),
            &crate::doorbell::DeferredMailRef {
                created_us: None,
                id: String::new(),
            },
            None,
        )
        .expect("journal the deferral");
        let clock = Arc::new(MovingClock {
            now_us: std::sync::atomic::AtomicI64::new(1_700_000_000_000_000),
        });
        let (tx, _rx) = mpsc::channel(8);
        let mut host = RtHost::new(Config::default(), &project, &workspace, tx)
            .expect("host")
            .with_clock(clock.clone())
            .with_pull_cursor(|_pin| None);
        host.tick(&BrainMsg::PlaneStatus {
            pin: pin.to_string(),
            status: "working".into(),
            now_us: 1_700_000_000_000_000,
        });
        host.tick(&BrainMsg::Sweep { now: 1 });
        // Past the ack bound with still no idle edge: the wake must NOT be
        // parked for a cursor read that could never decide it.
        clock.now_us.fetch_add(
            doorbell_core::EVENTS_ACK_BOUND_US as i64 + 1,
            std::sync::atomic::Ordering::SeqCst,
        );
        let sweep_effects = host.tick(&BrainMsg::Sweep { now: 2 });
        assert!(
            !sweep_effects.iter().any(|e| matches!(
                e,
                Effect::ReadToronCursor { pin: p } if p == pin
            )),
            "an identity-less handoff is never parked: {sweep_effects:?}"
        );
        let effects = host.tick(&BrainMsg::PlaneStatus {
            pin: pin.to_string(),
            status: "idle".into(),
            now_us: 1_700_000_000_000_001,
        });
        assert!(
            effects
                .iter()
                .any(|e| matches!(e, Effect::Prompt { pin: p, .. } if p == pin)),
            "the deferred wake rings once the pane is idle: {effects:?}"
        );
    }

    /// bd-fqzxg gate 10 (S2a): an unknown-presence pin with a queued wake
    /// must HOLD, not ring. A synthesized idle edge would journal a Prompt
    /// the seat never sees (rex refuses: unknown is not at a prompt), so
    /// the wake stays queued until a REAL injectable edge arrives — and
    /// that edge (unknown->idle) then drains exactly once.
    #[test]
    fn unknown_presence_with_queued_wake_holds_until_a_real_idle_edge() {
        let _home = crate::config::test_state_home();
        let project = format!("unknown-hold-{}", std::process::id());
        let workspace = format!("session:unknown-hold-{}", std::process::id());
        let state_dir = crate::config::state_dir();
        let pin = "BlueRidge";
        crate::doorbell::append_deferred_wake(
            &state_dir,
            &project,
            pin,
            &crate::doorbell::deferred_wake_line(),
        )
        .expect("journal the deferral");
        let (tx, _rx) = mpsc::channel(8);
        let mut host = RtHost::new(Config::default(), &project, &workspace, tx).expect("host");
        // The plane cannot classify the pane: unknown, not idle.
        host.tick(&BrainMsg::PlaneStatus {
            pin: pin.to_string(),
            status: "unknown".into(),
            now_us: 1_700_000_000_000_000,
        });
        let effects = host.tick(&BrainMsg::Sweep { now: 1 });
        assert!(
            !effects
                .iter()
                .any(|e| matches!(e, Effect::Prompt { pin: p, .. } if p == pin)),
            "an unknown pane holds its wake: no Prompt without a real edge: {effects:?}"
        );
        // The pane reaches a prompt for real: one ring, then silence.
        let rung = host.tick(&BrainMsg::PlaneStatus {
            pin: pin.to_string(),
            status: "idle".into(),
            now_us: 1_700_000_000_000_001,
        });
        assert_eq!(
            rung.iter()
                .filter(|e| matches!(e, Effect::Prompt { pin: p, .. } if p == pin))
                .count(),
            1,
            "the real idle edge drains exactly once: {rung:?}"
        );
        let again = host.tick(&BrainMsg::Sweep { now: 2 });
        assert!(
            !again
                .iter()
                .any(|e| matches!(e, Effect::Prompt { pin: p, .. } if p == pin)),
            "the drained wake never re-rings: {again:?}"
        );
    }

    /// bd-fqzxg gate 9: the journal refold stamps the mail id onto the queued
    /// wake (mid) while the fold key stays empty and no event id rides the
    /// refusal. The idle drain parks for a drain-time read, rings the wake
    /// once on the fresh answer, and the inbox fetch of the same mail —
    /// named by its id — must be already-rung, never a second ring. The ring
    /// names the real pull door (shared formatter, not the bare line).
    #[test]
    fn refold_stamped_mid_owns_its_mail_against_the_inbox_fetch() {
        let _home = crate::config::test_state_home();
        let project = format!("mid-owns-{}", std::process::id());
        let workspace = format!("session:mid-owns-{}", std::process::id());
        let pin = "BlueRidge";
        let created = 1_700_000_000_000_000i64;
        let line = crate::doorbell::deferred_wake_line_for(&project, pin);
        let (tx, _rx) = mpsc::channel(8);
        let mut host = RtHost::new(Config::default(), &project, &workspace, tx).expect("host");
        // Journal-refold shape: queued with an empty fold key, no event id.
        host.tick(&BrainMsg::PlaneStatus {
            pin: pin.to_string(),
            status: "working".into(),
            now_us: created as u64,
        });
        host.tick(&BrainMsg::PromptRefused {
            pin: pin.to_string(),
            line: line.clone(),
            event_id: None,
        });
        host.stamp_deferred_mail(
            pin,
            &line,
            &crate::doorbell::DeferredMailRef {
                created_us: Some(created),
                id: "m-1".into(),
            },
        );
        // The idle edge parks for a drain-time read and rings nothing yet.
        let parked = host.tick(&BrainMsg::PlaneStatus {
            pin: pin.to_string(),
            status: "idle".into(),
            now_us: created as u64 + 1,
        });
        assert!(
            parked
                .iter()
                .any(|e| matches!(e, Effect::ReadToronCursor { pin: p } if p == pin)),
            "the idle edge asks for a drain-time read: {parked:?}"
        );
        assert!(
            !parked
                .iter()
                .any(|e| matches!(e, Effect::Prompt { pin: p, .. } if p == pin)),
            "no ring before the fresh answer: {parked:?}"
        );
        // The fresh answer proves the mail unread: exactly one ring, and the
        // line names the reader's exact pull door.
        let rung = host.tick(&BrainMsg::ToronCursor {
            pin: pin.to_string(),
            cursor_us: Some(0),
            cursor_ids: Vec::new(),
            read_at_secs: created as u64 / 1_000_000 + 1,
        });
        let lines: Vec<&str> = rung
            .iter()
            .filter_map(|e| match e {
                Effect::Prompt { pin: p, line, .. } if p == pin => Some(line.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(lines.len(), 1, "one held wake, one ring: {rung:?}");
        assert!(
            lines[0].contains(&format!("toron next --project {project} --as {pin}")),
            "the ring names the real pull door: {}",
            lines[0]
        );
        // The same mail arrives via the inbox fetch, named by its id.
        let again = host.tick(&BrainMsg::InboxFetched {
            pin: pin.to_string(),
            rows: vec![serde_json::json!({"id": "m-1"})],
        });
        assert!(
            !again
                .iter()
                .any(|e| matches!(e, Effect::Prompt { pin: p, .. } if p == pin)),
            "the inbox fetch of a rung mail must not ring again: {again:?}"
        );
        assert!(
            again.iter().any(|e| matches!(
                e,
                Effect::Audit { kind, pin: p, .. } if kind == "already_rung" && p == pin
            )),
            "the second producer is audited, not rung: {again:?}"
        );
        // A different mail still rings — the dedupe is identity-scoped, not a
        // blanket gag — and its fresh line names the real pull door too.
        let next_mail = host.tick(&BrainMsg::InboxFetched {
            pin: pin.to_string(),
            rows: vec![serde_json::json!({"id": "m-2"})],
        });
        let fresh: Vec<&str> = next_mail
            .iter()
            .filter_map(|e| match e {
                Effect::Prompt { pin: p, line, .. } if p == pin => Some(line.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(fresh.len(), 1, "a new mail still rings: {next_mail:?}");
        assert!(
            fresh[0].contains(&format!("toron next --project {project} --as {pin}")),
            "fresh lines share the one formatter input: {}",
            fresh[0]
        );
    }

    /// bd-gtj47: the sweep pull gate must not fan out one toron CLI per
    /// hosted pin per second. Pins with no handoff rows cost zero reads;
    /// the pin whose row arrives costs exactly its own read.
    #[test]
    fn a_quiet_sweep_reads_no_pull_cursors() {
        let _home = crate::config::test_state_home();
        let project = format!("quiet-sweep-{}", std::process::id());
        let workspace = format!("session:quiet-sweep-{}", std::process::id());
        let reads = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let probe = reads.clone();
        let (tx, _rx) = mpsc::channel(8);
        let mut host = RtHost::new(Config::default(), &project, &workspace, tx)
            .expect("host")
            .with_pull_cursor(move |_pin| {
                probe.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                None
            });
        for pin in ["BlueRidge", "CopperHill", "DuneFox"] {
            host.tick(&BrainMsg::Presence {
                pin: pin.into(),
                state: "working".into(),
            });
        }
        host.tick(&BrainMsg::Sweep { now: 1 });
        assert_eq!(
            reads.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "a sweep with no handoff rows reads no pull cursors"
        );
        crate::doorbell::append_deferred_wake_with_mail(
            &crate::config::state_dir(),
            &project,
            "BlueRidge",
            &crate::doorbell::deferred_wake_line_for(&project, "BlueRidge"),
            &crate::doorbell::DeferredMailRef {
                created_us: None,
                id: String::new(),
            },
            None,
        )
        .expect("journal the deferral");
        host.tick(&BrainMsg::Sweep { now: 2 });
        assert_eq!(
            reads.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "only the row's pin costs a read"
        );
    }

    /// bd-gtj47: the sweep fetch must not park the brain on synchronous
    /// toron scans. With an async runtime the fetch detaches: the tick
    /// returns no rows inline and the rows arrive as InboxFetched messages.
    /// (Without a runtime — unit tests, CLI one-shots — it stays inline.)
    #[tokio::test]
    async fn detached_fetch_returns_at_once_and_delivers_rows_as_messages() {
        let _home = crate::config::test_state_home();
        let project = format!("detached-fetch-{}", std::process::id());
        let workspace = format!("session:detached-fetch-{}", std::process::id());
        let (tx, mut rx) = mpsc::channel(8);
        let mut host = RtHost::new(Config::default(), &project, &workspace, tx)
            .expect("host")
            .with_toron_bin("true");
        let out =
            host.fetch_inbox_detached(vec![("BlueRidge".into(), "2026-01-01T00:00:00Z".into())]);
        assert!(
            out.is_empty(),
            "a detached fetch never returns rows inline: {out:?}"
        );
        let msg = tokio::time::timeout(Duration::from_secs(10), rx.recv())
            .await
            .expect("rows arrive as messages")
            .expect("channel open");
        match msg {
            BrainMsg::InboxFetched { pin, .. } => assert_eq!(pin, "BlueRidge"),
            other => panic!("expected the fetch rows, got {other:?}"),
        }
    }

    /// bd-tdpix follow-up: a conflict Prompt raised during a Sweep must claim
    /// its event before delivery, not after — the native path may have won.
    /// Driven through the real Brain so host tick, claim, gate and journal all
    /// run.
    #[tokio::test]
    async fn a_sweep_conflict_prompt_claims_before_delivery() {
        let state = tempfile::tempdir().expect("tempdir");
        let project = format!("sweep-conflict-{}", std::process::id());
        let workspace = format!("session:sweep-conflict-{}", std::process::id());
        let claimed =
            doorbell_core::doorbell_line(doorbell_core::EventClass::RequestRelease, "toron next");
        let free =
            doorbell_core::doorbell_line(doorbell_core::EventClass::RequestRelease, "toron next");
        assert!(crate::wake_rung::claim(
            state.path(),
            "evt-conflict-claimed"
        ));

        let (tx, rx) = mpsc::channel(8);
        let mut host = RtHost::new(Config::default(), &project, &workspace, tx.clone())
            .expect("host")
            .with_state_dir(state.path().to_path_buf());
        host.pending_conflict_prompts.push((
            "BlueRidge".into(),
            claimed,
            Some("evt-conflict-claimed".into()),
        ));
        host.pending_conflict_prompts.push((
            "LilacChapel".into(),
            free,
            Some("evt-conflict-free".into()),
        ));
        let (sink, sent) = doorbell_rt::MockSink::new();
        let mut sinks = doorbell_rt::SinkManager::new(tx.clone());
        sinks.add_sink("hc", Box::new(sink));
        let journal_dir = tempfile::tempdir().expect("journal dir");
        let brain = doorbell_rt::Brain::new(
            doorbell_rt::BrainConfig::new(&workspace),
            host,
            FileStore::new(journal_dir.path()),
            sinks,
        );
        let run = tokio::spawn(brain.run(rx));
        tx.send(BrainMsg::Sweep { now: 1 }).await.unwrap();
        for _ in 0..16 {
            tokio::task::yield_now().await;
        }
        tx.send(BrainMsg::Shutdown).await.unwrap();
        let _ = tokio::time::timeout(std::time::Duration::from_secs(2), run).await;

        let rings = sent.lock().expect("sent").clone();
        assert!(
            !rings.iter().any(|(pin, _)| pin == "BlueRidge"),
            "native already claimed this conflict event: {rings:?}"
        );
        assert_eq!(
            rings.iter().filter(|(pin, _)| pin == "LilacChapel").count(),
            1,
            "a free conflict marker must ring exactly once: {rings:?}"
        );
        let rows = FileStore::new(journal_dir.path())
            .fold_workspace(&workspace)
            .rows;
        assert!(
            rows.iter()
                .filter(|row| {
                    !matches!(
                        row["executed"]["stage"].as_str(),
                        Some("claim_intent" | "released")
                    )
                })
                .all(|row| !row.to_string().contains("evt-conflict-claimed")),
            "a lost claim must not be journaled as a decided Prompt"
        );
        let grants: Vec<String> = rows
            .iter()
            .filter(|row| row["executed"]["stage"].as_str() == Some("budget"))
            .flat_map(|row| {
                row["executed"]["grants"]
                    .as_array()
                    .cloned()
                    .unwrap_or_default()
            })
            .filter_map(|v| v.as_str().map(str::to_string))
            .collect();
        assert!(
            !grants.iter().any(|pin| pin == "BlueRidge"),
            "a lost claim must spend no budget: {grants:?}"
        );
        // A conflict Prompt is a peer request, so it is a direct wake: the
        // live gate never charges it, and the budget row must not list it
        // either, or a restart would refold it as a charge the brain never
        // made (bd-0hkqh follow-up).
        assert!(
            doorbell_core::is_urgent_line(&doorbell_core::doorbell_line(
                doorbell_core::EventClass::RequestRelease,
                "toron next"
            )),
            "a conflict Prompt must stay a direct wake"
        );
        assert!(
            !grants.iter().any(|pin| pin == "LilacChapel"),
            "a won direct wake must not be journaled as a budget charge: {grants:?}"
        );
    }

    /// The converse: a deferral whose watermark is still ahead of the pin's
    /// cursor must ring at idle, as before (bd-fwt8r).
    #[test]
    fn an_unpulled_deferral_still_rings_at_idle() {
        let _home = crate::config::test_state_home();
        let project = format!("unpulled-host-{}", std::process::id());
        let workspace = format!("session:unpulled-{}", std::process::id());
        let state_dir = crate::config::state_dir();
        let pin = "LilacChapel";
        let future_wm = u64::MAX;
        crate::doorbell::append_deferred_wake_with_wm(
            &state_dir,
            &project,
            pin,
            &crate::doorbell::deferred_wake_line(),
            Some(future_wm),
            None,
        )
        .expect("queue the deferral");
        let mut st = crate::doorbell::WakeState::default();
        st.since_by_pin
            .insert(pin.to_string(), "2023-11-14T22:14:00.000000Z".to_string());
        crate::doorbell::save_wake_state(
            &crate::doorbell::wake_state_file(&state_dir, &workspace),
            &st,
        )
        .expect("save cursor");

        let (tx, _rx) = mpsc::channel(8);
        let mut host = RtHost::new(Config::default(), &project, &workspace, tx).expect("host");
        host.tick(&BrainMsg::PlaneStatus {
            pin: pin.to_string(),
            status: "working".into(),
            now_us: 1_700_000_000_000_000,
        });
        host.tick(&BrainMsg::Sweep { now: 1 });
        let effects = host.tick(&BrainMsg::PlaneStatus {
            pin: pin.to_string(),
            status: "idle".into(),
            now_us: 1_700_000_000_000_001,
        });
        assert!(
            effects
                .iter()
                .any(|e| matches!(e, Effect::Prompt { pin: p, .. } if p == pin)),
            "an unpulled deferral must still ring: {effects:?}"
        );
    }

    /// bd-cy1b0: a deferral taken while its pin is already idle must ring
    /// on that sweep, not wait for a transition that never comes. A
    /// registered captain pane in another Rex session gets no push
    /// subscription (`panes_in_session` keeps push to the host's session),
    /// and the poll only forwards transitions — a pin idle throughout
    /// produces no second idle edge, so the queue the refold marked working
    /// never drains.
    #[test]
    fn deferred_captain_wake_rings_when_idle() {
        let _home = crate::config::test_state_home();
        let project = format!("defer-idle-{}", std::process::id());
        let workspace = format!("session:defer-idle-{}", std::process::id());
        crate::doorbell::append_deferred_wake_with_mail(
            &crate::config::state_dir(),
            &project,
            "BlueRidge",
            &crate::doorbell::deferred_wake_line(),
            &crate::doorbell::DeferredMailRef {
                created_us: None,
                id: String::new(),
            },
            None,
        )
        .expect("record the deferral");
        let (tx, _rx) = mpsc::channel(8);
        let mut host = RtHost::new(Config::default(), &project, &workspace, tx)
            .expect("host")
            .with_pull_cursor(|_pin| None);
        // The pin is idle throughout: seed/poll observed idle, and the
        // transitions-only poll stays silent while nothing changes.
        host.tick(&BrainMsg::PlaneStatus {
            pin: "BlueRidge".into(),
            status: "idle".into(),
            now_us: 1_700_000_000_000_000,
        });
        let effects = host.tick(&BrainMsg::Sweep { now: 1 });
        assert!(
            effects
                .iter()
                .any(|e| matches!(e, Effect::Prompt { pin, .. } if pin == "BlueRidge")),
            "a deferral taken while its pin is idle rings on that sweep: {effects:?}"
        );
    }

    /// The CLI knows the project, never the dispatcher's plane session id, so
    /// the handoff is project-keyed; the host takes only the pins it hosts and
    /// folds the wake into its one queue, then rings it on the prompt
    /// transition.
    #[test]
    fn a_deferred_crew_wake_is_folded_and_rung_at_the_next_prompt() {
        let _home = crate::config::test_state_home();
        let project = format!("defer-host-{}", std::process::id());
        crate::doorbell::append_deferred_wake(
            &crate::config::state_dir(),
            &project,
            "BlueRidge",
            &crate::doorbell::deferred_wake_line(),
        )
        .expect("record the deferral");
        let (tx, _rx) = mpsc::channel(8);
        let mut host =
            RtHost::new(Config::default(), &project, "session:01a1d257", tx).expect("host");
        // A status is what makes this host the owner of the pin (presence is
        // the same set `cover_rex_panes` seeds for its own workspace).
        host.tick(&BrainMsg::PlaneStatus {
            pin: "BlueRidge".into(),
            status: "working".into(),
            now_us: 1_700_000_000_000_000,
        });

        let effects = host.tick(&BrainMsg::Sweep { now: 1 });
        assert!(
            !effects.iter().any(|e| matches!(e, Effect::Prompt { .. })),
            "a working pin is never prompted: {effects:?}"
        );
        let journal = std::fs::read_to_string(
            crate::config::state_dir()
                .join("journals")
                .join("doorbell-journal-session:01a1d257.jsonl"),
        )
        .expect("the taken wake is journaled");
        assert!(
            journal.contains("\"handoff\"")
                && journal.contains("PromptRefused")
                && journal.contains("\"deferred\""),
            "the handoff row carries its own fold actions: {journal}"
        );

        let effects = host.tick(&BrainMsg::PlaneStatus {
            pin: "BlueRidge".into(),
            status: "idle".into(),
            now_us: 1_700_000_000_000_000,
        });
        assert!(
            effects
                .iter()
                .any(|e| matches!(e, doorbell_rt::Effect::Audit { kind, .. } if kind == "drained")),
            "the prompt transition drains the queue: {effects:?}"
        );
        assert!(
            effects
                .iter()
                .any(|e| matches!(e, Effect::Prompt { pin, .. } if pin == "BlueRidge")),
            "and rings the deferred line: {effects:?}"
        );
    }

    /// One dispatcher per plane session (chiebukuro runs several). A host that
    /// does not host the pin must leave the handoff for the host that does;
    /// otherwise the wake is queued for a pane that host never prompts.
    #[test]
    fn a_foreign_pin_wake_is_left_for_the_host_that_owns_it() {
        let _home = crate::config::test_state_home();
        let project = format!("defer-two-{}", std::process::id());
        crate::doorbell::append_deferred_wake(
            &crate::config::state_dir(),
            &project,
            "BlueRidge",
            &crate::doorbell::deferred_wake_line(),
        )
        .expect("record the deferral");
        let (tx_a, _rx_a) = mpsc::channel(8);
        let mut host_a =
            RtHost::new(Config::default(), &project, "session:a", tx_a).expect("host a");
        host_a.tick(&BrainMsg::PlaneStatus {
            pin: "LilacChapel".into(),
            status: "working".into(),
            now_us: 1_700_000_000_000_000,
        });
        let (tx_b, _rx_b) = mpsc::channel(8);
        let mut host_b =
            RtHost::new(Config::default(), &project, "session:b", tx_b).expect("host b");
        host_b.tick(&BrainMsg::PlaneStatus {
            pin: "BlueRidge".into(),
            status: "working".into(),
            now_us: 1_700_000_000_000_000,
        });

        host_a.tick(&BrainMsg::Sweep { now: 1 });
        let journal_a = std::fs::read_to_string(
            crate::config::state_dir()
                .join("journals")
                .join("doorbell-journal-session:a.jsonl"),
        )
        .unwrap_or_default();
        assert!(
            !journal_a.contains("handoff"),
            "the foreign host takes nothing: {journal_a}"
        );
        host_b.tick(&BrainMsg::Sweep { now: 1 });
        let journal_b = std::fs::read_to_string(
            crate::config::state_dir()
                .join("journals")
                .join("doorbell-journal-session:b.jsonl"),
        )
        .expect("the owning host journals the handoff");
        assert!(
            journal_b.contains("handoff") && journal_b.contains("BlueRidge"),
            "the owning host takes and journals it: {journal_b}"
        );
        let ring = host_b.tick(&BrainMsg::PlaneStatus {
            pin: "BlueRidge".into(),
            status: "idle".into(),
            now_us: 1_700_000_000_000_000,
        });
        assert!(
            ring.iter()
                .any(|e| matches!(e, Effect::Prompt { pin, .. } if pin == "BlueRidge")),
            "and rings it on the prompt transition: {ring:?}"
        );
    }

    /// A dispatcher restart empties the per-pin queue. Boot must re-derive it
    /// from the journal, or a wake taken before the restart never rings.
    #[test]
    fn a_restart_refolds_a_journaled_unrung_handoff() {
        let _home = crate::config::test_state_home();
        let project = format!("refold-{}", std::process::id());
        let workspace = "session:refold";
        crate::doorbell::journal_deferred_wake(
            &crate::config::state_dir(),
            workspace,
            "BlueRidge",
            &crate::doorbell::deferred_wake_line(),
            &[],
        )
        .expect("journal the handoff");
        let (tx, _rx) = mpsc::channel(8);
        let mut host = RtHost::new(Config::default(), &project, workspace, tx).expect("host");
        host.tick(&BrainMsg::PlaneStatus {
            pin: "BlueRidge".into(),
            status: "idle".into(),
            now_us: 1_700_000_000_000_000,
        });

        // bd-evuag: the pin was already idle at boot, so the refolded wake must
        // ring AT the boot sweep — no later working->idle edge will arrive.
        let effects = host.tick(&BrainMsg::Sweep { now: 1 });
        assert!(
            effects
                .iter()
                .any(|e| matches!(e, Effect::Prompt { pin, .. } if pin == "BlueRidge")),
            "the refolded wake rings at boot: {effects:?}"
        );

        // The brain journals the ring; a host tick alone cannot.
        crate::doorbell::journal_append_workspace(
            &crate::config::state_dir(),
            workspace,
            &crate::workspace::Msg::PlaneStatus {
                pin: "BlueRidge".into(),
                status: "idle".into(),
                now_us: 1_700_000_000_000_000,
            },
            &[
                workspace::Cmd::Audit {
                    kind: "drained".into(),
                    pin: "BlueRidge".into(),
                    detail: "1 deferred wake(s) at prompt".into(),
                },
                workspace::Cmd::Prompt {
                    pin: "BlueRidge".into(),
                    line: crate::doorbell::deferred_wake_line(),
                    event_id: None,
                },
            ],
            serde_json::json!({ "stage": "drain" }),
            Some(&["BlueRidge".to_string()]),
        );
        let (tx2, _rx2) = mpsc::channel(8);
        let mut after = RtHost::new(Config::default(), &project, workspace, tx2).expect("host");
        after.tick(&BrainMsg::PlaneStatus {
            pin: "BlueRidge".into(),
            status: "idle".into(),
            now_us: 1_700_000_000_000_000,
        });
        after.tick(&BrainMsg::Sweep { now: 1 });
        let effects = after.tick(&BrainMsg::PlaneStatus {
            pin: "BlueRidge".into(),
            status: "idle".into(),
            now_us: 1_700_000_000_000_000,
        });
        assert!(
            !effects.iter().any(|e| matches!(e, Effect::Prompt { .. })),
            "a drained wake is never re-rung: {effects:?}"
        );
    }

    /// The hear tracker gets the pin's npub from the self index, so the
    /// agent's own reply (a watch event authored by that npub) clears the
    /// unanswered ring. With the trait default (`None`) the ring is
    /// npub-less and SwiftBay stayed unanswered after answering.
    #[test]
    fn pin_npub_resolves_through_the_self_index() {
        let _home = crate::config::test_state_home();
        let _mail = crate::mail::Mail::from_config(None)
            .expect("in-process mail")
            .expect("some");
        let (tx, _rx) = mpsc::channel(8);
        let mut host =
            RtHost::new(Config::default(), "offrt-npub", "offrt-npub", tx).expect("host");
        host.model
            .doorbell
            .index
            .insert_pin("SwiftBay".into(), Some("AB12".into()));
        assert_eq!(host.pin_npub("SwiftBay").as_deref(), Some("ab12"));
        assert_eq!(host.pin_npub("NoSuchPin"), None);
    }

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

    /// bd-0uzrq.18: the daemon's wake socket is the live door when it exists.
    /// The in-process bus is only the no-daemon fallback, so a mail published
    /// in the daemon process is not shadowed by a subscription that never
    /// sees it.
    #[test]
    fn in_process_bus_is_only_armed_without_a_wake_socket() {
        let dir = std::env::temp_dir().join(format!("offrt-wake-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let socket = dir.join("wake.sock");
        assert!(arm_in_process_bus(&socket));
        std::fs::write(&socket, b"").unwrap();
        assert!(!arm_in_process_bus(&socket));
        let _ = std::fs::remove_file(&socket);
    }

    /// bd-0uzrq.18: the constructor must put the npub-rich index where the
    /// reducer classifies, not in a side field. With the model index built
    /// from pin names alone, the hex `p` tag of a mail-delivered wake resolved
    /// zero targets and no Prompt was emitted; this asserts the ring that only
    /// the merged index can produce.
    #[test]
    fn host_construction_makes_a_hex_npub_mail_ring() {
        let _home = crate::config::test_state_home();
        let mail = crate::mail::Mail::from_config(None)
            .expect("in-process mail")
            .expect("some");
        let project = "offrt-npub-ring";
        let key = crate::state::spawn_registry_key(project);
        let agents = config::state_dir().join("agents");
        std::fs::create_dir_all(&agents).unwrap();
        std::fs::write(
            agents.join(format!("{key}.json")),
            serde_json::json!([{"pane_id": "p1", "name": "h1", "mail_identity": "SwiftBay"}])
                .to_string(),
        )
        .unwrap();
        mail.register_agent(project, "SwiftBay", "test-harness", "m", "t")
            .expect("register");
        let npub = mail.whois(project, "SwiftBay").expect("whois")["npub"]
            .as_str()
            .expect("npub")
            .to_string();

        let (tx, _rx) = mpsc::channel(8);
        let mut host =
            RtHost::new(Config::default(), project, "offrt-npub-ring", tx).expect("host");
        host.tick(&BrainMsg::PlaneStatus {
            pin: "SwiftBay".into(),
            status: "idle".into(),
            now_us: 1_700_000_000_000_000,
        });
        let line = format!(
            r#"{{"kind":9,"id":"wake-npub-1","tags":[["p","{npub}"],["t","{project}"],["toron-kind","mail-delivered"],["mid","msg-npub-1"]],"content":"[doorbell] mail from SwiftBay thread t importance normal"}}"#
        );
        let effects = host.tick(&BrainMsg::Watch(line));
        assert!(
            effects
                .iter()
                .any(|e| matches!(e, Effect::Prompt { pin, .. } if pin == "SwiftBay")),
            "the merged index must ring the hex npub: {effects:?}"
        );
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
            mail: Some(crate::config::MailSections {
                toron: Some(crate::config::MailServerConfig {
                    url: Some("http://127.0.0.1:9/mcp".into()),
                    token: None,
                }),
            }),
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

#[cfg(test)]
mod boot_drain_tests {
    //! bd-evuag: a pin that went idle during a host restart keeps its journaled
    //! deferrals forever if the new host only drains on a working->idle edge.
    use super::*;

    #[test]
    fn boot_refold_stamp_keeps_microsecond_precision() {
        let _home = crate::config::test_state_home();
        let project = format!("sweep-clock-{}", std::process::id());
        let workspace = format!("session:sweep-clock-{}", std::process::id());
        let state_dir = crate::config::state_dir();
        let pin = "ClockProbe";
        crate::doorbell::journal_deferred_wake_mail(
            &state_dir,
            &workspace,
            pin,
            &crate::doorbell::deferred_wake_line(),
            &[],
            &crate::doorbell::DeferredMailRef {
                created_us: Some(1_700_000_000_900_000),
                id: "rumor-clock".into(),
            },
        )
        .expect("deferred wake");
        state::save_spawn_registry(
            &project,
            &[crate::state::SpawnEntry::with_mail_identity(
                "block:clock-1".to_string(),
                "pane-clock-1".to_string(),
                pin.to_string(),
            )],
        )
        .expect("map pin to a pane");

        let (tx, _rx) = mpsc::channel(8);
        let mut host = RtHost::new(Config::default(), &project, &workspace, tx)
            .expect("host")
            .with_clock(Arc::new(crate::authority::SubSecondFixedClock {
                now: 1_700_000_000,
                nanos: 1_700_000_000_900_000_000,
            }));
        host.tick(&BrainMsg::Sweep { now: 1_700_000_000 });

        let journal = doorbell_rt::FileStore::new(&state_dir).journal_file(&workspace);
        let raw = std::fs::read_to_string(journal).expect("journal");
        let rows: Vec<serde_json::Value> = raw
            .lines()
            .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
            .collect();
        assert!(
            rows.len() >= 2,
            "the refold journals its own handoff row: {raw}"
        );
        let executed = &rows.last().expect("refold row")["executed"];
        assert_eq!(
            executed["created_us"], 1_700_000_000_900_000i64,
            "the send-time stamp must survive the boot refold"
        );
        assert_eq!(executed["id"], "rumor-clock", "the rumor id must survive");
    }

    #[test]
    fn subsecond_stamp_survives_a_partial_cursor() {
        let cursor = 1_700_000_000_400_000u64;
        let stamped = 1_700_000_000_900_000u64;
        let mail = crate::doorbell::DeferredMailRef {
            created_us: Some(stamped as i64),
            id: "rumor-a".into(),
        };
        let behind = crate::doorbell::PullCursor {
            cursor_us: cursor as i64,
            cursor_ids: Vec::new(),
        };
        assert!(
            !crate::doorbell::deferred_mail_consumed(Some(&behind), &mail),
            "a pull cursor at T+0.4s must not drop a mail stamped at T+0.9s"
        );
        let past = crate::doorbell::PullCursor {
            cursor_us: 1_700_000_001_000_000,
            cursor_ids: Vec::new(),
        };
        assert!(
            crate::doorbell::deferred_mail_consumed(Some(&past), &mail),
            "a pull past the mail's second drops it"
        );
    }

    /// An unpulled deferral for a pin already idle at boot must ring on the
    /// boot refold sweep — no working->idle edge will ever arrive.
    #[test]
    fn boot_refold_drains_a_deferral_for_a_pin_already_idle() {
        let _home = crate::config::test_state_home();
        let project = format!("boot-drain-{}", std::process::id());
        let workspace = format!("session:boot-drain-{}", std::process::id());
        let state_dir = crate::config::state_dir();
        let pin = "AmberProbe";
        let mut st = crate::doorbell::WakeState::default();
        st.since_by_pin
            .insert(pin.to_string(), "2023-11-14T22:14:00.000000Z".into());
        crate::doorbell::save_wake_state(
            &crate::doorbell::wake_state_file(&state_dir, &workspace),
            &st,
        )
        .expect("save cursor older than the deferral");
        crate::doorbell::journal_deferred_wake_with_wm(
            &state_dir,
            &workspace,
            pin,
            &crate::doorbell::deferred_wake_line(),
            &[],
            Some(u64::MAX), // unpulled: wm far ahead of the cursor
        )
        .expect("journal the handoff deferral");
        state::save_spawn_registry(
            &project,
            &[crate::state::SpawnEntry::with_mail_identity(
                "block:boot-1".to_string(),
                "pane-boot-1".to_string(),
                pin.to_string(),
            )],
        )
        .expect("map pin to a pane");

        let (tx, _rx) = mpsc::channel(8);
        let mut host = RtHost::new(Config::default(), &project, &workspace, tx).expect("host");
        // The pin is ALREADY idle at boot (it went idle during the restart gap).
        host.tick(&BrainMsg::PlaneStatus {
            pin: pin.to_string(),
            status: "idle".into(),
            now_us: 1_700_000_000_000_000,
        });
        let effects = host.tick(&BrainMsg::Sweep { now: 1 });
        assert!(
            effects
                .iter()
                .any(|e| matches!(e, Effect::Prompt { pin: p, .. } if p == pin)),
            "an idle-at-boot pin with an unpulled deferral must be drained at boot: {effects:?}"
        );
    }

    /// The converse: a deferral already pulled before boot must NOT ring on
    /// the boot sweep (bd-fwt8r cursor check), even for an idle-at-boot pin.
    #[test]
    fn boot_refold_skips_a_deferral_already_pulled_before_boot() {
        let _home = crate::config::test_state_home();
        let project = format!("boot-pulled-{}", std::process::id());
        let workspace = format!("session:boot-pulled-{}", std::process::id());
        let state_dir = crate::config::state_dir();
        let pin = "AmberProbe";
        let mut st = crate::doorbell::WakeState::default();
        st.since_by_pin
            .insert(pin.to_string(), "2999-01-01T00:00:00.000000Z".into()); // cursor ahead
        crate::doorbell::save_wake_state(
            &crate::doorbell::wake_state_file(&state_dir, &workspace),
            &st,
        )
        .expect("save pulled cursor");
        crate::doorbell::journal_deferred_wake_mail(
            &state_dir,
            &workspace,
            pin,
            &crate::doorbell::deferred_wake_line(),
            &[],
            &crate::doorbell::DeferredMailRef {
                created_us: Some(10),
                id: "rumor-a".into(),
            },
        )
        .expect("journal the handoff deferral");
        state::save_spawn_registry(
            &project,
            &[crate::state::SpawnEntry::with_mail_identity(
                "block:boot-2".to_string(),
                "pane-boot-2".to_string(),
                pin.to_string(),
            )],
        )
        .expect("map pin to a pane");

        let (tx, _rx) = mpsc::channel(8);
        let mut host = RtHost::new(Config::default(), &project, &workspace, tx)
            .expect("host")
            .with_pull_cursor(|_pin| {
                Some(crate::doorbell::PullCursor {
                    cursor_us: 11,
                    cursor_ids: Vec::new(),
                })
            });
        host.tick(&BrainMsg::PlaneStatus {
            pin: pin.to_string(),
            status: "idle".into(),
            now_us: 1_700_000_000_000_000,
        });
        let effects = host.tick(&BrainMsg::Sweep { now: 1 });
        assert!(
            !effects
                .iter()
                .any(|e| matches!(e, Effect::Prompt { pin: p, .. } if p == pin)),
            "a deferral past the pull cursor must not ring at boot: {effects:?}"
        );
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

/// Resolve a pin to the pane the embedded host may type into: the pin's
/// registry pane, only when it sits in `workspace`. With the plane's live
/// `(pane, session)` list the check is exact; without it (plane down) the
/// id-prefix heuristic [`state::pane_in_workspace`] is the fallback.
pub(crate) fn route_pin_to_pane(
    registry: &[state::SpawnEntry],
    pin: &str,
    workspace: &str,
    live: Option<&[(String, String)]>,
) -> Option<String> {
    registry
        .iter()
        .filter(|e| e.mail_identity.as_deref() == Some(pin))
        .map(|e| e.pane_id.clone())
        .filter(|p| !p.is_empty())
        .find(|p| match live {
            Some(live) => live.iter().any(|(id, ws)| id == p && ws == workspace),
            None => crate::state::pane_in_workspace(p, workspace),
        })
}

/// bd-9mjla: a mid-turn or in-dialog pane is a DEFERRAL, not a delivery
/// failure. The reducer keeps the wake and rings it at the next at-prompt
/// status; anything else stays a loud prompt failure.
pub(crate) fn wake_send_error(
    pin: &str,
    e: &toron_plane::backend::BackendError,
) -> doorbell_rt::RtError {
    if toron_plane::backend::is_wake_deferral(e) || e.message.contains("not at a prompt") {
        doorbell_rt::RtError::PaneBusy(pin.to_string())
    } else {
        doorbell_rt::RtError::PromptFailed(format!("{e}"))
    }
}

#[cfg(test)]
mod wake_send_error_tests {
    use super::*;
    use toron_plane::backend::{AgentStatus, Backend, BackendError, BackendErrorCode};

    /// A wake refused because the agent sits in a permission, question or
    /// sign-in dialog is a deferral: nothing was typed and the wake stays
    /// owed. Mutation: map AgentBlocked to PromptFailed and this fails.
    #[test]
    fn a_dialog_refusal_is_a_deferral_not_a_failure() {
        let e = toron_plane::backend::wake_refusal("pane-1", AgentStatus::Blocked);
        assert!(matches!(
            wake_send_error("BlueRidge", &e),
            doorbell_rt::RtError::PaneBusy(p) if p == "BlueRidge"
        ));
        let busy = BackendError::new(BackendErrorCode::AgentNotIdle, "mid-turn");
        assert!(matches!(
            wake_send_error("BlueRidge", &busy),
            doorbell_rt::RtError::PaneBusy(_)
        ));
        let gone = BackendError::new(BackendErrorCode::Connect, "rex down");
        assert!(matches!(
            wake_send_error("BlueRidge", &gone),
            doorbell_rt::RtError::PromptFailed(_)
        ));
    }

    /// End to end on the plane mock: a blocked agent gets no keystroke.
    #[test]
    fn the_wake_door_types_nothing_into_a_blocked_agent() {
        let mock = toron_plane::backend::mock::MockBackend::new();
        mock.set_wake_status(AgentStatus::Blocked);
        let err = mock.wake_prompt("pane-1", "[wake]").expect_err("refused");
        assert!(matches!(
            wake_send_error("BlueRidge", &err),
            doorbell_rt::RtError::PaneBusy(_)
        ));
        assert!(mock.prompts().is_empty(), "nothing typed into the dialog");
    }
}

pub struct PlanePromptSink {
    cfg: Config,
    project: String,
    workspace: String,
}

impl PlanePromptSink {
    pub fn new(cfg: Config, project: &str, workspace: &str) -> Self {
        Self {
            cfg,
            project: project.to_string(),
            workspace: workspace.to_string(),
        }
    }
}

impl doorbell_rt::PromptSink for PlanePromptSink {
    fn send(&mut self, pin: &str, line: &str) -> Result<(), doorbell_rt::RtError> {
        let registry = state::load_spawn_registry(&self.project);
        let backend = crate::backend::factory::multiplexer_backend(&self.cfg)
            .map_err(|e| doorbell_rt::RtError::PromptFailed(format!("plane: {e}")))?;
        // bd-3v182: the registry is per-project, so a pin can resolve to a
        // pane from another session (a test pin typed into a live pane).
        // Only this host's session is routable; anything else is undelivered
        // (loud), never a cross-session type. The session comes from the
        // plane itself: a block id shares only its UUIDv7 time prefix with
        // its session, so a pane split a minute or more after the session
        // started (a respawn, a late spawn) looks foreign to an id compare.
        let live = backend.pane_list(None).ok().map(|panes| {
            panes
                .into_iter()
                .map(|p| (p.pane_id, p.workspace_id))
                .collect::<Vec<_>>()
        });
        let Some(pane) = route_pin_to_pane(&registry, pin, &self.workspace, live.as_deref()) else {
            return Err(doorbell_rt::RtError::UndeliveredPin(pin.to_string()));
        };
        // A wake goes only to an idle or done agent: never into a
        // permission, question or sign-in dialog, where its Enter could
        // answer the dialog (`wake_prompt`, not the operator's `prompt`).
        backend
            .wake_prompt(&pane, line)
            .map(|_| {
                crate::wake_measure::ring(
                    crate::wake_measure::DOORBELL,
                    &self.project,
                    pin,
                    "",
                    None,
                    None,
                );
            })
            .map_err(|e| wake_send_error(pin, &e))
    }

    fn name(&self) -> &str {
        "plane"
    }
}

pub struct ShadowPromptEdge;

impl PromptEdge for ShadowPromptEdge {
    fn enqueue(&self, pin: &str, line: &str) -> Result<(), String> {
        eprintln!("flywheel: [Prompt shadow] {pin}: {line}");
        Ok(())
    }
}

/// bd-bm6v: detached spawn for FetchInbox / CheckAckSla. Serial dispatch
/// must never wait on subprocess/scan; the arm claims intent then succeeds
/// immediately, and rows re-enter through the existing pipe Msgs
/// (BrainMsg::InboxFetched / SlaFired). Unknown never settles as success.
pub trait DetachedEdge: Send + Sync {
    fn spawn(&self, kind: &str) -> Result<(), String>;
}

pub struct DetachedEdgeTag;

impl ServiceTag for DetachedEdgeTag {
    type Service = Arc<dyn DetachedEdge>;
    const ID: &'static str = "flywheel-durable-detached-edge";
}

/// Shadow-first production: record the spawn beside the live detached path.
/// The live sweep still performs the fetch/scan; this only proves the claim
/// precedes the spawn and the immediate success carries no rows.
pub struct ShadowDetachedEdge;

impl DetachedEdge for ShadowDetachedEdge {
    fn spawn(&self, kind: &str) -> Result<(), String> {
        eprintln!("flywheel: [Detached shadow] spawn {kind}");
        Ok(())
    }
}

/// Services for durable interpret (T3), built once per PROCESS, never
/// dropped: the host lives inside the async Brain, and dropping a
/// ManagedRuntime there panics (its TokioExecutor owns a tokio Runtime).
/// A process-wide static is never dropped, so the async-owned host can
/// safely borrow it. Audit + Prompt (Brain-gated) + Detached (fetch/scan).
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
        let detached = Layer::<DetachedEdgeTag, std::convert::Infallible, ()>::from_value(
            Arc::new(ShadowDetachedEdge) as Arc<dyn DetachedEdge>,
        );
        let layer = audit
            .merge(prompt)
            .expect("audit+prompt layers merge")
            .merge(detached)
            .expect("audit+prompt+detached layers merge");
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
            crate::workspace::Cmd::Prompt { pin, line, .. } => {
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
            crate::workspace::Cmd::FetchInbox
            | crate::workspace::Cmd::CheckAckSla
            | crate::workspace::Cmd::ReadToronCursor { .. } => {
                let Some(services) = services else {
                    return Self::interpret(cmd);
                };
                let kind: &'static str = match cmd {
                    crate::workspace::Cmd::FetchInbox => "fetch_inbox",
                    crate::workspace::Cmd::ReadToronCursor { .. } => "read_toron_cursor",
                    _ => "check_ack_sla",
                };
                let q = quiet();
                use_service::<DetachedEdgeTag>()
                    .map_err(|_: std::convert::Infallible| String::from("unreachable"))
                    .flat_map(move |edge| match edge.spawn(kind) {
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

    struct DetachedRecorder {
        ran: std::sync::Mutex<Vec<String>>,
        refuse: bool,
    }

    impl DetachedEdge for DetachedRecorder {
        fn spawn(&self, kind: &str) -> Result<(), String> {
            self.ran.lock().unwrap().push(kind.into());
            if self.refuse {
                Err("spawn refused".into())
            } else {
                Ok(())
            }
        }
    }

    fn services_with(
        refuse: bool,
    ) -> (
        ManagedRuntime,
        Arc<Recorder>,
        Arc<PromptRecorder>,
        Arc<DetachedRecorder>,
    ) {
        let rec = Arc::new(Recorder {
            ran: std::sync::Mutex::new(vec![]),
            refuse,
        });
        let prompt = Arc::new(PromptRecorder {
            ran: std::sync::Mutex::new(vec![]),
            refuse,
        });
        let detached = Arc::new(DetachedRecorder {
            ran: std::sync::Mutex::new(vec![]),
            refuse,
        });
        let audit_layer = Layer::<AuditEdgeTag, std::convert::Infallible, ()>::from_value(
            rec.clone() as Arc<dyn AuditEdge>,
        );
        let prompt_layer = Layer::<PromptEdgeTag, std::convert::Infallible, ()>::from_value(
            prompt.clone() as Arc<dyn PromptEdge>,
        );
        let detached_layer = Layer::<DetachedEdgeTag, std::convert::Infallible, ()>::from_value(
            detached.clone() as Arc<dyn DetachedEdge>,
        );
        let layer = audit_layer
            .merge(prompt_layer)
            .expect("test audit+prompt merge")
            .merge(detached_layer)
            .expect("test audit+prompt+detached merge");
        let rt = ManagedRuntime::make(&layer).expect("value layer builds");
        assert!(rt.context().is_some());
        (rt, rec, prompt, detached)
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
        let (rt, rec, _, _) = services_with(false);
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
        let (rt, rec, _, _) = services_with(true);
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
        let (rt, rec, prompt_rec, detached_rec) = services_with(false);
        let other = workspace::Cmd::Send {
            name: "n".into(),
            text: "t".into(),
        };
        let exit = Runtime::run(DurableInterpret::interpret_in_env(&other, rt.context()));
        assert!(!exit.is_success(), "unowned arms fail typed, never run");
        assert!(rec.ran.lock().unwrap().is_empty());
        assert!(prompt_rec.ran.lock().unwrap().is_empty());
        assert!(detached_rec.ran.lock().unwrap().is_empty());
    }

    #[test]
    fn services_builder_builds_once_and_carries_the_edge() {
        let a = durable_services();
        let b = durable_services();
        assert!(std::ptr::eq(a, b), "one runtime per process, never rebuilt");
        assert!(a.context().is_some());
    }

    fn quiet_preserves_model(msg: &Msg) {
        let mut model = workspace::WorkspaceModel::default();
        model.swarm.heal_states.insert(
            "probe".into(),
            crate::durable::HealState {
                awaiting_clear: true,
                ..Default::default()
            },
        );
        let (next, cmds) = workspace::tick(&model, msg);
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
    fn prompt_arm_enqueue_ok_succeeds_quiet() {
        let (rt, _, prompt_rec, detached_rec) = services_with(false);
        let cmd = workspace::Cmd::Prompt {
            pin: "p".into(),
            line: "[doorbell] hello".into(),
            event_id: None,
        };
        let exit = Runtime::run(DurableInterpret::interpret_in_env(&cmd, rt.context()));
        let Exit::Success(msg) = exit else {
            panic!("bd-bm6v: Prompt with services must succeed quiet via PromptEdge");
        };
        assert!(matches!(msg, Msg::DiagnoseFailed { .. }));
        assert_eq!(
            prompt_rec.ran.lock().unwrap().as_slice(),
            &[("p".to_string(), "[doorbell] hello".to_string())]
        );
        assert!(detached_rec.ran.lock().unwrap().is_empty());
        quiet_preserves_model(&msg);
    }

    #[test]
    fn prompt_arm_gate_refused_fails_typed() {
        let (rt, _, prompt_rec, _) = services_with(true);
        let cmd = workspace::Cmd::Prompt {
            pin: "p".into(),
            line: "[doorbell] hello".into(),
            event_id: None,
        };
        let exit = Runtime::run(DurableInterpret::interpret_in_env(&cmd, rt.context()));
        let Exit::Failure(cause) = exit else {
            panic!("prompt gate refusal must fail typed, never succeed");
        };
        assert_eq!(prompt_rec.ran.lock().unwrap().len(), 1);
        let msg = workspace::WorkspaceProgram::failure(&Failure::of_cause(cause));
        assert!(matches!(msg, Msg::DiagnoseFailed { ref name } if name == SHADOW_FAILURE_NAME));
    }

    #[test]
    fn prompt_arm_no_services_fails_typed() {
        let cmd = workspace::Cmd::Prompt {
            pin: "p".into(),
            line: "[doorbell] hello".into(),
            event_id: None,
        };
        assert!(!Runtime::run(DurableInterpret::interpret(&cmd)).is_success());
        assert!(!Runtime::run(DurableInterpret::interpret_in_env(&cmd, None)).is_success());
    }

    #[test]
    fn detached_fetch_spawns_and_succeeds_immediately() {
        let (rt, audit_rec, _, detached_rec) = services_with(false);
        let exit = Runtime::run(DurableInterpret::interpret_in_env(
            &workspace::Cmd::FetchInbox,
            rt.context(),
        ));
        let Exit::Success(msg) = exit else {
            panic!("bd-bm6v: FetchInbox with services must succeed immediately via DetachedEdge");
        };
        assert!(matches!(msg, Msg::DiagnoseFailed { .. }));
        assert_eq!(
            detached_rec.ran.lock().unwrap().as_slice(),
            &["fetch_inbox".to_string()]
        );
        assert!(audit_rec.ran.lock().unwrap().is_empty());
        quiet_preserves_model(&msg);
    }

    #[test]
    fn detached_ack_sla_spawns_and_succeeds_immediately() {
        let (rt, _, _, detached_rec) = services_with(false);
        let exit = Runtime::run(DurableInterpret::interpret_in_env(
            &workspace::Cmd::CheckAckSla,
            rt.context(),
        ));
        let Exit::Success(msg) = exit else {
            panic!("bd-bm6v: CheckAckSla with services must succeed immediately via DetachedEdge");
        };
        assert!(matches!(msg, Msg::DiagnoseFailed { .. }));
        assert_eq!(
            detached_rec.ran.lock().unwrap().as_slice(),
            &["check_ack_sla".to_string()]
        );
        quiet_preserves_model(&msg);
    }

    #[test]
    fn detached_spawn_refused_fails_typed() {
        let (rt, _, _, detached_rec) = services_with(true);
        let exit = Runtime::run(DurableInterpret::interpret_in_env(
            &workspace::Cmd::FetchInbox,
            rt.context(),
        ));
        let Exit::Failure(cause) = exit else {
            panic!("spawn refusal must fail typed, never succeed");
        };
        assert_eq!(detached_rec.ran.lock().unwrap().len(), 1);
        let msg = workspace::WorkspaceProgram::failure(&Failure::of_cause(cause));
        assert!(matches!(msg, Msg::DiagnoseFailed { ref name } if name == SHADOW_FAILURE_NAME));
    }

    #[test]
    fn detached_no_services_fails_typed() {
        assert!(
            !Runtime::run(DurableInterpret::interpret(&workspace::Cmd::FetchInbox)).is_success()
        );
        assert!(
            !Runtime::run(DurableInterpret::interpret_in_env(
                &workspace::Cmd::FetchInbox,
                None
            ))
            .is_success()
        );
        assert!(
            !Runtime::run(DurableInterpret::interpret(&workspace::Cmd::CheckAckSla)).is_success()
        );
        assert!(
            !Runtime::run(DurableInterpret::interpret_in_env(
                &workspace::Cmd::CheckAckSla,
                None
            ))
            .is_success()
        );
    }

    #[test]
    fn restart_and_factmiss_stay_on_the_live_path() {
        let (rt, _, prompt_rec, detached_rec) = services_with(false);
        for cmd in [
            workspace::Cmd::RestartWatch,
            workspace::Cmd::FactMiss { why: "w".into() },
        ] {
            let exit = Runtime::run(DurableInterpret::interpret_in_env(&cmd, rt.context()));
            assert!(
                !exit.is_success(),
                "live-path arms stay unowned by interpret"
            );
        }
        assert!(prompt_rec.ran.lock().unwrap().is_empty());
        assert!(detached_rec.ran.lock().unwrap().is_empty());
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

    /// bd-0jaqn: a forced re-observation answers even when the status did not
    /// change, and a pin the plane no longer lists answers unknown.
    #[test]
    fn a_forced_status_answer_always_reaches_the_fold() {
        let mut last: HashMap<String, String> =
            HashMap::from([("PinA".to_string(), "idle".to_string())]);
        let mut updates = vec![
            BrainMsg::PlaneStatus {
                pin: "PinA".into(),
                status: "idle".into(),
                now_us: 1,
            },
            BrainMsg::PlaneStatus {
                pin: "PinB".into(),
                status: "working".into(),
                now_us: 1,
            },
        ];
        merge_forced_statuses(
            &mut last,
            &mut updates,
            HashSet::from(["PinA".to_string(), "Gone".to_string()]),
            9,
        );
        let sent: Vec<(String, String)> = RtHost::changed_statuses(&mut last, updates)
            .into_iter()
            .filter_map(|m| match m {
                BrainMsg::PlaneStatus { pin, status, .. } => Some((pin, status)),
                _ => None,
            })
            .collect();
        assert!(
            sent.contains(&("PinA".to_string(), "idle".to_string())),
            "the unchanged answer still passes the transition filter: {sent:?}"
        );
        assert!(
            sent.iter().any(|(p, s)| p == "Gone" && s == "unknown"),
            "a pin the plane no longer lists answers unknown: {sent:?}"
        );
    }

    /// bd-0jaqn: the staleness rule is only about an injectable status that
    /// predates the answer; a busy/unknown status already holds the wake.
    #[test]
    fn only_an_old_injectable_status_parks_a_cursor_answer() {
        assert!(!cursor_answer_needs_fresh_status(
            Some("idle"),
            Some(200_000_000),
            100
        ));
        assert!(cursor_answer_needs_fresh_status(Some("idle"), Some(1), 100));
        assert!(cursor_answer_needs_fresh_status(Some("done"), None, 100));
        assert!(!cursor_answer_needs_fresh_status(
            Some("working"),
            Some(1),
            100
        ));
        assert!(!cursor_answer_needs_fresh_status(None, Some(1), 100));
    }

    /// bd-0jaqn: a cursor answer that would decide a wake on a status older
    /// than itself parks until the plane answers again, then replays.
    #[test]
    fn a_cursor_answer_on_a_stale_status_parks_for_one_observation() {
        let _home = crate::config::test_state_home();
        let (tx, _rx) = mpsc::channel(8);
        let mut host =
            RtHost::new(Config::default(), "stale-status", "stale-status", tx).expect("host");
        let (refresh_tx, refresh_rx) = std::sync::mpsc::channel();
        host.status_refresh = Some(refresh_tx);
        host.model
            .doorbell
            .statuses
            .insert("PinA".into(), "idle".into());
        host.status_seen.insert("PinA".into(), 1_000_000);
        let answer = BrainMsg::ToronCursor {
            pin: "PinA".into(),
            cursor_us: Some(0),
            cursor_ids: Vec::new(),
            read_at_secs: 100,
        };
        let parked = host.tick(&answer);
        assert!(
            parked
                .iter()
                .any(|e| matches!(e, Effect::Audit { kind, .. } if kind == "cursor_answer_parked")),
            "the park is visible: {parked:?}"
        );
        assert_eq!(refresh_rx.try_recv().expect("refresh asked"), "PinA");
        let replayed = host.tick(&BrainMsg::PlaneStatus {
            pin: "PinA".into(),
            status: "unknown".into(),
            now_us: 200_000_000,
        });
        assert!(
            replayed.iter().any(
                |e| matches!(e, Effect::Audit { kind, .. } if kind == "cursor_answer_replayed")
            ),
            "the answer replays after the fresh status: {replayed:?}"
        );
    }

    /// bd-0jaqn gate 36 order: stale idle, mail watch, cursor answer parked,
    /// refresh unknown. The parked answer must replay after the refresh, or
    /// the core waits forever for an answer the host swallowed.
    #[test]
    fn a_parked_cursor_answer_replays_after_the_refresh() {
        let _home = crate::config::test_state_home();
        let (tx, _rx) = mpsc::channel(8);
        let mut host = RtHost::new(Config::default(), "s8c", "s8c", tx).expect("host");
        let (refresh_tx, refresh_rx) = std::sync::mpsc::channel();
        host.status_refresh = Some(refresh_tx);
        host.model
            .doorbell
            .index
            .insert_pin("TopazCove".into(), None);
        host.tick(&BrainMsg::PlaneStatus {
            pin: "TopazCove".into(),
            status: "idle".into(),
            now_us: 1_000_000,
        });
        let line = serde_json::json!({
            "kind": 9, "id": "1".repeat(64), "pubkey": "b".repeat(64), "content": "",
            "tags": [
                ["p", "TopazCove"], ["toron-kind", "mail-delivered"],
                ["importance", "normal"], ["mid", "a".repeat(64)],
                ["ts_ms", "1796464054604000"],
            ],
            "created_at": 1_796_464_054,
        })
        .to_string();
        let effects = host.tick(&BrainMsg::Watch(line));
        assert!(
            effects
                .iter()
                .any(|e| matches!(e, Effect::ReadToronCursor { .. })),
            "the mail parks for its cursor read: {effects:?}"
        );
        let answer = BrainMsg::ToronCursor {
            pin: "TopazCove".into(),
            cursor_us: Some(0),
            cursor_ids: Vec::new(),
            read_at_secs: 1_796_464_060,
        };
        let parked = host.tick(&answer);
        assert!(
            parked
                .iter()
                .any(|e| matches!(e, Effect::Audit { kind, .. } if kind == "cursor_answer_parked")),
            "the answer waits: {parked:?}"
        );
        assert_eq!(refresh_rx.try_recv().expect("refresh asked"), "TopazCove");
        let replayed = host.tick(&BrainMsg::PlaneStatus {
            pin: "TopazCove".into(),
            status: "unknown".into(),
            now_us: 1_796_464_061_000_000,
        });
        assert!(
            replayed.iter().any(
                |e| matches!(e, Effect::Audit { kind, .. } if kind == "cursor_answer_replayed")
            ),
            "the parked answer replays after the refresh: {replayed:?}"
        );
        assert!(
            !replayed.iter().any(|e| matches!(e, Effect::Prompt { .. })),
            "a busy seat holds the wake: {replayed:?}"
        );
        // The command ends: the idle edge drains the held wake and re-reads
        // the cursor.
        let idle = host.tick(&BrainMsg::PlaneStatus {
            pin: "TopazCove".into(),
            status: "idle".into(),
            now_us: 1_796_464_200_000_000,
        });
        assert!(
            idle.iter()
                .any(|e| matches!(e, Effect::ReadToronCursor { .. })),
            "the idle edge asks for the cursor: {idle:?}"
        );
        // Its answer decides the wake exactly once.
        let rung = host.tick(&BrainMsg::ToronCursor {
            pin: "TopazCove".into(),
            cursor_us: Some(0),
            cursor_ids: Vec::new(),
            read_at_secs: 1_796_464_200,
        });
        assert_eq!(
            rung.iter()
                .filter(|e| matches!(e, Effect::Prompt { .. }))
                .count(),
            1,
            "the held wake rings exactly once: {rung:?}"
        );
    }
}

#[cfg(test)]
mod events_pump_arming_tests {
    use std::sync::Arc;

    /// bd-rrlo2: the pump reads the spawn registry, which is keyed by PROJECT.
    /// Arming it with the workspace (session id) finds no seats and leaves the
    /// events path inert; the live witness cannot see a journal row then.
    #[test]
    fn events_pumps_are_armed_by_project_not_workspace() {
        let src = crate::test_source::crate_source();
        let start = src
            .find("async fn run_embedded_async(")
            .expect("the embedded host runner");
        let window = &src[start..start + 12_000];
        // Built from pieces so this test's own source cannot satisfy it.
        let expected = format!("spawn_events_pumps(&cfg, {}, &tx);", "project");
        assert!(
            window.contains(&expected),
            "the daemon must arm events pumps with the project key"
        );
    }

    #[test]
    fn events_door_pins_follows_harness_registry_door_table() {
        let _home = crate::config::test_state_home();
        let project = "events-door-pins-table";
        let entries = vec![
            crate::state::SpawnEntry::profiled(
                "w1:p1",
                "oc",
                "coder",
                "opencode",
                Some("OcPin".into()),
            ),
            crate::state::SpawnEntry::profiled("w1:p2", "pi", "scout", "pi", Some("PiPin".into())),
            crate::state::SpawnEntry::profiled(
                "w1:p3",
                "cc",
                "planner",
                "claude",
                Some("CcPin".into()),
            ),
            crate::state::SpawnEntry::profiled(
                "w1:p4",
                "gk",
                "reviewer",
                "grok",
                Some("GkPin".into()),
            ),
            crate::state::SpawnEntry::profiled(
                "w1:p5",
                "ag",
                "coder",
                "antigravity",
                Some("AgPin".into()),
            ),
        ];
        crate::state::save_spawn_registry(project, &entries).expect("save registry");
        let pins = super::RtHost::events_door_pins_from_registry(
            &crate::state::load_spawn_registry(project),
        );
        assert_eq!(
            pins,
            ["AgPin", "CcPin", "OcPin", "PiPin"]
                .into_iter()
                .map(String::from)
                .collect()
        );
    }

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

    struct MovingClock {
        now_us: Arc<std::sync::atomic::AtomicI64>,
    }

    impl MovingClock {
        fn new(now_us: i64) -> Self {
            Self {
                now_us: Arc::new(std::sync::atomic::AtomicI64::new(now_us)),
            }
        }

        fn advance(&self, delta_us: i64) {
            self.now_us
                .fetch_add(delta_us, std::sync::atomic::Ordering::SeqCst);
        }
    }

    impl crate::authority::Clock for MovingClock {
        fn now_unix(&self) -> u64 {
            self.now_us.load(std::sync::atomic::Ordering::SeqCst).max(0) as u64 / 1_000_000
        }

        fn now_micros(&self) -> i64 {
            self.now_us.load(std::sync::atomic::Ordering::SeqCst)
        }
    }

    #[test]
    fn a_tick_with_nothing_to_stamp_never_reads_the_plane() {
        let (mut host, _tmp) = ack_host();
        queue_wake(
            &mut host,
            "GoldBluff",
            "evt-stamped",
            Some(1_700_000_000_000_000),
        );
        let before = host.plane_reads();
        doorbell_rt::Host::tick(
            &mut host,
            &doorbell_rt::BrainMsg::PlaneStatus {
                pin: "GoldBluff".into(),
                status: "working".into(),
                now_us: 1_700_000_000_000_000,
            },
        );
        assert_eq!(
            host.plane_reads(),
            before,
            "stamped-only tick must not resolve pins"
        );

        host.model
            .doorbell
            .events_door_pins
            .insert("GoldBluff".into());
        queue_wake(&mut host, "GoldBluff", "evt-unstamped", None);
        doorbell_rt::Host::tick(
            &mut host,
            &doorbell_rt::BrainMsg::PlaneStatus {
                pin: "GoldBluff".into(),
                status: "working".into(),
                now_us: 1_700_000_000_000_000,
            },
        );
        assert!(
            host.plane_reads() > before,
            "an unstamped wake must trigger pin resolution"
        );
        assert!(
            host.model.doorbell.queues["GoldBluff"]
                .iter()
                .any(|wake| wake.event_id.as_deref() == Some("evt-unstamped")
                    && wake.created_us.is_some()),
            "the new wake must be stamped"
        );
    }

    #[test]
    fn events_door_pins_come_from_the_toron_agent_profile() {
        let registry: Vec<crate::state::SpawnEntry> = Vec::new();
        let named: Vec<crate::state::SpawnEntry> = Vec::new();
        let bridged = vec![
            "IndigoBluff".to_string(),
            "ChartreuseBass".to_string(),
            "CreamDune".to_string(),
        ];
        let pins =
            super::RtHost::events_door_pins_for(&registry, &named, &bridged, |pin| match pin {
                "IndigoBluff" => Some("opencode".into()),
                "ChartreuseBass" => Some("pi".into()),
                "CreamDune" => Some("antigravity".into()),
                _ => None,
            });
        assert_eq!(pins.len(), 3, "live pins known only via whois: {pins:?}");
        for pin in &bridged {
            assert!(pins.contains(pin), "{pin} missing from {pins:?}");
        }
    }

    #[test]
    fn an_unclassifiable_queued_wake_is_audited_loudly() {
        let (mut host, _tmp) = ack_host();
        let line = crate::doorbell::deferred_wake_line_for("ack-timer", "GrayBluff");
        let effects = doorbell_rt::Host::tick(
            &mut host,
            &doorbell_rt::BrainMsg::PromptRefused {
                pin: "GrayBluff".into(),
                line,
                event_id: Some("evt-unclassified".into()),
            },
        );
        assert!(
            effects.iter().any(|effect| matches!(
                effect,
                crate::doorbell_host::Effect::Audit { kind, pin, .. }
                    if kind == "events_door_unclassified" && pin == "GrayBluff"
            )),
            "skip must be loud: {effects:?}"
        );
    }

    #[test]
    fn events_door_pins_cover_a_bridge_only_seat_not_a_codex_seat() {
        let registry: Vec<crate::state::SpawnEntry> = Vec::new();
        let named = vec![
            crate::state::SpawnEntry::profiled(
                "p1",
                "name-a",
                "role",
                "claude",
                Some("TanDune".into()),
            ),
            crate::state::SpawnEntry::profiled(
                "p2",
                "name-b",
                "role",
                "codex",
                Some("GrayBluff".into()),
            ),
        ];
        let bridged = vec!["TanDune".to_string(), "GrayBluff".to_string()];
        let pins = super::RtHost::events_door_pins_for(&registry, &named, &bridged, |_| None);
        assert!(
            pins.contains("TanDune"),
            "bridge-only events seat: {pins:?}"
        );
        assert!(!pins.contains("GrayBluff"), "codex seat has no events door");
    }

    #[tokio::test(start_paused = true)]
    async fn armed_events_ack_deadline_fires_without_a_sweep() {
        use doorbell_core::EVENTS_ACK_BOUND_US;
        let _home = crate::config::test_state_home();
        let tmp = tempfile::tempdir().expect("temp state dir");
        let base = 1_700_000_000_000_000i64;
        let now_us = Arc::new(std::sync::atomic::AtomicI64::new(base));
        let clock: Arc<dyn crate::authority::Clock> = Arc::new(MovingClock {
            now_us: Arc::clone(&now_us),
        });
        let (tx, mut rx) = tokio::sync::mpsc::channel(64);
        let mut host = super::RtHost::new(
            crate::Config::default(),
            "ack-timer",
            "ack-timer-ws",
            tx.clone(),
        )
        .expect("host")
        .with_clock(Arc::clone(&clock))
        .with_state_dir(tmp.path().to_path_buf());
        super::arm_events_ack_deadline(
            tx.clone(),
            host.ack_deadline_slot(),
            host.ack_deadline_notify(),
            Arc::clone(&clock),
        );
        // The events seat is live even though the spawn registry has no row.
        host.model
            .doorbell
            .events_door_pins
            .insert("TanDune".into());

        let line = crate::doorbell::deferred_wake_line_for("ack-timer", "TanDune");
        doorbell_rt::Host::tick(
            &mut host,
            &doorbell_rt::BrainMsg::PromptRefused {
                pin: "TanDune".into(),
                line,
                event_id: Some("evt-timer".into()),
            },
        );
        assert_eq!(
            host.next_events_ack_deadline_us(),
            Some(base + EVENTS_ACK_BOUND_US as i64)
        );

        // A seat with no events client must never be stamped or ack-ringed.
        let other_line = crate::doorbell::deferred_wake_line_for("ack-timer", "GrayBluff");
        doorbell_rt::Host::tick(
            &mut host,
            &doorbell_rt::BrainMsg::PromptRefused {
                pin: "GrayBluff".into(),
                line: other_line,
                event_id: Some("evt-no-events".into()),
            },
        );
        assert!(
            host.model.doorbell.queues["GrayBluff"]
                .iter()
                .all(|wake| wake.created_us.is_none()),
            "non-events seat must not get a deadline stamp"
        );

        // No Sweep is sent. Advance only the timer's own duration.
        let due = base + EVENTS_ACK_BOUND_US as i64 + 50_000;
        now_us.store(due, std::sync::atomic::Ordering::SeqCst);
        tokio::time::advance(std::time::Duration::from_micros(
            50_000 + EVENTS_ACK_BOUND_US,
        ))
        .await;
        let msg = tokio::time::timeout(std::time::Duration::from_secs(1), rx.recv())
            .await
            .expect("deadline task sent a message")
            .expect("channel open");
        assert!(
            matches!(msg, doorbell_rt::BrainMsg::EventsAckDeadline { .. }),
            "the armed deadline must fire without a sweep: {msg:?}"
        );
    }

    #[test]
    fn prompt_refused_keeps_the_agy_wake_id_through_the_host() {
        use doorbell_core::EVENTS_ACK_BOUND_US;
        let (mut host, _tmp) = ack_host();
        let line = crate::doorbell::deferred_wake_line_for("ack-expiry", "TanDune");
        doorbell_rt::Host::tick(
            &mut host,
            &doorbell_rt::BrainMsg::PromptRefused {
                pin: "TanDune".into(),
                line,
                event_id: Some("evt-agy".into()),
            },
        );
        let queued = host.model.doorbell.queues.get("TanDune").expect("queued");
        assert!(
            queued
                .iter()
                .any(|wake| wake.event_id.as_deref() == Some("evt-agy")),
            "host must not drop the wake id: {queued:?}"
        );

        let old = super::fixed_clock().now_micros() - EVENTS_ACK_BOUND_US as i64 - 1;
        for wake in host
            .model
            .doorbell
            .queues
            .get_mut("TanDune")
            .expect("queued")
        {
            wake.created_us = Some(old);
        }
        host.model
            .doorbell
            .statuses
            .insert("TanDune".into(), "idle".into());
        let effects = expire_and_answer(&mut host, Some(vec!["TanDune".into()]));
        assert!(
            effects.iter().any(|effect| matches!(
                effect,
                crate::doorbell_host::Effect::Audit { kind, detail, .. }
                    if kind == "deferred_ack_expired" && detail["id"] == "evt-agy"
            )),
            "expiry must name the wake id: {effects:?}"
        );
    }

    #[test]
    fn a_pulled_mail_never_rings_at_expiry() {
        use doorbell_core::EVENTS_ACK_BOUND_US;
        let (host, _tmp) = ack_host();
        let old = super::fixed_clock().now_micros() - EVENTS_ACK_BOUND_US as i64 - 1;
        let mut host = {
            let mut h = host;
            queue_wake(&mut h, "PlumDune", "evt-read", Some(old));
            h
        };
        host = host.with_pull_cursor(move |_pin| {
            Some(crate::doorbell::PullCursor {
                cursor_us: old + 1,
                cursor_ids: vec!["evt-read".to_string()],
            })
        });
        let effects = expire_and_answer(&mut host, Some(vec!["PlumDune".into()]));
        assert!(
            effects.iter().any(|effect| matches!(
                effect,
                crate::doorbell_host::Effect::Audit { kind, .. }
                    if kind == "deferred_ack_expired_read"
            )),
            "read mail must be journaled: {effects:?}"
        );
        assert!(
            !effects
                .iter()
                .any(|effect| matches!(effect, crate::doorbell_host::Effect::Prompt { .. })),
            "a pulled mail must never ring: {effects:?}"
        );
    }

    #[test]
    fn a_cursor_past_the_mail_stamp_also_counts_as_read() {
        use doorbell_core::EVENTS_ACK_BOUND_US;
        let (host, _tmp) = ack_host();
        let old = super::fixed_clock().now_micros() - EVENTS_ACK_BOUND_US as i64 - 1;
        let mut host = {
            let mut h = host;
            queue_wake(&mut h, "PlumDune", "evt-by-stamp", Some(old));
            h
        };
        host = host.with_pull_cursor(move |_pin| {
            Some(crate::doorbell::PullCursor {
                cursor_us: old + 1,
                cursor_ids: Vec::new(),
            })
        });
        let effects = expire_and_answer(&mut host, Some(vec!["PlumDune".into()]));
        assert!(
            effects.iter().any(|effect| matches!(
                effect,
                crate::doorbell_host::Effect::Audit { kind, .. }
                    if kind == "deferred_ack_expired_read"
            )),
            "stamp behind cursor must count as read: {effects:?}"
        );
    }

    #[test]
    fn a_non_due_wake_never_reads_the_pull_cursor() {
        use doorbell_core::EVENTS_ACK_BOUND_US;
        let (host, _tmp) = ack_host();
        let now = super::fixed_clock().now_micros();
        let reads = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = reads.clone();
        let mut host = host.with_pull_cursor(move |_pin| {
            counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            None
        });
        queue_wake(&mut host, "FreshPin", "evt-fresh", Some(now));
        let effects = expire_and_answer(&mut host, Some(vec!["FreshPin".into()]));
        assert_eq!(
            reads.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "a wake inside the ack window must not spawn a cursor read: {effects:?}"
        );

        let old = now - EVENTS_ACK_BOUND_US as i64 - 1;
        queue_wake(&mut host, "DuePin", "evt-due", Some(old));
        let effects = expire_and_answer(&mut host, Some(vec!["DuePin".into(), "FreshPin".into()]));
        assert_eq!(
            reads.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "only the due wake reads the cursor: {effects:?}"
        );
    }

    #[test]
    fn events_ack_deadline_expires_a_deferral_without_a_sweep() {
        use doorbell_core::EVENTS_ACK_BOUND_US;
        let (mut host, _tmp) = ack_host();
        let clock = super::fixed_clock();
        let old = clock.now_micros() - EVENTS_ACK_BOUND_US as i64 - 1;
        queue_wake(&mut host, "GoldBluff", "evt-deadline", Some(old));
        assert_eq!(
            host.next_events_ack_deadline_us(),
            Some(old + EVENTS_ACK_BOUND_US as i64)
        );

        let asks = doorbell_rt::Host::tick(
            &mut host,
            &doorbell_rt::BrainMsg::EventsAckDeadline {
                now_us: clock.now_micros() as u64,
            },
        );
        assert!(
            asks.iter().any(|effect| matches!(
                effect,
                crate::doorbell_host::Effect::ReadToronCursor { pin } if pin == "GoldBluff"
            )),
            "the deadline must ask for a fresh cursor: {asks:?}"
        );
        // The brain answers that ask on the ToronCursor row; no Sweep needed.
        let effects = doorbell_rt::Host::tick(
            &mut host,
            &doorbell_rt::BrainMsg::ToronCursor {
                pin: "GoldBluff".into(),
                cursor_us: None,
                cursor_ids: Vec::new(),
                read_at_secs: clock.now_unix(),
            },
        );
        assert!(
            effects.iter().any(|effect| matches!(
                effect,
                crate::doorbell_host::Effect::Audit { kind, detail, .. }
                    if kind == "deferred_ack_expired" && detail["id"] == "evt-deadline"
            )),
            "deadline must expire by itself, no Sweep: {effects:?}"
        );
        assert!(host.next_events_ack_deadline_us().is_none());
    }

    /// Drive the journaled ask -> fresh answer shape the brain uses, so a
    /// unit test sees the same decision the live doorbell journals.
    fn expire_and_answer(
        host: &mut super::RtHost,
        live: Option<Vec<String>>,
    ) -> Vec<doorbell_rt::Effect> {
        let asks = host.expire_ack_deferrals(live);
        let pins: Vec<String> = asks
            .iter()
            .filter_map(|effect| match effect {
                doorbell_rt::Effect::ReadToronCursor { pin } => Some(pin.clone()),
                _ => None,
            })
            .collect();
        let mut out = asks;
        for pin in pins {
            let (cursor_us, cursor_ids) = host
                .read_toron_pull_cursor(&pin)
                .map(|pull| (Some(pull.cursor_us), pull.cursor_ids))
                .unwrap_or((None, Vec::new()));
            out.extend(host.resolve_expiry_cursor(&pin, cursor_us, &cursor_ids));
        }
        out
    }

    fn queue_wake(host: &mut super::RtHost, pin: &str, id: &str, created_us: Option<i64>) {
        let line = crate::doorbell::deferred_wake_line_for("ack-expiry", pin);
        let mut wake = doorbell_core::QueuedWake::with_thread(
            doorbell_core::WakeKind::AtIdle,
            id,
            None,
            line,
            Some(id.to_string()),
        );
        wake.created_us = created_us;
        wake.pin = pin.to_string();
        wake.project = "ack-expiry".to_string();
        host.model
            .doorbell
            .queues
            .entry(pin.to_string())
            .or_default()
            .push(wake);
    }

    fn is_ack_ring(effects: &[doorbell_rt::Effect]) -> bool {
        effects.iter().any(|e| {
            matches!(
                e,
                doorbell_rt::Effect::Prompt { event_id: Some(id), .. } if id == "evt-ack-expiry"
            )
        })
    }

    fn is_audit(effects: &[doorbell_rt::Effect], kind: &str) -> bool {
        effects.iter().any(|e| {
            matches!(
                e,
                doorbell_rt::Effect::Audit { kind: k, .. } if k == kind
            )
        })
    }

    #[test]
    fn a_deferral_past_the_ack_bound_rings_once() {
        let (mut host, _tmp) = ack_host();
        let old = super::fixed_clock().now_micros() - doorbell_core::EVENTS_ACK_BOUND_US as i64 - 1;
        queue_wake(&mut host, "GoldBluff", "evt-ack-expiry", Some(old));
        let effects = expire_and_answer(&mut host, Some(vec!["GoldBluff".into()]));
        assert!(is_ack_ring(&effects), "ack expiry must ring: {effects:?}");
        assert!(is_audit(&effects, "deferred_ack_expired"));
        assert!(expire_and_answer(&mut host, Some(vec!["GoldBluff".into()])).is_empty());
    }

    /// bd-cwlp0 (live S8): a wake held for a working pane rings exactly
    /// once on the idle edge, through the host tick composition (fold,
    /// expiry scan, cursor answers) — never stranded, never twice.
    #[test]
    fn a_wake_held_for_a_busy_pane_rings_once_when_the_pane_idles() {
        use crate::authority::Clock;
        let (mut host, _tmp) = ack_host();
        let clock = std::sync::Arc::new(MovingClock::new(1_700_000_000_000_000));
        host = host.with_clock(clock.clone());
        host.model
            .doorbell
            .events_door_pins
            .insert("GoldBluff".into());
        let t0 = 1_700_000_000_000_000i64;
        queue_wake(&mut host, "GoldBluff", "evt-s8", Some(t0 - 31_000_000));
        let mut prompts = 0usize;
        let drive = |host: &mut super::RtHost, msg: doorbell_rt::BrainMsg, prompts: &mut usize| {
            let fx = doorbell_rt::Host::tick(host, &msg);
            *prompts += fx
                .iter()
                .filter(|e| matches!(e, doorbell_rt::Effect::Prompt { .. }))
                .count();
            fx
        };
        let _ = drive(
            &mut host,
            doorbell_rt::BrainMsg::PlaneStatus {
                pin: "GoldBluff".into(),
                status: "working".into(),
                now_us: t0 as u64,
            },
            &mut prompts,
        );
        clock.advance(40_000_000);
        let _ = drive(
            &mut host,
            doorbell_rt::BrainMsg::Sweep {
                now: clock.now_unix(),
            },
            &mut prompts,
        );
        let _ = drive(
            &mut host,
            doorbell_rt::BrainMsg::ToronCursor {
                pin: "GoldBluff".into(),
                cursor_us: Some(t0 - 32_000_000),
                cursor_ids: Vec::new(),
                read_at_secs: clock.now_unix(),
            },
            &mut prompts,
        );
        clock.advance(40_000_000);
        let _ = drive(
            &mut host,
            doorbell_rt::BrainMsg::Sweep {
                now: clock.now_unix(),
            },
            &mut prompts,
        );
        let _ = drive(
            &mut host,
            doorbell_rt::BrainMsg::ToronCursor {
                pin: "GoldBluff".into(),
                cursor_us: Some(t0 - 32_000_000),
                cursor_ids: Vec::new(),
                read_at_secs: clock.now_unix(),
            },
            &mut prompts,
        );
        assert_eq!(prompts, 0, "a working pane must not be rung yet");
        let _ = drive(
            &mut host,
            doorbell_rt::BrainMsg::PlaneStatus {
                pin: "GoldBluff".into(),
                status: "idle".into(),
                now_us: clock.now_micros() as u64,
            },
            &mut prompts,
        );
        let _ = drive(
            &mut host,
            doorbell_rt::BrainMsg::ToronCursor {
                pin: "GoldBluff".into(),
                cursor_us: Some(t0 - 32_000_000),
                cursor_ids: Vec::new(),
                read_at_secs: clock.now_unix(),
            },
            &mut prompts,
        );
        clock.advance(40_000_000);
        let _ = drive(
            &mut host,
            doorbell_rt::BrainMsg::Sweep {
                now: clock.now_unix(),
            },
            &mut prompts,
        );
        let _ = drive(
            &mut host,
            doorbell_rt::BrainMsg::ToronCursor {
                pin: "GoldBluff".into(),
                cursor_us: Some(t0 - 32_000_000),
                cursor_ids: Vec::new(),
                read_at_secs: clock.now_unix(),
            },
            &mut prompts,
        );
        assert_eq!(
            prompts, 1,
            "the held wake must ring exactly once after the pane idles"
        );
    }

    /// bd-cwlp0 variant: the idle-edge cursor answer lands on a status
    /// older than itself, so the host parks it for one fresh observation;
    /// the forced refresh replays it and the parked slot must ring.
    #[test]
    fn a_parked_cursor_answer_decides_the_idle_edge_slot_after_replay() {
        let (mut host, _tmp) = ack_host();
        let clock = std::sync::Arc::new(MovingClock::new(1_700_000_000_900_000));
        host = host.with_clock(clock.clone());
        let (refresh_tx, _refresh_rx) = std::sync::mpsc::channel::<String>();
        host.status_refresh = Some(refresh_tx);
        host.model
            .doorbell
            .events_door_pins
            .insert("GoldBluff".into());
        let t0 = 1_700_000_000_000_000i64;
        queue_wake(&mut host, "GoldBluff", "evt-s8park", Some(t0 - 31_000_000));
        host.model
            .doorbell
            .statuses
            .insert("GoldBluff".into(), "working".into());
        let idle_effects = doorbell_rt::Host::tick(
            &mut host,
            &doorbell_rt::BrainMsg::PlaneStatus {
                pin: "GoldBluff".into(),
                status: "idle".into(),
                now_us: 1_700_000_000_900_000,
            },
        );
        assert!(
            idle_effects
                .iter()
                .any(|e| matches!(e, doorbell_rt::Effect::ReadToronCursor { .. })),
            "idle edge parks and asks: {idle_effects:?}"
        );
        let parked = doorbell_rt::Host::tick(
            &mut host,
            &doorbell_rt::BrainMsg::ToronCursor {
                pin: "GoldBluff".into(),
                cursor_us: Some(t0 - 32_000_000),
                cursor_ids: Vec::new(),
                read_at_secs: 1_700_000_001,
            },
        );
        assert!(
            parked.iter().any(|e| matches!(
                e,
                doorbell_rt::Effect::Audit { kind, .. } if kind == "cursor_answer_parked"
            )),
            "the answer parks for a fresh status: {parked:?}"
        );
        let replayed = doorbell_rt::Host::tick(
            &mut host,
            &doorbell_rt::BrainMsg::PlaneStatus {
                pin: "GoldBluff".into(),
                status: "idle".into(),
                now_us: 1_700_000_002_000_000,
            },
        );
        assert!(
            replayed
                .iter()
                .any(|e| matches!(e, doorbell_rt::Effect::Prompt { .. })),
            "the replayed answer must ring the held wake: {replayed:?}"
        );
    }

    #[test]
    fn a_late_native_claim_stops_the_ack_ring() {
        let (mut host, tmp) = ack_host();
        let old = super::fixed_clock().now_micros() - doorbell_core::EVENTS_ACK_BOUND_US as i64 - 1;
        queue_wake(&mut host, "GoldBluff", "evt-ack-expiry", Some(old));
        assert!(crate::wake_rung::claim(tmp.path(), "evt-ack-expiry"));
        let effects = expire_and_answer(&mut host, Some(vec!["GoldBluff".into()]));
        assert!(!is_ack_ring(&effects), "a native claim must not be doubled");
        assert!(is_audit(&effects, "deferred_ack_expired_claimed"));
    }

    /// Gate #8 S3 + captain's id-join correction: the plugin delivered
    /// mail A (its delivery-log row carries A's mail id) but not mail B.
    /// Only A's wake settles as claimed; B still rings. No time window.
    #[test]
    fn a_plugin_delivery_of_one_wake_never_settles_another() {
        let (mut host, tmp) = ack_host();
        let old = super::fixed_clock().now_micros() - doorbell_core::EVENTS_ACK_BOUND_US as i64 - 1;
        queue_wake(&mut host, "GoldBluff", "evt-a", Some(old));
        queue_wake(&mut host, "GoldBluff", "evt-b", Some(old));
        for (idx, mid) in [(0usize, "mid-a"), (1usize, "mid-b")] {
            host.model
                .doorbell
                .queues
                .get_mut("GoldBluff")
                .expect("queue")[idx]
                .mid = Some(mid.into());
        }
        let log_dir = tmp.path().join("delivery-logs");
        std::fs::create_dir_all(&log_dir).expect("delivery log dir");
        std::fs::write(
            log_dir.join("ack-expiry-GoldBluff.jsonl"),
            "{\"ts\":\"2026-12-11T23:50:03.669Z\",\"watch\":\"mail-addressed-normal\",\"name\":\"mail.addressed\",\"event_id\":\"plugin-evt-1\",\"cursor\":\"42\",\"mail_id\":\"mid-a\"}\n",
        )
        .expect("delivery log row");
        let effects = expire_and_answer(&mut host, Some(vec!["GoldBluff".into()]));
        assert!(
            is_audit(&effects, "deferred_ack_expired_claimed"),
            "the delivered wake settles as claimed: {effects:?}"
        );
        assert!(
            effects.iter().any(|e| matches!(
                e,
                doorbell_rt::Effect::Prompt { event_id: Some(id), .. } if id == "evt-b"
            )),
            "the undelivered wake still rings: {effects:?}"
        );
        assert!(
            !effects.iter().any(|e| matches!(
                e,
                doorbell_rt::Effect::Prompt { event_id: Some(id), .. } if id == "evt-a"
            )),
            "the delivered wake never rings: {effects:?}"
        );
    }

    /// The claimed check must honour every identity the wake carries, not
    /// only the bus event id: a claim under the mail id stops the ring.
    #[test]
    fn a_claim_under_the_mail_id_stops_the_ack_ring() {
        let (mut host, tmp) = ack_host();
        let old = super::fixed_clock().now_micros() - doorbell_core::EVENTS_ACK_BOUND_US as i64 - 1;
        queue_wake(&mut host, "GoldBluff", "evt-ack-expiry", Some(old));
        host.model
            .doorbell
            .queues
            .get_mut("GoldBluff")
            .expect("queue")[0]
            .mid = Some("mid-ack-1".into());
        assert!(crate::wake_rung::claim(tmp.path(), "mid-ack-1"));
        let effects = expire_and_answer(&mut host, Some(vec!["GoldBluff".into()]));
        assert!(
            !is_ack_ring(&effects),
            "a mail-id claim must not be doubled"
        );
        assert!(is_audit(&effects, "deferred_ack_expired_claimed"));
    }

    #[test]
    fn an_unknown_pin_without_presence_or_registry_escalates() {
        let (mut host, _tmp) = ack_host();
        let old = super::fixed_clock().now_micros() - doorbell_core::EVENTS_ACK_BOUND_US as i64 - 1;
        queue_wake(&mut host, "GoldBluff", "evt-ack-expiry", Some(old));
        assert!(!host.model.presence.contains_key("GoldBluff"));
        let effects = expire_and_answer(&mut host, Some(vec![]));
        assert!(!is_ack_ring(&effects), "a gone pane cannot be typed into");
        assert!(
            is_audit(&effects, "deferred_ack_expired_escalated"),
            "{effects:?}"
        );
        assert!(
            expire_and_answer(&mut host, Some(vec![])).is_empty(),
            "no escalation spam"
        );
    }

    #[test]
    fn a_wake_without_a_stamp_ages_from_first_seen() {
        let (mut host, _tmp) = ack_host();
        queue_wake(&mut host, "GoldBluff", "evt-ack-expiry", None);
        host.deferred_seen.insert(
            "evt-ack-expiry".into(),
            super::fixed_clock().now_micros() - doorbell_core::EVENTS_ACK_BOUND_US as i64 - 1,
        );
        let effects = expire_and_answer(&mut host, Some(vec!["GoldBluff".into()]));
        assert!(
            is_ack_ring(&effects),
            "missing created_us must not silently skip: {effects:?}"
        );
        assert!(is_audit(&effects, "deferred_ack_expired"));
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

    #[test]
    fn an_unstamped_queue_entry_gets_the_injected_clock_at_enqueue() {
        let (mut host, _tmp) = ack_host();
        host.model
            .doorbell
            .events_door_pins
            .insert("GoldBluff".to_string());
        queue_wake(&mut host, "GoldBluff", "evt-ack-expiry", None);
        host.stamp_enqueued();
        assert_eq!(
            host.model.doorbell.queues["GoldBluff"][0].created_us,
            Some(super::fixed_clock().now_micros())
        );
    }

    /// bd-2l90d replay of the SunnyDune journal (session:01a2224f, 13:20):
    /// plugin wake with a mid, the seat's `toron next`, then the ack deadline.
    /// The cached cursor at ask time predates the mail; only the fresh answer
    /// carries the mid. No ring after the pull. On 40af0dac the expiry decided
    /// synchronously from the stale cache and rang — this test goes RED.
    #[test]
    fn the_sunny_dune_trace_never_rings_after_the_fresh_pull() {
        use doorbell_core::EVENTS_ACK_BOUND_US;

        let (mut host, _tmp) = ack_host();
        let clock = super::fixed_clock();
        let now = clock.now_micros();
        let mid = "f69994d023ef82315e19a1435179882b4550983bf77a4a1743a762f3ab8d167e";
        let watch = format!(
            r#"{{"kind":9,"id":"3623125620f407288ebd92c0993dd72fca3ce3573b204793154be728d90bdfc7","pubkey":"{}","created_at":{},"tags":[["p","{}"],["toron-kind","mail-delivered"],["mid","{mid}"],["ts_ms",{}]],"content":""}}"#,
            "a".repeat(64),
            now / 1_000_000,
            "b".repeat(64),
            now,
        );
        host.model
            .doorbell
            .index
            .insert_pin("SunnyDune".into(), Some("b".repeat(64)));
        host.model
            .doorbell
            .events_door_pins
            .insert("SunnyDune".into());

        // Plugin wake arrives; an events-door seat defers silently in-window.
        let arrival = doorbell_rt::Host::tick(&mut host, &doorbell_rt::BrainMsg::Watch(watch));
        assert!(
            !arrival
                .iter()
                .any(|effect| matches!(effect, doorbell_rt::Effect::Prompt { .. })),
            "the wake must defer during the ack window: {arrival:?}"
        );
        let queued = &host.model.doorbell.queues["SunnyDune"][0];
        assert_eq!(
            queued.event_id.as_deref(),
            Some("3623125620f407288ebd92c0993dd72fca3ce3573b204793154be728d90bdfc7"),
            "the bus id stays on event_id so wake_rung can dedupe"
        );
        assert_eq!(
            queued.mid.as_deref(),
            Some(mid),
            "the mid rides beside it so cursor_ids can prove the pull"
        );

        // The reader is stale at ask time (before toron next), fresh after.
        let reads = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = reads.clone();
        let stale = now - EVENTS_ACK_BOUND_US as i64 - 2_000_000;
        host = host.with_pull_cursor(move |_pin| {
            let n = counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
            if n == 1 {
                Some(crate::doorbell::PullCursor {
                    cursor_us: stale,
                    cursor_ids: Vec::new(),
                })
            } else {
                Some(crate::doorbell::PullCursor {
                    cursor_us: now + 1_000_000,
                    cursor_ids: vec![mid.to_string()],
                })
            }
        });
        for wake in host
            .model
            .doorbell
            .queues
            .get_mut("SunnyDune")
            .expect("queued")
        {
            wake.created_us = Some(now - EVENTS_ACK_BOUND_US as i64 - 1);
        }

        // Deadline asks for a fresh cursor; it must not ring from the cache.
        let asks = doorbell_rt::Host::tick(
            &mut host,
            &doorbell_rt::BrainMsg::EventsAckDeadline {
                now_us: clock.now_unix(),
            },
        );
        assert!(
            asks.iter().any(|effect| matches!(
                effect,
                doorbell_rt::Effect::ReadToronCursor { pin } if pin == "SunnyDune"
            )),
            "expiry must journal a cursor ask: {asks:?}"
        );
        assert!(
            !asks
                .iter()
                .any(|effect| matches!(effect, doorbell_rt::Effect::Prompt { .. })),
            "no ring before the fresh answer: {asks:?}"
        );

        // toron next pulled the mail; the fresh answer decides as read.
        let decided = doorbell_rt::Host::tick(
            &mut host,
            &doorbell_rt::BrainMsg::ToronCursor {
                pin: "SunnyDune".into(),
                cursor_us: Some(now + 1_000_000),
                cursor_ids: vec![mid.to_string()],
                read_at_secs: clock.now_unix(),
            },
        );
        assert!(
            is_audit(&decided, "deferred_ack_expired_read"),
            "the fresh answer must record the pull: {decided:?}"
        );
        assert!(
            !decided
                .iter()
                .any(|effect| matches!(effect, doorbell_rt::Effect::Prompt { .. })),
            "a pulled mail must never ring: {decided:?}"
        );
    }

    #[test]
    fn a_busy_pane_holds_its_expiry_ring_until_it_is_idle() {
        use crate::authority::Clock;
        use doorbell_core::EVENTS_ACK_BOUND_US;

        let (mut host, _tmp) = ack_host();
        let clock = std::sync::Arc::new(MovingClock::new(1_700_000_000_000_000));
        host = host.with_clock(clock.clone());
        host = host.with_live_pins(&["SunnyDune"]);
        host.model
            .doorbell
            .events_door_pins
            .insert("SunnyDune".into());
        host.model
            .doorbell
            .statuses
            .insert("SunnyDune".into(), "working".into());
        let mid = "e".repeat(64);
        doorbell_rt::Host::tick(
            &mut host,
            &doorbell_rt::BrainMsg::InboxFetched {
                pin: "SunnyDune".into(),
                rows: vec![serde_json::json!({
                    "id": mid, "created_ts_us": clock.now_micros(),
                    "tags": [["mid", mid]], "importance": "normal", "subject": "done"
                })],
            },
        );
        clock.advance(EVENTS_ACK_BOUND_US as i64 + 1);
        let held = doorbell_rt::Host::tick(
            &mut host,
            &doorbell_rt::BrainMsg::EventsAckDeadline {
                now_us: clock.now_unix(),
            },
        );
        assert!(
            !held.iter().any(|e| matches!(
                e,
                doorbell_rt::Effect::ReadToronCursor { .. } | doorbell_rt::Effect::Prompt { .. }
            )),
            "a busy captain's wake is held, not asked about or rung: {held:?}"
        );
        assert_eq!(
            host.model.doorbell.queues["SunnyDune"].len(),
            1,
            "still queued"
        );

        host.model
            .doorbell
            .statuses
            .insert("SunnyDune".into(), "idle".into());
        let due = doorbell_rt::Host::tick(
            &mut host,
            &doorbell_rt::BrainMsg::EventsAckDeadline {
                now_us: clock.now_unix(),
            },
        );
        assert!(
            due.iter().any(|e| matches!(
                e,
                doorbell_rt::Effect::ReadToronCursor { pin } if pin == "SunnyDune"
            )),
            "once idle the expiry asks: {due:?}"
        );
    }

    /// bd-s3-fallback-no-ring-nelgv (gate #5 pi leg): a pane whose status
    /// never leaves `unknown` (pi emits no idle record) must not busy-hold
    /// its ack-expiry fallback for the whole cap — the expiry cursor answer
    /// is the arbiter, and the ring refusal still gates the actual type.
    #[test]
    fn an_unknown_status_pane_expires_at_the_ack_bound() {
        use crate::authority::Clock;
        use doorbell_core::EVENTS_ACK_BOUND_US;

        let (mut host, _tmp) = ack_host();
        let clock = std::sync::Arc::new(MovingClock::new(1_700_000_000_000_000));
        host = host.with_clock(clock.clone());
        host = host.with_live_pins(&["SunnyDune"]);
        host.model
            .doorbell
            .events_door_pins
            .insert("SunnyDune".into());
        host.model
            .doorbell
            .statuses
            .insert("SunnyDune".into(), "unknown".into());
        let mid = "d".repeat(64);
        doorbell_rt::Host::tick(
            &mut host,
            &doorbell_rt::BrainMsg::InboxFetched {
                pin: "SunnyDune".into(),
                rows: vec![serde_json::json!({
                    "id": mid, "created_ts_us": clock.now_micros(),
                    "tags": [["mid", mid]], "importance": "normal", "subject": "done"
                })],
            },
        );
        clock.advance(EVENTS_ACK_BOUND_US as i64 + 1);
        let due = doorbell_rt::Host::tick(
            &mut host,
            &doorbell_rt::BrainMsg::EventsAckDeadline {
                now_us: clock.now_unix(),
            },
        );
        assert!(
            due.iter().any(|e| matches!(
                e,
                doorbell_rt::Effect::ReadToronCursor { pin } if pin == "SunnyDune"
            )),
            "unknown status must not busy-hold the expiry ask: {due:?}"
        );
    }

    #[test]
    fn a_pane_that_stays_busy_cannot_hold_a_wake_past_the_cap() {
        use crate::authority::Clock;
        use doorbell_core::EVENTS_ACK_BOUND_US;

        let (mut host, _tmp) = ack_host();
        let clock = std::sync::Arc::new(MovingClock::new(1_700_000_000_000_000));
        host = host.with_clock(clock.clone());
        host = host.with_live_pins(&["SunnyDune"]);
        host.model
            .doorbell
            .events_door_pins
            .insert("SunnyDune".into());
        host.model
            .doorbell
            .statuses
            .insert("SunnyDune".into(), "working".into());
        let mid = "f".repeat(64);
        doorbell_rt::Host::tick(
            &mut host,
            &doorbell_rt::BrainMsg::InboxFetched {
                pin: "SunnyDune".into(),
                rows: vec![serde_json::json!({
                    "id": mid, "created_ts_us": clock.now_micros(),
                    "tags": [["mid", mid]], "importance": "normal", "subject": "done"
                })],
            },
        );
        let asks = |host: &mut _, clock: &MovingClock| {
            doorbell_rt::Host::tick(
                host,
                &doorbell_rt::BrainMsg::EventsAckDeadline {
                    now_us: clock.now_unix(),
                },
            )
            .iter()
            .any(|e| matches!(e, doorbell_rt::Effect::ReadToronCursor { .. }))
        };
        clock.advance(EVENTS_ACK_BOUND_US as i64 + 1);
        assert!(!asks(&mut host, &clock), "inside the cap the hold stands");
        clock.advance(11 * 60 * 1_000_000);
        assert!(
            asks(&mut host, &clock),
            "a pane that never reports idle must not hold a wake forever"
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

    /// Same bound on the boot-refold cursor read: `read_toron_pull_cursor`
    /// rode an unbounded `.output()` while its sibling cursor reader was
    /// already bounded — one more place a hung CLI could stop the host
    /// ticking (operator direction bd-851g2 follow-up).
    #[test]
    fn a_hung_pull_cursor_read_fails_open_at_the_provider_limit() {
        let (mut host, tmp) = ack_host();
        let script = tmp.path().join("slow-toroner");
        std::fs::write(&script, "#!/bin/sh\nsleep 15\necho '{}'\n").expect("script");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = std::fs::metadata(&script).expect("meta").permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(&script, perms).expect("chmod");
        }
        host.toron_bin = script.to_string_lossy().into_owned();
        let started = std::time::Instant::now();
        let got = host.read_toron_pull_cursor("GoldBluff");
        assert!(got.is_none(), "a timed-out cursor read answers unknown");
        assert!(
            started.elapsed() < std::time::Duration::from_secs(10),
            "the hung read was cut off, took {:?}",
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

    /// The detached cursor read returns at once and the answer comes back
    /// through the lane as a message.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_detached_cursor_read_answers_through_the_lane() {
        use std::os::unix::fs::PermissionsExt;

        let (mut host, tmp) = ack_host();
        let script = tmp.path().join("fake-toron");
        std::fs::write(
            &script,
            "#!/bin/sh\nsleep 1\necho '{\"cursor_us\":5,\"cursor_ids\":[\"x\"]}'\n",
        )
        .expect("script");
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).expect("chmod");
        let (lane_tx, mut lane_rx) = tokio::sync::mpsc::channel(4);
        host = host.with_toron_bin(script.to_str().expect("path"));
        host.set_status_tx(lane_tx);
        host.detach_cursor_reads();
        let started = std::time::Instant::now();
        assert!(doorbell_rt::Host::read_toron_cursor_detached(
            &mut host, "PinA"
        ));
        assert!(
            started.elapsed() < std::time::Duration::from_millis(500),
            "the request returns before the toron call finishes"
        );
        let answer = tokio::time::timeout(std::time::Duration::from_secs(10), lane_rx.recv())
            .await
            .expect("answer in time")
            .expect("lane open");
        match answer {
            doorbell_rt::BrainMsg::ToronCursor {
                pin,
                cursor_us,
                cursor_ids,
                ..
            } => {
                assert_eq!(pin, "PinA");
                assert_eq!(cursor_us, Some(5));
                assert_eq!(cursor_ids, ["x"]);
            }
            other => panic!("expected the cursor answer, got {other:?}"),
        }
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

    /// Live S2 rows: the inbox row rang under the mail id; a bus event for the
    /// same mail then queued a second wake under its own event id and rang again.
    #[test]
    fn the_same_mail_under_a_second_event_id_rings_once() {
        use crate::authority::Clock;
        use doorbell_core::EVENTS_ACK_BOUND_US;

        let (mut host, _tmp) = ack_host();
        let clock = std::sync::Arc::new(MovingClock::new(1_700_000_000_000_000));
        host = host.with_clock(clock.clone());
        host = host.with_live_pins(&["SunnyDune"]);
        host.model
            .doorbell
            .index
            .insert_pin("SunnyDune".into(), Some("b".repeat(64)));
        host.model
            .doorbell
            .events_door_pins
            .insert("SunnyDune".into());
        let mid = "c".repeat(64);
        let bus_id = "d".repeat(64);
        let created = clock.now_micros();
        let rings = |effects: &[doorbell_rt::Effect]| {
            effects
                .iter()
                .filter(|e| matches!(e, doorbell_rt::Effect::Prompt { .. }))
                .count()
        };
        let expire = |host: &mut _, clock: &MovingClock| {
            doorbell_rt::Host::tick(
                host,
                &doorbell_rt::BrainMsg::EventsAckDeadline {
                    now_us: clock.now_unix(),
                },
            );
            doorbell_rt::Host::tick(
                host,
                &doorbell_rt::BrainMsg::ToronCursor {
                    pin: "SunnyDune".into(),
                    cursor_us: None,
                    cursor_ids: Vec::new(),
                    read_at_secs: clock.now_unix(),
                },
            )
        };

        doorbell_rt::Host::tick(
            &mut host,
            &doorbell_rt::BrainMsg::InboxFetched {
                pin: "SunnyDune".into(),
                rows: vec![serde_json::json!({
                    "id": mid, "created_ts_us": created,
                    "tags": [["mid", mid]], "importance": "normal", "subject": "done"
                })],
            },
        );
        clock.advance(EVENTS_ACK_BOUND_US as i64 + 1);
        assert_eq!(
            rings(&expire(&mut host, &clock)),
            1,
            "the first expiry rings"
        );

        let watch = format!(
            r#"{{"kind":9,"id":"{bus_id}","pubkey":"{}","created_at":{},"tags":[["p","{}"],["toron-kind","mail-delivered"],["mid","{mid}"],["ts_ms",{}]],"content":""}}"#,
            "a".repeat(64),
            created / 1_000_000,
            "b".repeat(64),
            created,
        );
        doorbell_rt::Host::tick(&mut host, &doorbell_rt::BrainMsg::Watch(watch));
        clock.advance(EVENTS_ACK_BOUND_US as i64 + 1);
        let second = expire(&mut host, &clock);
        assert_eq!(rings(&second), 0, "one mail, one ring: {second:?}");
    }

    /// bd-2l90d: wake_rung claims the BUS event id. If the native path already
    /// claimed it, the fallback deferral must not ring a second turn even
    /// though a different mid is present for the pull-cursor read.
    #[test]
    fn a_plugin_claimed_bus_id_stops_the_deferral_ring() {
        use doorbell_core::EVENTS_ACK_BOUND_US;

        let (mut host, tmp) = ack_host();
        let clock = super::fixed_clock();
        let now = clock.now_micros();
        let bus_id = "3623125620f407288ebd92c0993dd72fca3ce3573b204793154be728d90bdfc7";
        let mid = "f69994d023ef82315e19a1435179882b4550983bf77a4a1743a762f3ab8d167e";
        let watch = format!(
            r#"{{"kind":9,"id":"{bus_id}","pubkey":"{}","created_at":{},"tags":[["p","{}"],["toron-kind","mail-delivered"],["mid","{mid}"],["ts_ms",{}]],"content":""}}"#,
            "a".repeat(64),
            now / 1_000_000,
            "b".repeat(64),
            now,
        );
        host.model
            .doorbell
            .index
            .insert_pin("SunnyDune".into(), Some("b".repeat(64)));
        host.model
            .doorbell
            .events_door_pins
            .insert("SunnyDune".into());
        doorbell_rt::Host::tick(&mut host, &doorbell_rt::BrainMsg::Watch(watch));
        assert!(crate::wake_rung::claim(tmp.path(), bus_id));
        for wake in host
            .model
            .doorbell
            .queues
            .get_mut("SunnyDune")
            .expect("queued")
        {
            wake.created_us = Some(now - EVENTS_ACK_BOUND_US as i64 - 1);
        }

        let asks = doorbell_rt::Host::tick(
            &mut host,
            &doorbell_rt::BrainMsg::EventsAckDeadline {
                now_us: clock.now_unix(),
            },
        );
        assert!(
            asks.iter().any(|effect| matches!(
                effect,
                doorbell_rt::Effect::ReadToronCursor { pin } if pin == "SunnyDune"
            )),
            "expiry must ask: {asks:?}"
        );
        let decided = doorbell_rt::Host::tick(
            &mut host,
            &doorbell_rt::BrainMsg::ToronCursor {
                pin: "SunnyDune".into(),
                cursor_us: None,
                cursor_ids: Vec::new(),
                read_at_secs: clock.now_unix(),
            },
        );
        assert!(
            is_audit(&decided, "deferred_ack_expired_claimed"),
            "the bus-id claim must stop the ring: {decided:?}"
        );
        assert!(
            !decided
                .iter()
                .any(|effect| matches!(effect, doorbell_rt::Effect::Prompt { .. })),
            "one mail, one turn: {decided:?}"
        );
    }

    /// Replay of the 9b58a739 live run (MagentaBluff 15:30-15:32): mail1 is
    /// pulled and must not ring, then the client dies and mail2 arrives with
    /// the same generic wake line. On 9b58a739 both wakes keyed on the empty
    /// event id + line core, so mail1's read verdict swallowed mail2 — no
    /// fallback ring. This test goes RED there.
    #[test]
    fn mail2_after_the_kill_rings_even_after_mail1_was_read() {
        use crate::authority::Clock;
        use doorbell_core::EVENTS_ACK_BOUND_US;

        let (mut host, _tmp) = ack_host();
        let clock = std::sync::Arc::new(MovingClock::new(1_700_000_000_000_000));
        host = host.with_clock(clock.clone());
        // The pane survives the client kill; only the events client is gone.
        host = host.with_live_pins(&["MagentaBluff"]);
        host.model
            .doorbell
            .events_door_pins
            .insert("MagentaBluff".into());
        let mid1 = "a".repeat(64);
        let mid2 = "b".repeat(64);
        let row = |mid: &str, at: i64| {
            serde_json::json!({
                "id": mid, "created_ts_us": at,
                "tags": [["mid", mid]], "importance": "normal", "subject": "pos-live-1"
            })
        };

        // mail1: inbox fetch is the live enqueue path (no Watch line after the
        // client is gone), and it carries only the mid, no bus event id.
        let t1 = clock.now_micros();
        doorbell_rt::Host::tick(
            &mut host,
            &doorbell_rt::BrainMsg::InboxFetched {
                pin: "MagentaBluff".into(),
                rows: vec![row(&mid1, t1)],
            },
        );
        assert_eq!(
            host.model.doorbell.queues["MagentaBluff"][0].mid.as_deref(),
            Some(mid1.as_str()),
            "the live inbox path must carry the mid"
        );

        clock.advance(EVENTS_ACK_BOUND_US as i64 + 1);
        let asks = doorbell_rt::Host::tick(
            &mut host,
            &doorbell_rt::BrainMsg::EventsAckDeadline {
                now_us: clock.now_unix(),
            },
        );
        assert!(
            asks.iter().any(|effect| matches!(
                effect,
                doorbell_rt::Effect::ReadToronCursor { pin } if pin == "MagentaBluff"
            )),
            "mail1 must ask: {asks:?}"
        );
        let read = doorbell_rt::Host::tick(
            &mut host,
            &doorbell_rt::BrainMsg::ToronCursor {
                pin: "MagentaBluff".into(),
                cursor_us: Some(t1 + 1),
                cursor_ids: vec![mid1.clone()],
                read_at_secs: clock.now_unix(),
            },
        );
        assert!(is_audit(&read, "deferred_ack_expired_read"));
        assert!(
            !read
                .iter()
                .any(|effect| matches!(effect, doorbell_rt::Effect::Prompt { .. })),
            "mail1 was pulled: {read:?}"
        );

        // Client killed; mail2 arrives with the same generic line, new mid.
        clock.advance(2_000_000);
        let t2 = clock.now_micros();
        doorbell_rt::Host::tick(
            &mut host,
            &doorbell_rt::BrainMsg::InboxFetched {
                pin: "MagentaBluff".into(),
                rows: vec![row(&mid2, t2)],
            },
        );
        assert!(
            host.model.doorbell.queues["MagentaBluff"]
                .iter()
                .any(|w| w.mid.as_deref() == Some(mid2.as_str())),
            "mail2 must be enqueued, not swallowed by mail1's read key: {:?}",
            host.model.doorbell.queues
        );

        clock.advance(EVENTS_ACK_BOUND_US as i64 + 1);
        let asks2 = doorbell_rt::Host::tick(
            &mut host,
            &doorbell_rt::BrainMsg::EventsAckDeadline {
                now_us: clock.now_unix(),
            },
        );
        assert!(
            asks2.iter().any(|effect| matches!(
                effect,
                doorbell_rt::Effect::ReadToronCursor { pin } if pin == "MagentaBluff"
            )),
            "mail2 must ask too: {asks2:?}"
        );
        let ring = doorbell_rt::Host::tick(
            &mut host,
            &doorbell_rt::BrainMsg::ToronCursor {
                pin: "MagentaBluff".into(),
                cursor_us: Some(t2 - 1),
                cursor_ids: Vec::new(),
                read_at_secs: clock.now_unix(),
            },
        );
        assert!(is_audit(&ring, "deferred_ack_expired"), "{ring:?}");
        assert!(
            ring.iter()
                .any(|effect| matches!(effect, doorbell_rt::Effect::Prompt { .. })),
            "an unread mail2 must ring after the kill: {ring:?}"
        );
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

    /// A cursor answer that never arrives fails toward ringing, with the
    /// timeout named in the journal row (a lost wake beats a duplicate).
    #[test]
    fn an_unanswered_expiry_cursor_rings_with_a_timeout_reason() {
        use doorbell_core::EVENTS_ACK_BOUND_US;

        let (mut host, _tmp) = ack_host();
        use crate::authority::Clock;
        let clock = std::sync::Arc::new(MovingClock::new(1_700_000_000_000_000));
        host = host.with_clock(clock.clone());
        let old = 1_700_000_000_000_000 - EVENTS_ACK_BOUND_US as i64 - 1;
        queue_wake(&mut host, "SunnyDune", "evt-lost-answer", Some(old));

        let asks = doorbell_rt::Host::tick(
            &mut host,
            &doorbell_rt::BrainMsg::EventsAckDeadline {
                now_us: clock.now_micros() as u64,
            },
        );
        assert!(
            asks.iter().any(|effect| matches!(
                effect,
                doorbell_rt::Effect::ReadToronCursor { pin } if pin == "SunnyDune"
            )),
            "the deadline must ask first: {asks:?}"
        );
        assert!(
            !asks
                .iter()
                .any(|effect| matches!(effect, doorbell_rt::Effect::Prompt { .. })),
            "no ring while the answer is pending: {asks:?}"
        );

        clock.advance(super::EXPIRY_CURSOR_TIMEOUT_US);
        let timed_out = host.expire_ack_deferrals(Some(vec!["SunnyDune".into()]));
        assert!(
            timed_out.iter().any(|effect| matches!(
                effect,
                doorbell_rt::Effect::Audit { detail, .. }
                    if detail["reason"] == "cursor-answer-timeout"
            )),
            "the timeout must name its reason: {timed_out:?}"
        );
        assert!(
            timed_out
                .iter()
                .any(|effect| matches!(effect, doorbell_rt::Effect::Prompt { .. })),
            "a lost answer must ring: {timed_out:?}"
        );
    }

    /// bd-gobor: a parked wake whose mail already rang (fallback ring
    /// marked the core rung) must not prompt again when the cursor
    /// answer times out (S3-kill double ring, gate on 15ea8eb8).
    #[test]
    fn a_timed_out_expiry_never_reprompts_an_already_rung_mail() {
        use doorbell_core::EVENTS_ACK_BOUND_US;

        let (mut host, _tmp) = ack_host();
        use crate::authority::Clock;
        let clock = std::sync::Arc::new(MovingClock::new(1_700_000_000_000_000));
        host = host.with_clock(clock.clone());
        let old = 1_700_000_000_000_000 - EVENTS_ACK_BOUND_US as i64 - 1;
        queue_wake(&mut host, "SunnyDune", "evt-lost-answer", Some(old));

        let asks = doorbell_rt::Host::tick(
            &mut host,
            &doorbell_rt::BrainMsg::EventsAckDeadline {
                now_us: clock.now_micros() as u64,
            },
        );
        assert!(
            asks.iter().any(|effect| matches!(
                effect,
                doorbell_rt::Effect::ReadToronCursor { pin } if pin == "SunnyDune"
            )),
            "the deadline must ask first: {asks:?}"
        );

        // The fallback already rang this mail: core rung holds pin:event.
        host.model
            .doorbell
            .rung
            .insert("SunnyDune:evt-lost-answer".to_string());

        clock.advance(super::EXPIRY_CURSOR_TIMEOUT_US);
        let timed_out = host.expire_ack_deferrals(Some(vec!["SunnyDune".into()]));
        assert!(
            !timed_out
                .iter()
                .any(|effect| matches!(effect, doorbell_rt::Effect::Prompt { .. })),
            "an already-rung mail must never prompt again: {timed_out:?}"
        );
    }

    /// bd-gobor: two producers park the same mail under different event
    /// ids (watch hint vs inbox row) but one mail id. The timeout path
    /// must prompt once, not once per parked copy.
    #[test]
    fn a_timed_out_expiry_prompts_once_for_two_producers_one_mail() {
        use doorbell_core::EVENTS_ACK_BOUND_US;

        let (mut host, _tmp) = ack_host();
        use crate::authority::Clock;
        let clock = std::sync::Arc::new(MovingClock::new(1_700_000_000_000_000));
        host = host.with_clock(clock.clone());
        let old = 1_700_000_000_000_000 - EVENTS_ACK_BOUND_US as i64 - 1;
        queue_wake(&mut host, "SunnyDune", "evt-watch", Some(old));
        queue_wake(&mut host, "SunnyDune", "evt-inbox", Some(old));
        for wake in host
            .model
            .doorbell
            .queues
            .get_mut("SunnyDune")
            .expect("queued")
        {
            wake.mid = Some("mail-1".to_string());
        }

        let _asks = doorbell_rt::Host::tick(
            &mut host,
            &doorbell_rt::BrainMsg::EventsAckDeadline {
                now_us: clock.now_micros() as u64,
            },
        );
        clock.advance(super::EXPIRY_CURSOR_TIMEOUT_US);
        let timed_out = host.expire_ack_deferrals(Some(vec!["SunnyDune".into()]));
        let prompts = timed_out
            .iter()
            .filter(|effect| matches!(effect, doorbell_rt::Effect::Prompt { .. }))
            .count();
        assert_eq!(
            prompts, 1,
            "one mail (mid mail-1) must prompt once across producers: {timed_out:?}"
        );
    }

    /// bd-0jaqn wake-A: a deferred wake with no live pane escalates to the
    /// captain. The escalation mail rides off the runtime like scan_ack_sla —
    /// inline it panics "Cannot start a runtime from within a runtime" and
    /// crash-loops the dispatcher until the owner parks it. Driving the
    /// expiry timeout inside a runtime proves the path is safe.
    #[test]
    fn escalation_with_no_live_pane_does_not_nest_block_on_inside_a_runtime() {
        use doorbell_core::EVENTS_ACK_BOUND_US;

        let _home = crate::config::test_state_home();
        let _mail = crate::mail::Mail::from_config(None)
            .expect("in-process mail")
            .expect("some");
        crate::state::save_captain_alias("esc-nowhere", "SlateHarbor").expect("captain");
        let tmp = tempfile::tempdir().expect("temp state dir");
        let (tx, _rx) = tokio::sync::mpsc::channel(64);
        let mut host = super::RtHost::new(
            crate::Config::default(),
            "esc-nowhere",
            "esc-nowhere-ws",
            tx,
        )
        .expect("host")
        .with_state_dir(tmp.path().to_path_buf());
        let clock = std::sync::Arc::new(MovingClock::new(1_700_000_000_000_000));
        host = host.with_clock(clock.clone());
        // Old enough to be due on the first tick; nobody will ever have a
        // pane, so the timeout escalates instead of ringing.
        let old = 1_700_000_000_000_000 - EVENTS_ACK_BOUND_US as i64 - 1;
        queue_wake(&mut host, "LostPin", "evt-esc-no-pane", Some(old));
        let rt = tokio::runtime::Runtime::new().expect("rt");
        rt.block_on(async {
            let asks = host.expire_ack_deferrals(Some(vec!["SomebodyElse".into()]));
            assert!(
                asks.iter().any(|effect| matches!(
                    effect,
                    doorbell_rt::Effect::ReadToronCursor { pin } if pin == "LostPin"
                )),
                "the deadline must ask first: {asks:?}"
            );
            clock.advance(super::EXPIRY_CURSOR_TIMEOUT_US + 1);
            let timed_out = host.expire_ack_deferrals(Some(Vec::new()));
            assert!(
                timed_out.iter().any(|effect| matches!(
                    effect,
                    doorbell_rt::Effect::Audit { kind, .. } if kind == "deferred_ack_expired_escalated"
                )),
                "a pane-less expiry must escalate, not panic: {timed_out:?}"
            );
        });
    }
}
