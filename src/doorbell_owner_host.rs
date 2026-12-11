// governed-by: ADR-0012
//! Doorbell owner host: runs the owner core on a machine.
//!
//! One loop owns one [`owner_core::Model`]. Observer threads (rex events,
//! hc subscribe, plane listings, probes, child waiters) send timestamped
//! messages into one channel; the loop folds each message through
//! [`owner_core::tick`] and executes the returned effects in order. The core
//! reads no clock: every message carries the host clock in milliseconds.
//! Journal effects run through [`OwnerStore::admit`], so no child starts
//! without its journaled start.
//!
//! Planes and child processes sit behind [`Planes`] and [`Children`] so a
//! test drives the whole loop without rex, hc or a real dispatcher.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::Child;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use doorbell_core::owner_core::{
    self as core, AuditKind, Blocks, Boot, ChildLease, Effect, ListScope, Model, Msg, MsgBody,
    OwnerLease, Probe, Registry, Snapshot, SpawnSpec, StopHow, StreamEnd, WsKey, tick,
};
use doorbell_rt::lease::{OwnerLease as LeaseRecord, acquire_lease, refresh_lease, release_lease};
use toron_core::index::durable_engine::ToronEngineStore;
use toron_core::journal::ToronJournal;
use toron_core::kernel::{EngineStorage, JournalStore};
use toron_core::pane_types::BackendErrorCode;
use toron_plane::backend::EventStream;
use toron_plane::backend::hc::Client;
use toron_plane::backend::rex_cli::{Rex, RexFail, list_blocks_args, ls_args};

use crate::doorbell::{self, OWNER_LEASE_WORKSPACE};
use crate::doorbell_owner_obs::{self as obs, ObsMsg, ProjectRef};
use crate::doorbell_owner_store::{Admission, Applied, OwnerStore};

/// Host clock in unix milliseconds.
pub type Clock = Arc<dyn Fn() -> u64 + Send + Sync>;

pub fn system_clock_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

/// Registry pin to projects, shared by the observers that join seats.
pub type RegistryIndex = BTreeMap<String, Vec<ProjectRef>>;

const WAKE_MS: u64 = 1_000;
const EXE_CHECK_MS: u64 = 5_000;
const STOP_POLL: Duration = Duration::from_millis(200);
const STOP_WAIT: Duration = Duration::from_secs(15);
const STREAM_POLL: Duration = Duration::from_secs(1);

/// What the host needs to know about its machine.
#[derive(Debug, Clone)]
pub struct HostEnv {
    pub state_dir: PathBuf,
    /// Root that relative project names resolve against.
    pub workspace_root: PathBuf,
    /// The running binary; children start from it.
    pub exe: PathBuf,
    pub owner_id: String,
    /// HOME is a temp dir: the owner runs nothing.
    pub temp_home: bool,
    /// `FLYWHEEL_NO_DOORBELL_ENSURE` is set.
    pub no_ensure: bool,
}

/// One observation sink: stamps each message with the host clock.
#[derive(Clone)]
pub struct Sink {
    tx: Sender<Msg>,
    clock: Clock,
    index: Arc<Mutex<RegistryIndex>>,
}

impl Sink {
    fn send(&self, body: MsgBody) {
        let _ = self.tx.send(Msg::new((self.clock)(), body));
    }

    fn observe(&self, obs: ObsMsg) {
        self.send(body_of(obs));
    }

    fn at(&self) -> u64 {
        (self.clock)()
    }

    pub fn index(&self) -> RegistryIndex {
        self.index.lock().map(|i| i.clone()).unwrap_or_default()
    }

    pub fn hint(&self, plane: obs::Plane, hint: obs::Hint) {
        let at_ms = self.at();
        self.observe(ObsMsg::PlaneHint { plane, hint, at_ms });
    }

    pub fn opened(&self, plane: obs::Plane) {
        let at_ms = self.at();
        self.observe(ObsMsg::StreamOpened { plane, at_ms });
    }

    pub fn closed(&self, plane: obs::Plane, reason: &str) {
        let at_ms = self.at();
        self.observe(ObsMsg::StreamEnded {
            plane,
            reason: reason.to_string(),
            at_ms,
        });
    }

    /// The plane has no CLI or socket.
    pub fn unavailable(&self, plane: obs::Plane) {
        self.send(MsgBody::StreamEnded {
            plane: core_plane(plane),
            reason: StreamEnd::Unavailable,
        });
    }

    pub fn snapshot(&self, observation: obs::PlaneObservation) {
        let at_ms = self.at();
        self.observe(ObsMsg::PlaneSnapshot { observation, at_ms });
    }
}

/// The multiplexers the owner watches.
pub trait Planes: Send + Sync + 'static {
    /// Follow `plane` events: report [`Sink::opened`], hints and snapshots,
    /// and return when `stop` is set or the stream ends.
    fn stream(&self, plane: obs::Plane, sink: &Sink, stop: &AtomicBool);
    /// Every session of `plane`; hc includes its seats.
    fn sessions(&self, plane: obs::Plane, index: &RegistryIndex) -> obs::PlaneObservation;
    /// The seats of one rex session.
    fn blocks(&self, session: &str, index: &RegistryIndex) -> Result<Vec<obs::SeatRow>, String>;
    fn probe(&self, plane: obs::Plane, session: &str) -> obs::SessionProbe;
}

/// Starts dispatcher children.
pub trait Children: Send + Sync + 'static {
    fn spawn(&self, spec: &SpawnSpec) -> Result<Child, String>;
}

pub fn core_plane(plane: obs::Plane) -> core::Plane {
    match plane {
        obs::Plane::Rex => core::Plane::Rex,
        obs::Plane::Hc => core::Plane::Hc,
    }
}

fn core_hint(hint: obs::Hint) -> core::Hint {
    match hint {
        obs::Hint::SessionCreated { session } => core::Hint::SessionCreated { session },
        obs::Hint::SessionDestroyed { session } => core::Hint::SessionDestroyed { session },
        obs::Hint::BlockChanged { session } => core::Hint::BlockChanged { session },
        obs::Hint::StatusChanged { session } => core::Hint::ProgramStatusChanged { session },
    }
}

fn core_seat(seat: &obs::SeatRow) -> core::SeatRow {
    let project = match (&seat.join, seat.plane) {
        (obs::Join::Joined(project), obs::Plane::Hc) => Some(project.key.clone()),
        _ => None,
    };
    core::SeatRow {
        session: seat.session.clone(),
        block: seat.block.clone(),
        pin: seat.pin.clone(),
        project,
        ws: seat.ws_key.clone(),
    }
}

/// Rex reports its seats per session through [`MsgBody::BlocksListed`]; hc
/// reports every seat with its sessions.
fn core_snapshot(observation: obs::PlaneObservation) -> (core::Plane, Snapshot) {
    match observation {
        obs::PlaneObservation::Unreadable { plane, reason } => {
            (core_plane(plane), Snapshot::Unreadable { reason })
        }
        obs::PlaneObservation::Authoritative {
            plane,
            sessions,
            seats,
        } => {
            let ids: Vec<String> = sessions.into_iter().map(|s| s.session).collect();
            let (seats, scanned) = match plane {
                obs::Plane::Rex => (Vec::new(), Vec::new()),
                obs::Plane::Hc => (seats.iter().map(core_seat).collect(), ids.clone()),
            };
            (
                core_plane(plane),
                Snapshot::Authoritative {
                    sessions: ids,
                    seats,
                    scanned,
                },
            )
        }
    }
}

fn core_probe(probe: &obs::SessionProbe) -> Probe {
    match probe {
        obs::SessionProbe::Present => Probe::Present,
        obs::SessionProbe::NotFound => Probe::NotFound,
        obs::SessionProbe::Unreadable(_) => Probe::Unreadable,
    }
}

pub fn core_registry(scan: &obs::RegistryScan) -> Registry {
    let mut registry = Registry::default();
    for entry in &scan.projects {
        let key = entry.project.key.clone();
        for pin in &entry.pins {
            registry
                .pins
                .entry(pin.clone())
                .or_default()
                .insert(key.clone());
        }
        if let Some(dir) = &entry.project.dir {
            registry.dirs.insert(key, dir.clone());
        }
    }
    registry
}

/// A lease scan row as the core message for `ws`.
pub fn lease_body(ws: WsKey, row: &obs::LeaseRow) -> MsgBody {
    MsgBody::LeaseObserved {
        ws,
        lease: row.lease.as_ref().map(|l| ChildLease {
            pid: l.pid,
            heartbeat_ms: l.heartbeat_ms,
        }),
        pid_alive: row.pid_alive,
    }
}

/// The one mapping from an observation to a core message.
pub fn body_of(observation: ObsMsg) -> MsgBody {
    match observation {
        ObsMsg::PlaneHint { plane, hint, .. } => MsgBody::PlaneHint {
            plane: core_plane(plane),
            hint: core_hint(hint),
        },
        ObsMsg::StreamOpened { plane, .. } => MsgBody::StreamOpened {
            plane: core_plane(plane),
        },
        ObsMsg::StreamEnded { plane, .. } => MsgBody::StreamEnded {
            plane: core_plane(plane),
            reason: StreamEnd::Closed,
        },
        ObsMsg::PlaneSnapshot { observation, .. } => {
            let (plane, result) = core_snapshot(observation);
            MsgBody::PlaneSnapshot { plane, result }
        }
        ObsMsg::SessionProbe {
            plane,
            session,
            probe,
            ..
        } => MsgBody::SessionProbe {
            plane: core_plane(plane),
            session,
            result: core_probe(&probe),
        },
        ObsMsg::RegistrySnapshot { scan, .. } => MsgBody::RegistrySnapshot(core_registry(&scan)),
    }
}

fn binary_stamp(path: &Path) -> Option<(u64, std::time::SystemTime)> {
    let meta = std::fs::metadata(path).ok()?;
    Some((meta.len(), meta.modified().ok()?))
}

/// Project directories the registry scan needs: the leases name some, a
/// claim file or the workspace root name the rest. A retired project gets no
/// directory, so the core never starts it.
/// Spawn names the project and directory behind each hashed registry key.
fn apply_hints(env: &HostEnv, scan: &mut obs::RegistryScan) {
    for entry in &mut scan.projects {
        let Some(hint) = doorbell::read_owner_hint(&env.state_dir, &entry.project.key) else {
            continue;
        };
        entry.project.key = hint.project;
        entry.project.dir = Some(hint.dir).filter(|dir| Path::new(dir).is_dir());
    }
}

fn resolve_dirs(env: &HostEnv, scan: &mut obs::RegistryScan) {
    for entry in &mut scan.projects {
        let key = entry.project.key.clone();
        if entry.project.dir.is_none() {
            entry.project.dir = doorbell::claimed_project_dir(&env.state_dir, &key)
                .or_else(|| Some(env.workspace_root.join(&key)))
                .filter(|dir| dir.is_dir())
                .map(|dir| dir.to_string_lossy().into_owned());
        }
        let retired = doorbell::project_retired(&env.state_dir, &key)
            || entry.project.dir.as_deref().is_some_and(|dir| {
                doorbell::project_retired(
                    &env.state_dir,
                    &doorbell::canonical_project_in(&env.state_dir, dir),
                )
            });
        if retired {
            entry.project.dir = None;
        }
    }
}

/// Everything the owner reads from files: registries and child leases.
pub fn scan_files(env: &HostEnv) -> (obs::RegistryScan, obs::LeaseScan) {
    let leases = obs::scan_leases(&env.state_dir, &env.workspace_root, doorbell::pid_alive);
    let mut scan = obs::scan_registries(&env.state_dir, &leases.project_dirs);
    apply_hints(env, &mut scan);
    resolve_dirs(env, &mut scan);
    (scan, leases)
}

pub struct Host<S: EngineStorage, J: JournalStore> {
    env: HostEnv,
    clock: Clock,
    planes: Arc<dyn Planes>,
    children: Arc<dyn Children>,
    store: OwnerStore<S, J>,
    model: Model,
    sink: Sink,
    rx: Receiver<Msg>,
    streams: BTreeMap<core::Plane, Arc<AtomicBool>>,
    inflight: Arc<Mutex<BTreeSet<String>>>,
    lease: Option<LeaseRecord>,
    timer_ms: Option<u64>,
    exit: Option<i32>,
    stop: Arc<AtomicBool>,
}

impl<S: EngineStorage, J: JournalStore> Host<S, J> {
    pub fn new(
        env: HostEnv,
        clock: Clock,
        planes: Arc<dyn Planes>,
        children: Arc<dyn Children>,
        store: OwnerStore<S, J>,
        stop: Arc<AtomicBool>,
    ) -> Self {
        let (tx, rx) = mpsc::channel();
        let sink = Sink {
            tx,
            clock: clock.clone(),
            index: Arc::new(Mutex::new(RegistryIndex::new())),
        };
        Self {
            env,
            clock,
            planes,
            children,
            store,
            model: Model::default(),
            sink,
            rx,
            streams: BTreeMap::new(),
            inflight: Arc::new(Mutex::new(BTreeSet::new())),
            lease: None,
            timer_ms: None,
            exit: None,
            stop,
        }
    }

    fn now(&self) -> u64 {
        (self.clock)()
    }

    /// Run until the core asks to exit; returns the exit code.
    pub fn run(mut self) -> i32 {
        let now = self.now();
        let rows = self.store.boot_rows(now).unwrap_or_else(|e| {
            eprintln!("doorbell owner: journal read failed: {e}");
            Vec::new()
        });
        let boot = Boot {
            owner_id: self.env.owner_id.clone(),
            exe: self.env.exe.to_string_lossy().into_owned(),
            rows,
            temp_home: self.env.temp_home,
            no_ensure: self.env.no_ensure,
        };
        self.step(Msg::new(now, MsgBody::Boot(boot)));
        let exe_stamp = binary_stamp(&self.env.exe);
        let mut next_exe_check = self.now() + EXE_CHECK_MS;
        while self.exit.is_none() {
            let wait = self
                .timer_ms
                .map_or(WAKE_MS, |at| at.saturating_sub(self.now()))
                .clamp(1, WAKE_MS);
            match self.rx.recv_timeout(Duration::from_millis(wait)) {
                Ok(msg) => self.step(msg),
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => break,
            }
            self.housekeeping(&exe_stamp, &mut next_exe_check);
        }
        self.finish()
    }

    fn housekeeping(
        &mut self,
        exe_stamp: &Option<(u64, std::time::SystemTime)>,
        next_exe_check: &mut u64,
    ) {
        let now = self.now();
        if self.exit.is_some() {
            return;
        }
        if self.stop.load(Ordering::SeqCst) {
            self.step(Msg::new(now, MsgBody::Shutdown));
        }
        if doorbell::take_owner_nudge(&self.env.state_dir) {
            self.step(Msg::new(now, MsgBody::Nudge));
        }
        if now >= *next_exe_check {
            *next_exe_check = now + EXE_CHECK_MS;
            if binary_stamp(&self.env.exe) != *exe_stamp {
                self.step(Msg::new(now, MsgBody::ExeChanged));
            }
        }
        if self.timer_ms.is_some_and(|at| at <= now) {
            self.timer_ms = None;
            self.step(Msg::new(now, MsgBody::Tick));
        }
    }

    fn finish(self) -> i32 {
        for stop in self.streams.values() {
            stop.store(true, Ordering::SeqCst);
        }
        if let Some(lease) = &self.lease {
            release_lease(&self.env.state_dir, OWNER_LEASE_WORKSPACE, lease);
        }
        self.exit.unwrap_or(core::EXIT_OK)
    }

    fn step(&mut self, msg: Msg) {
        let (next, effects) = tick(&self.model, &msg);
        self.model = next;
        for effect in effects {
            self.execute(effect);
        }
    }

    fn execute(&mut self, effect: Effect) {
        let now = self.now();
        match &effect {
            Effect::Journal(_) => match self.store.admit(&effect, now) {
                Admission::JournalFailed(e) => {
                    eprintln!("doorbell owner: journal write failed: {e}");
                }
                Admission::Journaled(Applied::Stale) => {
                    eprintln!("doorbell owner: journal op ignored as stale: {effect:?}");
                }
                _ => {}
            },
            Effect::SpawnChild(spec) => match self.store.admit(&effect, now) {
                Admission::SpawnAllowed => {
                    eprintln!(
                        "doorbell owner: start admitted {} project {} gen {} cwd {}",
                        spec.key.run_key(),
                        spec.project,
                        spec.generation,
                        spec.cwd
                    );
                    self.spawn(spec);
                }
                _ => {
                    eprintln!(
                        "doorbell owner: start refused {} gen {}: no journaled start",
                        spec.key.run_key(),
                        spec.generation
                    );
                    self.sink.send(MsgBody::SpawnFailed {
                        ws: spec.key.clone(),
                        generation: spec.generation,
                        reason: "no journaled start".into(),
                    });
                }
            },
            Effect::Subscribe { plane } => self.subscribe(*plane),
            Effect::Unsubscribe { plane } => {
                if let Some(stop) = self.streams.remove(plane) {
                    stop.store(true, Ordering::SeqCst);
                }
            }
            Effect::ListPlane {
                plane,
                scope,
                session,
            } => self.list(*plane, *scope, session.clone()),
            Effect::ProbeSession { plane, session } => self.probe(*plane, session.clone()),
            Effect::ScanRegistries => self.scan_registries(),
            Effect::ReadLeases { keys } => self.read_leases(keys),
            Effect::StopChild {
                key,
                generation,
                pid,
                how,
            } => self.stop_child(key.clone(), *generation, *pid, *how),
            Effect::RetireWorkspace { state_key, .. } => self.retire(state_key),
            Effect::ArmTimer { at_ms } => self.timer_ms = Some(*at_ms),
            Effect::AcquireOwnerLease => self.acquire_lease(),
            Effect::HeartbeatOwnerLease => self.heartbeat_lease(),
            Effect::ExitOwner { code } => self.exit = Some(*code),
            Effect::Audit(row) => self.audit(row),
            Effect::CaptainFact { key, text } => self.captain_fact(key, text),
        }
    }

    fn spawn(&self, spec: &SpawnSpec) {
        match self.children.spawn(spec) {
            Ok(mut child) => {
                let (ws, generation) = (spec.key.clone(), spec.generation);
                eprintln!(
                    "doorbell owner: child spawned {} gen {} pid {} cwd {}",
                    ws.run_key(),
                    generation,
                    child.id(),
                    spec.cwd
                );
                self.sink.send(MsgBody::ChildSpawned {
                    ws: ws.clone(),
                    generation,
                    pid: child.id(),
                });
                let sink = self.sink.clone();
                std::thread::spawn(move || {
                    let code = child.wait().ok().and_then(|status| status.code());
                    eprintln!(
                        "doorbell owner: child exit {} gen {} code {:?} class {:?}",
                        ws.run_key(),
                        generation,
                        code,
                        core::ExitClass::of(code)
                    );
                    sink.send(MsgBody::ChildExited {
                        ws,
                        generation,
                        code,
                    });
                });
            }
            Err(reason) => {
                eprintln!(
                    "doorbell owner: spawn failed {} gen {}: {reason}",
                    spec.key.run_key(),
                    spec.generation
                );
                self.sink.send(MsgBody::SpawnFailed {
                    ws: spec.key.clone(),
                    generation: spec.generation,
                    reason,
                });
            }
        }
    }

    fn subscribe(&mut self, plane: core::Plane) {
        let stop = Arc::new(AtomicBool::new(false));
        if let Some(old) = self.streams.insert(plane, stop.clone()) {
            old.store(true, Ordering::SeqCst);
        }
        let (planes, sink) = (self.planes.clone(), self.sink.clone());
        let plane = obs_plane(plane);
        std::thread::spawn(move || planes.stream(plane, &sink, &stop));
    }

    fn once(&self, key: String, work: impl FnOnce(&Arc<dyn Planes>, &Sink) + Send + 'static) {
        let fresh = self
            .inflight
            .lock()
            .map(|mut set| set.insert(key.clone()))
            .unwrap_or(false);
        if !fresh {
            return;
        }
        let (planes, sink, inflight) = (
            self.planes.clone(),
            self.sink.clone(),
            self.inflight.clone(),
        );
        std::thread::spawn(move || {
            work(&planes, &sink);
            if let Ok(mut set) = inflight.lock() {
                set.remove(&key);
            }
        });
    }

    fn list(&self, plane: core::Plane, scope: ListScope, session: Option<String>) {
        let plane = obs_plane(plane);
        match (scope, session) {
            (ListScope::Blocks, Some(session)) => {
                let key = format!("blocks/{session}");
                self.once(key, move |planes, sink| {
                    let result = match planes.blocks(&session, &sink.index()) {
                        Ok(seats) => Blocks::Seats(seats.iter().map(core_seat).collect()),
                        Err(reason) => Blocks::Unreadable { reason },
                    };
                    sink.send(MsgBody::BlocksListed {
                        plane: core_plane(plane),
                        session,
                        result,
                    });
                });
            }
            _ => self.once(format!("sessions/{plane:?}"), move |planes, sink| {
                sink.snapshot(planes.sessions(plane, &sink.index()));
            }),
        }
    }

    fn probe(&self, plane: core::Plane, session: String) {
        let plane = obs_plane(plane);
        self.once(format!("probe/{plane:?}/{session}"), move |planes, sink| {
            let probe = planes.probe(plane, &session);
            let at_ms = sink.at();
            sink.observe(ObsMsg::SessionProbe {
                plane,
                session,
                probe,
                at_ms,
            });
        });
    }

    fn scan_registries(&self) {
        let (scan, _) = scan_files(&self.env);
        for name in &scan.unreadable {
            eprintln!("doorbell owner: registry {name} does not parse");
        }
        if let Ok(mut index) = self.sink.index.lock() {
            *index = obs::registry_index(&scan);
        }
        let at_ms = self.sink.at();
        self.sink.observe(ObsMsg::RegistrySnapshot { scan, at_ms });
    }

    fn read_leases(&self, keys: &[WsKey]) {
        let (_, leases) = scan_files(&self.env);
        for key in keys {
            let row = leases
                .rows
                .iter()
                .find(|row| row.ws == key.id)
                .cloned()
                .unwrap_or(obs::LeaseRow {
                    ws: key.id.clone(),
                    project: None,
                    lease: None,
                    pid_alive: false,
                });
            self.sink.send(lease_body(key.clone(), &row));
        }
    }

    fn stop_child(&self, key: WsKey, generation: u64, pid: u32, how: StopHow) {
        doorbell::signal_pid(pid, how == StopHow::Kill);
        let sink = self.sink.clone();
        std::thread::spawn(move || {
            let deadline = std::time::Instant::now() + STOP_WAIT;
            while doorbell::pid_alive(pid) && std::time::Instant::now() < deadline {
                std::thread::sleep(STOP_POLL);
            }
            if !doorbell::pid_alive(pid) {
                sink.send(MsgBody::ChildStopped {
                    ws: key,
                    generation,
                });
            }
        });
    }

    fn retire(&self, state_key: &str) {
        let pid = doorbell::read_state(&self.env.state_dir, state_key).and_then(|s| s.pid);
        if let Some(pid) = pid.filter(|pid| !doorbell::pid_alive(*pid)) {
            doorbell::retire_workspace(&self.env.state_dir, state_key, pid);
        }
    }

    fn acquire_lease(&mut self) {
        let body = match acquire_lease(
            &self.env.state_dir,
            OWNER_LEASE_WORKSPACE,
            doorbell_rt::lease::unix_now(),
        ) {
            Ok(lease) => {
                let epoch = lease.started_unix;
                self.lease = Some(lease);
                OwnerLease::Held { epoch }
            }
            Err(_) => OwnerLease::Lost,
        };
        self.sink.send(MsgBody::OwnerLease(body));
    }

    fn heartbeat_lease(&mut self) {
        let held = self.lease.as_mut().is_some_and(|lease| {
            refresh_lease(
                &self.env.state_dir,
                OWNER_LEASE_WORKSPACE,
                lease,
                doorbell_rt::lease::unix_now(),
            )
        });
        if held {
            self.sink.send(MsgBody::OwnerLease(OwnerLease::Held {
                epoch: self.epoch(),
            }));
        } else {
            self.lease = None;
            self.sink.send(MsgBody::OwnerLease(OwnerLease::Lost));
        }
    }

    fn epoch(&self) -> u64 {
        self.lease.as_ref().map_or(0, |lease| lease.started_unix)
    }

    fn audit(&self, row: &core::AuditRow) {
        let kind = format!("{:?}", row.kind);
        eprintln!("doorbell owner: {kind} {} {}", row.subject, row.detail);
        let workspace = match row.kind {
            AuditKind::OwnerExit => OWNER_LEASE_WORKSPACE,
            _ => row.subject.rsplit('/').next().unwrap_or(&row.subject),
        };
        doorbell::audit_append(
            &self.env.state_dir,
            workspace,
            serde_json::json!({
                "kind": format!("owner_{}", kind.to_lowercase()),
                "subject": row.subject,
                "detail": row.detail,
                "at_ms": self.now(),
            }),
        );
    }

    fn captain_fact(&self, key: &WsKey, text: &str) {
        let Some(project) = doorbell::read_project_sidecar(&self.env.state_dir, &key.id) else {
            eprintln!("doorbell owner: no project for {}: {text}", key.id);
            return;
        };
        if let Err(e) = crate::append_pending_fact(&self.env.state_dir, &project, text) {
            eprintln!("doorbell owner: captain fact for {project} failed: {e:#}");
        }
        // The dispatcher is dead by the time it parks, so nobody drains the
        // pending fact. Tell the captain directly (best effort, never fail
        // the owner): a parked dispatcher that stays silent leaves every
        // wake unrung with only a log line to show for it.
        self.mail_captain_parked(&project, key, text);
    }

    /// Best-effort captain mail for a parked dispatcher. The owner has no
    /// mailbox of its own; it shells out to the toron CLI the way the rest
    /// of flywheel does. A missing captain, toron, or key only warns — the
    /// pending fact above is the durable half of the notification.
    fn mail_captain_parked(&self, project: &str, key: &WsKey, text: &str) {
        let Some(captain) = crate::state::captain_pin(project, project) else {
            eprintln!("doorbell owner: no captain for {project}, park mail skipped");
            return;
        };
        if let Err(e) = mail_park_notice(
            std::path::Path::new("toron"),
            project,
            &captain,
            &format!("[doorbell] dispatcher parked: {}", key.id),
            &format!("{text}\n(nudge the workspace or restart the dispatcher to revive it)"),
        ) {
            eprintln!("doorbell owner: park mail failed: {e:#} (fact kept on disk)");
        }
    }
}

/// One toron mail send naming a parked dispatcher. Free function so a fake
/// toron on PATH proves the exact argv without standing up an owner.
fn mail_park_notice(
    toron_bin: &std::path::Path,
    project: &str,
    captain: &str,
    subject: &str,
    body: &str,
) -> anyhow::Result<()> {
    let status = std::process::Command::new(toron_bin)
        .args(crate::toron_argv::mail_send(
            project,
            captain,
            captain,
            subject,
            body,
            &Default::default(),
        ))
        .status()
        .map_err(|e| anyhow::anyhow!("spawn {} mail send: {e:#}", toron_bin.display()))?;
    if status.success() {
        eprintln!("doorbell owner: mailed park notice to {captain}");
        Ok(())
    } else {
        anyhow::bail!("toron mail send exited {status}");
    }
}

fn obs_plane(plane: core::Plane) -> obs::Plane {
    match plane {
        core::Plane::Rex => obs::Plane::Rex,
        core::Plane::Hc => obs::Plane::Hc,
    }
}

/// Rex and hc as the machine has them.
pub struct LivePlanes;

impl LivePlanes {
    fn rex_stream(sink: &Sink, stop: &AtomicBool) {
        let plane = obs::Plane::Rex;
        let rex = match Rex::resolve() {
            Ok(rex) => rex,
            Err(_) => return sink.unavailable(plane),
        };
        // Supervised like every other long-lived rex events child: the
        // reaper kills it if this process dies, and Drop reaps it after.
        // No watched session (--all follows the server), so no tribunal.
        let mut events = match rex.spawn_supervised_events(&obs::rex_events_args(), None) {
            Ok(events) => events,
            Err(RexFail::NotInstalled { .. }) => return sink.unavailable(plane),
            Err(e) => return sink.closed(plane, &format!("{e:?}")),
        };
        events.set_timeout(Some(STREAM_POLL));
        sink.opened(plane);
        while !stop.load(Ordering::SeqCst) {
            match events.next_line() {
                Ok(Some(line)) => match obs::parse_rex_event_line(&line) {
                    obs::EventLine::Hint(hint) => sink.hint(plane, hint),
                    obs::EventLine::Dropped => {}
                    obs::EventLine::Malformed(text) => {
                        eprintln!("doorbell owner: unreadable rex event: {text}");
                    }
                },
                Ok(None) => return sink.closed(plane, "rex events ended"),
                Err(RexFail::Interrupted { .. }) => {}
                Err(e) => return sink.closed(plane, &format!("{e:?}")),
            }
        }
    }

    fn hc_stream(sink: &Sink, stop: &AtomicBool) {
        let plane = obs::Plane::Hc;
        let Ok(client) = Client::connect(None) else {
            return sink.unavailable(plane);
        };
        let (terminals, mut events) = match client.subscribe_terminals(None) {
            Ok(pair) => pair,
            Err(e) => return sink.closed(plane, &e.message),
        };
        sink.snapshot(obs::hc_observation(&terminals, &sink.index()));
        sink.opened(plane);
        let _ = events.set_read_timeout(Some(STREAM_POLL));
        while !stop.load(Ordering::SeqCst) {
            match events.read_event() {
                Ok(Some(_)) => sink.hint(
                    plane,
                    obs::Hint::BlockChanged {
                        session: String::new(),
                    },
                ),
                Ok(None) => return sink.closed(plane, "hc events ended"),
                Err(e) if e.code == BackendErrorCode::Timeout => {}
                Err(e) => return sink.closed(plane, &e.message),
            }
        }
    }
}

impl Planes for LivePlanes {
    fn stream(&self, plane: obs::Plane, sink: &Sink, stop: &AtomicBool) {
        match plane {
            obs::Plane::Rex => Self::rex_stream(sink, stop),
            obs::Plane::Hc => Self::hc_stream(sink, stop),
        }
    }

    fn sessions(&self, plane: obs::Plane, index: &RegistryIndex) -> obs::PlaneObservation {
        let unreadable = |reason: String| obs::PlaneObservation::Unreadable { plane, reason };
        match plane {
            obs::Plane::Rex => {
                let listed = Rex::resolve()
                    .and_then(|rex| rex.json(&ls_args()))
                    .map_err(|e| format!("{e:?}"))
                    .and_then(|value| obs::rex_session_rows(&value));
                match listed {
                    Ok(rows) => obs::rex_observation(rows, Vec::new()),
                    Err(reason) => unreadable(reason),
                }
            }
            obs::Plane::Hc => match Client::connect(None).and_then(|c| c.terminal_list(true)) {
                Ok(terminals) => obs::hc_observation(&terminals, index),
                Err(e) => unreadable(e.message),
            },
        }
    }

    fn blocks(&self, session: &str, index: &RegistryIndex) -> Result<Vec<obs::SeatRow>, String> {
        let value = Rex::resolve()
            .and_then(|rex| rex.json(&list_blocks_args(session)))
            .map_err(|e| format!("{e:?}"))?;
        let blocks = obs::parse_rex_blocks(&value)?;
        Ok(obs::rex_seats(session, &blocks, index))
    }

    fn probe(&self, plane: obs::Plane, session: &str) -> obs::SessionProbe {
        if plane == obs::Plane::Hc {
            return obs::SessionProbe::Unreadable("hc has no typed not-found probe".into());
        }
        match Rex::resolve().and_then(|rex| rex.run(&list_blocks_args(session))) {
            Ok(_) => obs::SessionProbe::Present,
            Err(RexFail::Exited { code, stderr }) => {
                obs::classify_rex_session_probe(session, code, &stderr)
            }
            Err(e) => obs::SessionProbe::Unreadable(format!("{e:?}")),
        }
    }
}

/// Dispatcher children as `flywheel __doorbell` processes in their own group.
pub struct LiveChildren {
    pub state_dir: PathBuf,
}

impl Children for LiveChildren {
    fn spawn(&self, spec: &SpawnSpec) -> Result<Child, String> {
        let cwd = Path::new(&spec.cwd);
        let env = doorbell::read_owner_hint_for_project(&self.state_dir, &spec.project)
            .map(|hint| hint.env)
            .unwrap_or_default();
        doorbell::spawn_child_handle(
            Path::new(&spec.exe),
            &self.state_dir,
            &spec.project,
            &spec.state_key,
            cwd,
            &env,
        )
        .map_err(|e| format!("{e:#}"))
    }
}

/// Run the owner on this machine until the core exits; returns its exit code.
pub fn run_live(workspace_root: PathBuf, state_dir: &Path) -> anyhow::Result<i32> {
    let exe = std::env::current_exe()?;
    let env = HostEnv {
        state_dir: state_dir.to_path_buf(),
        workspace_root,
        exe,
        owner_id: format!("owner-{}", std::process::id()),
        temp_home: crate::daemon::sandbox_refusal().is_some(),
        no_ensure: std::env::var("FLYWHEEL_NO_DOORBELL_ENSURE").as_deref() == Ok("1"),
    };
    let runtime = tokio::runtime::Runtime::new()?;
    let effects = crate::effect_journal::journal_store()
        .ok_or_else(|| anyhow::anyhow!("doorbell owner: no effect journal"))?;
    let store: OwnerStore<ToronEngineStore, ToronJournal> = OwnerStore::open(
        &effects,
        runtime.handle(),
        env.owner_id.clone(),
        &state_dir.join("doorbell-owner-runs.json"),
    )?;
    let host = Host::new(
        env,
        Arc::new(system_clock_ms),
        Arc::new(LivePlanes),
        Arc::new(LiveChildren {
            state_dir: state_dir.to_path_buf(),
        }),
        store,
        Arc::new(AtomicBool::new(false)),
    );
    Ok(host.run())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicU32;
    use toron_core::index::schema;
    use toron_core::index::workflow_effects::WorkflowEffectStore;
    use toron_plane::backend::rex_cli::RexBlock;

    const PIN: &str = "BoldCliff";
    const SESSION: &str = "session:s1";

    fn scratch(tag: &str) -> PathBuf {
        static N: AtomicU32 = AtomicU32::new(0);
        let base = std::env::current_exe()
            .expect("exe")
            .parent()
            .expect("dir")
            .to_path_buf();
        let dir = base.join(format!(
            "owner-host-{tag}-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::SeqCst)
        ));
        std::fs::create_dir_all(dir.join("ws/proj")).expect("project dir");
        std::fs::create_dir_all(dir.join("state/agents")).expect("state dir");
        std::fs::write(
            dir.join("state/agents/proj.json"),
            format!(r#"[{{"mail_identity":"{PIN}"}}]"#),
        )
        .expect("registry");
        dir
    }

    fn env(dir: &Path) -> HostEnv {
        HostEnv {
            state_dir: dir.join("state"),
            workspace_root: dir.join("ws"),
            exe: dir.join("fake-flywheel"),
            owner_id: "owner-test".into(),
            temp_home: false,
            no_ensure: false,
        }
    }

    struct FakePlanes;

    impl Planes for FakePlanes {
        fn stream(&self, plane: obs::Plane, sink: &Sink, stop: &AtomicBool) {
            if plane == obs::Plane::Hc {
                return sink.unavailable(plane);
            }
            sink.opened(plane);
            sink.hint(
                plane,
                obs::Hint::SessionCreated {
                    session: SESSION.into(),
                },
            );
            while !stop.load(Ordering::SeqCst) {
                std::thread::sleep(Duration::from_millis(20));
            }
        }

        fn sessions(&self, plane: obs::Plane, _: &RegistryIndex) -> obs::PlaneObservation {
            match plane {
                obs::Plane::Rex => obs::rex_observation(
                    vec![obs::SessionRow {
                        plane,
                        session: SESSION.into(),
                        label: "proj".into(),
                    }],
                    Vec::new(),
                ),
                obs::Plane::Hc => obs::PlaneObservation::Unreadable {
                    plane,
                    reason: "no hc".into(),
                },
            }
        }

        fn blocks(
            &self,
            session: &str,
            index: &RegistryIndex,
        ) -> Result<Vec<obs::SeatRow>, String> {
            let block = RexBlock {
                block_id: "block:b1".into(),
                label: PIN.into(),
                creator_name: "term".into(),
                window_id: "window:w1".into(),
            };
            Ok(obs::rex_seats(session, &[block], index))
        }

        fn probe(&self, _: obs::Plane, _: &str) -> obs::SessionProbe {
            obs::SessionProbe::Present
        }
    }

    /// A plane whose authoritative snapshot lists only `session:other`
    /// (empty), while a creation hint and a blocks listing still report a
    /// seat in the registered workspace's (dead) session — the sole host
    /// for its project, as an aborted gate run leaves behind.
    struct GhostPlanes {
        saw_blocks: Arc<AtomicBool>,
    }

    impl Planes for GhostPlanes {
        fn stream(&self, plane: obs::Plane, sink: &Sink, stop: &AtomicBool) {
            if plane == obs::Plane::Hc {
                return sink.unavailable(plane);
            }
            sink.opened(plane);
            sink.hint(
                plane,
                obs::Hint::SessionCreated {
                    session: SESSION.into(),
                },
            );
            while !stop.load(Ordering::SeqCst) {
                std::thread::sleep(Duration::from_millis(20));
            }
        }

        fn sessions(&self, plane: obs::Plane, _: &RegistryIndex) -> obs::PlaneObservation {
            match plane {
                obs::Plane::Rex => obs::rex_observation(
                    vec![obs::SessionRow {
                        plane,
                        session: "session:other".into(),
                        label: "elsewhere".into(),
                    }],
                    Vec::new(),
                ),
                obs::Plane::Hc => obs::PlaneObservation::Unreadable {
                    plane,
                    reason: "no hc".into(),
                },
            }
        }

        fn blocks(
            &self,
            session: &str,
            index: &RegistryIndex,
        ) -> Result<Vec<obs::SeatRow>, String> {
            if session != SESSION {
                return Ok(Vec::new());
            }
            self.saw_blocks.store(true, Ordering::SeqCst);
            let block = RexBlock {
                block_id: "block:b1".into(),
                label: PIN.into(),
                creator_name: "term".into(),
                window_id: "window:w1".into(),
            };
            Ok(obs::rex_seats(session, &[block], index))
        }

        fn probe(&self, _: obs::Plane, _: &str) -> obs::SessionProbe {
            obs::SessionProbe::Present
        }
    }

    /// bd-mh6mq: the owner must not start (or restart) a child for a
    /// registered workspace whose session the last authoritative snapshot
    /// does not list — an aborted run's throwaway projects kept coming
    /// back after `doorbell stop`.
    #[test]
    fn doorbell_owner_never_starts_a_child_for_an_unlisted_session() {
        let dir = scratch("ghost");
        let children = FakeChildren::running("sleep 30");
        let stop = Arc::new(AtomicBool::new(false));
        let saw_blocks = Arc::new(AtomicBool::new(false));
        let host = start_with_planes(
            &dir,
            env(&dir),
            children.clone(),
            stop.clone(),
            Arc::new(GhostPlanes {
                saw_blocks: saw_blocks.clone(),
            }),
        );
        wait_for("the dead session's blocks listing", 20, || {
            saw_blocks.load(Ordering::SeqCst)
        });
        std::thread::sleep(Duration::from_secs(1));
        assert!(
            children.spawned().is_empty(),
            "no child may start for unlisted {}: {:?}",
            SESSION,
            children.spawned()
        );
        stop.store(true, Ordering::SeqCst);
        assert_eq!(host.join().expect("host"), 0);
        children.reap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[derive(Default)]
    struct FakeChildren {
        script: &'static str,
        specs: Mutex<Vec<SpawnSpec>>,
        pids: Mutex<Vec<u32>>,
    }

    impl Children for FakeChildren {
        fn spawn(&self, spec: &SpawnSpec) -> Result<Child, String> {
            self.specs.lock().expect("specs").push(spec.clone());
            let child = std::process::Command::new("sh")
                .args(["-c", self.script])
                .spawn()
                .map_err(|e| e.to_string())?;
            self.pids.lock().expect("pids").push(child.id());
            Ok(child)
        }
    }

    impl FakeChildren {
        fn running(script: &'static str) -> Arc<Self> {
            Arc::new(Self {
                script,
                ..Self::default()
            })
        }

        fn spawned(&self) -> Vec<SpawnSpec> {
            self.specs.lock().expect("specs").clone()
        }

        fn reap(&self) {
            for pid in self.pids.lock().expect("pids").iter() {
                doorbell::signal_pid(*pid, true);
            }
        }
    }

    fn start(
        dir: &Path,
        env: HostEnv,
        children: Arc<FakeChildren>,
        stop: Arc<AtomicBool>,
    ) -> std::thread::JoinHandle<i32> {
        start_with_planes(dir, env, children, stop, Arc::new(FakePlanes))
    }

    fn start_with_planes(
        dir: &Path,
        env: HostEnv,
        children: Arc<FakeChildren>,
        stop: Arc<AtomicBool>,
        planes: Arc<dyn Planes>,
    ) -> std::thread::JoinHandle<i32> {
        let db = dir.join("index.sqlite");
        let runs = dir.join("runs.json");
        std::thread::spawn(move || {
            let runtime = tokio::runtime::Runtime::new().expect("runtime");
            let pool = runtime
                .block_on(schema::connect(db.to_str().expect("utf8")))
                .expect("connect");
            runtime.block_on(schema::migrate(&pool)).expect("migrate");
            let store = OwnerStore::open(
                &WorkflowEffectStore::new(pool),
                runtime.handle(),
                "owner-test",
                &runs,
            )
            .expect("store");
            Host::new(
                env,
                Arc::new(system_clock_ms),
                planes,
                children,
                store,
                stop,
            )
            .run()
        })
    }

    fn wait_for(what: &str, secs: u64, mut done: impl FnMut() -> bool) {
        let deadline = std::time::Instant::now() + Duration::from_secs(secs);
        while !done() {
            assert!(std::time::Instant::now() < deadline, "timed out: {what}");
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// bd-0jaqn wake-A: a parked dispatcher must tell the captain. The park
    /// notice goes out as toron mail with the workspace in the subject and
    /// the attempts in the body; a fake toron proves the exact argv.
    #[test]
    fn park_notice_mails_the_captain_with_the_workspace_and_attempts() {
        let dir = scratch("park-mail");
        let log = dir.join("toron-argv.log");
        let bin = dir.join("toron");
        std::fs::write(
            &bin,
            format!(
                "#!/usr/bin/env bash\nprintf '%s\\n' \"$*\" >> {}\nexit 0\n",
                log.display()
            ),
        )
        .expect("fake toron");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mut perms = std::fs::metadata(&bin).expect("meta").permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(&bin, perms).expect("chmod");
        }
        super::mail_park_notice(
            &bin,
            "flywheel",
            "SteadyHarbor",
            "[doorbell] dispatcher parked: session:abc",
            "doorbell for abc crashed 8 times and is parked until a nudge",
        )
        .expect("park notice sends");
        let argv = std::fs::read_to_string(&log).expect("argv log");
        for want in [
            "mail",
            "send",
            "--project",
            "flywheel",
            "--as",
            "SteadyHarbor",
            "--to",
            "SteadyHarbor",
            "[doorbell] dispatcher parked: session:abc",
            "crashed 8 times",
        ] {
            assert!(argv.contains(want), "park mail names {want}: {argv}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn doorbell_owner_second_owner_exits_zero_and_starts_nothing() {
        let dir = scratch("second");
        let first = acquire_lease(
            &dir.join("state"),
            OWNER_LEASE_WORKSPACE,
            doorbell_rt::lease::unix_now(),
        )
        .expect("first owner holds the lease");
        let children = FakeChildren::running("sleep 30");
        let code = start(
            &dir,
            env(&dir),
            children.clone(),
            Arc::new(AtomicBool::new(false)),
        )
        .join()
        .expect("host");
        assert_eq!(
            code, 0,
            "a second owner exits clean so launchd leaves it be"
        );
        assert!(children.spawned().is_empty());
        let held = doorbell_rt::lease::read_lease(&dir.join("state"), OWNER_LEASE_WORKSPACE)
            .expect("the first owner keeps its lease");
        assert_eq!(held.started_unix, first.started_unix);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn doorbell_owner_under_a_temp_home_exits_without_a_lease() {
        let dir = scratch("temp-home");
        let children = FakeChildren::running("sleep 30");
        let code = start(
            &dir,
            HostEnv {
                temp_home: true,
                ..env(&dir)
            },
            children.clone(),
            Arc::new(AtomicBool::new(false)),
        )
        .join()
        .expect("host");
        assert_eq!(code, 0);
        assert!(children.spawned().is_empty());
        assert!(
            doorbell_rt::lease::read_lease(&dir.join("state"), OWNER_LEASE_WORKSPACE).is_none()
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn doorbell_owner_starts_one_child_in_the_project_dir_and_reads_nudges() {
        let dir = scratch("one-child");
        let state = dir.join("state");
        let children = FakeChildren::running("sleep 30");
        let stop = Arc::new(AtomicBool::new(false));
        let host = start(&dir, env(&dir), children.clone(), stop.clone());
        wait_for("the first child", 20, || !children.spawned().is_empty());
        let spec = children.spawned().remove(0);
        assert_eq!(spec.key, WsKey::new(core::Plane::Rex, SESSION));
        assert_eq!(spec.generation, 1);
        assert_eq!(spec.state_key, SESSION);
        assert_eq!(Path::new(&spec.cwd), dir.join("ws/proj"));
        assert!(
            doorbell_rt::lease::read_lease(&state, OWNER_LEASE_WORKSPACE).is_some(),
            "the owner holds its lease while it runs"
        );
        doorbell::write_owner_nudge(&state).expect("nudge");
        wait_for("the nudge to be read", 10, || {
            !doorbell::owner_nudge_file(&state).exists()
        });
        std::thread::sleep(Duration::from_millis(500));
        assert_eq!(children.spawned().len(), 1, "a nudge never doubles a child");
        stop.store(true, Ordering::SeqCst);
        assert_eq!(host.join().expect("host"), 0);
        assert!(
            doorbell_rt::lease::read_lease(&state, OWNER_LEASE_WORKSPACE).is_none(),
            "a clean exit releases the lease"
        );
        children.reap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn doorbell_owner_starts_a_hashed_registry_project_from_the_spawn_hint() {
        let dir = scratch("hinted");
        let state = dir.join("state");
        std::fs::remove_file(state.join("agents/proj.json")).expect("drop plain registry");
        std::fs::write(
            state.join("agents/proj-ab12cd34.json"),
            format!(r#"[{{"mail_identity":"{PIN}"}}]"#),
        )
        .expect("hashed registry");
        let elsewhere = dir.join("elsewhere/proj");
        std::fs::create_dir_all(&elsewhere).expect("project dir outside the owner root");
        doorbell::write_owner_hint(
            &state,
            "proj-ab12cd34",
            "proj",
            &elsewhere,
            &BTreeMap::new(),
        )
        .expect("hint");
        let children = FakeChildren::running("sleep 30");
        let stop = Arc::new(AtomicBool::new(false));
        let host = start(&dir, env(&dir), children.clone(), stop.clone());
        wait_for("the child of the hinted project", 20, || {
            !children.spawned().is_empty()
        });
        let spec = children.spawned().remove(0);
        assert_eq!(
            spec.project, "proj",
            "the child gets the project name, not the registry key"
        );
        assert_eq!(Path::new(&spec.cwd), elsewhere);
        stop.store(true, Ordering::SeqCst);
        assert_eq!(host.join().expect("host"), 0);
        children.reap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn live_children_run_the_project_name_with_the_spawn_env_and_the_hint_cwd() {
        use std::os::unix::fs::PermissionsExt;

        let dir = scratch("live-children");
        let state = dir.join("state");
        let out = dir.join("argv.txt");
        let exe = dir.join("fake-flywheel");
        std::fs::write(
            &exe,
            format!(
                "#!/bin/sh\necho \"$@\" > {0}\necho \"as=$AGENT_NAME root=$FLYWHEEL_ROOT leak=$SECRET_THING pwd=$(pwd -P)\" >> {0}\n",
                out.display()
            ),
        )
        .expect("fake exe");
        std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).expect("chmod");
        let project_dir = dir.join("ws/proj").canonicalize().expect("project dir");
        let env = BTreeMap::from([
            ("AGENT_NAME".to_string(), "GateCaptain".to_string()),
            ("FLYWHEEL_ROOT".to_string(), "/gate/root".to_string()),
        ]);
        doorbell::write_owner_hint(&state, "slug-ab12cd34", "slug", &project_dir, &env)
            .expect("hint");
        let spec = SpawnSpec {
            key: WsKey::new(core::Plane::Rex, SESSION),
            state_key: SESSION.into(),
            project: "slug".into(),
            cwd: project_dir.to_string_lossy().into_owned(),
            generation: 1,
            exe: exe.to_string_lossy().into_owned(),
        };
        let mut child = LiveChildren {
            state_dir: state.clone(),
        }
        .spawn(&spec)
        .expect("spawn");
        child.wait().expect("child exits");
        let seen = std::fs::read_to_string(&out).expect("argv");
        assert!(
            seen.starts_with(&format!("__doorbell --project slug --workspace {SESSION}")),
            "the child gets the project name, not its cwd: {seen}"
        );
        assert!(seen.contains("as=GateCaptain root=/gate/root"), "{seen}");
        assert!(
            seen.contains(&format!("pwd={}", project_dir.display())),
            "{seen}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn doorbell_owner_restarts_a_crashed_child_under_the_next_generation() {
        let dir = scratch("crash");
        let children = FakeChildren::running("exit 1");
        let stop = Arc::new(AtomicBool::new(false));
        let host = start(&dir, env(&dir), children.clone(), stop.clone());
        wait_for("the restart after a backoff", 30, || {
            children.spawned().len() >= 2
        });
        let generations: Vec<u64> = children.spawned().iter().map(|s| s.generation).collect();
        assert_eq!(generations[..2], [1, 2]);
        stop.store(true, Ordering::SeqCst);
        assert_eq!(host.join().expect("host"), 0);
        children.reap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn rex_seat(join: obs::Join) -> obs::SeatRow {
        obs::SeatRow {
            plane: obs::Plane::Rex,
            session: SESSION.into(),
            block: "block:b1".into(),
            pin: PIN.into(),
            ws_key: SESSION.into(),
            join,
        }
    }

    #[test]
    fn doorbell_owner_obs_maps_to_core_messages() {
        let hint = body_of(ObsMsg::PlaneHint {
            plane: obs::Plane::Rex,
            hint: obs::Hint::StatusChanged {
                session: SESSION.into(),
            },
            at_ms: 1,
        });
        assert_eq!(
            hint,
            MsgBody::PlaneHint {
                plane: core::Plane::Rex,
                hint: core::Hint::ProgramStatusChanged {
                    session: SESSION.into()
                },
            }
        );
        let rex = body_of(ObsMsg::PlaneSnapshot {
            observation: obs::rex_observation(
                vec![obs::SessionRow {
                    plane: obs::Plane::Rex,
                    session: SESSION.into(),
                    label: "proj".into(),
                }],
                vec![rex_seat(obs::Join::Unjoined(
                    obs::Unjoined::NoRegistryEntry,
                ))],
            ),
            at_ms: 1,
        });
        assert_eq!(
            rex,
            MsgBody::PlaneSnapshot {
                plane: core::Plane::Rex,
                result: Snapshot::Authoritative {
                    sessions: vec![SESSION.into()],
                    seats: Vec::new(),
                    scanned: Vec::new(),
                },
            },
            "rex seats arrive per session, never in the listing"
        );
        let project = ProjectRef {
            key: "proj".into(),
            dir: None,
        };
        let mut hc_seat = rex_seat(obs::Join::Joined(project));
        hc_seat.plane = obs::Plane::Hc;
        let seat = core_seat(&hc_seat);
        assert_eq!(seat.project.as_deref(), Some("proj"));
        assert_eq!(
            core_seat(&rex_seat(obs::Join::Joined(ProjectRef {
                key: "proj".into(),
                dir: None,
            })))
            .project,
            None,
            "the core joins rex seats from the registry"
        );
    }

    #[test]
    fn doorbell_owner_registry_maps_pins_and_dirs() {
        let scan = obs::RegistryScan {
            projects: vec![
                obs::RegistryProject {
                    project: ProjectRef {
                        key: "a".into(),
                        dir: Some("/w/a".into()),
                    },
                    pins: BTreeSet::from([PIN.to_string()]),
                },
                obs::RegistryProject {
                    project: ProjectRef {
                        key: "b".into(),
                        dir: None,
                    },
                    pins: BTreeSet::from([PIN.to_string()]),
                },
            ],
            unreadable: Vec::new(),
        };
        let registry = core_registry(&scan);
        assert_eq!(
            registry.pins[PIN],
            BTreeSet::from(["a".to_string(), "b".to_string()])
        );
        assert_eq!(registry.dirs.len(), 1);
        assert_eq!(registry.dirs["a"], "/w/a");
    }

    #[test]
    fn doorbell_owner_dirs_skip_a_retired_project() {
        let dir = scratch("retired");
        let env = env(&dir);
        let (scan, _) = scan_files(&env);
        assert_eq!(
            scan.projects[0].project.dir.as_deref(),
            Some(dir.join("ws/proj").to_str().expect("utf8"))
        );
        doorbell::mark_project_retired(&env.state_dir, "proj").expect("retire");
        let (scan, _) = scan_files(&env);
        assert_eq!(scan.projects[0].project.dir, None);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
