//! The conductor: the one writer. It owns the reducer's state, appends every
//! event to the store before acting on it, turns effects into lane jobs and
//! answers the socket's requests. Lanes and requests reach it as [`Msg`]s on
//! one channel, so everything happens in one order.
//!
//! In tree mode ([`onetree`]) the reducer's tasks are crew sessions, each a
//! pack of plan tasks; the one tree's committer lands their programs.

mod onetree;

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use fw_core::{
    Amendment, Effect, Event, Head, MsgId, NeedId, NeedKind, Notice, Party, Phase, State, TaskId,
    Why, step, weave,
};
use fw_git::gate::{Exec, TestCounter};
use fw_git::queue::Merged;
use fw_git::slots::Pool;
use fw_proc::brief::{BRIEF_PATH, Brief, FIRST_PROMPT};
use fw_proc::harness::{self, Failure, Harness, Launch};
use fw_proc::hook::{Decision, HookCall, HookEvent};
use serde_json::{Value, json};

use crate::config::{Config, HarnessKind, PaneKind, Rung};
use crate::lanes::{
    Backend, GateJob, GateOutcome, LaneDone, Lanes, LaunchJob, MergeJob, ProcJob, Proof,
};
use crate::proto::{ExecReport, Request, Response};
use crate::store::{GateRow, Note, Pane, ResultRow, Spent, Store, now_ms};

pub const RESUME_PATH: &str = ".fw/resume.md";
const RESUME_PROMPT: &str = "Read .fw/resume.md and continue.";
const REVIEW_PATH: &str = ".fw/review.md";
const REVIEW_PROMPT: &str = "Read .fw/review.md and do it.";
pub const CAPTAIN: &str = "captain";
pub const YOU: &str = "you";
const BUILD: &str = "build";
const REVIEW: &str = "review";
/// Sections a launch appends after the rendered brief.
const LEFT_OFF: &str = "\n## Where you left off\n\n";
const MESSAGES: &str = "\n## Messages\n\n";

pub enum Msg {
    Req(Request, std::sync::mpsc::Sender<Response>),
    Lane(LaneDone),
    Tick,
}

/// The hook's view of one session's turn.
#[derive(Default)]
struct Turn {
    blocks: u32,
    /// `fw done` or `fw need` ran this turn.
    settled: bool,
    /// The result row this turn decided: what the turn spent, reported when
    /// it ends, goes onto it.
    row: Option<i64>,
}

enum Role {
    Build(TaskId),
    Review(TaskId),
    Captain,
}

/// What a command acts on, for `--seen`: one task, or the run's waiting
/// work (gates, reviews and the batch proof).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Target {
    Task(TaskId),
    Run,
}

/// The targets whose state a step changed. A task changes with its phase,
/// its need, its attempt counts, its head, gate or approval, or its spec
/// (not with its process coming and going or its inbox); the run with
/// `fw/next`, main, the batch proof, the hold, or what gates and reviews.
fn touched(before: &State, after: &State) -> Vec<Target> {
    type Mark<'a> = (
        Phase,
        Option<NeedId>,
        (u8, u8, u8),
        (Head, Option<(Head, Head)>, Option<Head>),
        &'a weave::TaskSpec,
    );
    fn task(s: &State, i: usize) -> Option<Mark<'_>> {
        s.tasks.get(i).map(|t| {
            (
                t.phase,
                t.parked,
                (t.attempts, t.conflicts, t.reviews),
                (t.head, t.gated, t.approved),
                &s.specs[i],
            )
        })
    }
    let run = |s: &State| {
        let waiting: Vec<(usize, Head)> = (s.tasks.iter().enumerate())
            .filter(|(_, t)| matches!(t.phase, Phase::Gating | Phase::Reviewing))
            .map(|(i, t)| (i, t.head))
            .collect();
        (
            (s.generation, s.green, s.merged.len()),
            (s.batch, s.held.clone()),
            waiting,
        )
    };
    let mut out: Vec<Target> = (0..after.tasks.len())
        .filter(|i| task(before, *i) != task(after, *i))
        .map(|i| Target::Task(i as TaskId))
        .collect();
    if run(before) != run(after) {
        out.push(Target::Run);
    }
    out
}

pub struct Conductor {
    cfg: Config,
    store: Store,
    s: State,
    lanes: Box<dyn Lanes + Send>,
    backend: Backend,
    pool: Arc<Pool>,
    fw_bin: PathBuf,
    /// The panes table, by (task, role).
    panes: BTreeMap<(String, String), Pane>,
    /// Slot worktree -> the task whose work it holds until main has it or it
    /// blocked (the reducer starts a task only when one is free).
    bound: Vec<Option<TaskId>>,
    /// Launches waiting for a worktree to free or a usage cap to reset.
    deferred: VecDeque<Effect>,
    /// Tasks whose process the conductor asked to end: their exit is no
    /// crash. Rebuilt from the log's effects, so a restart keeps them.
    stopping: BTreeSet<TaskId>,
    turns: BTreeMap<String, Turn>,
    goals: BTreeMap<String, String>,
    /// Tasks on a usage cap: not launched before this time (ms). Rebuilt
    /// from the log's `Capped` events, so a restart keeps the wait.
    capped: BTreeMap<TaskId, u64>,
    /// Review sessions waiting for a verdict.
    reviews: BTreeMap<String, (TaskId, Head)>,
    pending: VecDeque<Event>,
    /// The last captain notice a turn-end pointer named.
    pointed: MsgId,
    /// The last batch proof's log and output tail, for its notice.
    proof_note: String,
    /// The log sequence at which each target last changed (`--seen`).
    changed: BTreeMap<Target, u64>,
    /// Added to the clock the reducer sees (`fw clock --advance`).
    skew_ms: u64,
    stopped: bool,
    /// Tree mode: the committer and the crews' calls waiting on it.
    tree: Option<onetree::TreeRun>,
    /// Crews whose work is in (`fw done`, a landing) and whose turn has not
    /// ended yet: since when, and whether their session's end waits for it.
    ending: BTreeMap<TaskId, (u64, bool)>,
}

/// How long a crew whose work is in may take to end its turn before its
/// session is ended. The turn end reports what the turn spent, and in tree
/// mode `fw try` hears its answer first (after a restart it asks again).
const ENDING_GRACE_MS: u64 = 10_000;

/// A store that cannot be written is fatal: the panic names the caller.
#[track_caller]
fn store_err(e: rusqlite::Error) -> ! {
    panic!("fw store: {e}")
}

trait OrDie<T> {
    #[track_caller]
    fn or_die(self) -> T;
}

impl<T> OrDie<T> for rusqlite::Result<T> {
    #[track_caller]
    fn or_die(self) -> T {
        self.unwrap_or_else(|e| store_err(e))
    }
}

/// A fresh session id (uuid v4).
fn new_session() -> String {
    let mut b = [0u8; 16];
    if let Ok(mut f) = std::fs::File::open("/dev/urandom") {
        let _ = std::io::Read::read_exact(&mut f, &mut b);
    }
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    let h: String = b.iter().map(|x| format!("{x:02x}")).collect();
    format!(
        "{}-{}-{}-{}-{}",
        &h[0..8],
        &h[8..12],
        &h[12..16],
        &h[16..20],
        &h[20..32]
    )
}

/// A pid that runs (a zombie does not).
pub fn alive(pid: u32) -> bool {
    fw_proc::exec::pid_alive(pid)
        && std::fs::read_to_string(format!("/proc/{pid}/stat")).map_or(true, |s| {
            s.rsplit(')')
                .next()
                .and_then(|r| r.split_whitespace().next())
                != Some("Z")
        })
}

/// What a hook payload or a crew's result says was spent.
fn spent(v: &Value) -> Spent {
    let n = |a: &str, b: &str| {
        v[a].as_u64()
            .or_else(|| v["usage"][b].as_u64())
            .unwrap_or(0)
    };
    Spent {
        tokens_in: n("tokens_in", "input_tokens"),
        tokens_out: n("tokens_out", "output_tokens"),
        calls: v["calls"].as_u64().unwrap_or(0),
    }
}

/// A build launch's session: fw's id (kept on the same harness, else new),
/// the harness's own id a resume passes (for one that names its sessions),
/// and whether it resumes. A resume needs a session that started on the same
/// harness and, where the harness names its sessions, the id its hooks
/// reported; otherwise it starts over.
fn build_session(
    prev: Option<&Pane>,
    rung: &Rung,
    h: &dyn Harness,
    resume: bool,
) -> (String, Option<String>, bool) {
    let same = prev.filter(|p| p.harness == rung.harness_name());
    let session = same.map_or_else(new_session, |p| p.session.clone());
    let native = same.and_then(|p| p.native.clone());
    let resume = resume
        && same.is_some_and(|p| p.pid.is_some())
        && (native.is_some() || !h.names_own_session());
    (session, native.filter(|_| resume), resume)
}

pub fn harness(cfg: &Config, rung: &Rung, task: &str, fw_bin: &Path) -> Box<dyn Harness + Send> {
    match rung.harness {
        HarnessKind::Claude => Box::new(harness::Claude {
            bin: "claude".into(),
        }),
        HarnessKind::Pi => Box::new(harness::Pi { bin: "pi".into() }),
        HarnessKind::Opencode => Box::new(harness::Opencode {
            bin: "opencode".into(),
        }),
        HarnessKind::Relay => Box::new(harness::Relay {
            fw_bin: fw_bin.to_owned(),
        }),
        HarnessKind::Stub => Box::new(harness::Stub {
            fw_bin: fw_bin.to_owned(),
            script: cfg.stub_script(rung, task),
        }),
    }
}

impl Conductor {
    /// Replay the store into the reducer and rebuild the runtime's view.
    pub fn new(
        cfg: Config,
        store: Store,
        lanes: Box<dyn Lanes + Send>,
        backend: Backend,
        pool: Arc<Pool>,
        fw_bin: PathBuf,
    ) -> Conductor {
        let events = store.events().or_die();
        let capped = events
            .iter()
            .filter_map(|(_, ev)| match ev {
                Event::Capped { task, reset_at } => Some((*task, *reset_at)),
                _ => None,
            })
            .collect();
        let mut stopping = BTreeSet::new();
        let mut changed = BTreeMap::new();
        // Tree mode has no slot worktrees for a task to hold.
        let spare = if cfg.tree() {
            u8::MAX
        } else {
            cfg.spare_worktrees
        };
        let s = events.iter().fold(
            State::new(cfg.slots, spare, cfg.top_tier()),
            |before, (seq, ev)| {
                if let Event::ProcessExited { task } = ev {
                    stopping.remove(task);
                }
                let (s, fx) = step(before.clone(), ev);
                for t in touched(&before, &s) {
                    changed.insert(t, *seq);
                }
                for e in fx {
                    match e {
                        Effect::EndProcess { task } | Effect::Interrupt { task } => {
                            stopping.insert(task);
                        }
                        Effect::Launch { task, .. } => {
                            stopping.remove(&task);
                        }
                        _ => {}
                    }
                }
                s
            },
        );
        let panes: BTreeMap<_, _> = store
            .panes()
            .or_die()
            .into_iter()
            .map(|p| ((p.task.clone(), p.role.clone()), p))
            .collect();
        let mut bound = vec![None; usize::from(cfg.worktrees())];
        for p in panes.values().filter(|p| p.role == BUILD) {
            if let Some(t) = s.task_id(&p.task)
                && !s.tasks[t as usize].phase.finished()
                && let Some(b) = bound.get_mut(p.slot)
            {
                *b = Some(t);
            }
        }
        let mut goals = BTreeMap::new();
        for g in store.plan_goals().or_die() {
            if let Value::Object(m) = g {
                goals.extend(
                    m.into_iter()
                        .filter_map(|(k, v)| Some((k, v.as_str()?.to_string()))),
                );
            }
        }
        let tree = cfg.tree().then(|| onetree::TreeRun::replay(&cfg, &store));
        Conductor {
            cfg,
            store,
            s,
            lanes,
            backend,
            pool,
            fw_bin,
            panes,
            bound,
            deferred: VecDeque::new(),
            stopping,
            turns: BTreeMap::new(),
            goals,
            capped,
            reviews: BTreeMap::new(),
            pending: VecDeque::new(),
            pointed: 0,
            proof_note: String::new(),
            changed,
            skew_ms: 0,
            stopped: false,
            tree,
            ending: BTreeMap::new(),
        }
    }

    pub fn stopped(&self) -> bool {
        self.stopped
    }

    /// The time the reducer sees.
    fn clock(&self) -> u64 {
        now_ms() + self.skew_ms
    }

    /// How long until the next capped task may launch, if one waits.
    pub fn cap_wake(&self) -> Option<std::time::Duration> {
        let now = now_ms();
        self.capped
            .values()
            .filter(|until| **until > now)
            .min()
            .map(|until| std::time::Duration::from_millis(until - now + 1))
    }

    fn repo(&self) -> &Path {
        &self.cfg.repos[0].path
    }

    fn repo_name(&self) -> &str {
        &self.cfg.repos[0].name
    }

    /// Bring `fw/next` in line with the log, then adopt the harnesses still
    /// running: `Restart` with exactly the tasks whose process is alive.
    pub fn start(&mut self) {
        let fresh = if self.tree.is_some() {
            self.store.seq().or_die() == 0
        } else {
            let fresh = self.store.next(0).or_die().is_none();
            if fresh {
                let main = self.git_rev("main");
                self.store.set_next(0, &main).or_die();
            }
            if let Some(next) = self.store.next(self.s.generation).or_die() {
                self.lanes.merge(MergeJob::Reset { to: next });
            }
            fresh
        };
        self.post(Event::Tick {
            now_ms: self.clock(),
        });
        if !fresh {
            let running = self.running();
            // A crew found dead has ended here: an exit it reports late is stale.
            let dead: Vec<Pane> = self
                .panes
                .values()
                .filter(|p| p.role == BUILD && !p.exited)
                .filter(|p| {
                    self.s
                        .task_id(&p.task)
                        .is_none_or(|t| !running.contains(&t))
                })
                .cloned()
                .collect();
            for mut p in dead {
                p.exited = true;
                self.put_pane(p);
            }
            // An end asked for before the restart may never have been sent.
            self.stopping.retain(|t| running.contains(t));
            let ending: Vec<TaskId> = self.stopping.iter().copied().collect();
            self.post(Event::Restart { running });
            for t in ending {
                if self.s.tasks[t as usize].live {
                    self.stop_process(t);
                }
            }
        }
        if self.tree.is_some() {
            self.tree_open();
        }
    }

    /// Tasks whose last launch still runs.
    fn running(&self) -> BTreeSet<TaskId> {
        self.panes
            .values()
            .filter(|p| p.role == BUILD && !p.exited)
            .filter(|p| match (p.pid, &p.pane) {
                (Some(pid), _) => alive(pid),
                (None, Some(pane)) => self.backend.alive(pane).unwrap_or(false),
                (None, None) => false,
            })
            .filter_map(|p| self.s.task_id(&p.task))
            .collect()
    }

    pub fn handle(&mut self, msg: Msg) {
        match msg {
            Msg::Req(
                Request::Try {
                    session,
                    epoch,
                    seq,
                    edits,
                },
                reply,
            ) => self.tree_try(&session, epoch, seq, edits, reply),
            Msg::Req(
                Request::Run {
                    session,
                    epoch,
                    cmd,
                    edits,
                },
                reply,
            ) => self.tree_run(&session, epoch, cmd, edits, reply),
            Msg::Req(req, reply) => {
                let resp = self.request(req);
                let _ = reply.send(resp);
            }
            Msg::Lane(done) => self.lane(done),
            Msg::Tick => {
                // Reaps headless children so a dead one never reads as alive.
                for p in self.panes.values() {
                    if let Some(pane) = &p.pane {
                        let _ = self.backend.status(pane);
                    }
                }
                self.post(Event::Tick {
                    now_ms: self.clock(),
                });
                self.ends_past_grace();
            }
        }
    }

    /// Append, step, act; then events the effects raised, in order.
    fn post(&mut self, ev: Event) {
        self.pending.push_back(ev);
        self.drain();
    }

    fn drain(&mut self) {
        loop {
            while let Some(ev) = self.pending.pop_front() {
                let seq = self.store.append(&ev).or_die();
                let before = std::mem::take(&mut self.s);
                let (s, fx) = step(before.clone(), &ev);
                for t in touched(&before, &s) {
                    self.changed.insert(t, seq);
                }
                self.s = s;
                for e in fx {
                    self.effect(e);
                }
            }
            // A tree-mode launch goes through the committer, which may raise
            // events of its own.
            self.place_launches();
            if self.pending.is_empty() {
                break;
            }
        }
        self.store.release().or_die();
    }

    fn name(&self, t: TaskId) -> String {
        self.s.specs[t as usize].id.clone()
    }

    fn party(&self, p: Party) -> String {
        match p {
            Party::Task(t) => self.name(t),
            Party::Captain => CAPTAIN.into(),
            Party::You => YOU.into(),
        }
    }

    fn git_rev(&self, rev: &str) -> String {
        fw_git::rev(self.repo(), rev).unwrap_or_default()
    }

    fn live_builder(&self, t: TaskId) -> bool {
        self.s
            .task(t)
            .is_some_and(|x| x.phase == Phase::Building && x.live && x.parked.is_none())
    }

    fn slot_of(&self, t: TaskId) -> Option<usize> {
        self.bound.iter().position(|b| *b == Some(t))
    }

    fn worktree(&self, slot: usize) -> PathBuf {
        self.pool.worktree(slot, self.repo_name())
    }

    /// How a gate or proof runs, its whole output appended to `log`.
    fn exec(&self, log: PathBuf) -> Exec {
        Exec {
            timeout: self.cfg.gate_timeout(),
            env: Vec::new(),
            log: Some(log),
            cancel: None,
        }
    }

    /// `<state>/logs/<task>/<attempt>-gate.log`: every gate run of the
    /// task's running attempt.
    fn gate_log(&self, t: TaskId) -> PathBuf {
        let attempt = u32::from(self.s.tasks[t as usize].attempts) + 1;
        self.cfg
            .state
            .join("logs")
            .join(self.name(t))
            .join(format!("{attempt}-gate.log"))
    }

    /// `<state>/logs/proof/<generation>.log`: a batch proof and its culprit
    /// search.
    fn proof_log(&self, generation: Head) -> PathBuf {
        self.cfg
            .state
            .join("logs")
            .join("proof")
            .join(format!("{generation}.log"))
    }

    fn effect(&mut self, e: Effect) {
        match e {
            Effect::Launch { .. } => self.deferred.push_back(e),
            Effect::Deliver { msgs, .. } => {
                for m in msgs {
                    self.store.set_message_state(m, "deliver").or_die();
                }
            }
            Effect::Interrupt { task } | Effect::EndProcess { task } => self.stop_process(task),
            Effect::Bounce { msg, task, to } => self.bounce(msg, task, to),
            Effect::RunReview { task, head } => self.launch_review(task, head),
            Effect::RunGate { task, head, main } => self.run_gate(task, head, main),
            Effect::MergeFastForward { task, head } => self.merge(task, head),
            Effect::RunBatch { upto, generation } => self.run_batch(upto, generation),
            // The proof that passed moved main already.
            Effect::AdvanceMain { .. } | Effect::Escalate { .. } => {}
            Effect::ResetNext { keep } => self.reset_next(keep),
            Effect::Reprofile { task, reset_at } => {
                let text = format!(
                    "Task `{}` hit a usage cap; it resumes on the same tier (cap resets at {reset_at} ms).",
                    self.name(task)
                );
                self.tell(CAPTAIN, &text);
            }
            Effect::Notify { to, notice } => self.notify(to, &notice),
        }
    }

    /// Crew `t`'s work is in: ending its session waits for its turn to end.
    fn end_after_turn(&mut self, t: TaskId) {
        self.ending.entry(t).or_insert((now_ms(), false));
    }

    /// Whether ending crew `t`'s session waits for its turn to end; the end
    /// is then held until that, or the grace.
    fn hold_end(&mut self, t: TaskId) -> bool {
        match self.ending.get_mut(&t) {
            Some(held) => {
                held.1 = true;
                true
            }
            None => false,
        }
    }

    /// Crew `t`'s turn ended: an end held for it is due now.
    fn turn_ended(&mut self, t: TaskId) {
        if self.ending.remove(&t).is_some_and(|(_, due)| due) {
            self.stop_process(t);
        }
    }

    /// At a tick: ends held past the grace are due.
    fn ends_past_grace(&mut self) {
        let now = now_ms();
        let late: Vec<TaskId> = self
            .ending
            .iter()
            .filter(|(_, (since, _))| now.saturating_sub(*since) >= ENDING_GRACE_MS)
            .map(|(t, _)| *t)
            .collect();
        for t in late {
            self.turn_ended(t);
        }
    }

    fn stop_process(&mut self, t: TaskId) {
        if self.hold_end(t) {
            return;
        }
        let was_deferred = self.deferred.len();
        self.deferred
            .retain(|e| !matches!(e, Effect::Launch { task, .. } if *task == t));
        if self.deferred.len() != was_deferred {
            // It never started: it has ended.
            self.pending.push_back(Event::ProcessExited { task: t });
            return;
        }
        self.stopping.insert(t);
        if let Some(p) = self.panes.get(&(self.name(t), BUILD.into())) {
            self.lanes.proc(ProcJob::Stop {
                pgid: p.pid,
                pane: p.pane.clone(),
            });
        }
    }

    fn free_slot(&self, t: TaskId) -> Option<usize> {
        self.slot_of(t).or_else(|| {
            self.bound.iter().position(|b| {
                b.is_none_or(|o| {
                    let x = &self.s.tasks[o as usize];
                    x.phase.finished() && !x.live
                })
            })
        })
    }

    fn place_launches(&mut self) {
        if self.tree.is_some() {
            return self.tree_place_launches();
        }
        let mut waiting = VecDeque::new();
        while let Some(e) = self.deferred.pop_front() {
            let Effect::Launch {
                task,
                resume,
                msgs,
                tier,
                freeze_first,
            } = e
            else {
                continue;
            };
            let capped = self
                .capped
                .get(&task)
                .is_some_and(|until| now_ms() < *until);
            match self.free_slot(task).filter(|_| !capped) {
                Some(slot) => self.launch(task, slot, resume, &msgs, tier, freeze_first),
                None => waiting.push_back(Effect::Launch {
                    task,
                    resume,
                    msgs,
                    tier,
                    freeze_first,
                }),
            }
        }
        self.deferred = waiting;
    }

    /// The commit a fresh task starts from: `fw/next`, or the frozen head of
    /// a contract it needs whose owner has not merged.
    fn base_for(&self, t: TaskId, generation: Head) -> String {
        let unmerged_owner = self.s.tasks[t as usize].needs.iter().find_map(|c| {
            let o = self.s.owner(*c)?;
            let owner = &self.s.tasks[o as usize];
            (o != t && !matches!(owner.phase, Phase::Merged | Phase::Done))
                .then(|| self.s.frozen.get(c).copied())
                .flatten()
        });
        match unmerged_owner {
            Some(h) => self.store.sha(h).or_die().unwrap_or_default(),
            None => self.store.next(generation).or_die().unwrap_or_default(),
        }
    }

    fn launch(
        &mut self,
        t: TaskId,
        slot: usize,
        resume: bool,
        msgs: &[MsgId],
        tier: u8,
        freeze_first: bool,
    ) {
        // An end asked of an older process whose exit never came is moot.
        self.stopping.remove(&t);
        let name = self.name(t);
        let rung = self.cfg.rung(tier).clone();
        let h = harness(&self.cfg, &rung, &name, &self.fw_bin);
        let prev = self.panes.get(&(name.clone(), BUILD.into())).cloned();
        let (session, native, resume_session) = build_session(prev.as_ref(), &rung, &*h, resume);
        let prepare = (self.slot_of(t) != Some(slot)).then(|| {
            let base = if prev.is_some() {
                format!("fw/{name}")
            } else {
                self.base_for(t, self.s.generation)
            };
            (name.clone(), base)
        });
        let notes = self.resume_notes(t, msgs);
        let mut files = Vec::new();
        if resume_session {
            files.push((RESUME_PATH.to_string(), notes));
        } else {
            let mut brief = self.brief(t, freeze_first).render();
            if resume {
                brief.push_str(LEFT_OFF);
                brief.push_str(&notes);
            } else if !msgs.is_empty() {
                brief.push_str(MESSAGES);
                brief.push_str(&notes);
            }
            files.push((BRIEF_PATH.to_string(), brief));
        }
        let launch = prev.as_ref().map_or(1, |p| p.launch + 1);
        let model = (rung.harness != HarnessKind::Stub).then_some(rung.model.as_str());
        let first_prompt = if resume_session {
            RESUME_PROMPT
        } else {
            FIRST_PROMPT
        };
        let mut argv = self.exec_argv(&name, &session, launch);
        argv.extend(h.launch_argv(&Launch {
            session: native.as_deref().unwrap_or(&session),
            model,
            resume: resume_session,
            first_prompt,
            edits_off: false,
        }));
        let pane_name = self.pane_name(&format!("slot-{slot}"), &name, launch);
        self.bound[slot] = Some(t);
        let row = Pane {
            task: name.clone(),
            role: BUILD.into(),
            session: session.clone(),
            launch,
            slot,
            pane: None,
            pid: None,
            harness: rung.harness_name().into(),
            model: rung.model.clone(),
            exited: false,
            started_ms: now_ms(),
            spent: Spent::default(),
            native,
        };
        self.put_pane(row);
        self.turns.insert(session.clone(), Turn::default());
        let env = self.pane_env(&name, &session);
        let cwd = self.worktree(slot);
        self.lanes.proc(ProcJob::Launch(LaunchJob {
            session,
            launch,
            slot,
            name: pane_name,
            prepare,
            cwd,
            files,
            harness: h,
            argv,
            env,
        }));
    }

    fn exec_argv(&self, task: &str, session: &str, launch: u64) -> Vec<String> {
        [
            self.fw_bin.to_string_lossy().as_ref(),
            "exec",
            "--task",
            task,
            "--session",
            session,
            "--launch",
            &launch.to_string(),
            "--",
        ]
        .map(str::to_string)
        .to_vec()
    }

    fn pane_env(&self, task: &str, session: &str) -> Vec<(String, String)> {
        // Crews call `fw` by name.
        let dir = self.fw_bin.parent().unwrap_or(Path::new("/"));
        let path = std::env::var("PATH").unwrap_or_default();
        vec![
            ("PATH".into(), format!("{}:{path}", dir.display())),
            ("FW_STATE".into(), self.cfg.state.display().to_string()),
            ("FW_TASK".into(), task.into()),
            (fw_proc::hook::SESSION_ENV.into(), session.into()),
        ]
    }

    /// tmux and rex keep one pane per slot; headless names a log per launch.
    fn pane_name(&self, base: &str, task: &str, launch: u64) -> String {
        match self.cfg.pane {
            PaneKind::Tmux | PaneKind::Rex => base.to_string(),
            PaneKind::Headless => format!("{base}.{task}.{launch}"),
        }
    }

    /// A notice from the conductor in the captain's or your inbox.
    fn tell(&self, to: &str, text: &str) {
        self.store.add_message("fw", to, text, "new").or_die();
    }

    fn put_pane(&mut self, row: Pane) {
        self.store.put_pane(&row).or_die();
        self.panes.insert((row.task.clone(), row.role.clone()), row);
    }

    pub fn brief(&self, t: TaskId, freeze_first: bool) -> Brief {
        let spec = &self.s.specs[t as usize];
        let task = &self.s.tasks[t as usize];
        let goal = self.goals.get(&spec.id).cloned().unwrap_or_else(|| {
            format!(
                "Do task `{}` of the plan. It touches: {}.",
                spec.id,
                spec.touches.join(", ")
            )
        });
        let contract = (!spec.gives.is_empty()).then(|| {
            let mut text = format!("You give: {}.", spec.gives.join(", "));
            if freeze_first {
                text.push_str(
                    " Freeze each first: write its signatures and a contract test, commit, \
                     run `fw freeze <contract>`, then build the rest. Consumers start building \
                     against it once you freeze.",
                );
            }
            text
        });
        let rules = task
            .needs
            .iter()
            .filter_map(|c| {
                let o = self.s.owner(*c)?;
                (o != t).then(|| {
                    format!(
                        "You build against contract `{}` from task `{}`; ask its owner with `fw need decision {} \"<question>\"`.",
                        self.s.contracts[*c as usize],
                        self.name(o),
                        self.s.contracts[*c as usize]
                    )
                })
            })
            .collect();
        Brief {
            task: spec.id.clone(),
            goal,
            verify: spec.verify.clone().unwrap_or_default(),
            contract,
            returns: spec.returns.clone(),
            rules,
            ..Brief::default()
        }
    }

    /// Messages for a resumed session (marked delivered), then why it came
    /// back: the last result of the task when that was a failure, with its
    /// kind, reason and output tail, or a rebase conflict with its files.
    fn resume_notes(&mut self, t: TaskId, msgs: &[MsgId]) -> String {
        let mut out = String::new();
        for m in msgs {
            if let Some(msg) = self.store.message(*m).or_die() {
                out.push_str(&format!("Message from {}:\n{}\n\n", msg.from, msg.body));
                self.store.set_message_state(*m, "delivered").or_die();
            }
        }
        let name = self.name(t);
        let last = self
            .store
            .results()
            .or_die()
            .into_iter()
            .rfind(|r| r.task == name);
        if let Some(r) = last {
            out.push_str(&failure_note(&r));
        }
        if out.is_empty() {
            out.push_str("Carry on with the task in .fw/brief.md.\n");
        }
        out
    }

    fn launch_review(&mut self, t: TaskId, head: Head) {
        let name = self.name(t);
        let builder = self.cfg.rung(self.s.tasks[t as usize].tier).clone();
        let (Some(reviewer), Some(slot)) = (self.cfg.reviewer(&builder).cloned(), self.slot_of(t))
        else {
            let text = format!(
                "Task `{name}` needs a review and no reviewer of another family is configured."
            );
            self.tell(CAPTAIN, &text);
            return;
        };
        let prev = self.panes.get(&(name.clone(), REVIEW.into())).cloned();
        if let Some(p) = prev.as_ref().filter(|p| !p.exited) {
            // Never two reviewers: an older one still running is ended.
            self.lanes.proc(ProcJob::Stop {
                pgid: p.pid,
                pane: p.pane.clone(),
            });
            self.reviews.remove(&p.session);
        }
        let range = self.s.tasks[t as usize]
            .gated
            .and_then(|(h, g)| self.store.gate(&name, h, g).or_die())
            .map_or_else(
                || "main..HEAD".to_string(),
                |g| format!("{}..{}", g.base, g.sha),
            );
        let notes = format!(
            "# Review of task `{name}`\n\nYou review another model's work. Read its brief in `{BRIEF_PATH}` and the diff \
             (`git diff {range}`). Do not change files.\n\nFinish with \
             `fw done --json '{{\"approve\": true}}'` or \
             `fw done --json '{{\"approve\": false, \"agenda\": \"<what to change>\"}}'`.\n"
        );
        let session = new_session();
        let launch = prev.as_ref().map_or(1, |p| p.launch + 1);
        let h = harness(&self.cfg, &reviewer, &name, &self.fw_bin);
        let mut argv = self.exec_argv(&name, &session, launch);
        argv.extend(h.launch_argv(&Launch {
            session: &session,
            model: Some(&reviewer.model),
            resume: false,
            first_prompt: REVIEW_PROMPT,
            edits_off: false,
        }));
        self.put_pane(Pane {
            task: name.clone(),
            role: REVIEW.into(),
            session: session.clone(),
            launch,
            slot,
            pane: None,
            pid: None,
            harness: reviewer.harness_name().into(),
            model: reviewer.model.clone(),
            exited: false,
            started_ms: now_ms(),
            spent: Spent::default(),
            native: None,
        });
        self.turns.insert(session.clone(), Turn::default());
        self.reviews.insert(session.clone(), (t, head));
        let env = self.pane_env(&name, &session);
        self.lanes.proc(ProcJob::Launch(LaunchJob {
            session,
            launch,
            slot,
            name: self.pane_name(&format!("review-{name}"), &name, launch),
            prepare: None,
            cwd: self.worktree(slot),
            files: vec![(REVIEW_PATH.into(), notes)],
            harness: h,
            argv,
            env,
        }));
    }

    fn run_gate(&mut self, t: TaskId, head: Head, generation: Head) {
        let Some(slot) = self.slot_of(t) else {
            let text = format!("Task `{}` has no slot to gate in.", self.name(t));
            self.tell(CAPTAIN, &text);
            return;
        };
        let spec = &self.s.specs[t as usize];
        // A consumer of an unmerged owner gates on the owner's frozen head; it
        // re-gates on `fw/next` once the owner merged.
        let onto = self.base_for(t, generation);
        let tests = self
            .cfg
            .tests
            .as_deref()
            .and_then(|r| TestCounter::regex(r).ok())
            .unwrap_or_else(TestCounter::cargo);
        self.lanes.gate(GateJob {
            task: t,
            head,
            generation,
            slot,
            repo: self.repo_name().to_string(),
            onto,
            verify: spec.verify.clone().unwrap_or_default(),
            touches: spec.touches.clone(),
            exec: self.exec(self.gate_log(t)),
            tests,
            require_new_test: self.cfg.require_new_test,
        });
    }

    fn merge(&mut self, t: TaskId, head: Head) {
        let name = self.name(t);
        let found = self
            .s
            .merged
            .iter()
            .rev()
            .find(|m| m.task == t && m.head == head)
            .and_then(|m| {
                let row = self.store.gate(&name, head, m.generation).or_die()?;
                let from = self.store.next(m.generation).or_die()?;
                Some((m.generation, row.sha, from))
            });
        match found {
            Some((generation, to, from)) => {
                self.store.set_next(generation + 1, &to).or_die();
                self.lanes.merge(MergeJob::Advance { from, to });
            }
            None => {
                let text = format!("Merge of `{name}`: no gate record for its head.");
                self.tell(CAPTAIN, &text);
            }
        }
    }

    fn merged_rows(&self, upto: usize) -> Vec<Merged> {
        self.s.merged[self.s.green..upto]
            .iter()
            .filter_map(|m| {
                let name = self.name(m.task);
                let row = self.store.gate(&name, m.head, m.generation).or_die()?;
                Some(Merged {
                    verify: self.s.specs[m.task as usize]
                        .verify
                        .clone()
                        .unwrap_or_default(),
                    task: name,
                    base: row.base,
                    head: row.sha,
                })
            })
            .collect()
    }

    fn run_batch(&mut self, upto: usize, generation: Head) {
        let merged = self.merged_rows(upto);
        // A proof that passed just before a restart already moved main.
        if merged
            .last()
            .is_some_and(|m| m.head == self.git_rev("main"))
        {
            self.pending.push_back(Event::BatchResult {
                upto,
                generation,
                pass: true,
                culprit: None,
            });
            return;
        }
        let proof = self
            .cfg
            .proof
            .clone()
            .or_else(|| self.cfg.verify.clone())
            .unwrap_or_else(|| "cargo test".into());
        self.lanes.merge(MergeJob::Prove {
            upto,
            generation,
            proof,
            exec: self.exec(self.proof_log(generation)),
            merged,
        });
    }

    fn reset_next(&mut self, keep: usize) {
        let to = if keep == self.s.green {
            self.git_rev("main")
        } else {
            self.merged_rows(keep)
                .last()
                .map(|m| m.head.clone())
                .unwrap_or_default()
        };
        self.store.set_next(self.s.generation, &to).or_die();
        self.lanes.merge(MergeJob::Reset { to });
    }

    fn render(&self, n: &Notice) -> String {
        match n {
            Notice::Blocked { task, why } => {
                let why = match why {
                    Why::Attempts => "its attempts ran out".to_string(),
                    Why::Conflicts => "it kept conflicting with fw/next".to_string(),
                    Why::Reviews => "author and reviewer still disagree".to_string(),
                    Why::Upstream(u) => format!("task `{}` it waits on blocked", self.name(*u)),
                };
                format!("Task `{}` blocked: {why}.", self.name(*task))
            }
            Notice::Need { need, task, msg } => {
                let q = self
                    .store
                    .message(*msg)
                    .or_die()
                    .map(|m| m.body)
                    .unwrap_or_default();
                let asker = self.name(*task);
                let seq = self.store.seq().or_die();
                format!(
                    "Task `{asker}` asks (need {need}): {q}\nAnswer with: fw send {asker} \"<answer>\" --seen {seq}"
                )
            }
            Notice::Stalled { task } => format!(
                "Task `{}` has worked 20 minutes without ending a turn.",
                self.name(*task)
            ),
            Notice::PlanRefused(e) => format!("Plan refused: {e}"),
            Notice::ProofFailed { upto } => format!(
                "Infrastructure failure: the batch proof of {upto} merge(s) failed, yet every \
                 task's own verify passed, so no one is charged. fw/next went back to main and \
                 the merges re-queue; no proof runs again until a new task merges or \
                 `fw retry`.\n{}",
                self.proof_note
            ),
        }
    }

    fn notify(&mut self, to: Party, n: &Notice) {
        let text = self.render(n);
        match to {
            Party::Task(o) => {
                // A question for the contract's owner rides its inbox.
                if let Notice::Need { task, .. } = n {
                    let id = self
                        .store
                        .add_message(&self.name(*task), &self.name(o), &text, "queued")
                        .or_die();
                    self.pending.push_back(Event::Send {
                        from: Party::Task(*task),
                        to: o,
                        msg: id,
                        now: false,
                    });
                }
            }
            Party::Captain => {
                self.tell(CAPTAIN, &text);
            }
            Party::You => {
                self.tell(YOU, &text);
                if let Some(cmd) = self.cfg.notify.clone() {
                    std::thread::spawn(move || {
                        let _ = std::process::Command::new("sh")
                            .args(["-c", &cmd])
                            .env("FW_NOTICE", text)
                            .status();
                    });
                }
            }
        }
    }

    fn bounce(&mut self, msg: MsgId, t: TaskId, to: Party) {
        self.store.set_message_state(msg, "bounced").or_die();
        let body = self
            .store
            .message(msg)
            .or_die()
            .map(|m| m.body)
            .unwrap_or_default();
        let text = format!(
            "Not delivered: task `{}` has finished. Your message: {body}",
            self.name(t)
        );
        let to_name = self.party(to);
        match to {
            Party::Task(back) => {
                let id = self
                    .store
                    .add_message("fw", &to_name, &text, "queued")
                    .or_die();
                self.pending.push_back(Event::Send {
                    from: Party::Captain,
                    to: back,
                    msg: id,
                    now: false,
                });
            }
            Party::Captain | Party::You => {
                self.tell(&to_name, &text);
            }
        }
    }

    /// The running attempt's result: its outcome, why, and what decided it
    /// (a gate's output tail comes from its record). It takes the tokens off
    /// the pane row, and both commit with the event that follows it.
    fn result_row(
        &mut self,
        t: TaskId,
        outcome: &str,
        reason: &str,
        gate: Option<&GateRow>,
        detail: Detail,
    ) {
        self.store.hold().or_die();
        let name = self.name(t);
        // The attempt's tokens live on its pane row until a result takes them.
        let mut pane = self.panes.get(&(name.clone(), BUILD.into())).cloned();
        let (harness, model, secs, spent) = match &mut pane {
            Some(p) => (
                p.harness.clone(),
                p.model.clone(),
                now_ms().saturating_sub(p.started_ms) as f64 / 1000.0,
                std::mem::take(&mut p.spent),
            ),
            None => {
                let rung = self.cfg.rung(self.s.tasks[t as usize].tier);
                let none = Spent::default();
                (rung.harness_name().into(), rung.model.clone(), 0.0, none)
            }
        };
        let session = pane.as_ref().map(|p| p.session.clone());
        if let Some(p) = pane {
            self.put_pane(p);
        }
        let row = ResultRow {
            attempt: u32::from(self.s.tasks[t as usize].attempts) + 1,
            harness,
            model,
            effort: String::new(),
            tokens_in: spent.tokens_in,
            tokens_out: spent.tokens_out,
            outcome: outcome.into(),
            verify_cmd: self.s.specs[t as usize].verify.clone().unwrap_or_default(),
            exit: gate.and_then(|g| g.exit),
            head: gate.map(|g| g.sha.clone()).unwrap_or_default(),
            main: gate.map(|g| g.base.clone()).unwrap_or_default(),
            secs,
            reason: reason.into(),
            tail: gate.map_or(detail.tail, |g| g.tail.clone()),
            changed: detail.changed,
            log: detail.log,
            group: None,
            calls: spent.calls(),
            task: name,
        };
        let id = self.store.add_result(&row).or_die();
        self.decided(session, id);
    }

    /// A session's turn decided result row `id`.
    fn decided(&mut self, session: Option<String>, id: i64) {
        if let Some(session) = session {
            self.turns.entry(session).or_default().row = Some(id);
        }
    }

    /// The running attempt's last result row is green.
    fn attempt_green(&self, t: TaskId) -> bool {
        let (name, attempt) = (
            self.name(t),
            u32::from(self.s.tasks[t as usize].attempts) + 1,
        );
        self.store
            .results()
            .or_die()
            .into_iter()
            .rfind(|r| r.task == name && r.attempt == attempt)
            .is_some_and(|r| r.outcome == "green")
    }

    fn lane(&mut self, done: LaneDone) {
        match done {
            LaneDone::Opened {
                session,
                launch,
                pane,
            } => {
                if let Some(mut row) = self.row(&session).filter(|r| r.launch == launch) {
                    row.pane = Some(pane);
                    self.put_pane(row);
                }
            }
            LaneDone::LaunchFailed {
                session,
                launch,
                error,
            } => {
                let Some(mut row) = self.row(&session).filter(|r| r.launch == launch) else {
                    return;
                };
                row.exited = true;
                self.put_pane(row.clone());
                let text = format!("Launch of `{}` failed: {error}", row.task);
                self.tell(CAPTAIN, &text);
                if let (BUILD, Some(t)) = (row.role.as_str(), self.s.task_id(&row.task)) {
                    if self.live_builder(t) {
                        self.result_row(t, "launch failed", &error, None, Detail::default());
                        self.pending.push_back(Event::TurnEmpty { task: t });
                    }
                    self.stopping.remove(&t);
                    self.pending.push_back(Event::ProcessExited { task: t });
                    self.drain();
                } else {
                    self.reviews.remove(&session);
                }
            }
            LaneDone::Gated {
                task,
                head,
                generation,
                outcome,
            } => {
                let name = self.name(task);
                // A result row for each outcome the reducer counts; a green
                // re-gate of an attempt already green adds none.
                let awaited = self.s.task(task).is_some_and(|x| {
                    x.phase == Phase::Gating && x.gate_for == Some(generation) && x.head == head
                });
                let counts = awaited && generation == self.s.generation;
                let regate = self.s.holder == Some(task) && self.attempt_green(task);
                let ev = match outcome {
                    GateOutcome::Conflict(files) => {
                        if awaited {
                            self.result_row(
                                task,
                                "conflict",
                                &files.join(", "),
                                None,
                                Detail::default(),
                            );
                        }
                        Event::RebaseConflict {
                            task,
                            main: generation,
                        }
                    }
                    GateOutcome::Ran(r) => {
                        let last = r.last_run();
                        let row = GateRow {
                            task: name,
                            head,
                            generation,
                            sha: r.head.clone(),
                            base: r.base.clone(),
                            pass: r.pass(),
                            reason: r
                                .reason
                                .as_ref()
                                .map(ToString::to_string)
                                .unwrap_or_default(),
                            exit: last.and_then(|l| l.exit),
                            secs: last.map_or(0.0, |l| l.duration.as_secs_f64()),
                            tail: last.map(|l| l.tail.clone()).unwrap_or_default(),
                        };
                        self.store.put_gate(&row).or_die();
                        if counts && !(row.pass && regate) {
                            let outcome = if row.pass { "green" } else { "red" };
                            let detail = Detail {
                                changed: r.changed.clone(),
                                log: written(self.gate_log(task)),
                                ..Detail::default()
                            };
                            self.result_row(task, outcome, &row.reason, Some(&row), detail);
                        }
                        Event::GateResult {
                            task,
                            head,
                            main: generation,
                            pass: row.pass,
                        }
                    }
                    GateOutcome::Error(e) => {
                        if counts {
                            let detail = Detail {
                                log: written(self.gate_log(task)),
                                ..Detail::default()
                            };
                            self.result_row(task, "gate error", &e, None, detail);
                        }
                        Event::GateResult {
                            task,
                            head,
                            main: generation,
                            pass: false,
                        }
                    }
                };
                self.post(ev);
            }
            LaneDone::Batched {
                upto,
                generation,
                outcome,
            } => match outcome {
                Ok(Proof {
                    pass,
                    culprit,
                    tail,
                }) => {
                    // The culprit's attempt ends red after all, on its own
                    // verify's output.
                    if let Some((c, light)) = culprit
                        .as_ref()
                        .filter(|_| self.s.batch == Some((upto, generation)))
                    {
                        let at = self.s.green + c % (upto - self.s.green);
                        let t = self.s.merged[at].task;
                        let reason = "the batch proof failed and your verify fails on fw/next";
                        let detail = Detail {
                            tail: light.clone(),
                            log: written(self.proof_log(generation)),
                            ..Detail::default()
                        };
                        self.result_row(t, "proof red", reason, None, detail);
                    }
                    self.proof_note = format!(
                        "Full output: {}\n\n```\n{tail}\n```",
                        self.proof_log(generation).display()
                    );
                    self.post(Event::BatchResult {
                        upto,
                        generation,
                        pass,
                        culprit: culprit.map(|(c, _)| c),
                    });
                }
                Err(e) => {
                    let text = format!("Batch proof could not run: {e}. `fw retry` runs it again.");
                    self.tell(CAPTAIN, &text);
                }
            },
            done @ (LaneDone::Tree { .. } | LaneDone::Ran { .. } | LaneDone::Checked { .. }) => {
                self.tree_lane(done);
            }
            LaneDone::Failed(e) => {
                eprintln!("fw: {e}");
                // The committer waits for that job's result: only a restart,
                // which probes main, settles it.
                if self.tree.is_some() && e.starts_with("tree ") {
                    let text = format!(
                        "The one tree failed: {e}. Restart the conductor (`fw stop`, then `fw serve`) to go on."
                    );
                    self.tell(CAPTAIN, &text);
                }
            }
        }
    }

    fn row(&self, session: &str) -> Option<Pane> {
        self.panes.values().find(|p| p.session == session).cloned()
    }

    fn role(&self, session: &str) -> Option<Role> {
        if session == CAPTAIN {
            return Some(Role::Captain);
        }
        let p = self.row(session)?;
        let t = self.s.task_id(&p.task)?;
        Some(if p.role == BUILD {
            Role::Build(t)
        } else {
            Role::Review(t)
        })
    }

    fn request(&mut self, req: Request) -> Response {
        match req {
            Request::Brief { session } => match self.role(&session) {
                Some(Role::Build(t)) if self.tree.is_some() => {
                    Response::ok(json!(self.tree_brief(t).render()))
                }
                Some(Role::Build(t)) => {
                    Response::ok(json!(self.brief(t, self.freeze_first(t)).render()))
                }
                Some(Role::Review(t)) => {
                    let wt = self.slot_of(t).map(|n| self.worktree(n).join(REVIEW_PATH));
                    let text = wt.and_then(|p| std::fs::read_to_string(p).ok());
                    Response::ok(json!(text.unwrap_or_default()))
                }
                _ => Response::err(format!("no task session `{session}`")),
            },
            Request::Done { .. } if self.tree.is_some() => {
                Response::err("in tree mode your work ends when it lands: send it with `fw try`")
            }
            Request::Done { session, result } => self.done(&session, result),
            Request::Need {
                session,
                kind,
                contract,
                text,
            } => self.need(&session, &kind, contract.as_deref(), &text),
            Request::Freeze { session, contract } => {
                let Some(Role::Build(t)) = self.role(&session) else {
                    return Response::err("fw freeze runs in a build session");
                };
                let Some(c) = self.s.contract_id(&contract) else {
                    return Response::err(format!("unknown contract `{contract}`"));
                };
                let head = self.head_of(t);
                self.post(Event::Frozen {
                    task: t,
                    contract: c,
                    head,
                });
                let ok = self.s.frozen.contains_key(&c);
                if ok {
                    Response::ok(json!({"frozen": contract}))
                } else {
                    Response::err(format!("`{contract}` is not yours to freeze now"))
                }
            }
            Request::Send {
                session,
                to,
                text,
                now,
                seen,
            } => {
                let target = self.s.task_id(&to).map(Target::Task);
                match self.stale(target, seen) {
                    Some(refused) => refused,
                    None => self.send(session.as_deref(), &to, &text, now),
                }
            }
            Request::Inbox { session } => self.inbox(session.as_deref()),
            Request::Amend {
                session,
                task,
                verify,
                touches,
                budget,
                seen,
            } => {
                let target = self.s.task_id(&task).map(Target::Task);
                match self.stale(target, seen) {
                    Some(refused) => refused,
                    None => self.amend(session.as_deref(), &task, verify, touches, budget),
                }
            }
            Request::Hook {
                session,
                event,
                arg,
                payload,
            } => {
                let mut args = vec![event];
                args.extend(arg);
                match HookCall::parse(&args, &payload.to_string()) {
                    Ok(call) => Response::ok(self.hook(&session, &call).to_json()),
                    Err(e) => Response::err(e),
                }
            }
            Request::Exec {
                session,
                launch,
                report,
            } => {
                self.exec_report(&session, launch, report);
                Response::ok(Value::Null)
            }
            Request::Plan { text, goals } if self.tree.is_some() => self.tree_plan(&text, goals),
            Request::Plan { text, goals } => self.plan(&text, goals),
            Request::Try { .. } | Request::Run { .. } => {
                Response::err("`fw try` and `fw run` answer later")
            }
            Request::Status => Response::ok(self.status()),
            Request::Pause { task } | Request::Resume { task }
                if self.s.task_id(&task).is_none() =>
            {
                Response::err(format!("unknown task `{task}`"))
            }
            Request::Pause { task } => {
                let t = self.s.task_id(&task).expect("checked");
                self.post(Event::Pause { task: t });
                Response::ok(Value::Null)
            }
            Request::Resume { task } => {
                let t = self.s.task_id(&task).expect("checked");
                self.post(Event::Resume { task: t });
                Response::ok(Value::Null)
            }
            Request::Retry { seen } => {
                if let Some(refused) = self.stale(Some(Target::Run), seen) {
                    return refused;
                }
                let running = (0..self.s.tasks.len() as TaskId)
                    .filter(|t| self.s.tasks[*t as usize].live)
                    .collect();
                self.post(Event::Retry { running });
                if self.tree.is_some() {
                    self.tree_retry();
                }
                Response::ok(Value::Null)
            }
            Request::Focus { task } => {
                let pane = self
                    .panes
                    .get(&(task.clone(), BUILD.into()))
                    .and_then(|p| p.pane.clone());
                match pane.map(|p| self.backend.focus(&p)) {
                    Some(Ok(())) => Response::ok(Value::Null),
                    Some(Err(e)) => Response::err(e.to_string()),
                    None => Response::err(format!("task `{task}` has no pane")),
                }
            }
            Request::Clock { advance_ms } => {
                self.skew_ms += advance_ms;
                self.post(Event::Tick {
                    now_ms: self.clock(),
                });
                Response::ok(Value::Null)
            }
            Request::Stop => {
                self.stopped = true;
                Response::ok(Value::Null)
            }
        }
    }

    /// The refusal of a command that read the log up to `seen` when its
    /// target changed after that (or `seen` is past the log's end); it
    /// names the current sequence. No `seen`, or no target (a message to the
    /// captain or you), checks only that `seen` was ever written.
    fn stale(&self, target: Option<Target>, seen: Option<u64>) -> Option<Response> {
        let seen = seen?;
        let now = self.store.seq().or_die();
        if seen > now {
            return Some(Response::err(format!(
                "--seen {seen} is past the log, which ends at seq {now}"
            )));
        }
        let what = match target? {
            Target::Task(t) => format!("task `{}`", self.name(t)),
            Target::Run => "the waiting gates, reviews and proof".to_string(),
        };
        let at = self.changed.get(&target?).copied().unwrap_or(0);
        (at > seen).then(|| {
            Response::err(format!(
                "refused: {what} changed at seq {at}, after the seq you saw ({seen}); the log is \
                 at seq {now}. Read what changed (`fw events --from {}`), then decide again \
                 with --seen {now}.",
                seen + 1
            ))
        })
    }

    /// The handle of the HEAD in a task's slot.
    fn head_of(&self, t: TaskId) -> Head {
        let sha = self
            .slot_of(t)
            .and_then(|n| fw_git::rev(&self.worktree(n), "HEAD").ok())
            .unwrap_or_default();
        self.store.head(&sha).or_die()
    }

    /// What a build session spent waits on its pane row for the next result
    /// row. A harness reports it when a turn ends, which can be after the
    /// call that decided a result (`fw done`'s gate, `fw try`'s landing): it
    /// then goes onto the row that turn decided.
    fn add_spent(&mut self, t: TaskId, session: &str, v: &Value) {
        let s = spent(v);
        if s.is_empty() {
            return;
        }
        if let Some(id) = self.turns.get_mut(session).and_then(|x| x.row.take()) {
            self.store.add_to_result(id, s).or_die();
        } else if let Some(mut p) = self.panes.get(&(self.name(t), BUILD.into())).cloned() {
            p.spent.add(s);
            self.put_pane(p);
        }
    }

    fn settle(&mut self, session: &str) {
        self.turns.entry(session.to_string()).or_default().settled = true;
    }

    fn done(&mut self, session: &str, result: Value) -> Response {
        match self.role(session) {
            Some(Role::Build(t)) => {
                // The tokens commit with TurnDone: a done retried after a
                // kill between the two counts them once.
                self.store.hold().or_die();
                self.add_spent(t, session, &result);
                let head = self.head_of(t);
                self.settle(session);
                if self.live_builder(t) {
                    self.end_after_turn(t);
                }
                self.post(Event::TurnDone {
                    task: t,
                    head,
                    returns: Some(result),
                });
                Response::ok(json!({"head": self.store.sha(head).or_die()}))
            }
            Some(Role::Review(t)) => {
                let Some((task, head)) = self.reviews.remove(session) else {
                    return Response::err("this review is no longer awaited");
                };
                let Some(approve) = result["approve"].as_bool() else {
                    self.reviews.insert(session.to_string(), (task, head));
                    return Response::err("a verdict needs \"approve\": true or false");
                };
                let agenda = result["agenda"].as_str().unwrap_or("");
                let reviewer = format!("reviewer of {}", self.name(t));
                let msg = self
                    .store
                    .add_message(&reviewer, &self.name(t), agenda, "note")
                    .or_die();
                self.settle(session);
                // A verdict ends the reviewer's session.
                if let Some(p) = self.row(session) {
                    self.lanes.proc(ProcJob::Stop {
                        pgid: p.pid,
                        pane: p.pane,
                    });
                }
                self.post(Event::ReviewResult {
                    task,
                    head,
                    approve,
                    agenda: msg,
                });
                Response::ok(Value::Null)
            }
            _ => Response::err(format!("no task session `{session}`")),
        }
    }

    fn need(&mut self, session: &str, kind: &str, contract: Option<&str>, text: &str) -> Response {
        let Some(Role::Build(t)) = self.role(session) else {
            return Response::err("fw need runs in a build session");
        };
        let kind = match kind {
            "decision" => {
                let Some(c) = contract.and_then(|c| self.s.contract_id(c)) else {
                    return Response::err(
                        "fw need decision <contract> \"<question>\": unknown contract",
                    );
                };
                NeedKind::Decision(c)
            }
            // The reducer routes help to the captain; a review ask goes the same way.
            "help" | "review" => NeedKind::Help,
            other => return Response::err(format!("unknown need `{other}`")),
        };
        let msg = self
            .store
            .add_message(&self.name(t), "need", text, "note")
            .or_die();
        self.settle(session);
        // The need's rungs count from now, not from the last tick.
        self.post(Event::Tick {
            now_ms: self.clock(),
        });
        self.post(Event::Need { task: t, kind, msg });
        Response::ok(json!({"msg": msg}))
    }

    fn send(&mut self, session: Option<&str>, to: &str, text: &str, now: bool) -> Response {
        let from = match session.and_then(|s| self.role(s)) {
            Some(Role::Build(t)) => Party::Task(t),
            Some(Role::Review(_) | Role::Captain) => Party::Captain,
            None if session.is_some() => {
                return Response::err(format!("unknown session `{}`", session.unwrap_or("")));
            }
            None => Party::You,
        };
        let from_name = self.party(from);
        if to == CAPTAIN || to == YOU {
            let id = self.store.add_message(&from_name, to, text, "new").or_die();
            return Response::ok(json!({"msg": id}));
        }
        let Some(t) = self.s.task_id(to) else {
            return Response::err(format!("unknown task `{to}`"));
        };
        let id = self
            .store
            .add_message(&from_name, to, text, "queued")
            .or_die();
        self.post(Event::Send {
            from,
            to: t,
            msg: id,
            now,
        });
        Response::ok(json!({"msg": id}))
    }

    /// `fw amend`: refused, changing nothing, unless the whole plan with the
    /// change passes the checker and a widened claim overlaps no active task.
    fn amend(
        &mut self,
        session: Option<&str>,
        task: &str,
        verify: Option<String>,
        touches: Option<Vec<String>>,
        budget: Option<u8>,
    ) -> Response {
        let from = match session.map(|s| self.role(s)) {
            None => Party::You,
            Some(Some(Role::Captain)) => Party::Captain,
            Some(_) => return Response::err("fw amend is the captain's or yours"),
        };
        let Some(t) = self.s.task_id(task) else {
            return Response::err(format!("unknown task `{task}`"));
        };
        if verify.is_none() && touches.is_none() && budget.is_none() {
            return Response::err("fw amend needs --verify, --touches or --budget");
        }
        let mut lines = Vec::new();
        if let Some(v) = &verify {
            lines.push(format!("- verify: `{v}`"));
        }
        if let Some(g) = &touches {
            lines.push(format!("- touches: {}", g.join(", ")));
        }
        if let Some(b) = budget {
            lines.push(format!("- budget: {b} attempts"));
        }
        let change = Amendment {
            verify,
            touches: touches.map(|g| {
                let paths = self.claim(&g);
                (g, paths)
            }),
            budget,
        };
        if let Some(e) = self.s.amend_refused(t, &change) {
            return Response::err(format!("amend refused: {e}"));
        }
        let from_name = self.party(from);
        let who = if from == Party::Captain {
            "The captain"
        } else {
            "Your operator"
        };
        let text = format!(
            "{who} amended your task; from your next gate on:\n{}",
            lines.join("\n")
        );
        let msg = self
            .store
            .add_message(&from_name, task, &text, "queued")
            .or_die();
        self.post(Event::Amend {
            task: t,
            change,
            from,
            msg,
        });
        self.refresh_brief(t);
        Response::ok(json!({"amended": task, "msg": msg}))
    }

    /// Rewrite the brief in a task's slot from its spec as it is now,
    /// keeping the notes its launch appended.
    fn refresh_brief(&self, t: TaskId) {
        let Some(slot) = self.slot_of(t) else { return };
        let path = self.worktree(slot).join(BRIEF_PATH);
        let Ok(old) = std::fs::read_to_string(&path) else {
            return;
        };
        let text = with_notes(&self.brief(t, self.freeze_first(t)).render(), &old);
        if let Err(e) = std::fs::write(&path, text) {
            eprintln!("fw: {}: {e}", path.display());
        }
    }

    /// The task gives a contract not frozen yet: its brief says freeze first.
    fn freeze_first(&self, t: TaskId) -> bool {
        self.s.tasks[t as usize]
            .gives
            .iter()
            .any(|c| !self.s.frozen.contains_key(c))
    }

    /// The claim of `touches` globs: tracked files they match on main, plus
    /// each plain path as written (a file the task will add).
    fn claim(&self, touches: &[String]) -> BTreeSet<String> {
        let globs: Vec<&str> = touches.iter().map(String::as_str).collect();
        let mut paths = fw_git::gate::expand_globs(self.repo(), &globs).unwrap_or_default();
        paths.extend(
            touches
                .iter()
                .filter(|g| !g.contains(['*', '?', '[']))
                .cloned(),
        );
        paths
    }

    fn inbox(&mut self, session: Option<&str>) -> Response {
        let (to, states, mark) = match session.and_then(|s| self.role(s)) {
            Some(Role::Build(t)) => (self.name(t), vec!["deliver", "delivered"], "delivered"),
            Some(Role::Captain) => (CAPTAIN.to_string(), vec!["new"], "read"),
            Some(Role::Review(_)) => return Response::ok(json!([])),
            None => (YOU.to_string(), vec!["new"], "read"),
        };
        let msgs = self.store.messages_to(&to, &states).or_die();
        for m in &msgs {
            self.store.set_message_state(m.id, mark).or_die();
        }
        Response::ok(json!(msgs))
    }

    fn hook(&mut self, session: &str, call: &HookCall) -> Decision {
        self.note_own_session(session, call);
        if call.event == HookEvent::ToolEnd {
            // Recorded for now; shared facts and steering answer here later.
            if let Some(row) = self.row(session) {
                let p = &call.payload;
                let tool = p["tool_name"].as_str().or(p["toolName"].as_str());
                let note = Note::ToolEnd {
                    task: row.task,
                    session: session.to_string(),
                    tool: tool.map(str::to_string),
                };
                self.store.note(&note).or_die();
            }
            return Decision::Allow;
        }
        match self.role(session) {
            Some(Role::Build(t)) => {
                // The tokens commit with what the hook writes (a delivery, a
                // result row and its event), so a hook retried after a kill
                // counts them once.
                self.store.hold().or_die();
                self.add_spent(t, session, &call.payload);
                let d = match call.event {
                    HookEvent::TurnEnd => self.turn_end(session, t),
                    HookEvent::Failure => {
                        let rung = self.cfg.rung(self.s.tasks[t as usize].tier);
                        let h = harness(&self.cfg, rung, &self.name(t), &self.fw_bin);
                        if let Some(kind @ (Failure::RateLimit | Failure::Billing)) =
                            h.classify_failure(None, Some(call))
                            && self.live_builder(t)
                        {
                            let reset_at = call.payload["reset_at"]
                                .as_u64()
                                .unwrap_or(now_ms() + self.cfg.cap_wait * 1000);
                            self.capped.insert(t, reset_at);
                            self.result_row(
                                t,
                                "capped",
                                &format!("{kind:?}"),
                                None,
                                Detail::default(),
                            );
                            self.post(Event::Capped { task: t, reset_at });
                        }
                        // The failed turn is over.
                        self.turn_ended(t);
                        Decision::Allow
                    }
                    _ => Decision::Allow,
                };
                self.store.release().or_die();
                d
            }
            Some(Role::Review(_)) if call.event == HookEvent::TurnEnd => {
                let turn = self.turns.entry(session.to_string()).or_default();
                let d = Decision::decide(turn.blocks, turn.settled, &[]);
                turn.blocks += 1;
                d
            }
            Some(Role::Captain) if call.event == HookEvent::TurnEnd => {
                let fresh: Vec<MsgId> = self
                    .store
                    .messages_to(CAPTAIN, &["new"])
                    .or_die()
                    .into_iter()
                    .map(|m| m.id)
                    .filter(|id| *id > self.pointed)
                    .collect();
                match fresh.last() {
                    Some(last) => {
                        self.pointed = *last;
                        Decision::Block {
                            reason: format!("{} new notices: run fw inbox", fresh.len()),
                        }
                    }
                    None => Decision::Allow,
                }
            }
            _ => Decision::Allow,
        }
    }

    /// Record the harness's own session id once its hooks report it (or
    /// report a new one): a resume of that session passes it back.
    fn note_own_session(&mut self, session: &str, call: &HookCall) {
        let Some(mut row) = self.row(session) else {
            return;
        };
        let Ok(rung) = format!("{}:{}", row.harness, row.model).parse::<Rung>() else {
            return;
        };
        let own = harness(&self.cfg, &rung, &row.task, &self.fw_bin).own_session(call);
        if own.is_some() && own != row.native {
            row.native = own;
            self.put_pane(row);
        }
    }

    /// A build session's turn end: hand over messages (the session goes on),
    /// let a settled turn end, else nudge up to three times, then the empty
    /// turn costs an attempt.
    fn turn_end(&mut self, session: &str, t: TaskId) -> Decision {
        // Tree mode: a session whose work landed (or blocked) is over.
        if self.tree.is_some() && self.s.tasks[t as usize].phase.finished() {
            self.turns.insert(session.to_string(), Turn::default());
            self.turn_ended(t);
            return Decision::Allow;
        }
        if let Some(reason) = self.tree.is_some().then(|| self.tree_checking(t)).flatten() {
            return Decision::Block { reason };
        }
        let nudge = if self.tree.is_some() {
            fw_proc::hook::TREE_NUDGE
        } else {
            fw_proc::hook::NUDGE
        };
        for first in [true, false] {
            let name = self.name(t);
            let queued = self.store.messages_to(&name, &["deliver"]).or_die();
            if !queued.is_empty() {
                let bodies: Vec<String> = queued
                    .iter()
                    .map(|m| format!("from {}: {}", m.from, m.body))
                    .collect();
                for m in &queued {
                    self.store.set_message_state(m.id, "delivered").or_die();
                }
                self.turns.insert(session.to_string(), Turn::default());
                return Decision::decide_with(nudge, 0, false, &bodies);
            }
            if self.turns.get(session).is_some_and(|x| x.settled) {
                self.turns.insert(session.to_string(), Turn::default());
                self.turn_ended(t);
                return Decision::Allow;
            }
            // Messages waiting in the reducer's inbox: this boundary hands them over.
            if first && !self.s.tasks[t as usize].inbox.is_empty() && self.live_builder(t) {
                self.post(Event::TurnEmpty { task: t });
            } else {
                break;
            }
        }
        let turn = self.turns.entry(session.to_string()).or_default();
        let d = Decision::decide_with(nudge, turn.blocks, false, &[]);
        turn.blocks += 1;
        if d == Decision::Stuck && self.live_builder(t) {
            let without = if self.tree.is_some() {
                "landing"
            } else {
                "fw done"
            };
            self.result_row(
                t,
                "no result",
                &format!("the turn ended three times without {without}"),
                None,
                Detail::default(),
            );
            self.post(Event::TurnEmpty { task: t });
        }
        d
    }

    fn exec_report(&mut self, session: &str, launch: u64, report: ExecReport) {
        let Some(mut row) = self.row(session) else {
            return;
        };
        if row.launch != launch || row.exited {
            // A process from an older launch, or one already counted ended:
            // never two at once.
            if let ExecReport::Started { pid } = report {
                self.lanes.proc(ProcJob::Stop {
                    pgid: Some(pid),
                    pane: None,
                });
            }
            return;
        }
        match report {
            ExecReport::Started { pid } => {
                row.pid = Some(pid);
                self.put_pane(row);
            }
            ExecReport::Exited { code, signal } => {
                row.exited = true;
                self.put_pane(row.clone());
                let Some(t) = self.s.task_id(&row.task) else {
                    return;
                };
                if row.role == REVIEW {
                    if self.reviews.remove(session).is_some() {
                        let text = format!(
                            "The review of `{}` ended without a verdict; `fw retry` runs it again.",
                            row.task
                        );
                        self.tell(CAPTAIN, &text);
                    }
                    return;
                }
                // An end held for the turn's end was asked for too.
                let held = self.ending.remove(&t).is_some_and(|(_, due)| due);
                if !self.stopping.remove(&t) && !held && self.live_builder(t) {
                    let why = format!("exit {code:?} signal {signal:?}");
                    self.result_row(t, "exited", &why, None, Detail::default());
                    self.pending.push_back(Event::TurnEmpty { task: t });
                }
                self.pending.push_back(Event::ProcessExited { task: t });
                self.drain();
            }
        }
    }

    fn plan(&mut self, text: &str, goals: BTreeMap<String, String>) -> Response {
        let mut plan = match weave::parse(text) {
            Ok(p) => p,
            Err(e) => return Response::err(e.to_string()),
        };
        for t in &mut plan.tasks {
            if t.verify.is_none() {
                t.verify.clone_from(&self.cfg.verify);
            }
            t.paths = self.claim(&t.touches);
        }
        let whole = weave::Plan {
            tasks: self.s.specs.iter().chain(&plan.tasks).cloned().collect(),
            ..weave::Plan::default()
        };
        if let Err(e) = weave::check(&whole) {
            return Response::err(e.to_string());
        }
        self.store.add_plan(text, &json!(goals)).or_die();
        let ids: Vec<String> = plan.tasks.iter().map(|t| t.id.clone()).collect();
        self.goals.extend(goals);
        self.post(Event::PlanAdded { tasks: plan.tasks });
        Response::ok(json!({ "added": ids }))
    }

    pub fn status(&self) -> Value {
        let mut spent: BTreeMap<String, Spent> = BTreeMap::new();
        for r in self.store.results().or_die() {
            spent.entry(r.task).or_default().add(Spent {
                tokens_in: r.tokens_in,
                tokens_out: r.tokens_out,
                calls: r.calls.unwrap_or(0),
            });
        }
        let tasks: Vec<Value> = self
            .s
            .tasks
            .iter()
            .enumerate()
            .map(|(i, x)| {
                let t = i as TaskId;
                let name = self.name(t);
                let row = self.panes.get(&(name.clone(), BUILD.into()));
                let rung = self.cfg.rung(x.tier);
                json!({
                    "id": name.clone(),
                    "phase": format!("{:?}", x.phase),
                    "slot": self.slot_of(t),
                    "harness": rung.harness_name(),
                    "model": rung.model,
                    "tier": x.tier,
                    "attempts": x.attempts,
                    "live": x.live,
                    "paused": x.paused,
                    "parked": x.parked.is_some(),
                    "session": row.map(|r| r.session.clone()),
                    "launches": row.map_or(0, |r| r.launch),
                    "tokens_in": spent.get(&name).map_or(0, |s| s.tokens_in),
                    "tokens_out": spent.get(&name).map_or(0, |s| s.tokens_out),
                    "calls": spent.get(&name).map_or(0, |s| s.calls),
                    "pid": row.and_then(|r| r.pid),
                })
            })
            .collect();
        let now = self.clock();
        let needs: Vec<Value> = self
            .s
            .needs
            .iter()
            .map(|(n, need)| {
                let q = self.store.message(need.msg).or_die().map(|m| m.body);
                // owner -> captain -> you, one rung up every 10 minutes.
                let (rung, next) = match need.to {
                    Party::Task(_) => ("owner", Some(CAPTAIN)),
                    Party::Captain => ("captain", Some(YOU)),
                    Party::You => ("you", None),
                };
                let moves_at = next.map(|_| need.since + fw_core::conductor::NEED_RUNG_MS);
                json!({
                    "need": n,
                    "from": self.name(need.from),
                    "to": self.party(need.to),
                    "question": q,
                    "rung": rung,
                    "next": next,
                    "moves_at_ms": moves_at,
                    "moves_in_s": moves_at.map(|at| at.saturating_sub(now) / 1000),
                })
            })
            .collect();
        let unread = |to: &str| self.store.messages_to(to, &["new"]).or_die().len();
        let mut tasks = tasks;
        if let Some(run) = &self.tree {
            run.annotate(&mut tasks);
        }
        json!({
            "mode": if self.tree.is_some() { "tree" } else { "slots" },
            "tree": self.tree.as_ref().map(onetree::TreeRun::status),
            "tasks": tasks,
            "needs": needs,
            "seq": self.store.seq().or_die(),
            "generation": self.s.generation,
            "merged": self.s.merged.len(),
            "green": self.s.green,
            "main": self.git_rev("main"),
            "next": self.git_rev(fw_git::NEXT),
            "finished": self.s.finished(),
            "inbox": { CAPTAIN: unread(CAPTAIN), YOU: unread(YOU) },
        })
    }
}

/// What decided an attempt's result, beyond its outcome and reason.
#[derive(Default)]
struct Detail {
    tail: String,
    changed: Vec<String>,
    /// The file holding the whole output, when one was written.
    log: String,
}

/// `path` as text when the file exists, else empty.
fn written(path: PathBuf) -> String {
    if path.exists() {
        path.display().to_string()
    } else {
        String::new()
    }
}

/// Why the last attempt came back, for its resume notes: empty unless the
/// result was a failure (a pass or a usage cap needs no note).
fn failure_note(r: &ResultRow) -> String {
    let next = fw_git::NEXT;
    let head = match r.outcome.as_str() {
        "green" | "capped" => return String::new(),
        "conflict" => {
            return format!(
                "Rebasing onto {next} conflicted on: {}. Rebase your commits onto {next} and resolve.\n",
                r.reason
            );
        }
        "red" => format!("Your last gate was red: {}.", r.reason),
        "gate error" => format!("Your last gate could not run: {}.", r.reason),
        "proof red" => format!("Your merge was rolled back out of {next}: {}.", r.reason),
        "exited" => format!("Your session exited before `fw done` ({}).", r.reason),
        "no result" => format!("Your last attempt failed: {}.", r.reason),
        "launch failed" => format!("Your last launch failed: {}.", r.reason),
        other => format!("Your last attempt ended `{other}`: {}.", r.reason),
    };
    let mut out = format!("{head}\n");
    if !r.changed.is_empty() {
        out.push_str(&format!(
            "Your verify changed {}; the gate put them back to your commit.\n",
            r.changed.join(", ")
        ));
    }
    if !r.log.is_empty() {
        out.push_str(&format!("Full output: {}\n", r.log));
    }
    if !r.tail.is_empty() {
        out.push_str(&format!("\n```\n{}\n```\n", r.tail));
    }
    out
}

/// How often the clock reaches the reducer (need rungs, stalls) and dead
/// headless children are reaped, at the latest.
/// `rendered` with the notes a launch appended to the brief `old`.
fn with_notes(rendered: &str, old: &str) -> String {
    let notes = [LEFT_OFF, MESSAGES]
        .iter()
        .filter_map(|h| old.find(h))
        .min()
        .map_or("", |i| &old[i..]);
    format!("{rendered}{notes}")
}

const TICK: std::time::Duration = std::time::Duration::from_secs(15);

/// Run the conductor until `fw stop`. Every fatal error and panic is written
/// to stderr and the conductor's log before the process exits.
pub fn run(cfg: Config) -> Result<(), String> {
    crate::fatal::install(&cfg.state);
    if let Err(e) = serve(cfg) {
        crate::fatal::exit(1, &format!("the conductor stops: {e}"));
    }
    Ok(())
}

/// Bind the socket, open the store, slots and queue, start the lanes,
/// replay and adopt, then serve until `fw stop`.
fn serve(cfg: Config) -> Result<(), String> {
    use std::sync::mpsc;
    use std::thread;
    use std::time::Instant;

    crate::ops::slots_resolve(&cfg)?;
    let fw_bin = std::env::current_exe().map_err(|e| e.to_string())?;
    std::fs::create_dir_all(&cfg.state).map_err(|e| e.to_string())?;
    let sock = cfg.state.join(crate::proto::SOCKET);
    let listener = crate::proto::bind(&sock)?;
    let store = Store::open(&cfg.state.join("fw.db")).map_err(|e| e.to_string())?;
    let repos: Vec<fw_git::slots::Repo> = cfg
        .repos
        .iter()
        .map(|r| fw_git::slots::Repo {
            name: r.name.clone(),
            path: r.path.clone(),
        })
        .collect();
    let (tx, rx) = mpsc::channel::<Msg>();
    let (lane_tx, lane_rx) = mpsc::channel();
    let work = if cfg.tree() {
        crate::lanes::Work::Tree(onetree::lane(&cfg, &repos, lane_tx.clone())?)
    } else {
        crate::lanes::Work::Slots {
            queue: fw_git::queue::Queue::open(&repos, &cfg.state, cfg.push.clone())
                .map_err(|e| e.to_string())?,
            build_cap: cfg.build_cap_gb,
        }
    };
    let pool = Arc::new(
        Pool::open(&cfg.state, repos, usize::from(cfg.worktrees())).map_err(|e| e.to_string())?,
    );
    let backend: Backend = match cfg.pane {
        PaneKind::Tmux => Arc::new(fw_proc::pane::Tmux::for_state_dir(&cfg.state)),
        PaneKind::Rex => Arc::new(fw_proc::pane::Rex::for_state_dir(&cfg.state)),
        PaneKind::Headless => Arc::new(fw_proc::pane::Headless::new(cfg.state.join("logs"))),
    };
    let lanes = crate::lanes::RealLanes::start(
        pool.clone(),
        work,
        backend.clone(),
        fw_bin.clone(),
        lane_tx,
    );
    let (req_tx, req_rx) = mpsc::channel();
    thread::spawn(move || crate::proto::serve(listener, req_tx));
    {
        let tx = tx.clone();
        thread::spawn(move || {
            for d in lane_rx {
                if tx.send(Msg::Lane(d)).is_err() {
                    return;
                }
            }
        });
    }
    {
        let tx = tx.clone();
        thread::spawn(move || {
            for (r, a) in req_rx {
                if tx.send(Msg::Req(r, a)).is_err() {
                    return;
                }
            }
        });
    }
    drop(tx);
    let mut c = Conductor::new(cfg, store, Box::new(lanes), backend, pool, fw_bin);
    c.start();
    let mut tick_at = Instant::now() + TICK;
    while !c.stopped() {
        let now = Instant::now();
        // Tick on the clock, or sooner when a capped crew's reset comes.
        if let Some(cap) = c.cap_wake() {
            tick_at = tick_at.min(now + cap);
        }
        match rx.recv_timeout(tick_at.saturating_duration_since(now)) {
            Ok(msg) => c.handle(msg),
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                return Err("its socket and lanes all stopped".into());
            }
        }
        if Instant::now() >= tick_at {
            tick_at = Instant::now() + TICK;
            c.handle(Msg::Tick);
        }
    }
    let _ = std::fs::remove_file(sock);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proto::{Pending, call};
    use std::process::Command;
    use std::sync::Mutex;
    use std::sync::mpsc;
    use std::time::Duration;

    enum Job {
        Proc(ProcJob),
        Gate(GateJob),
        Merge(MergeJob),
    }

    #[derive(Clone, Default)]
    struct Fake(Arc<Mutex<Vec<Job>>>);

    impl Lanes for Fake {
        fn proc(&self, job: ProcJob) {
            self.0.lock().unwrap().push(Job::Proc(job));
        }
        fn gate(&self, job: GateJob) {
            self.0.lock().unwrap().push(Job::Gate(job));
        }
        fn merge(&self, job: MergeJob) {
            self.0.lock().unwrap().push(Job::Merge(job));
        }
        fn tree(&self, _: crate::treelane::TreeJob) {}
    }

    impl Fake {
        fn take(&self) -> Vec<Job> {
            std::mem::take(&mut self.0.lock().unwrap())
        }
    }

    fn git(dir: &Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {out:?}");
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    /// A repo with one commit on main, fw.toml with 2 headless slots.
    fn setup(dir: &Path) -> (Config, Arc<Pool>) {
        let repo = dir.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        git(&repo, &["init", "-q", "-b", "main"]);
        git(&repo, &["config", "user.name", "t"]);
        git(&repo, &["config", "user.email", "t@t"]);
        std::fs::write(repo.join("README"), "x\n").unwrap();
        git(&repo, &["add", "README"]);
        git(&repo, &["commit", "-qm", "init"]);
        let toml = dir.join(crate::config::FILE);
        std::fs::write(
            &toml,
            "slots = 2\npane = \"headless\"\nverify = \"true\"\n[[repo]]\nname = \"app\"\npath = \"repo\"\n\
             [roles]\nbuild = [\"stub:{task}.json\"]\n",
        )
        .unwrap();
        let cfg = Config::load(&toml).unwrap();
        let repos = vec![fw_git::slots::Repo {
            name: "app".into(),
            path: cfg.repos[0].path.clone(),
        }];
        let pool = Arc::new(Pool::open(&cfg.state, repos, cfg.worktrees().into()).unwrap());
        (cfg, pool)
    }

    fn conductor(dir: &Path, fake: &Fake) -> Conductor {
        let (cfg, pool) = setup(dir);
        let store = Store::open(&dir.join("fw.db")).unwrap();
        let backend: Backend = Arc::new(fw_proc::pane::Headless::new(dir.join("logs")));
        Conductor::new(
            cfg,
            store,
            Box::new(fake.clone()),
            backend,
            pool,
            "/fw".into(),
        )
    }

    const PLAN: &str = "plan t\nstage 1\n  task a touches a.txt review never\n  task b touches b.txt review never\n";

    /// The conductor over the state `conductor` left in `dir` (a restart).
    fn reopen(dir: &Path, fake: &Fake) -> Conductor {
        let cfg = Config::load(&dir.join(crate::config::FILE)).unwrap();
        let repos = vec![fw_git::slots::Repo {
            name: "app".into(),
            path: cfg.repos[0].path.clone(),
        }];
        let pool = Arc::new(Pool::open(&cfg.state, repos, cfg.worktrees().into()).unwrap());
        let store = Store::open(&dir.join("fw.db")).unwrap();
        let backend: Backend = Arc::new(fw_proc::pane::Headless::new(dir.join("logs")));
        Conductor::new(
            cfg,
            store,
            Box::new(fake.clone()),
            backend,
            pool,
            "/fw".into(),
        )
    }

    /// Every mailbox, rebuilt from the event log alone, is the index.
    fn assert_mail_replays(c: &Conductor) {
        let entries: Vec<crate::store::Entry> = c
            .store
            .entries()
            .unwrap()
            .into_iter()
            .map(|e| e.1)
            .collect();
        let index = c.store.messages().unwrap();
        assert!(!index.is_empty());
        assert_eq!(crate::store::mailboxes(&entries), index);
    }

    fn ok(c: &mut Conductor, req: Request) -> Value {
        let r = c.request(req);
        assert!(r.ok, "{r:?}");
        r.data
    }

    fn sessions(jobs: &[Job]) -> Vec<(String, usize, u64)> {
        jobs.iter()
            .filter_map(|j| match j {
                Job::Proc(ProcJob::Launch(l)) => Some((l.session.clone(), l.slot, l.launch)),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn effects_map_to_lane_jobs() {
        let dir = tempfile::tempdir().unwrap();
        let fake = Fake::default();
        let mut c = conductor(dir.path(), &fake);
        c.start();
        let main = c.git_rev("main");
        assert!(matches!(&fake.take()[..], [Job::Merge(MergeJob::Reset { to })] if *to == main));

        ok(
            &mut c,
            Request::Plan {
                text: PLAN.into(),
                goals: BTreeMap::new(),
            },
        );
        let jobs = fake.take();
        let launched = sessions(&jobs);
        assert_eq!(
            launched.iter().map(|l| (l.1, l.2)).collect::<Vec<_>>(),
            [(0, 1), (1, 1)]
        );
        let Job::Proc(ProcJob::Launch(a)) = &jobs[0] else {
            panic!()
        };
        assert_eq!(a.prepare, Some(("a".into(), main.clone())));
        assert_eq!(a.files[0].0, BRIEF_PATH);
        assert!(a.files[0].1.contains("# Task `a`"));
        assert_eq!(&a.argv[..3], ["/fw", "exec", "--task"]);
        assert!(a.argv.iter().any(|w| w == "stub-harness"));
        assert!(a.env.contains(&("FW_SESSION".into(), a.session.clone())));
        let (sa, sb) = (launched[0].0.clone(), launched[1].0.clone());

        // a starts, finishes: its gate runs, and its process ends once its
        // turn ends (which reports what the turn spent).
        for (s, pid) in [(&sa, 4_000_001), (&sb, 4_000_002)] {
            let report = ExecReport::Started { pid };
            ok(
                &mut c,
                Request::Exec {
                    session: s.clone(),
                    launch: 1,
                    report,
                },
            );
        }
        ok(
            &mut c,
            Request::Done {
                session: sa.clone(),
                result: json!({"summary": "a", "tokens_in": 7, "tokens_out": 3}),
            },
        );
        let jobs = fake.take();
        let [Job::Gate(g)] = &jobs[..] else {
            panic!("only the gate job")
        };
        // A pass must have run a test the work adds or changes, by default.
        assert!(g.require_new_test);
        let turn_end = Request::Hook {
            session: sa.clone(),
            event: "turn-end".into(),
            arg: None,
            payload: json!({"calls": 2}),
        };
        assert_eq!(ok(&mut c, turn_end), json!({}));
        assert!(matches!(
            fake.take()[..],
            [Job::Proc(ProcJob::Stop {
                pgid: Some(4_000_001),
                ..
            })]
        ));
        assert_eq!(
            (g.task, g.generation, g.slot, g.onto.as_str()),
            (0, 0, 0, main.as_str())
        );
        assert_eq!(g.touches, ["a.txt"]);

        // Green gate: merge into fw/next, then the batch proof.
        let gated = fw_git::gate::GateResult {
            head: "s1".into(),
            base: main.clone(),
            reason: None,
            runs: Vec::new(),
            changed: Vec::new(),
        };
        let head = g.head;
        c.lane(LaneDone::Gated {
            task: 0,
            head,
            generation: 0,
            outcome: GateOutcome::Ran(gated),
        });
        let jobs = fake.take();
        assert!(
            matches!(&jobs[0], Job::Merge(MergeJob::Advance { from, to }) if *from == main && to == "s1")
        );
        let Job::Merge(MergeJob::Prove {
            upto: 1, merged, ..
        }) = &jobs[1]
        else {
            panic!("proof")
        };
        assert_eq!(
            (merged[0].task.as_str(), merged[0].head.as_str()),
            ("a", "s1")
        );
        c.lane(LaneDone::Batched {
            upto: 1,
            generation: 1,
            outcome: Ok(Proof {
                pass: true,
                culprit: None,
                tail: String::new(),
            }),
        });
        assert_eq!(c.s.tasks[0].phase, Phase::Done);
        assert_eq!(c.store.next(1).unwrap().as_deref(), Some("s1"));

        // The asked-for exit is no failure; the result row has the tokens.
        let exited = ExecReport::Exited {
            code: Some(0),
            signal: None,
        };
        ok(
            &mut c,
            Request::Exec {
                session: sa.clone(),
                launch: 1,
                report: exited,
            },
        );
        let rows = c.store.results().unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(
            (
                rows[0].outcome.as_str(),
                rows[0].tokens_in,
                rows[0].tokens_out
            ),
            ("green", 7, 3)
        );
        assert_eq!(
            (rows[0].harness.as_str(), rows[0].head.as_str()),
            ("stub", "s1")
        );

        // A steer stops b's process and resumes the session with the message,
        // costing no attempt; a stale launch's start is stopped on sight.
        ok(
            &mut c,
            Request::Send {
                session: None,
                to: "b".into(),
                text: "use the log".into(),
                now: true,
                seen: None,
            },
        );
        assert!(matches!(
            fake.take()[..],
            [Job::Proc(ProcJob::Stop {
                pgid: Some(4_000_002),
                ..
            })]
        ));
        ok(
            &mut c,
            Request::Exec {
                session: sb.clone(),
                launch: 1,
                report: exited,
            },
        );
        let jobs = fake.take();
        let Job::Proc(ProcJob::Launch(b)) = &jobs[0] else {
            panic!("relaunch")
        };
        assert_eq!((b.session.as_str(), b.launch, b.slot), (sb.as_str(), 2, 1));
        assert_eq!(b.prepare, None);
        assert_eq!(b.files[0].0, RESUME_PATH);
        assert!(b.files[0].1.contains("use the log"));
        assert_eq!(c.s.tasks[1].attempts, 0);
        let report = ExecReport::Started { pid: 4_000_003 };
        ok(
            &mut c,
            Request::Exec {
                session: sb.clone(),
                launch: 1,
                report,
            },
        );
        assert!(matches!(
            fake.take()[..],
            [Job::Proc(ProcJob::Stop {
                pgid: Some(4_000_003),
                ..
            })]
        ));

        // A crash mid-turn costs an attempt and resumes one tier up (capped
        // at the ladder's top).
        let report = ExecReport::Started { pid: 4_000_004 };
        ok(
            &mut c,
            Request::Exec {
                session: sb.clone(),
                launch: 2,
                report,
            },
        );
        let crashed = ExecReport::Exited {
            code: Some(3),
            signal: None,
        };
        ok(
            &mut c,
            Request::Exec {
                session: sb.clone(),
                launch: 2,
                report: crashed,
            },
        );
        assert_eq!(c.s.tasks[1].attempts, 1);
        assert_eq!(sessions(&fake.take()).len(), 1);
        assert_eq!(c.store.results().unwrap().last().unwrap().outcome, "exited");
        assert_mail_replays(&c);
    }

    #[test]
    fn turn_end_hands_over_messages_then_nudges_then_fails() {
        let dir = tempfile::tempdir().unwrap();
        let fake = Fake::default();
        let mut c = conductor(dir.path(), &fake);
        c.start();
        ok(
            &mut c,
            Request::Plan {
                text: PLAN.into(),
                goals: BTreeMap::new(),
            },
        );
        let sa = sessions(&fake.take())[0].0.clone();
        let hook = |c: &mut Conductor| {
            let req = Request::Hook {
                session: sa.clone(),
                event: "turn-end".into(),
                arg: None,
                payload: json!({}),
            };
            ok(c, req)
        };
        let sb = c.panes[&("b".into(), BUILD.into())].session.clone();
        ok(
            &mut c,
            Request::Send {
                session: Some(sb),
                to: "a".into(),
                text: "ping".into(),
                now: false,
                seen: None,
            },
        );
        let reply = hook(&mut c);
        assert_eq!(reply["decision"], "block");
        assert!(reply["reason"].as_str().unwrap().contains("from b: ping"));
        for _ in 0..3 {
            assert_eq!(hook(&mut c)["decision"], "block");
        }
        assert_eq!(hook(&mut c), json!({}));
        assert_eq!(c.s.tasks[0].attempts, 1, "the empty turn cost an attempt");
        let inbox = ok(
            &mut c,
            Request::Inbox {
                session: Some(sa.clone()),
            },
        );
        assert_eq!(inbox[0]["body"], "ping");
        assert_mail_replays(&c);
    }

    #[test]
    fn a_usage_cap_costs_no_attempt_and_waits_to_relaunch() {
        let dir = tempfile::tempdir().unwrap();
        let fake = Fake::default();
        let mut c = conductor(dir.path(), &fake);
        c.start();
        ok(
            &mut c,
            Request::Plan {
                text: PLAN.into(),
                goals: BTreeMap::new(),
            },
        );
        let sa = sessions(&fake.take())[0].0.clone();
        let report = ExecReport::Started { pid: 4_000_010 };
        ok(
            &mut c,
            Request::Exec {
                session: sa.clone(),
                launch: 1,
                report,
            },
        );
        let payload = json!({"error": "rate_limit", "reset_at": now_ms() + 60_000});
        let hook = Request::Hook {
            session: sa.clone(),
            event: "failure".into(),
            arg: Some("rate_limit".into()),
            payload,
        };
        assert_eq!(ok(&mut c, hook), json!({}));
        assert!(matches!(
            fake.take()[..],
            [Job::Proc(ProcJob::Stop {
                pgid: Some(4_000_010),
                ..
            })]
        ));
        let exited = ExecReport::Exited {
            code: Some(1),
            signal: None,
        };
        ok(
            &mut c,
            Request::Exec {
                session: sa,
                launch: 1,
                report: exited,
            },
        );
        assert_eq!(c.s.tasks[0].attempts, 0);
        assert!(
            sessions(&fake.take()).is_empty(),
            "no relaunch before the cap resets"
        );
        assert_eq!(c.deferred.len(), 1);
        assert_eq!(c.store.results().unwrap()[0].outcome, "capped");
        c.capped.clear();
        c.handle(Msg::Tick);
        assert_eq!(sessions(&fake.take()).len(), 1);
    }

    /// opencode's free tier running out (its error, as the plugin sends it
    /// after opencode's own retries) is a cap: no attempt is charged, the
    /// session ends, and the capped row keeps what the turn spent.
    #[test]
    fn an_opencode_free_usage_error_is_a_cap() {
        let dir = tempfile::tempdir().unwrap();
        let fake = Fake::default();
        drop(conductor(dir.path(), &fake));
        let toml = dir.path().join(crate::config::FILE);
        let text = std::fs::read_to_string(&toml)
            .unwrap()
            .replace("stub:{task}.json", "opencode:opencode/muse-ember-1.1-free");
        std::fs::write(&toml, text).unwrap();
        let mut c = reopen(dir.path(), &fake);
        c.start();
        fake.take();
        plan(&mut c, PLAN);
        let sa = launches(fake.take())[0].session.clone();
        started(&mut c, &sa, 1, 4_000_011);
        let body = r#"{"type":"error","error":{"type":"FreeUsageLimitError","message":"Free usage limit reached"}}"#;
        let hook = Request::Hook {
            session: sa.clone(),
            event: "failure".into(),
            arg: None,
            payload: json!({
                "sessionID": "ses_a1",
                "error": {"name": "APIError", "data": {
                    "message": "Unauthorized", "statusCode": 401, "isRetryable": false,
                    "responseBody": body,
                }},
                "tokens_in": 9, "tokens_out": 2, "calls": 3,
            }),
        };
        assert_eq!(ok(&mut c, hook), json!({}));
        assert!(matches!(
            fake.take()[..],
            [Job::Proc(ProcJob::Stop {
                pgid: Some(4_000_011),
                ..
            })]
        ));
        exited(&mut c, &sa, 1);
        assert_eq!(c.s.tasks[0].attempts, 0);
        let rows = c.store.results().unwrap();
        assert_eq!(
            (rows[0].outcome.as_str(), rows[0].reason.as_str()),
            ("capped", "RateLimit")
        );
        assert_eq!((rows[0].tokens_in, rows[0].calls), (9, Some(3)));
    }

    #[test]
    fn an_end_asked_before_a_restart_is_kept() {
        let dir = tempfile::tempdir().unwrap();
        let fake = Fake::default();
        let mut c = conductor(dir.path(), &fake);
        c.start();
        ok(
            &mut c,
            Request::Plan {
                text: PLAN.into(),
                goals: BTreeMap::new(),
            },
        );
        let sa = sessions(&fake.take())[0].0.clone();
        // This test's own pid stands for a crew that outlives the conductor.
        let pid = std::process::id();
        let report = ExecReport::Started { pid };
        ok(
            &mut c,
            Request::Exec {
                session: sa.clone(),
                launch: 1,
                report,
            },
        );
        let payload = json!({"error": "rate_limit", "reset_at": now_ms() + 60_000});
        let hook = Request::Hook {
            session: sa.clone(),
            event: "failure".into(),
            arg: Some("rate_limit".into()),
            payload,
        };
        ok(&mut c, hook);
        drop(c);
        fake.take();

        // Restarted before the capped crew exited: it is ended again, its
        // exit costs no attempt, and it waits out its cap.
        let mut c = reopen(dir.path(), &fake);
        c.start();
        let stops: Vec<Option<u32>> = fake
            .take()
            .into_iter()
            .filter_map(|j| match j {
                Job::Proc(ProcJob::Stop { pgid, .. }) => Some(pgid),
                _ => None,
            })
            .collect();
        assert_eq!(stops, [Some(pid)]);
        let exited = ExecReport::Exited {
            code: None,
            signal: Some(15),
        };
        ok(
            &mut c,
            Request::Exec {
                session: sa,
                launch: 1,
                report: exited,
            },
        );
        assert_eq!(c.s.tasks[0].attempts, 0);
        assert!(
            sessions(&fake.take()).is_empty(),
            "relaunched inside its cap"
        );
        assert_eq!(c.store.results().unwrap().len(), 1);
    }

    #[test]
    fn an_amended_brief_keeps_its_launch_notes() {
        let old = format!("# Task `a`\n\nverify: old\n{LEFT_OFF}red gate: x\n{MESSAGES}hi\n");
        assert_eq!(
            with_notes("# Task `a`\n\nverify: new\n", &old),
            format!("# Task `a`\n\nverify: new\n{LEFT_OFF}red gate: x\n{MESSAGES}hi\n")
        );
        assert_eq!(with_notes("new\n", "old\n"), "new\n");
    }

    /// A capped crew that died while the conductor was down: the restart
    /// already counts it ended, so its exit report arriving afterwards adds
    /// no second launch once the cap resets.
    #[test]
    fn an_exit_reported_after_a_restart_launches_nothing_more() {
        let dir = tempfile::tempdir().unwrap();
        let fake = Fake::default();
        let mut c = conductor(dir.path(), &fake);
        c.start();
        ok(
            &mut c,
            Request::Plan {
                text: PLAN.into(),
                goals: BTreeMap::new(),
            },
        );
        let sa = sessions(&fake.take())[0].0.clone();
        let mut gone = Command::new("true").spawn().unwrap();
        let pid = gone.id();
        gone.wait().unwrap();
        ok(
            &mut c,
            Request::Exec {
                session: sa.clone(),
                launch: 1,
                report: ExecReport::Started { pid },
            },
        );
        let payload = json!({"error": "rate_limit", "reset_at": now_ms() + 60_000});
        let hook = Request::Hook {
            session: sa.clone(),
            event: "failure".into(),
            arg: Some("rate_limit".into()),
            payload,
        };
        ok(&mut c, hook);
        drop(c);
        fake.take();

        let mut c = reopen(dir.path(), &fake);
        c.start();
        let exited = ExecReport::Exited {
            code: None,
            signal: Some(15),
        };
        ok(
            &mut c,
            Request::Exec {
                session: sa.clone(),
                launch: 1,
                report: exited,
            },
        );
        let of_a = |jobs: &[Job]| -> Vec<u64> {
            sessions(jobs)
                .into_iter()
                .filter(|(s, ..)| *s == sa)
                .map(|(.., launch)| launch)
                .collect()
        };
        assert!(of_a(&fake.take()).is_empty(), "relaunched inside its cap");
        c.capped.clear();
        c.handle(Msg::Tick);
        assert_eq!(of_a(&fake.take()), [2]);
        assert_eq!(c.s.tasks[0].attempts, 0);
    }

    #[test]
    fn socket_round_trips_through_the_conductor() {
        let dir = tempfile::tempdir().unwrap();
        let fake = Fake::default();
        let mut c = conductor(dir.path(), &fake);
        let sock = dir.path().join("fw.sock");
        let listener = crate::proto::bind(&sock).unwrap();
        let (tx, rx) = mpsc::channel::<Pending>();
        std::thread::spawn(move || crate::proto::serve(listener, tx));
        let server = std::thread::spawn(move || {
            c.start();
            for (req, reply) in rx {
                c.handle(Msg::Req(req, reply));
                if c.stopped() {
                    return c.s.tasks.len();
                }
            }
            0
        });
        let ask = |req: Request| call(&sock, &req, Duration::from_secs(5)).unwrap();
        let cyclic =
            "plan c\nstage 1\n  task x after y touches x.txt\n  task y after x touches y.txt\n";
        let r = ask(Request::Plan {
            text: cyclic.into(),
            goals: BTreeMap::new(),
        });
        assert!(!r.ok && r.error.unwrap().contains("wait on each other"));
        assert!(
            ask(Request::Plan {
                text: PLAN.into(),
                goals: BTreeMap::new()
            })
            .ok
        );
        let status = ask(Request::Status).data;
        assert_eq!(status["tasks"][0]["phase"], "Building");
        assert_eq!(status["tasks"][1]["slot"], 1);
        let r = ask(Request::Send {
            session: None,
            to: "nobody".into(),
            text: "x".into(),
            now: false,
            seen: None,
        });
        assert!(!r.ok);
        assert!(
            ask(Request::Send {
                session: None,
                to: "captain".into(),
                text: "hello".into(),
                now: false,
                seen: None,
            })
            .ok
        );
        let r = ask(Request::Inbox {
            session: Some(CAPTAIN.into()),
        });
        assert_eq!(r.data[0]["body"], "hello");
        assert!(ask(Request::Pause { task: "a".into() }).ok);
        assert_eq!(ask(Request::Status).data["tasks"][0]["paused"], true);
        assert!(
            !ask(Request::Brief {
                session: "nope".into()
            })
            .ok
        );
        assert!(ask(Request::Stop).ok);
        assert_eq!(server.join().unwrap(), 2);
    }

    fn plan(c: &mut Conductor, text: &str) {
        ok(
            c,
            Request::Plan {
                text: text.into(),
                goals: BTreeMap::new(),
            },
        );
    }

    fn started(c: &mut Conductor, session: &str, launch: u64, pid: u32) {
        let report = ExecReport::Started { pid };
        ok(
            c,
            Request::Exec {
                session: session.into(),
                launch,
                report,
            },
        );
    }

    fn exited(c: &mut Conductor, session: &str, launch: u64) {
        let report = ExecReport::Exited {
            code: Some(0),
            signal: None,
        };
        ok(
            c,
            Request::Exec {
                session: session.into(),
                launch,
                report,
            },
        );
    }

    fn launches(jobs: Vec<Job>) -> Vec<LaunchJob> {
        jobs.into_iter()
            .filter_map(|j| match j {
                Job::Proc(ProcJob::Launch(l)) => Some(l),
                _ => None,
            })
            .collect()
    }

    /// Two crews parked on a need keep their worktrees: with 2 process slots
    /// and the default spare worktree a third task launches into the spare,
    /// a fourth waits, and the answered asker resumes in its own worktree
    /// first. `fw status` shows each need's rung and when it moves next.
    #[test]
    fn parked_crews_keep_their_worktrees_and_a_spare_takes_a_new_task() {
        let dir = tempfile::tempdir().unwrap();
        let fake = Fake::default();
        let mut c = conductor(dir.path(), &fake);
        c.start();
        assert_eq!(c.pool.size(), 3);
        plan(
            &mut c,
            "plan p\nstage 1\n  task a touches a.txt review never\n  task b touches b.txt review never\n  \
             task c touches c.txt review never\n  task d touches d.txt review never\n",
        );
        let first = launches(fake.take());
        let slots: Vec<(String, usize)> =
            first.iter().map(|l| (l.session.clone(), l.slot)).collect();
        assert_eq!(slots.iter().map(|s| s.1).collect::<Vec<_>>(), [0, 1]);
        for (i, (session, _)) in slots.iter().enumerate() {
            started(&mut c, session, 1, 4_100_000 + i as u32);
            let need = Request::Need {
                session: session.clone(),
                kind: "help".into(),
                contract: None,
                text: format!("question {i}"),
            };
            ok(&mut c, need);
            exited(&mut c, session, 1);
        }
        let third = launches(fake.take());
        assert_eq!(third.len(), 1, "one new task, into the spare worktree");
        assert_eq!(
            (
                third[0].slot,
                third[0].prepare.as_ref().map(|p| p.0.as_str())
            ),
            (2, Some("c"))
        );
        let status = c.status();
        assert_eq!(status["tasks"][3]["phase"], "Ready");
        let need = &status["needs"][0];
        assert_eq!(
            (
                need["from"].as_str(),
                need["rung"].as_str(),
                need["next"].as_str()
            ),
            (Some("a"), Some("captain"), Some("you"))
        );
        let secs = need["moves_in_s"].as_u64().unwrap();
        assert!((590..=600).contains(&secs), "{need}");
        assert!(crate::ops::routing(need).starts_with("to captain (captain rung; to you in 9m"));

        // The captain answers a: it resumes in slot 0 before d starts.
        ok(
            &mut c,
            Request::Send {
                session: Some(CAPTAIN.into()),
                to: "a".into(),
                text: "use u32".into(),
                now: false,
                seen: None,
            },
        );
        let resumed = launches(fake.take());
        assert_eq!(resumed.len(), 1);
        assert_eq!(
            (resumed[0].session.as_str(), resumed[0].slot),
            (slots[0].0.as_str(), 0)
        );
        assert_eq!(resumed[0].prepare, None);
        assert!(resumed[0].files[0].1.contains("use u32"));
        assert_eq!(c.status()["tasks"][3]["phase"], "Ready");
        assert!(c.deferred.is_empty(), "no launch waits for a worktree");
        assert_mail_replays(&c);
    }

    /// A rebase conflict resumes the session with the conflicting files and
    /// what to do about them.
    #[test]
    fn a_conflict_resumes_the_session_with_its_files() {
        let dir = tempfile::tempdir().unwrap();
        let fake = Fake::default();
        let mut c = conductor(dir.path(), &fake);
        c.start();
        plan(&mut c, PLAN);
        let sa = launches(fake.take())[0].session.clone();
        started(&mut c, &sa, 1, 4_200_001);
        ok(
            &mut c,
            Request::Done {
                session: sa.clone(),
                result: json!({}),
            },
        );
        let head = fake
            .take()
            .into_iter()
            .find_map(|j| match j {
                Job::Gate(g) => Some(g.head),
                _ => None,
            })
            .unwrap();
        c.lane(LaneDone::Gated {
            task: 0,
            head,
            generation: 0,
            outcome: GateOutcome::Conflict(vec!["a.txt".into(), "src/lib.rs".into()]),
        });
        exited(&mut c, &sa, 1);
        let back = launches(fake.take());
        assert_eq!(back[0].files[0].0, RESUME_PATH);
        assert_eq!(
            back[0].files[0].1,
            "Rebasing onto fw/next conflicted on: a.txt, src/lib.rs. Rebase your commits onto fw/next and resolve.\n"
        );
    }

    /// Runs a's turn to a green gate and its merge; returns the proof job's
    /// (upto, generation).
    fn merge_a(c: &mut Conductor, fake: &Fake) -> (usize, Head) {
        plan(c, PLAN);
        let sa = launches(fake.take())[0].session.clone();
        started(c, &sa, 1, 4_400_001);
        ok(
            c,
            Request::Done {
                session: sa.clone(),
                result: json!({}),
            },
        );
        exited(c, &sa, 1);
        let head = fake
            .take()
            .into_iter()
            .find_map(|j| match j {
                Job::Gate(g) => Some(g.head),
                _ => None,
            })
            .unwrap();
        let gated = fw_git::gate::GateResult {
            head: "s1".into(),
            base: c.git_rev("main"),
            reason: None,
            runs: Vec::new(),
            changed: Vec::new(),
        };
        c.lane(LaneDone::Gated {
            task: 0,
            head,
            generation: 0,
            outcome: GateOutcome::Ran(gated),
        });
        let (upto, generation, log) = fake
            .take()
            .into_iter()
            .find_map(|j| match j {
                Job::Merge(MergeJob::Prove {
                    upto,
                    generation,
                    exec,
                    ..
                }) => Some((upto, generation, exec.log)),
                _ => None,
            })
            .expect("a batch proof");
        assert_eq!(log, Some(c.cfg.state.join("logs/proof/1.log")));
        (upto, generation)
    }

    /// A red proof that no task's light verify explains charges no one: no
    /// result row, no attempt; fw/next goes back to main and the captain
    /// hears of an infrastructure failure with the proof's output.
    #[test]
    fn a_red_proof_without_a_culprit_is_an_infrastructure_failure() {
        let dir = tempfile::tempdir().unwrap();
        let fake = Fake::default();
        let mut c = conductor(dir.path(), &fake);
        c.start();
        let (upto, generation) = merge_a(&mut c, &fake);
        c.lane(LaneDone::Batched {
            upto,
            generation,
            outcome: Ok(Proof {
                pass: false,
                culprit: None,
                tail: "error: failed to read `../toron/Cargo.toml`".into(),
            }),
        });
        assert_eq!(c.s.tasks[0].attempts, 0);
        assert!(
            c.store
                .results()
                .unwrap()
                .iter()
                .all(|r| r.outcome == "green"),
            "no one is charged"
        );
        let main = c.git_rev("main");
        assert!(
            fake.take()
                .iter()
                .any(|j| matches!(j, Job::Merge(MergeJob::Reset { to }) if *to == main))
        );
        let notice = ok(
            &mut c,
            Request::Inbox {
                session: Some(CAPTAIN.into()),
            },
        );
        let body = notice[0]["body"].as_str().unwrap();
        assert!(
            body.starts_with("Infrastructure failure") && body.contains("../toron/Cargo.toml"),
            "{body}"
        );
        assert_mail_replays(&c);
    }

    /// Every answer and command can name the log sequence it read: an answer
    /// to a need whose task changed after it (another answer came first) is
    /// refused with the current sequence; so are an amend and a retry that
    /// read an older log, and a sequence the log never reached.
    #[test]
    fn a_late_answer_is_refused_with_the_current_seq() {
        let dir = tempfile::tempdir().unwrap();
        let fake = Fake::default();
        let mut c = conductor(dir.path(), &fake);
        c.start();
        plan(&mut c, PLAN);
        let sa = launches(fake.take())[0].session.clone();
        started(&mut c, &sa, 1, 4_700_001);
        let need = Request::Need {
            session: sa.clone(),
            kind: "help".into(),
            contract: None,
            text: "u32 or u64?".into(),
        };
        ok(&mut c, need);
        exited(&mut c, &sa, 1);
        let notice = c.store.messages_to(CAPTAIN, &["new"]).unwrap()[0]
            .body
            .clone();
        let seen: u64 = notice
            .rsplit("--seen ")
            .next()
            .and_then(|n| n.trim().parse().ok())
            .unwrap_or_else(|| panic!("{notice}"));
        let answer = |seen: u64, text: &str| Request::Send {
            session: Some(CAPTAIN.into()),
            to: "a".into(),
            text: text.into(),
            now: false,
            seen: Some(seen),
        };
        ok(&mut c, answer(seen, "u32"));
        let r = c.request(answer(seen, "u64"));
        let now = c.store.seq().unwrap();
        let err = r.error.unwrap_or_default();
        assert!(
            err.contains("task `a` changed at seq")
                && err.contains(&format!("the log is at seq {now}"))
                && err.contains(&format!("--seen {now}")),
            "{err}"
        );
        let amend = |seen: u64| Request::Amend {
            session: None,
            task: "a".into(),
            verify: None,
            touches: None,
            budget: Some(5),
            seen: Some(seen),
        };
        assert!(!c.request(amend(seen)).ok, "an amend on an older read");
        ok(&mut c, amend(now));
        let now = c.store.seq().unwrap();
        let r = c.request(Request::Retry {
            seen: Some(now + 10),
        });
        assert!(r.error.unwrap_or_default().contains("past the log"));

        // The run's waiting work moves when a gate starts.
        let before = c.store.seq().unwrap();
        let sb = c.panes[&("b".into(), BUILD.into())].session.clone();
        started(&mut c, &sb, 1, 4_700_002);
        ok(
            &mut c,
            Request::Done {
                session: sb,
                result: json!({}),
            },
        );
        let r = c.request(Request::Retry { seen: Some(before) });
        assert!(
            r.error
                .unwrap_or_default()
                .contains("the waiting gates, reviews and proof changed"),
        );
        let seq = c.status()["seq"].as_u64().unwrap();
        ok(&mut c, Request::Retry { seen: Some(seq) });

        // A restart rebuilds when each target changed from the log.
        drop(c);
        let mut c = reopen(dir.path(), &fake);
        assert!(!c.request(answer(seen, "again")).ok);
        let seq = c.store.seq().unwrap();
        ok(&mut c, answer(seq, "again"));
    }

    /// A tool call's end is recorded in the log with its tool and decides
    /// nothing: the hook replies with nothing.
    #[test]
    fn a_tool_end_is_recorded_and_answered_with_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let fake = Fake::default();
        let mut c = conductor(dir.path(), &fake);
        c.start();
        plan(&mut c, PLAN);
        let sa = launches(fake.take())[0].session.clone();
        for payload in [json!({"tool_name": "Bash"}), json!({"toolName": "edit"})] {
            let hook = Request::Hook {
                session: sa.clone(),
                event: "tool-end".into(),
                arg: None,
                payload,
            };
            assert_eq!(ok(&mut c, hook), json!({}));
        }
        let tools: Vec<Note> = c
            .store
            .entries()
            .unwrap()
            .into_iter()
            .filter_map(|(_, e)| match e {
                crate::store::Entry::Note(n @ Note::ToolEnd { .. }) => Some(n),
                _ => None,
            })
            .collect();
        let want = |tool: &str| Note::ToolEnd {
            task: "a".into(),
            session: sa.clone(),
            tool: Some(tool.into()),
        };
        assert_eq!(tools, [want("Bash"), want("edit")]);
        assert!(fake.take().is_empty(), "a tool end acts on nothing");
    }

    /// opencode names its own sessions: a launch starts without one, the
    /// hooks' payloads report it, and a resume passes it back. A session
    /// whose id never came starts over from its brief.
    #[test]
    fn an_opencode_session_resumes_the_id_its_hooks_reported() {
        let dir = tempfile::tempdir().unwrap();
        let fake = Fake::default();
        setup(dir.path());
        let toml = dir.path().join(crate::config::FILE);
        let text = std::fs::read_to_string(&toml)
            .unwrap()
            .replace("stub:{task}.json", "opencode:opencode/glm-5.3-flash-free");
        std::fs::write(&toml, text).unwrap();
        let mut c = reopen(dir.path(), &fake);
        c.start();
        fake.take();
        plan(&mut c, PLAN);
        let first = launches(fake.take());
        let fresh = |argv: &[String]| {
            let at = argv.iter().position(|w| w == "env").unwrap();
            assert_eq!(
                argv[at..],
                [
                    "env",
                    "OPENCODE_CONFIG=.fw/opencode.json",
                    r#"OPENCODE_CONFIG_CONTENT={"small_model":"opencode/glm-5.3-flash-free"}"#,
                    "opencode",
                    "--model",
                    "opencode/glm-5.3-flash-free",
                    "--prompt",
                    FIRST_PROMPT
                ]
            );
        };
        fresh(&first[0].argv);
        fresh(&first[1].argv);
        let (sa, sb) = (first[0].session.clone(), first[1].session.clone());
        started(&mut c, &sa, 1, 4_000_001);
        started(&mut c, &sb, 1, 4_000_002);
        let hook = Request::Hook {
            session: sa.clone(),
            event: "tool-end".into(),
            arg: None,
            payload: json!({"sessionID": "ses_a1", "tool_name": "bash"}),
        };
        ok(&mut c, hook);
        let row = c.row(&sa).unwrap();
        assert_eq!(row.native.as_deref(), Some("ses_a1"));
        let mut again = Vec::new();
        for (to, session, pid) in [("a", &sa, 4_000_001), ("b", &sb, 4_000_002)] {
            let steer = Request::Send {
                session: None,
                to: to.into(),
                text: "use the log".into(),
                now: true,
                seen: None,
            };
            ok(&mut c, steer);
            assert!(matches!(
                fake.take()[..],
                [Job::Proc(ProcJob::Stop { pgid: Some(p), .. })] if p == pid
            ));
            exited(&mut c, session, 1);
            again.extend(launches(fake.take()));
        }
        let (a, b) = (&again[0], &again[1]);
        assert_eq!(
            (a.session.as_str(), b.session.as_str()),
            (sa.as_str(), sb.as_str())
        );
        assert_eq!(a.files[0].0, RESUME_PATH);
        let at = a.argv.iter().position(|w| w == "env").unwrap();
        assert_eq!(
            a.argv[at..],
            [
                "env",
                "OPENCODE_CONFIG=.fw/opencode.json",
                r#"OPENCODE_CONFIG_CONTENT={"small_model":"opencode/glm-5.3-flash-free"}"#,
                "FW_RESUME=ses_a1",
                &format!("FW_PROMPT={RESUME_PROMPT}"),
                "FW_MODEL=opencode/glm-5.3-flash-free",
                "opencode",
                "--session",
                "ses_a1",
                "--model",
                "opencode/glm-5.3-flash-free",
            ]
        );
        assert_eq!(c.row(&sa).unwrap().native.as_deref(), Some("ses_a1"));
        assert_eq!(b.files[0].0, BRIEF_PATH);
        fresh(&b.argv);
        assert_eq!(c.row(&sb).unwrap().native, None);
        drop(c);
        assert_eq!(
            reopen(dir.path(), &Fake::default())
                .row(&sa)
                .unwrap()
                .native
                .as_deref(),
            Some("ses_a1"),
            "the id survives a restart"
        );
    }

    /// The resume notes after any failure carry its kind, reason and output:
    /// a gate that could not run, and a red proof that blamed the task.
    #[test]
    fn resume_notes_carry_every_failure() {
        let dir = tempfile::tempdir().unwrap();
        let fake = Fake::default();
        let mut c = conductor(dir.path(), &fake);
        c.start();
        let (upto, generation) = merge_a(&mut c, &fake);
        let sb = c.panes[&("b".into(), BUILD.into())].session.clone();
        started(&mut c, &sb, 1, 4_500_001);
        ok(
            &mut c,
            Request::Done {
                session: sb.clone(),
                result: json!({}),
            },
        );
        exited(&mut c, &sb, 1);
        let head = fake
            .take()
            .into_iter()
            .find_map(|j| match j {
                Job::Gate(g) => Some(g.head),
                _ => None,
            })
            .unwrap();
        c.lane(LaneDone::Gated {
            task: 1,
            head,
            generation: c.s.generation,
            outcome: GateOutcome::Error("No space left on device".into()),
        });
        let notes = &launches(fake.take())[0].files[0];
        assert_eq!(notes.0, RESUME_PATH);
        assert_eq!(
            notes.1,
            "Your last gate could not run: No space left on device.\n"
        );

        c.lane(LaneDone::Batched {
            upto,
            generation,
            outcome: Ok(Proof {
                pass: false,
                culprit: Some((0, "assertion `left == right` failed".into())),
                tail: "test result: FAILED".into(),
            }),
        });
        let notes = &launches(fake.take())[0].files[0];
        assert_eq!(
            notes.1,
            "Your merge was rolled back out of fw/next: the batch proof failed and your verify \
             fails on fw/next.\n\n```\nassertion `left == right` failed\n```\n"
        );
    }

    /// After a red gate the resume notes name the files the verify changed
    /// (the gate put them back) beside the reason and the output.
    #[test]
    fn a_red_gate_names_the_files_its_verify_changed() {
        let dir = tempfile::tempdir().unwrap();
        let fake = Fake::default();
        let mut c = conductor(dir.path(), &fake);
        c.start();
        plan(&mut c, PLAN);
        let sa = launches(fake.take())[0].session.clone();
        started(&mut c, &sa, 1, 4_600_001);
        ok(
            &mut c,
            Request::Done {
                session: sa.clone(),
                result: json!({}),
            },
        );
        exited(&mut c, &sa, 1);
        let gate = fake
            .take()
            .into_iter()
            .find_map(|j| match j {
                Job::Gate(g) => Some(g),
                _ => None,
            })
            .unwrap();
        let (head, log) = (gate.head, gate.exec.log.unwrap());
        assert_eq!(log, c.cfg.state.join("logs/a/1-gate.log"));
        std::fs::create_dir_all(log.parent().unwrap()).unwrap();
        std::fs::write(&log, "the whole output\n").unwrap();
        let run = fw_git::gate::RunSummary {
            exit: Some(101),
            timed_out: false,
            duration: std::time::Duration::from_secs(1),
            tests: Some(0),
            passed: Vec::new(),
            tail: "error[E0425]: cannot find value `x`".into(),
        };
        let red = fw_git::gate::GateResult {
            head: "s1".into(),
            base: c.git_rev("main"),
            reason: Some(fw_git::gate::Refusal::Failed(Some(101))),
            runs: vec![run.clone(), run],
            changed: vec!["Cargo.lock".into()],
        };
        c.lane(LaneDone::Gated {
            task: 0,
            head,
            generation: 0,
            outcome: GateOutcome::Ran(red),
        });
        let notes = &launches(fake.take())[0].files[0];
        assert_eq!(
            notes.1,
            format!(
                "Your last gate was red: the verify failed (exit 101).\n\
                 Your verify changed Cargo.lock; the gate put them back to your commit.\n\
                 Full output: {}\n\n```\nerror[E0425]: cannot find value `x`\n```\n",
                log.display()
            )
        );
        assert_eq!(c.store.results().unwrap()[0].log, log.display().to_string());
    }

    /// `fw amend` is the captain's or yours; a widened claim that overlaps an
    /// active task is refused; an accepted change reaches the crew at its
    /// turn end and its next gate runs the new verify on the new claim.
    #[test]
    fn amend_changes_a_running_task_from_its_next_gate() {
        let dir = tempfile::tempdir().unwrap();
        let fake = Fake::default();
        let mut c = conductor(dir.path(), &fake);
        c.start();
        plan(&mut c, PLAN);
        let l = launches(fake.take());
        let (sa, sb) = (l[0].session.clone(), l[1].session.clone());
        started(&mut c, &sa, 1, 4_300_001);
        let amend = |session: Option<&str>, touches: Option<Vec<&str>>, verify: Option<&str>| {
            Request::Amend {
                session: session.map(str::to_string),
                task: "a".into(),
                verify: verify.map(str::to_string),
                touches: touches.map(|t| t.into_iter().map(str::to_string).collect()),
                budget: Some(5),
                seen: None,
            }
        };
        let r = c.request(amend(Some(&sb), None, Some("true")));
        assert_eq!(
            r.error.as_deref(),
            Some("fw amend is the captain's or yours")
        );
        let r = c.request(amend(None, Some(vec!["a.txt", "b.txt"]), None));
        assert!(
            r.error
                .as_deref()
                .is_some_and(|e| e.contains("active task `b` holds")),
            "{r:?}"
        );
        assert_eq!(c.s.specs[0].touches, ["a.txt"], "a refusal changes nothing");
        ok(
            &mut c,
            amend(
                Some(CAPTAIN),
                Some(vec!["a.txt", "c.txt"]),
                Some("test -e a.txt"),
            ),
        );
        assert_eq!(c.s.specs[0].budget, 5);
        let hook = Request::Hook {
            session: sa.clone(),
            event: "turn-end".into(),
            arg: None,
            payload: json!({}),
        };
        let d = ok(&mut c, hook);
        let reason = d["reason"].as_str().unwrap_or_default();
        assert!(
            reason.contains("The captain amended your task; from your next gate on:")
                && reason.contains("- verify: `test -e a.txt`")
                && reason.contains("- touches: a.txt, c.txt"),
            "{d}"
        );
        fake.take();
        ok(
            &mut c,
            Request::Done {
                session: sa,
                result: json!({}),
            },
        );
        let gate = fake
            .take()
            .into_iter()
            .find_map(|j| match j {
                Job::Gate(g) => Some(g),
                _ => None,
            })
            .unwrap();
        assert_eq!(
            (gate.verify.as_str(), &gate.touches[..]),
            (
                "test -e a.txt",
                &["a.txt".to_string(), "c.txt".to_string()][..]
            )
        );
    }

    /// Plans a and b and starts a's crew as a pid that stays alive, so a
    /// restart adopts it; returns a's session.
    fn a_running(c: &mut Conductor, fake: &Fake) -> String {
        plan(c, PLAN);
        let sa = sessions(&fake.take())[0].0.clone();
        started(c, &sa, 1, std::process::id());
        sa
    }

    /// Runs `f` while an insert into `table` matching `when` fails, the way
    /// a kill lands between two writes: the conductor dies on the store
    /// error, and what it had not committed is gone.
    fn killed(
        dir: &Path,
        table: &str,
        when: &str,
        mut c: Conductor,
        f: impl FnOnce(&mut Conductor),
    ) {
        let db = rusqlite::Connection::open(dir.join("fw.db")).unwrap();
        db.execute_batch(&format!(
            "CREATE TRIGGER kill BEFORE INSERT ON {table} WHEN {when} \
             BEGIN SELECT RAISE(ABORT, 'killed'); END;"
        ))
        .unwrap();
        let died = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| f(&mut c)));
        assert!(died.is_err(), "the conductor outlived the failed insert");
        drop(c);
        db.execute_batch("DROP TRIGGER kill").unwrap();
    }

    fn gate_of(jobs: Vec<Job>, task: TaskId) -> (Head, String) {
        jobs.into_iter()
            .find_map(|j| match j {
                Job::Gate(g) if g.task == task => Some((g.head, g.onto)),
                _ => None,
            })
            .expect("a gate job")
    }

    fn green(c: &mut Conductor, head: Head, main: &str) {
        c.lane(LaneDone::Gated {
            task: 0,
            head,
            generation: 0,
            outcome: GateOutcome::Ran(fw_git::gate::GateResult {
                head: "s1".into(),
                base: main.into(),
                reason: None,
                runs: Vec::new(),
                changed: Vec::new(),
            }),
        });
    }

    fn spent(c: &Conductor) -> Vec<(String, u64, u64)> {
        c.store
            .results()
            .unwrap()
            .into_iter()
            .map(|r| (r.outcome, r.tokens_in, r.tokens_out))
            .collect()
    }

    fn done_a(session: &str) -> Request {
        Request::Done {
            session: session.into(),
            result: json!({"summary": "a", "tokens_in": 7, "tokens_out": 3}),
        }
    }

    #[test]
    fn a_kill_while_writing_a_result_row_keeps_the_tokens() {
        let dir = tempfile::tempdir().unwrap();
        let fake = Fake::default();
        let mut c = conductor(dir.path(), &fake);
        c.start();
        let sa = a_running(&mut c, &fake);
        ok(&mut c, done_a(&sa));
        let (head, main) = gate_of(fake.take(), 0);
        killed(dir.path(), "results", "1", c, |c| green(c, head, &main));

        // The restart gates a again, and its one result row has the tokens.
        let mut c = reopen(dir.path(), &fake);
        c.start();
        let (head, main) = gate_of(fake.take(), 0);
        green(&mut c, head, &main);
        assert_eq!(spent(&c), [("green".to_string(), 7, 3)]);
    }

    #[test]
    fn a_done_retried_after_a_kill_counts_its_tokens_once() {
        let dir = tempfile::tempdir().unwrap();
        let fake = Fake::default();
        let mut c = conductor(dir.path(), &fake);
        c.start();
        let sa = a_running(&mut c, &fake);
        killed(dir.path(), "events", "NEW.json LIKE '%TurnDone%'", c, |c| {
            c.request(done_a(&sa));
        });

        // The client retries against the restarted conductor.
        let mut c = reopen(dir.path(), &fake);
        c.start();
        fake.take();
        ok(&mut c, done_a(&sa));
        let (head, main) = gate_of(fake.take(), 0);
        green(&mut c, head, &main);
        assert_eq!(spent(&c), [("green".to_string(), 7, 3)]);
    }

    /// Model calls come from the hooks: what a turn end reports waits on
    /// the pane for the attempt's result row, and a turn that ends after the
    /// call that decided a row (here `fw done`, gated green before its turn
    /// ended) adds what it spent to that row, once.
    #[test]
    fn hooks_count_calls_onto_the_row_their_turn_decided() {
        let dir = tempfile::tempdir().unwrap();
        let fake = Fake::default();
        let mut c = conductor(dir.path(), &fake);
        c.start();
        let sa = a_running(&mut c, &fake);
        let turn_end = |tokens_in: u64, calls: u64| Request::Hook {
            session: sa.clone(),
            event: "turn-end".into(),
            arg: None,
            payload: json!({"tokens_in": tokens_in, "tokens_out": 1, "calls": calls}),
        };
        ok(&mut c, turn_end(5, 2));
        ok(&mut c, done_a(&sa));
        let (head, main) = gate_of(fake.take(), 0);
        green(&mut c, head, &main);
        let calls = |c: &Conductor| -> Vec<(u64, u64, Option<u64>)> {
            c.store
                .results()
                .unwrap()
                .into_iter()
                .map(|r| (r.tokens_in, r.tokens_out, r.calls))
                .collect()
        };
        assert_eq!(calls(&c), [(12, 4, Some(2))]);
        ok(&mut c, turn_end(4, 1));
        assert_eq!(calls(&c), [(16, 5, Some(3))]);
        // A later turn's spending waits for the next row.
        ok(&mut c, turn_end(1, 1));
        assert_eq!(calls(&c), [(16, 5, Some(3))]);
        assert_eq!(c.status()["tasks"][0]["calls"], 3);
    }

    #[test]
    fn a_hook_retried_after_a_kill_counts_its_tokens_once() {
        let dir = tempfile::tempdir().unwrap();
        let fake = Fake::default();
        let mut c = conductor(dir.path(), &fake);
        c.start();
        let sa = a_running(&mut c, &fake);
        let hook = || Request::Hook {
            session: sa.clone(),
            event: "failure".into(),
            arg: Some("rate_limit".into()),
            payload: json!({
                "error": "rate_limit",
                "reset_at": now_ms() + 60_000,
                "tokens_in": 7,
                "tokens_out": 3,
            }),
        };
        killed(dir.path(), "events", "NEW.json LIKE '%Capped%'", c, |c| {
            c.request(hook());
        });

        // The hook runs again against the restarted conductor.
        let mut c = reopen(dir.path(), &fake);
        c.start();
        ok(&mut c, hook());
        assert_eq!(spent(&c), [("capped".to_string(), 7, 3)]);
    }
}
