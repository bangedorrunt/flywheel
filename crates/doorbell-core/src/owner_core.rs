// governed-by: ADR-0012
//! Doorbell owner core: the pure decision kernel of the machine-wide owner.
//!
//! One `Model`, one `Msg`, one `Effect` vocabulary and one function,
//! [`tick`]: `tick(&Model, &Msg) -> (Model, Vec<Effect>)`. The core reads no
//! clock, environment, file, process or network. Time enters only as
//! [`Msg::at_ms`]; the host executes the returned effects in order.
//!
//! # Shape
//!
//! `tick` runs two steps. `observe` folds the message into the model.
//! `decide` compares the wanted state with the actual state and emits
//! effects. Decide is level-triggered and idempotent: ticking the same model
//! again without a new message emits nothing, so a lost or doubled event
//! changes nothing. A hint never starts or stops a child; it only schedules a
//! plane listing. Only an authoritative snapshot, a probe, or a child message
//! moves a workspace.
//!
//! # For observers
//!
//! Build a [`Msg`] with `at_ms` set to the host clock in milliseconds.
//! Rex events become hints only through [`rex_hint`], which drops every
//! `client_*` event: the owner's own `rex ls` calls create them, and letting
//! them through would make the owner trigger itself. A plane listing that
//! returns no sessions must be reported as authoritative with an empty list;
//! the core treats an empty list as unreadable. Report a plane that cannot be
//! reached as [`Snapshot::Unreadable`], never as an empty list.
//!
//! # For the store and host
//!
//! Execute the effects of one tick in order. A [`JournalOp::Start`] always
//! precedes the [`Effect::SpawnChild`] that carries the same key and
//! generation; if the journal write fails, do not spawn. The core owns the
//! generation counter: it is the journal step label ([`step_label`]) of the
//! incarnation. Feed [`Boot::rows`] from the journal on start so attempts
//! and generations survive a restart.
//!
//! # Statecharts
//!
//! Workspace ([`WsState`]):
//! `Discovered -> Refused | Starting -> Running -> Backoff -> Starting`;
//! `Running | Backoff | Discovered | Starting -> Retiring -> Retired`;
//! `Backoff -> Parked` after `max_attempts` crashes; a boot row with a live
//! journal entry starts in `Unknown` until a lease read adopts or fails it.
//!
//! Plane ([`PlaneState`], one region per [`Plane`]):
//! `Absent -> Connecting -> Streaming -> Polling -> Streaming`; any state
//! moves to `Degraded` after `degrade_after` unreadable snapshots and back on
//! the next authoritative one.

use std::collections::{BTreeMap, BTreeSet};

/// Milliseconds on the host clock.
pub type Ms = u64;

/// Owner exit code: clean exit, children keep running.
pub const EXIT_OK: i32 = 0;
/// Owner exit code: the owner binary changed on disk; the supervisor restarts it.
pub const EXIT_STALE_EXE: i32 = 76;
/// Child exit code: the child retired itself.
pub const CHILD_EXIT_RETIRED: i32 = 0;
/// Child exit code: another host holds the workspace lease.
pub const CHILD_EXIT_LEASE_HELD: i32 = 75;
/// Child exit code: the child binary is stale and wants a fresh start.
pub const CHILD_EXIT_STALE_BINARY: i32 = 76;

/// A terminal multiplexer. Every row of every message carries its plane; an id
/// shape never decides it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Plane {
    Rex,
    Hc,
}

impl Plane {
    /// Lowercase name used in journal run keys.
    pub fn as_str(self) -> &'static str {
        match self {
            Plane::Rex => "rex",
            Plane::Hc => "hc",
        }
    }
}

/// One workspace: a plane and the workspace key spawn uses for it.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct WsKey {
    pub plane: Plane,
    pub id: String,
}

impl WsKey {
    pub fn new(plane: Plane, id: impl Into<String>) -> Self {
        Self {
            plane,
            id: id.into(),
        }
    }

    /// Journal run key and idempotency key: `door/<plane>/<ws>`.
    pub fn run_key(&self) -> String {
        format!("door/{}/{}", self.plane.as_str(), self.id)
    }
}

/// Journal step label of one incarnation: `g<generation>`.
pub fn step_label(generation: u64) -> String {
    format!("g{generation}")
}

/// Tunable rules. `Policy::default()` carries the approved values.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Policy {
    /// Authoritative absent snapshots needed to retire a workspace.
    pub gone_streak: u32,
    /// Minimum span between the first and the last of those snapshots.
    pub gone_span_ms: Ms,
    /// Full resync period of a streaming plane.
    pub resync_ms: Ms,
    /// Snapshot period of a polling or degraded plane.
    pub poll_ms: Ms,
    /// Hints inside this window collapse into one listing.
    pub hint_debounce_ms: Ms,
    /// First backoff delay; also the first resubscribe delay.
    pub backoff_base_ms: Ms,
    pub backoff_factor: u64,
    pub backoff_cap_ms: Ms,
    /// Crashes after which a workspace is parked.
    pub max_attempts: u32,
    /// Age after which a child lease is stale.
    pub lease_stale_ms: Ms,
    /// Journal heartbeat and lease read period.
    pub heartbeat_ms: Ms,
    /// Consecutive unreadable snapshots that degrade a plane.
    pub degrade_after: u32,
    /// Period of the full block listing sweep on rex.
    pub block_sweep_ms: Ms,
    /// `NotFound` probes needed to retire the last workspace of a plane.
    pub probe_notfound: u32,
    pub probe_interval_ms: Ms,
    /// Time after boot before the owner acts without a first snapshot.
    pub boot_grace_ms: Ms,
    /// Time between the stop request and the kill.
    pub stop_grace_ms: Ms,
    /// Registry rescan period while a recently seen seat has no project.
    pub unjoined_rescan_ms: Ms,
    /// How long after first sight an unjoined seat keeps the fast rescan.
    pub unjoined_window_ms: Ms,
}

impl Default for Policy {
    fn default() -> Self {
        Self {
            gone_streak: 3,
            gone_span_ms: 90_000,
            resync_ms: 60_000,
            poll_ms: 15_000,
            hint_debounce_ms: 2_000,
            backoff_base_ms: 2_000,
            backoff_factor: 2,
            backoff_cap_ms: 300_000,
            max_attempts: 8,
            lease_stale_ms: 90_000,
            heartbeat_ms: 30_000,
            degrade_after: 3,
            block_sweep_ms: 600_000,
            probe_notfound: 2,
            probe_interval_ms: 5_000,
            boot_grace_ms: 30_000,
            stop_grace_ms: 10_000,
            unjoined_rescan_ms: 5_000,
            unjoined_window_ms: 60_000,
        }
    }
}

/// Delay before attempt `attempts + 1`: `base * factor^(attempts - 1)`,
/// capped. One attempt waits `base`.
pub fn backoff_ms(policy: &Policy, attempts: u32) -> Ms {
    if policy.backoff_factor <= 1 {
        return policy.backoff_base_ms.min(policy.backoff_cap_ms);
    }
    let exponent = attempts.saturating_sub(1);
    let mut delay = policy.backoff_base_ms;
    for _ in 0..exponent {
        delay = delay.saturating_mul(policy.backoff_factor);
        if delay >= policy.backoff_cap_ms {
            return policy.backoff_cap_ms;
        }
    }
    delay.min(policy.backoff_cap_ms)
}

/// Why a project gets no dispatcher.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Refusal {
    EmptySlug,
    NumericSlug,
    EnvOptOut,
    /// Joined seats of one workspace name different projects.
    AmbiguousProject,
    /// The same workspace key shows up on both planes.
    KeyOnBothPlanes,
}

/// The refusal predicate: slug shape and the `FLYWHEEL_NO_DOORBELL_ENSURE`
/// opt-out. `None` means the project may run. Scratch names and temp
/// directories are not refused: a child is a process that retires with its
/// session, not a unit that outlives the run.
pub fn refusal(project: &str, no_ensure: bool) -> Option<Refusal> {
    if no_ensure {
        return Some(Refusal::EnvOptOut);
    }
    if project.is_empty() {
        return Some(Refusal::EmptySlug);
    }
    if project.bytes().all(|b| b.is_ascii_digit()) {
        return Some(Refusal::NumericSlug);
    }
    None
}

/// What a child exit code means.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExitClass {
    /// The child retired itself and dropped its state files.
    Retired,
    /// Another host holds the workspace lease; counts as a crash.
    LeaseHeld,
    /// The child binary is stale; restart at once, no attempt counted.
    StaleBinary,
    /// Anything else, or death by signal (`None`).
    Crash,
}

impl ExitClass {
    pub fn of(code: Option<i32>) -> Self {
        match code {
            Some(CHILD_EXIT_RETIRED) => Self::Retired,
            Some(CHILD_EXIT_LEASE_HELD) => Self::LeaseHeld,
            Some(CHILD_EXIT_STALE_BINARY) => Self::StaleBinary,
            _ => Self::Crash,
        }
    }
}

/// A rex or hc event reduced to what may schedule a listing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Hint {
    SessionCreated {
        session: String,
    },
    SessionDestroyed {
        session: String,
    },
    /// A block was created or closed in the session.
    BlockChanged {
        session: String,
    },
    ProgramStatusChanged {
        session: String,
    },
}

/// Map a rex event type to a hint. Only `session_created`,
/// `session_destroyed`, `block_created`, `block_closed` and
/// `program_status_changed` qualify; every other type, `client_*` included,
/// returns `None`. `session` is the session id the event belongs to.
pub fn rex_hint(event_type: &str, session: &str) -> Option<Hint> {
    let session = session.to_string();
    match event_type {
        "session_created" => Some(Hint::SessionCreated { session }),
        "session_destroyed" => Some(Hint::SessionDestroyed { session }),
        "block_created" | "block_closed" => Some(Hint::BlockChanged { session }),
        "program_status_changed" => Some(Hint::ProgramStatusChanged { session }),
        _ => None,
    }
}

/// Owner process facts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Owner {
    pub id: String,
    /// Owner lease epoch; `None` until the lease is held.
    pub epoch: Option<u64>,
    /// Executable stamp handed to every spawned child.
    pub exe: String,
    pub mode: Mode,
    pub boot_at_ms: Option<Ms>,
    pub next_lease_heartbeat_ms: Option<Ms>,
    pub lease_requested: bool,
    /// Exit code once draining; the `ExitOwner` effect is emitted once.
    pub exit_code: Option<i32>,
    pub exit_sent: bool,
}

/// Owner mode. Children start and stop only while `Active`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Booting,
    Active,
    Draining,
}

/// Plane region state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlaneState {
    /// No CLI or socket answered.
    Absent,
    Connecting,
    Streaming,
    Polling,
    /// Too many unreadable snapshots: no starts, no retires, children untouched.
    Degraded,
}

/// Event stream state of a plane, independent of [`PlaneState`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StreamState {
    Down,
    Opening,
    Open,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlaneModel {
    pub state: PlaneState,
    pub stream: StreamState,
    pub last_auth_snapshot_ms: Option<Ms>,
    pub unreadable_streak: u32,
    pub next_resync_ms: Option<Ms>,
    pub next_resubscribe_ms: Option<Ms>,
    pub resubscribe_attempts: u32,
    pub hint_due_ms: Option<Ms>,
    pub next_block_sweep_ms: Option<Ms>,
    /// Sessions the last authoritative snapshot listed.
    pub known_sessions: BTreeSet<String>,
    /// Sessions whose blocks the next round lists: new, unjoined or hinted.
    pub needs_blocks: BTreeSet<String>,
    /// Sessions a `SessionDestroyed` hint named and no snapshot has listed since.
    pub destroyed_sessions: BTreeSet<String>,
}

impl PlaneModel {
    fn new() -> Self {
        Self {
            state: PlaneState::Absent,
            stream: StreamState::Down,
            last_auth_snapshot_ms: None,
            unreadable_streak: 0,
            next_resync_ms: None,
            next_resubscribe_ms: Some(0),
            resubscribe_attempts: 0,
            hint_due_ms: None,
            next_block_sweep_ms: None,
            known_sessions: BTreeSet::new(),
            needs_blocks: BTreeSet::new(),
            destroyed_sessions: BTreeSet::new(),
        }
    }
}

/// Pin to projects and project to directory, from a scan of every registry.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Registry {
    pub pins: BTreeMap<String, BTreeSet<String>>,
    pub dirs: BTreeMap<String, String>,
}

/// One agent block on a plane.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct SeatKey {
    pub plane: Plane,
    pub session: String,
    pub block: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Seat {
    pub pin: String,
    /// Project the plane itself names (hc labels); wins over the registry.
    pub project: Option<String>,
    /// Workspace key spawn uses for this seat.
    pub ws: String,
    /// Project after the join; `None` is an unjoined seat.
    pub joined: Option<String>,
    pub unjoined_noted: bool,
    /// When the owner first saw this seat.
    pub first_seen_ms: Ms,
}

/// Workspace state. See the module docs for the edges.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WsState {
    Discovered,
    Refused(Refusal),
    Starting,
    Running,
    Backoff,
    /// A journaled incarnation whose child the owner has not yet found or lost.
    Unknown,
    Retiring,
    Retired,
    /// Dead letter: no start until a nudge or a seat change.
    Parked,
}

/// Why the owner retires a workspace.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RetireBasis {
    /// `gone_streak` own-plane authoritative snapshots spanning `gone_span_ms`.
    Snapshots,
    /// `probe_notfound` typed not-found probes of the last workspace.
    Probes,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopPhase {
    None,
    Term,
    Kill,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ws {
    pub project: Option<String>,
    pub cwd: Option<String>,
    pub state: WsState,
    /// Last journaled generation; the next start claims `generation + 1`.
    pub generation: u64,
    pub attempts: u32,
    pub absent_snapshots: u32,
    pub first_absent_ms: Option<Ms>,
    pub last_absent_ms: Option<Ms>,
    pub pid: Option<u32>,
    /// A child of `generation` may exist.
    pub live: bool,
    pub lease_seen_ms: Option<Ms>,
    pub last_heartbeat_ms: Option<Ms>,
    pub spawned_ms: Option<Ms>,
    /// Backoff end, or the kill deadline while retiring.
    pub until_ms: Option<Ms>,
    pub probe_notfound: u32,
    pub next_probe_ms: Option<Ms>,
    pub retire_basis: Option<RetireBasis>,
    pub stop: StopPhase,
    /// A retired workspace may start again once its seat is present.
    pub revivable: bool,
    /// At least one joined seat maps to this workspace.
    pub has_seat: bool,
    /// Sessions of its joined seats.
    pub sessions: BTreeSet<String>,
    pub conflict: bool,
    /// The missing-directory audit went out for this workspace.
    pub dir_noted: bool,
}

impl Ws {
    fn discovered() -> Self {
        Self {
            project: None,
            cwd: None,
            state: WsState::Discovered,
            generation: 0,
            attempts: 0,
            absent_snapshots: 0,
            first_absent_ms: None,
            last_absent_ms: None,
            pid: None,
            live: false,
            lease_seen_ms: None,
            last_heartbeat_ms: None,
            spawned_ms: None,
            until_ms: None,
            probe_notfound: 0,
            next_probe_ms: None,
            retire_basis: None,
            stop: StopPhase::None,
            revivable: false,
            has_seat: false,
            sessions: BTreeSet::new(),
            conflict: false,
            dir_noted: false,
        }
    }

    fn clear_absence(&mut self) {
        self.absent_snapshots = 0;
        self.first_absent_ms = None;
        self.last_absent_ms = None;
    }
}

/// The whole owner state. Maps are `BTreeMap` so effects come out in a fixed order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Model {
    pub owner: Owner,
    pub policy: Policy,
    pub booted: bool,
    pub no_ensure: bool,
    pub planes: BTreeMap<Plane, PlaneModel>,
    pub registry: Registry,
    pub next_registry_scan_ms: Option<Ms>,
    pub next_lease_read_ms: Option<Ms>,
    pub seats: BTreeMap<SeatKey, Seat>,
    pub workspaces: BTreeMap<WsKey, Ws>,
    /// Latest timer the model asked the host to arm.
    pub armed_timer_ms: Option<Ms>,
    /// Greatest `at_ms` seen.
    pub now_ms: Ms,
}

impl Default for Model {
    fn default() -> Self {
        Self::new(Policy::default())
    }
}

impl Model {
    pub fn new(policy: Policy) -> Self {
        Self {
            owner: Owner {
                id: String::new(),
                epoch: None,
                exe: String::new(),
                mode: Mode::Booting,
                boot_at_ms: None,
                next_lease_heartbeat_ms: None,
                lease_requested: false,
                exit_code: None,
                exit_sent: false,
            },
            policy,
            booted: false,
            no_ensure: false,
            planes: BTreeMap::from([
                (Plane::Rex, PlaneModel::new()),
                (Plane::Hc, PlaneModel::new()),
            ]),
            registry: Registry::default(),
            next_registry_scan_ms: None,
            next_lease_read_ms: None,
            seats: BTreeMap::new(),
            workspaces: BTreeMap::new(),
            armed_timer_ms: None,
            now_ms: 0,
        }
    }
}

/// One host message. `at_ms` is the only clock the core sees.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Msg {
    pub at_ms: Ms,
    pub body: MsgBody,
}

impl Msg {
    pub fn new(at_ms: Ms, body: MsgBody) -> Self {
        Self { at_ms, body }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MsgBody {
    /// First message: journal rows and process facts.
    Boot(Boot),
    /// Answer to [`Effect::AcquireOwnerLease`] or a heartbeat failure.
    OwnerLease(OwnerLease),
    /// The armed timer fired, or any wake-up with nothing new to say.
    Tick,
    PlaneHint {
        plane: Plane,
        hint: Hint,
    },
    StreamOpened {
        plane: Plane,
    },
    StreamEnded {
        plane: Plane,
        reason: StreamEnd,
    },
    /// Answer to [`ListScope::Sessions`]. Rex reports no seats; hc reports all.
    PlaneSnapshot {
        plane: Plane,
        result: Snapshot,
    },
    /// Answer to [`ListScope::Blocks`].
    BlocksListed {
        plane: Plane,
        session: String,
        result: Blocks,
    },
    /// Answer to [`Effect::ProbeSession`].
    SessionProbe {
        plane: Plane,
        session: String,
        result: Probe,
    },
    /// Answer to [`Effect::ScanRegistries`].
    RegistrySnapshot(Registry),
    /// Answer to [`Effect::ReadLeases`], one message per workspace.
    LeaseObserved {
        ws: WsKey,
        lease: Option<ChildLease>,
        pid_alive: bool,
    },
    ChildSpawned {
        ws: WsKey,
        generation: u64,
        pid: u32,
    },
    SpawnFailed {
        ws: WsKey,
        generation: u64,
        reason: String,
    },
    /// `code` is `None` for death by signal.
    ChildExited {
        ws: WsKey,
        generation: u64,
        code: Option<i32>,
    },
    /// The child went away after [`Effect::StopChild`].
    ChildStopped {
        ws: WsKey,
        generation: u64,
    },
    /// The owner binary on disk is no longer the running one.
    ExeChanged,
    /// A spawn, kill or doorbell start asked for a look: unpark, rescan, relist.
    Nudge,
    Shutdown,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Boot {
    pub owner_id: String,
    pub exe: String,
    pub rows: Vec<JournalRow>,
    /// HOME is a temp dir: the owner must not run.
    pub temp_home: bool,
    /// `FLYWHEEL_NO_DOORBELL_ENSURE` is set.
    pub no_ensure: bool,
}

/// One `door/*` run as the journal holds it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JournalRow {
    pub key: WsKey,
    pub generation: u64,
    pub attempts: u32,
    pub status: RowStatus,
    /// The row's lease had expired when the store read it.
    pub lease_expired: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RowStatus {
    InFlight,
    RetryParked { until_ms: Ms },
    DeadLettered,
    Succeeded,
    Cancelled,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OwnerLease {
    Held {
        epoch: u64,
    },
    /// Another owner holds it, or a heartbeat found it taken.
    Lost,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StreamEnd {
    /// No CLI or socket: the plane is absent.
    Unavailable,
    /// The stream closed or failed; polling continues.
    Closed,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Snapshot {
    /// `sessions` lists every session. `seats` holds the blocks of the
    /// `scanned` sessions; seats of other sessions stay as they were.
    Authoritative {
        sessions: Vec<String>,
        seats: Vec<SeatRow>,
        scanned: Vec<String>,
    },
    Unreadable {
        reason: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SeatRow {
    pub session: String,
    pub block: String,
    pub pin: String,
    pub project: Option<String>,
    pub ws: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Blocks {
    Seats(Vec<SeatRow>),
    Unreadable { reason: String },
}

/// A probe answers `NotFound` only for the typed not-found error; everything
/// else is `Unreadable`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Probe {
    Present,
    NotFound,
    Unreadable,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChildLease {
    pub pid: u32,
    pub heartbeat_ms: Ms,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ListScope {
    Sessions,
    /// Rex only: hc lists every block with its sessions.
    Blocks,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopHow {
    Term,
    Kill,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Settle {
    Succeeded,
    Cancelled,
}

/// A journal write, one engine call each. `generation` names the step
/// (`step_key(key.run_key(), step_label(generation))`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JournalOp {
    /// `start_with` before a spawn.
    Start {
        key: WsKey,
        generation: u64,
        max_attempts: u32,
        lease_ms: Ms,
    },
    /// Claim the next generation for a live child found at boot; no spawn follows.
    Adopt {
        key: WsKey,
        generation: u64,
    },
    Heartbeat {
        key: WsKey,
        generation: u64,
    },
    /// `retry_after`: counts the attempt and parks until `until_ms`.
    RetryAfter {
        key: WsKey,
        generation: u64,
        attempts: u32,
        until_ms: Ms,
    },
    DeadLetter {
        key: WsKey,
        generation: u64,
        attempts: u32,
    },
    /// `expire_lease`: the row becomes Unknown.
    ExpireLease {
        key: WsKey,
        generation: u64,
    },
    Cancel {
        key: WsKey,
        generation: u64,
    },
    Settle {
        key: WsKey,
        generation: u64,
        outcome: Settle,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpawnSpec {
    pub key: WsKey,
    /// State-file key: the workspace id.
    pub state_key: String,
    pub project: String,
    pub cwd: String,
    pub generation: u64,
    pub exe: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuditKind {
    Refused,
    UnjoinedSeat,
    /// A joined project has no known directory, so no child can start.
    NoProjectDir,
    StaleChildMessage,
    PlaneDegraded,
    Retiring,
    Retired,
    Adopted,
    Parked,
    OwnerExit,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuditRow {
    pub kind: AuditKind,
    pub subject: String,
    pub detail: String,
}

/// What the host must do. Execute in order; an effect that fails does not stop
/// the rest, except that a failed [`JournalOp::Start`] forbids the spawn that follows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Effect {
    /// Start the plane event stream; answer [`MsgBody::StreamOpened`] or [`MsgBody::StreamEnded`].
    Subscribe {
        plane: Plane,
    },
    Unsubscribe {
        plane: Plane,
    },
    ListPlane {
        plane: Plane,
        scope: ListScope,
        /// Set for [`ListScope::Blocks`].
        session: Option<String>,
    },
    ProbeSession {
        plane: Plane,
        session: String,
    },
    ScanRegistries,
    ReadLeases {
        keys: Vec<WsKey>,
    },
    SpawnChild(SpawnSpec),
    StopChild {
        key: WsKey,
        generation: u64,
        pid: u32,
        how: StopHow,
    },
    /// Drop the state files of a retired workspace.
    RetireWorkspace {
        key: WsKey,
        state_key: String,
    },
    Journal(JournalOp),
    /// One timer: the earliest deadline in the model. Answer with [`MsgBody::Tick`].
    ArmTimer {
        at_ms: Ms,
    },
    AcquireOwnerLease,
    HeartbeatOwnerLease,
    ExitOwner {
        code: i32,
    },
    Audit(AuditRow),
    /// Tell the captain once that a workspace is dead-lettered.
    CaptainFact {
        key: WsKey,
        text: String,
    },
}

/// Workspaces the planes and registry say should run, whatever their run
/// state: a joined seat in a session the last authoritative snapshot listed,
/// and no refusal. Depends on snapshots and registry only, never on event order.
pub fn wanted_set(model: &Model) -> BTreeSet<WsKey> {
    let both = keys_on_both_planes(&model.seats);
    group_seats(&model.seats)
        .into_iter()
        .filter(|(key, group)| {
            let listed = model
                .planes
                .get(&key.plane)
                .is_some_and(|p| group.sessions.iter().any(|s| p.known_sessions.contains(s)));
            let refused = match group.single_project() {
                Some(project) => refusal(project, model.no_ensure).is_some(),
                None => true,
            };
            listed && !refused && !both.contains(&key.id)
        })
        .map(|(key, _)| key)
        .collect()
}

/// Fold one message into the model and decide the effects.
pub fn tick(model: &Model, msg: &Msg) -> (Model, Vec<Effect>) {
    let mut next = model.clone();
    let mut out = Vec::new();
    next.now_ms = next.now_ms.max(msg.at_ms);
    observe(&mut next, &msg.body, &mut out);
    decide(&mut next, &mut out);
    (next, out)
}

fn observe(m: &mut Model, body: &MsgBody, out: &mut Vec<Effect>) {
    let now = m.now_ms;
    match body {
        MsgBody::Boot(boot) => on_boot(m, boot, out),
        MsgBody::OwnerLease(OwnerLease::Held { epoch }) => {
            if m.owner.mode != Mode::Draining {
                m.owner.epoch = Some(*epoch);
                m.owner.next_lease_heartbeat_ms = Some(now.saturating_add(m.policy.heartbeat_ms));
            }
        }
        MsgBody::OwnerLease(OwnerLease::Lost) => drain(m, EXIT_OK, "owner lease lost", out),
        MsgBody::Tick => {
            if m.armed_timer_ms.is_some_and(|t| t <= now) {
                m.armed_timer_ms = None;
            }
        }
        MsgBody::PlaneHint { plane, hint } => on_hint(m, *plane, hint),
        MsgBody::StreamOpened { plane } => on_stream_opened(m, *plane),
        MsgBody::StreamEnded { plane, reason } => on_stream_ended(m, *plane, *reason),
        MsgBody::PlaneSnapshot { plane, result } => on_snapshot(m, *plane, result, out),
        MsgBody::BlocksListed {
            plane,
            session,
            result,
        } => on_blocks(m, *plane, session, result, out),
        MsgBody::SessionProbe {
            plane,
            session,
            result,
        } => on_probe(m, *plane, session, *result),
        MsgBody::RegistrySnapshot(registry) => {
            m.registry = registry.clone();
            reconcile(m, out);
        }
        MsgBody::LeaseObserved {
            ws,
            lease,
            pid_alive,
        } => on_lease(m, ws, *lease, *pid_alive, out),
        MsgBody::ChildSpawned {
            ws,
            generation,
            pid,
        } => on_spawned(m, ws, *generation, *pid, out),
        MsgBody::SpawnFailed { ws, generation, .. } => {
            on_child_gone(m, ws, *generation, ExitClass::Crash, out)
        }
        MsgBody::ChildExited {
            ws,
            generation,
            code,
        } => on_child_gone(m, ws, *generation, ExitClass::of(*code), out),
        MsgBody::ChildStopped { ws, generation } => on_child_stopped(m, ws, *generation, out),
        MsgBody::ExeChanged => drain(m, EXIT_STALE_EXE, "owner executable changed", out),
        MsgBody::Nudge => on_nudge(m),
        MsgBody::Shutdown => drain(m, EXIT_OK, "shutdown", out),
    }
}

fn audit(kind: AuditKind, subject: impl Into<String>, detail: impl Into<String>) -> Effect {
    Effect::Audit(AuditRow {
        kind,
        subject: subject.into(),
        detail: detail.into(),
    })
}

fn drain(m: &mut Model, code: i32, detail: &str, out: &mut Vec<Effect>) {
    if m.owner.mode == Mode::Draining {
        return;
    }
    m.owner.mode = Mode::Draining;
    m.owner.exit_code = Some(code);
    out.push(audit(AuditKind::OwnerExit, m.owner.id.clone(), detail));
}

fn on_boot(m: &mut Model, boot: &Boot, out: &mut Vec<Effect>) {
    if m.booted {
        return;
    }
    let now = m.now_ms;
    m.booted = true;
    m.owner.id = boot.owner_id.clone();
    m.owner.exe = boot.exe.clone();
    m.owner.boot_at_ms = Some(now);
    m.no_ensure = boot.no_ensure;
    if boot.temp_home {
        drain(m, EXIT_OK, "HOME is a temp dir", out);
        return;
    }
    m.next_registry_scan_ms = Some(now);
    for row in &boot.rows {
        let mut ws = Ws::discovered();
        ws.generation = row.generation;
        ws.attempts = row.attempts;
        match row.status {
            RowStatus::InFlight => {
                ws.state = WsState::Unknown;
                ws.live = true;
                m.next_lease_read_ms = Some(now);
                if row.lease_expired {
                    out.push(Effect::Journal(JournalOp::ExpireLease {
                        key: row.key.clone(),
                        generation: row.generation,
                    }));
                }
            }
            RowStatus::RetryParked { until_ms } => {
                ws.state = WsState::Backoff;
                ws.until_ms = Some(until_ms);
            }
            RowStatus::DeadLettered => ws.state = WsState::Parked,
            RowStatus::Succeeded | RowStatus::Cancelled => {
                ws.state = WsState::Retired;
                ws.revivable = true;
                ws.attempts = 0;
            }
        }
        m.workspaces.insert(row.key.clone(), ws);
    }
}

fn on_hint(m: &mut Model, plane: Plane, hint: &Hint) {
    let now = m.now_ms;
    let debounce = m.policy.hint_debounce_ms;
    let Some(p) = m.planes.get_mut(&plane) else {
        return;
    };
    if p.hint_due_ms.is_none() {
        p.hint_due_ms = Some(now.saturating_add(debounce));
    }
    match hint {
        Hint::SessionCreated { session }
        | Hint::BlockChanged { session }
        | Hint::ProgramStatusChanged { session } => {
            p.needs_blocks.insert(session.clone());
        }
        Hint::SessionDestroyed { session } => {
            p.needs_blocks.remove(session);
            p.destroyed_sessions.insert(session.clone());
            for (key, ws) in m.workspaces.iter_mut() {
                if key.plane == plane && ws.sessions.contains(session) && ws.next_probe_ms.is_none()
                {
                    ws.next_probe_ms = Some(now.saturating_add(debounce));
                }
            }
        }
    }
}

fn on_stream_opened(m: &mut Model, plane: Plane) {
    let now = m.now_ms;
    let Some(p) = m.planes.get_mut(&plane) else {
        return;
    };
    p.stream = StreamState::Open;
    p.resubscribe_attempts = 0;
    p.next_resubscribe_ms = None;
    if matches!(
        p.state,
        PlaneState::Absent | PlaneState::Connecting | PlaneState::Polling
    ) {
        p.state = PlaneState::Streaming;
    }
    p.next_resync_ms = Some(now);
}

fn on_stream_ended(m: &mut Model, plane: Plane, reason: StreamEnd) {
    let now = m.now_ms;
    let Some(p) = m.planes.get_mut(&plane) else {
        return;
    };
    p.stream = StreamState::Down;
    p.resubscribe_attempts = p.resubscribe_attempts.saturating_add(1);
    p.next_resubscribe_ms = Some(now.saturating_add(backoff_ms(&m.policy, p.resubscribe_attempts)));
    match (reason, p.state) {
        (_, PlaneState::Degraded) => {}
        (StreamEnd::Unavailable, _) => {
            p.state = PlaneState::Absent;
            p.next_resync_ms = None;
        }
        (
            StreamEnd::Closed,
            PlaneState::Streaming | PlaneState::Connecting | PlaneState::Absent,
        ) => {
            p.state = PlaneState::Polling;
            p.next_resync_ms = Some(now.saturating_add(m.policy.poll_ms));
        }
        (StreamEnd::Closed, PlaneState::Polling) => {}
    }
}

fn on_snapshot(m: &mut Model, plane: Plane, result: &Snapshot, out: &mut Vec<Effect>) {
    match result {
        Snapshot::Unreadable { reason } => on_unreadable(m, plane, reason, out),
        Snapshot::Authoritative { sessions, .. } if sessions.is_empty() => {
            on_unreadable(m, plane, "empty plane list", out)
        }
        Snapshot::Authoritative {
            sessions,
            seats,
            scanned,
        } => on_authoritative(m, plane, sessions, seats, scanned, out),
    }
}

fn on_unreadable(m: &mut Model, plane: Plane, reason: &str, out: &mut Vec<Effect>) {
    let degrade_after = m.policy.degrade_after;
    let Some(p) = m.planes.get_mut(&plane) else {
        return;
    };
    p.unreadable_streak = p.unreadable_streak.saturating_add(1);
    if p.unreadable_streak >= degrade_after && p.state != PlaneState::Degraded {
        p.state = PlaneState::Degraded;
        out.push(audit(AuditKind::PlaneDegraded, plane.as_str(), reason));
    }
    for (key, ws) in m.workspaces.iter_mut() {
        if key.plane == plane {
            ws.clear_absence();
        }
    }
}

fn on_authoritative(
    m: &mut Model,
    plane: Plane,
    sessions: &[String],
    seats: &[SeatRow],
    scanned: &[String],
    out: &mut Vec<Effect>,
) {
    let now = m.now_ms;
    let listed: BTreeSet<String> = sessions.iter().cloned().collect();
    let Some(p) = m.planes.get_mut(&plane) else {
        return;
    };
    p.unreadable_streak = 0;
    p.last_auth_snapshot_ms = Some(now);
    if matches!(p.state, PlaneState::Degraded | PlaneState::Absent) {
        p.state = if p.stream == StreamState::Open {
            PlaneState::Streaming
        } else {
            PlaneState::Polling
        };
    }
    let fresh: Vec<String> = if plane == Plane::Rex {
        listed
            .difference(&p.known_sessions)
            .filter(|s| !scanned.contains(s))
            .cloned()
            .collect()
    } else {
        Vec::new()
    };
    p.known_sessions = listed.clone();
    p.destroyed_sessions.retain(|s| !listed.contains(s));
    for session in scanned {
        p.needs_blocks.remove(session);
    }
    replace_seats(m, plane, scanned, seats);
    reconcile(m, out);
    for (key, ws) in m.workspaces.iter_mut() {
        if key.plane != plane {
            continue;
        }
        // A workspace counts as present when a joined seat's session is
        // listed, or when the plane lists live blocks in the workspace's own
        // session anyway. The second arm is the stale-registry guard: seats
        // that lost their join (ambiguous pin, cleaned-up project dir) must
        // not let a live session look absent, or the owner retires a session
        // someone is working in.
        let live_here = seats.iter().any(|s| s.session == key.id);
        let present = (ws.has_seat && ws.sessions.iter().any(|s| listed.contains(s)))
            || (listed.contains(&key.id) && live_here);
        if present {
            ws.clear_absence();
        } else if ws.state == WsState::Retired {
            ws.revivable = true;
        } else {
            ws.absent_snapshots = ws.absent_snapshots.saturating_add(1);
            ws.first_absent_ms.get_or_insert(now);
            ws.last_absent_ms = Some(now);
        }
    }
    let joined: BTreeSet<&str> = m
        .seats
        .iter()
        .filter(|(k, s)| k.plane == plane && s.joined.is_some())
        .map(|(k, _)| k.session.as_str())
        .collect();
    let unjoined: Vec<String> = listed
        .iter()
        .filter(|s| !joined.contains(s.as_str()))
        .cloned()
        .collect();
    if !unjoined.is_empty() {
        m.next_registry_scan_ms = Some(m.next_registry_scan_ms.map_or(now, |t| t.min(now)));
    }
    if let Some(p) = m.planes.get_mut(&plane) {
        p.needs_blocks
            .extend(unjoined.into_iter().filter(|s| !fresh.contains(s)));
    }
    for session in fresh {
        out.push(Effect::ListPlane {
            plane,
            scope: ListScope::Blocks,
            session: Some(session),
        });
    }
}

fn replace_seats(m: &mut Model, plane: Plane, scanned: &[String], rows: &[SeatRow]) {
    let noted: BTreeSet<SeatKey> = m
        .seats
        .iter()
        .filter(|(k, s)| k.plane == plane && scanned.contains(&k.session) && s.unjoined_noted)
        .map(|(k, _)| k.clone())
        .collect();
    let first_seen: BTreeMap<SeatKey, Ms> = m
        .seats
        .iter()
        .filter(|(k, _)| k.plane == plane && scanned.contains(&k.session))
        .map(|(k, s)| (k.clone(), s.first_seen_ms))
        .collect();
    m.seats
        .retain(|k, _| !(k.plane == plane && scanned.contains(&k.session)));
    for row in rows {
        insert_seat(m, plane, row, &noted, &first_seen);
    }
}

fn insert_seat(
    m: &mut Model,
    plane: Plane,
    row: &SeatRow,
    noted: &BTreeSet<SeatKey>,
    first_seen: &BTreeMap<SeatKey, Ms>,
) {
    let key = SeatKey {
        plane,
        session: row.session.clone(),
        block: row.block.clone(),
    };
    let unjoined_noted = noted.contains(&key);
    let first_seen_ms = first_seen.get(&key).copied().unwrap_or(m.now_ms);
    m.seats.insert(
        key,
        Seat {
            pin: row.pin.clone(),
            project: row.project.clone(),
            ws: row.ws.clone(),
            joined: None,
            unjoined_noted,
            first_seen_ms,
        },
    );
}

fn on_blocks(m: &mut Model, plane: Plane, session: &str, result: &Blocks, out: &mut Vec<Effect>) {
    match result {
        Blocks::Seats(rows) => {
            if let Some(p) = m.planes.get_mut(&plane) {
                p.needs_blocks.remove(session);
            }
            replace_seats(m, plane, &[session.to_string()], rows);
            reconcile(m, out);
        }
        Blocks::Unreadable { .. } => {
            if let Some(p) = m.planes.get_mut(&plane) {
                p.needs_blocks.insert(session.to_string());
            }
        }
    }
}

fn on_probe(m: &mut Model, plane: Plane, session: &str, result: Probe) {
    let Some(p) = m.planes.get_mut(&plane) else {
        return;
    };
    let hinted = p.destroyed_sessions.contains(session);
    if result == Probe::Present {
        p.destroyed_sessions.remove(session);
    }
    for (key, ws) in m.workspaces.iter_mut() {
        if key.plane != plane || !ws.sessions.contains(session) {
            continue;
        }
        match result {
            Probe::NotFound if hinted => ws.probe_notfound = ws.probe_notfound.saturating_add(1),
            Probe::NotFound => {}
            Probe::Present => {
                ws.probe_notfound = 0;
                ws.next_probe_ms = None;
            }
            Probe::Unreadable => ws.probe_notfound = 0,
        }
    }
}

fn on_nudge(m: &mut Model) {
    let now = m.now_ms;
    m.next_registry_scan_ms = Some(now);
    for p in m.planes.values_mut() {
        if p.state != PlaneState::Absent {
            p.next_resync_ms = Some(now);
        }
        if p.stream == StreamState::Down {
            p.next_resubscribe_ms = Some(now);
            p.resubscribe_attempts = 0;
        }
    }
    for ws in m.workspaces.values_mut() {
        if ws.state == WsState::Parked {
            ws.state = WsState::Discovered;
            ws.attempts = 0;
        }
    }
}

fn live_child<'a>(
    m: &'a mut Model,
    key: &WsKey,
    generation: u64,
    out: &mut Vec<Effect>,
) -> Option<&'a mut Ws> {
    match m.workspaces.get_mut(key) {
        Some(ws) if ws.generation == generation && ws.live => Some(ws),
        _ => {
            out.push(audit(
                AuditKind::StaleChildMessage,
                key.run_key(),
                format!("generation {generation}"),
            ));
            None
        }
    }
}

fn on_spawned(m: &mut Model, key: &WsKey, generation: u64, pid: u32, out: &mut Vec<Effect>) {
    let now = m.now_ms;
    let Some(ws) = live_child(m, key, generation, out) else {
        return;
    };
    ws.pid = Some(pid);
    ws.spawned_ms = Some(now);
    ws.last_heartbeat_ms = Some(now);
    ws.lease_seen_ms = None;
    if ws.state == WsState::Starting {
        ws.state = WsState::Running;
    }
}

fn on_child_stopped(m: &mut Model, key: &WsKey, generation: u64, out: &mut Vec<Effect>) {
    let Some(ws) = live_child(m, key, generation, out) else {
        return;
    };
    ws.live = false;
    ws.pid = None;
    if ws.state != WsState::Retiring {
        ws.state = WsState::Discovered;
    }
}

fn on_child_gone(
    m: &mut Model,
    key: &WsKey,
    generation: u64,
    class: ExitClass,
    out: &mut Vec<Effect>,
) {
    let now = m.now_ms;
    let policy = m.policy.clone();
    let Some(ws) = live_child(m, key, generation, out) else {
        return;
    };
    ws.live = false;
    ws.pid = None;
    ws.lease_seen_ms = None;
    if ws.state == WsState::Retiring {
        return;
    }
    match class {
        ExitClass::Retired => {
            out.push(Effect::Journal(JournalOp::Settle {
                key: key.clone(),
                generation,
                outcome: Settle::Succeeded,
            }));
            ws.state = WsState::Retired;
            ws.revivable = false;
            ws.attempts = 0;
        }
        ExitClass::StaleBinary => {
            out.push(Effect::Journal(JournalOp::Settle {
                key: key.clone(),
                generation,
                outcome: Settle::Succeeded,
            }));
            ws.state = WsState::Discovered;
            ws.attempts = 0;
        }
        ExitClass::LeaseHeld | ExitClass::Crash => crash(key, ws, now, &policy, out),
    }
}

fn crash(key: &WsKey, ws: &mut Ws, now: Ms, policy: &Policy, out: &mut Vec<Effect>) {
    ws.live = false;
    ws.pid = None;
    ws.attempts = ws.attempts.saturating_add(1);
    if ws.attempts >= policy.max_attempts {
        ws.state = WsState::Parked;
        ws.until_ms = None;
        out.push(Effect::Journal(JournalOp::DeadLetter {
            key: key.clone(),
            generation: ws.generation,
            attempts: ws.attempts,
        }));
        out.push(audit(
            AuditKind::Parked,
            key.run_key(),
            format!("{} attempts", ws.attempts),
        ));
        out.push(Effect::CaptainFact {
            key: key.clone(),
            text: format!(
                "doorbell for {} crashed {} times and is parked until a nudge or a seat change",
                key.id, ws.attempts
            ),
        });
    } else {
        let until = now.saturating_add(backoff_ms(policy, ws.attempts));
        ws.state = WsState::Backoff;
        ws.until_ms = Some(until);
        out.push(Effect::Journal(JournalOp::RetryAfter {
            key: key.clone(),
            generation: ws.generation,
            attempts: ws.attempts,
            until_ms: until,
        }));
    }
}

fn on_lease(
    m: &mut Model,
    key: &WsKey,
    lease: Option<ChildLease>,
    pid_alive: bool,
    out: &mut Vec<Effect>,
) {
    let now = m.now_ms;
    let stale_after = m.policy.lease_stale_ms;
    let fresh = lease.filter(|l| pid_alive && now.saturating_sub(l.heartbeat_ms) <= stale_after);
    let Some(ws) = m.workspaces.get_mut(key) else {
        return;
    };
    match (ws.state, fresh) {
        (WsState::Running, Some(l)) => {
            ws.lease_seen_ms = Some(now);
            ws.pid.get_or_insert(l.pid);
        }
        (WsState::Running, None) => {
            let spawned = ws.spawned_ms.unwrap_or(0);
            if now.saturating_sub(spawned) >= stale_after {
                crash(key, ws, now, &m.policy, out);
            }
        }
        (WsState::Unknown, Some(l)) => {
            ws.generation += 1;
            ws.state = WsState::Running;
            ws.live = true;
            ws.pid = Some(l.pid);
            ws.spawned_ms = Some(now);
            ws.last_heartbeat_ms = Some(now);
            ws.lease_seen_ms = Some(now);
            out.push(Effect::Journal(JournalOp::Adopt {
                key: key.clone(),
                generation: ws.generation,
            }));
            out.push(audit(
                AuditKind::Adopted,
                key.run_key(),
                format!("pid {}", l.pid),
            ));
        }
        (WsState::Unknown, None) => crash(key, ws, now, &m.policy, out),
        _ => {}
    }
}

struct Group {
    projects: BTreeSet<String>,
    sessions: BTreeSet<String>,
}

impl Group {
    fn single_project(&self) -> Option<&str> {
        match self.projects.len() {
            1 => self.projects.iter().next().map(String::as_str),
            _ => None,
        }
    }
}

fn join(registry: &Registry, seat: &Seat) -> Option<String> {
    if let Some(project) = &seat.project {
        return Some(project.clone());
    }
    // bd-0jaqn wake-B: stale test registries never vote. A pin claimed by
    // several live projects stays unjoined (ambiguous), but a project whose
    // directory is gone is test debris — cleaned tmpdirs, dead runs — and
    // joining it would retire a live session under a ghost project.
    match registry.pins.get(&seat.pin) {
        Some(projects) => {
            let mut live = projects.iter().filter(|p| registry.dirs.contains_key(*p));
            match (live.next(), live.next()) {
                (Some(one), None) => Some(one.clone()),
                _ => None,
            }
        }
        None => None,
    }
}

fn group_seats(seats: &BTreeMap<SeatKey, Seat>) -> BTreeMap<WsKey, Group> {
    let mut groups: BTreeMap<WsKey, Group> = BTreeMap::new();
    for (seat_key, seat) in seats {
        let Some(project) = &seat.joined else {
            continue;
        };
        let group = groups
            .entry(WsKey::new(seat_key.plane, seat.ws.clone()))
            .or_insert_with(|| Group {
                projects: BTreeSet::new(),
                sessions: BTreeSet::new(),
            });
        group.projects.insert(project.clone());
        group.sessions.insert(seat_key.session.clone());
    }
    groups
}

fn keys_on_both_planes(seats: &BTreeMap<SeatKey, Seat>) -> BTreeSet<String> {
    let ids = |plane: Plane| -> BTreeSet<&str> {
        seats
            .iter()
            .filter(|(k, s)| k.plane == plane && s.joined.is_some())
            .map(|(_, s)| s.ws.as_str())
            .collect()
    };
    ids(Plane::Rex)
        .intersection(&ids(Plane::Hc))
        .map(|id| id.to_string())
        .collect()
}

fn ws_refusal(no_ensure: bool, key: &WsKey, ws: &Ws, both: &BTreeSet<String>) -> Option<Refusal> {
    if ws.conflict {
        return Some(Refusal::AmbiguousProject);
    }
    if both.contains(&key.id) {
        return Some(Refusal::KeyOnBothPlanes);
    }
    let project = ws.project.as_deref()?;
    refusal(project, no_ensure)
}

fn reconcile(m: &mut Model, out: &mut Vec<Effect>) {
    for (seat_key, seat) in m.seats.iter_mut() {
        seat.joined = join(&m.registry, seat);
        if seat.joined.is_some() {
            seat.unjoined_noted = false;
        } else if !seat.unjoined_noted {
            seat.unjoined_noted = true;
            out.push(audit(
                AuditKind::UnjoinedSeat,
                format!(
                    "{}/{}/{}",
                    seat_key.plane.as_str(),
                    seat_key.session,
                    seat_key.block
                ),
                format!("pin {} has no single project", seat.pin),
            ));
        }
    }
    let groups = group_seats(&m.seats);
    for (key, group) in &groups {
        let ws = m
            .workspaces
            .entry(key.clone())
            .or_insert_with(Ws::discovered);
        ws.has_seat = true;
        ws.sessions = group.sessions.clone();
        ws.conflict = group.projects.len() > 1;
        let project = group.single_project().map(str::to_string);
        if ws.project.is_some()
            && project.is_some()
            && ws.project != project
            && matches!(ws.state, WsState::Parked | WsState::Refused(_))
        {
            ws.state = WsState::Discovered;
            ws.attempts = 0;
        }
        ws.cwd = project
            .as_ref()
            .and_then(|p| m.registry.dirs.get(p).cloned());
        ws.project = project;
    }
    for (key, ws) in m.workspaces.iter_mut() {
        if !groups.contains_key(key) {
            // No joined seat claims this workspace: its project is stale.
            // Clear it with the seats (a dead run's registry must not keep
            // voting), so a live session is never retired under a ghost
            // project it no longer belongs to.
            ws.has_seat = false;
            ws.sessions.clear();
            ws.project = None;
        }
    }
    let both = keys_on_both_planes(&m.seats);
    for (key, ws) in m.workspaces.iter_mut() {
        if !ws.has_seat {
            continue;
        }
        let verdict = ws_refusal(m.no_ensure, key, ws, &both);
        match (ws.state, verdict) {
            (WsState::Discovered | WsState::Backoff, Some(reason)) => {
                ws.state = WsState::Refused(reason);
                out.push(audit(
                    AuditKind::Refused,
                    key.run_key(),
                    format!("{reason:?}"),
                ));
            }
            (WsState::Refused(old), Some(reason)) if old != reason => {
                ws.state = WsState::Refused(reason);
                out.push(audit(
                    AuditKind::Refused,
                    key.run_key(),
                    format!("{reason:?}"),
                ));
            }
            (WsState::Refused(_), None) => ws.state = WsState::Discovered,
            (WsState::Retired, None) if ws.revivable => {
                let listed = m
                    .planes
                    .get(&key.plane)
                    .is_some_and(|p| ws.sessions.iter().any(|s| p.known_sessions.contains(s)));
                if listed {
                    ws.state = WsState::Discovered;
                    ws.attempts = 0;
                    ws.revivable = false;
                    ws.clear_absence();
                }
            }
            _ => {}
        }
    }
}

fn trusted(plane: &PlaneModel) -> bool {
    !matches!(plane.state, PlaneState::Degraded | PlaneState::Absent)
}

fn may_retire(state: WsState) -> bool {
    matches!(
        state,
        WsState::Discovered
            | WsState::Refused(_)
            | WsState::Starting
            | WsState::Running
            | WsState::Backoff
            | WsState::Parked
    )
}

fn absence_met(ws: &Ws, policy: &Policy) -> bool {
    ws.absent_snapshots >= policy.gone_streak
        && matches!(
            (ws.first_absent_ms, ws.last_absent_ms),
            (Some(first), Some(last)) if last.saturating_sub(first) >= policy.gone_span_ms
        )
}

fn decide(m: &mut Model, out: &mut Vec<Effect>) {
    let now = m.now_ms;
    if m.owner.mode == Mode::Draining {
        if let (false, Some(code)) = (m.owner.exit_sent, m.owner.exit_code) {
            m.owner.exit_sent = true;
            out.push(Effect::ExitOwner { code });
        }
        return;
    }
    if !m.booted {
        return;
    }
    if m.owner.epoch.is_none() {
        if !m.owner.lease_requested {
            m.owner.lease_requested = true;
            out.push(Effect::AcquireOwnerLease);
        }
        return;
    }
    let boot_at = m.owner.boot_at_ms.unwrap_or(now);
    if m.owner.mode == Mode::Booting
        && (m.planes.values().any(|p| p.last_auth_snapshot_ms.is_some())
            || now >= boot_at.saturating_add(m.policy.boot_grace_ms))
    {
        m.owner.mode = Mode::Active;
    }
    if m.owner.next_lease_heartbeat_ms.is_some_and(|t| t <= now) {
        out.push(Effect::HeartbeatOwnerLease);
        m.owner.next_lease_heartbeat_ms = Some(now.saturating_add(m.policy.heartbeat_ms));
    }
    decide_planes(m, out);
    if m.next_registry_scan_ms.is_some_and(|t| t <= now) {
        out.push(Effect::ScanRegistries);
        let fresh_unjoined = m.seats.values().any(|s| {
            s.joined.is_none() && now.saturating_sub(s.first_seen_ms) < m.policy.unjoined_window_ms
        });
        let period = if fresh_unjoined {
            m.policy.unjoined_rescan_ms
        } else {
            m.policy.resync_ms
        };
        m.next_registry_scan_ms = Some(now.saturating_add(period));
    }
    loop {
        let emitted = out.len();
        decide_workspaces(m, out);
        if out.len() == emitted {
            break;
        }
    }
    decide_leases(m, out);
    if let Some(at_ms) = next_deadline(m)
        && m.armed_timer_ms != Some(at_ms)
    {
        m.armed_timer_ms = Some(at_ms);
        out.push(Effect::ArmTimer { at_ms });
    }
}

fn decide_planes(m: &mut Model, out: &mut Vec<Effect>) {
    let now = m.now_ms;
    let mut scan = false;
    for (plane, p) in m.planes.iter_mut() {
        let plane = *plane;
        if p.stream == StreamState::Down && p.next_resubscribe_ms.is_some_and(|t| t <= now) {
            out.push(Effect::Subscribe { plane });
            p.stream = StreamState::Opening;
            p.next_resubscribe_ms = None;
            if p.state == PlaneState::Absent {
                p.state = PlaneState::Connecting;
            }
        }
        if p.state == PlaneState::Absent {
            continue;
        }
        let hint_due = p.hint_due_ms.is_some_and(|t| t <= now);
        let resync_due = p.next_resync_ms.is_some_and(|t| t <= now);
        let sweep_due = p.next_block_sweep_ms.is_some_and(|t| t <= now);
        if !(hint_due || resync_due || sweep_due) {
            continue;
        }
        out.push(Effect::ListPlane {
            plane,
            scope: ListScope::Sessions,
            session: None,
        });
        if plane == Plane::Rex {
            let mut targets = p.needs_blocks.clone();
            if sweep_due {
                targets.extend(p.known_sessions.iter().cloned());
            }
            for session in targets {
                out.push(Effect::ListPlane {
                    plane,
                    scope: ListScope::Blocks,
                    session: Some(session),
                });
            }
        }
        let interval = if p.state == PlaneState::Streaming {
            m.policy.resync_ms
        } else {
            m.policy.poll_ms
        };
        p.hint_due_ms = None;
        p.next_resync_ms = Some(now.saturating_add(interval));
        if sweep_due || p.next_block_sweep_ms.is_none() {
            p.next_block_sweep_ms = Some(now.saturating_add(m.policy.block_sweep_ms));
        }
        scan = true;
    }
    if scan && m.next_registry_scan_ms.is_none_or(|t| t > now) {
        m.next_registry_scan_ms = Some(now);
    }
}

fn decide_workspaces(m: &mut Model, out: &mut Vec<Effect>) {
    let now = m.now_ms;
    let active = m.owner.mode == Mode::Active;
    let live_per_plane = |plane: Plane, ws: &BTreeMap<WsKey, Ws>| {
        ws.iter()
            .filter(|(k, w)| k.plane == plane && w.state != WsState::Retired)
            .count()
    };
    let sole: BTreeMap<Plane, bool> = [Plane::Rex, Plane::Hc]
        .into_iter()
        .map(|p| (p, live_per_plane(p, &m.workspaces) == 1))
        .collect();
    let both = keys_on_both_planes(&m.seats);
    let hosts = project_hosts(&m.workspaces);
    let mut finished: Vec<WsKey> = Vec::new();
    for (key, ws) in m.workspaces.iter_mut() {
        let hosts_project = ws
            .project
            .as_ref()
            .is_none_or(|p| hosts.get(p) == Some(key));
        let Some(plane) = m.planes.get(&key.plane) else {
            continue;
        };
        let healthy = active && trusted(plane);
        // A fresh start needs the workspace's session in the last
        // authoritative snapshot. Registry seats alone never spawn: an
        // aborted run's dead workspaces otherwise come back forever.
        // Backoff restarts keep the older rule and retire by absence.
        let listed = ws.sessions.iter().any(|s| plane.known_sessions.contains(s))
            || plane.known_sessions.contains(&key.id);
        if healthy && may_retire(ws.state) {
            let basis = if absence_met(ws, &m.policy) {
                Some(RetireBasis::Snapshots)
            } else if ws.probe_notfound >= m.policy.probe_notfound
                && plane.state == PlaneState::Streaming
            {
                Some(RetireBasis::Probes)
            } else {
                None
            };
            if let Some(basis) = basis {
                ws.state = WsState::Retiring;
                ws.retire_basis = Some(basis);
                ws.stop = StopPhase::None;
                ws.until_ms = None;
                if ws.generation > 0 {
                    out.push(Effect::Journal(JournalOp::Cancel {
                        key: key.clone(),
                        generation: ws.generation,
                    }));
                }
                out.push(audit(
                    AuditKind::Retiring,
                    key.run_key(),
                    format!("{basis:?}"),
                ));
            }
        }
        if healthy
            && may_retire(ws.state)
            && plane.state == PlaneState::Streaming
            && sole[&key.plane]
            && ws.next_probe_ms.is_some_and(|t| t <= now)
            && let Some(session) = ws
                .sessions
                .iter()
                .find(|s| plane.destroyed_sessions.contains(*s))
        {
            out.push(Effect::ProbeSession {
                plane: key.plane,
                session: session.clone(),
            });
            ws.next_probe_ms = Some(now.saturating_add(m.policy.probe_interval_ms));
        }
        match ws.state {
            WsState::Retiring if healthy => {
                if !ws.live {
                    finished.push(key.clone());
                } else if let Some(pid) = ws.pid {
                    match ws.stop {
                        StopPhase::None => {
                            out.push(Effect::StopChild {
                                key: key.clone(),
                                generation: ws.generation,
                                pid,
                                how: StopHow::Term,
                            });
                            ws.stop = StopPhase::Term;
                            ws.until_ms = Some(now.saturating_add(m.policy.stop_grace_ms));
                        }
                        StopPhase::Term if ws.until_ms.is_some_and(|t| t <= now) => {
                            out.push(Effect::StopChild {
                                key: key.clone(),
                                generation: ws.generation,
                                pid,
                                how: StopHow::Kill,
                            });
                            ws.stop = StopPhase::Kill;
                        }
                        _ => {}
                    }
                }
            }
            WsState::Discovered if hosts_project => start(
                key,
                ws,
                healthy && listed,
                now,
                &m.owner.exe,
                &m.policy,
                out,
            ),
            WsState::Backoff if ws.until_ms.is_some_and(|t| t <= now) => {
                if let Some(reason) = ws_refusal(m.no_ensure, key, ws, &both) {
                    ws.state = WsState::Refused(reason);
                    out.push(audit(
                        AuditKind::Refused,
                        key.run_key(),
                        format!("{reason:?}"),
                    ));
                } else if hosts_project {
                    start(key, ws, healthy, now, &m.owner.exe, &m.policy, out)
                }
            }
            WsState::Running => {
                let last = ws.last_heartbeat_ms.unwrap_or(0);
                if ws.lease_seen_ms.is_some() && now.saturating_sub(last) >= m.policy.heartbeat_ms {
                    out.push(Effect::Journal(JournalOp::Heartbeat {
                        key: key.clone(),
                        generation: ws.generation,
                    }));
                    ws.last_heartbeat_ms = Some(now);
                }
            }
            _ => {}
        }
    }
    for key in finished {
        finalize_retire(m, &key, out);
    }
}

/// The one workspace that hosts each project. A host child watches every pin
/// of its project whatever session the pane lives in, so a second child for
/// the same project would ring every wake twice. A workspace that already
/// runs, backs off or awaits adoption keeps the role; otherwise the lowest key
/// takes it.
fn project_hosts(workspaces: &BTreeMap<WsKey, Ws>) -> BTreeMap<String, WsKey> {
    let mut hosts: BTreeMap<String, (u8, WsKey)> = BTreeMap::new();
    for (key, ws) in workspaces {
        let Some(project) = &ws.project else {
            continue;
        };
        if !ws.has_seat
            || matches!(
                ws.state,
                WsState::Retired | WsState::Retiring | WsState::Refused(_)
            )
        {
            continue;
        }
        let rank = u8::from(!matches!(
            ws.state,
            WsState::Starting
                | WsState::Running
                | WsState::Backoff
                | WsState::Unknown
                | WsState::Parked
        ));
        let candidate = (rank, key.clone());
        match hosts.get(project) {
            Some(held) if *held <= candidate => {}
            _ => {
                hosts.insert(project.clone(), candidate);
            }
        }
    }
    hosts.into_iter().map(|(p, (_, k))| (p, k)).collect()
}

fn start(
    key: &WsKey,
    ws: &mut Ws,
    may_start: bool,
    now: Ms,
    exe: &str,
    policy: &Policy,
    out: &mut Vec<Effect>,
) {
    if !may_start || !ws.has_seat {
        return;
    }
    let Some(project) = ws.project.clone() else {
        return;
    };
    let Some(cwd) = ws.cwd.clone() else {
        if !ws.dir_noted {
            ws.dir_noted = true;
            out.push(audit(
                AuditKind::NoProjectDir,
                key.run_key(),
                format!("project {project} has no known directory"),
            ));
        }
        return;
    };
    ws.dir_noted = false;
    let generation = ws.generation + 1;
    out.push(Effect::Journal(JournalOp::Start {
        key: key.clone(),
        generation,
        max_attempts: policy.max_attempts,
        lease_ms: policy.lease_stale_ms,
    }));
    out.push(Effect::SpawnChild(SpawnSpec {
        key: key.clone(),
        state_key: key.id.clone(),
        project,
        cwd,
        generation,
        exe: exe.to_string(),
    }));
    ws.generation = generation;
    ws.state = WsState::Starting;
    ws.live = true;
    ws.pid = None;
    ws.spawned_ms = Some(now);
    ws.last_heartbeat_ms = Some(now);
    ws.lease_seen_ms = None;
    ws.until_ms = None;
}

fn finalize_retire(m: &mut Model, key: &WsKey, out: &mut Vec<Effect>) {
    let Some(ws) = m.workspaces.get_mut(key) else {
        return;
    };
    ws.state = WsState::Retired;
    ws.revivable = true;
    ws.has_seat = false;
    ws.until_ms = None;
    if ws.generation > 0 {
        out.push(Effect::Journal(JournalOp::Settle {
            key: key.clone(),
            generation: ws.generation,
            outcome: Settle::Cancelled,
        }));
    }
    out.push(Effect::RetireWorkspace {
        key: key.clone(),
        state_key: key.id.clone(),
    });
    out.push(audit(
        AuditKind::Retired,
        key.run_key(),
        format!("{:?}", ws.retire_basis),
    ));
    let sessions = std::mem::take(&mut ws.sessions);
    m.seats
        .retain(|k, s| !(k.plane == key.plane && s.ws == key.id));
    if let Some(p) = m.planes.get_mut(&key.plane) {
        for session in &sessions {
            p.known_sessions.remove(session);
            p.destroyed_sessions.remove(session);
        }
    }
}

fn decide_leases(m: &mut Model, out: &mut Vec<Effect>) {
    let now = m.now_ms;
    if m.next_lease_read_ms.is_none() {
        m.next_lease_read_ms = Some(now.saturating_add(m.policy.heartbeat_ms));
    }
    if m.next_lease_read_ms.is_some_and(|t| t <= now) {
        let keys: Vec<WsKey> = m
            .workspaces
            .iter()
            .filter(|(_, w)| matches!(w.state, WsState::Running | WsState::Unknown))
            .map(|(k, _)| k.clone())
            .collect();
        if !keys.is_empty() {
            out.push(Effect::ReadLeases { keys });
        }
        m.next_lease_read_ms = Some(now.saturating_add(m.policy.heartbeat_ms));
    }
}

fn next_deadline(m: &Model) -> Option<Ms> {
    let now = m.now_ms;
    let mut best: Option<Ms> = None;
    let mut see = |t: Option<Ms>| {
        if let Some(t) = t.filter(|t| *t > now) {
            best = Some(best.map_or(t, |b| b.min(t)));
        }
    };
    for p in m.planes.values() {
        if p.state != PlaneState::Absent {
            see(p.next_resync_ms);
            see(p.hint_due_ms);
            see(p.next_block_sweep_ms);
        }
        see(p.next_resubscribe_ms);
    }
    see(m.owner.next_lease_heartbeat_ms);
    see(m.next_registry_scan_ms);
    see(m.next_lease_read_ms);
    if m.owner.mode == Mode::Booting {
        see(m
            .owner
            .boot_at_ms
            .map(|t| t.saturating_add(m.policy.boot_grace_ms)));
    }
    for ws in m.workspaces.values() {
        match ws.state {
            WsState::Backoff | WsState::Retiring => see(ws.until_ms),
            WsState::Running if ws.lease_seen_ms.is_some() => see(ws
                .last_heartbeat_ms
                .map(|t| t.saturating_add(m.policy.heartbeat_ms))),
            _ => {}
        }
        see(ws.next_probe_ms);
    }
    best
}
