//! Pure core of the proposed conductor: one reducer for every task, the
//! path claims and the merge queue. No I/O: effects are returned for a
//! runtime to perform. Scratch prototype for the redesign proposal.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

pub type TaskId = u8;
/// Declared paths, as a bitmask of path groups (the planner's `touches:`).
pub type Paths = u8;
pub const MAX_ATTEMPTS: u8 = 3;
pub const MAX_CONFLICTS: u8 = 2;
pub const MAX_REVIEWS: u8 = 2;
/// A message: a consult question or answer, a steer from the captain, or a
/// review agenda. Ids are unique per run.
pub type Msg = u16;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    Ready,
    Building,
    Gating,
    /// Gate passed; a reviewer in a fresh context reads the diff.
    Reviewing,
    Queued,
    /// In `fw/next`, waiting for a batch proof.
    Merged,
    /// Covered by a passing batch proof: main has it.
    Done,
    Blocked,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Task {
    pub phase: Phase,
    pub paths: Paths,
    pub attempts: u8,
    pub conflicts: u8,
    pub process_live: bool,
    pub paused: bool,
    pub head: u32,
    /// (head, main) the gate passed.
    pub gated: Option<(u32, u32)>,
    /// Main of the one gate run we wait for (fencing).
    pub gate_for: Option<u32>,
    /// The recipe asks for a review by another agent before merge.
    pub review: bool,
    /// Head the reviewer approved, and the head of the review we wait for.
    pub approved: Option<u32>,
    pub review_for: Option<u32>,
    pub reviews: u8,
    /// Messages waiting for this task's session, delivered only at a turn
    /// boundary or in the prompt of its next launch, never typed mid-turn.
    pub inbox: Vec<Msg>,
    /// The live session ended its turn and waits (after `fw need`).
    pub idle: bool,
}

impl Task {
    fn active(&self) -> bool {
        matches!(self.phase, Phase::Building | Phase::Gating | Phase::Reviewing | Phase::Queued | Phase::Merged)
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct State {
    pub slots: u8,
    pub main: u32,
    pub tasks: BTreeMap<TaskId, Task>,
    pub queue: VecDeque<TaskId>,
    pub holder: Option<TaskId>,
    /// (task, head, gen) for each merge into `fw/next`, in order.
    pub merged: Vec<(TaskId, u32, u32)>,
    /// Bumped on every change to `fw/next` (merge or rollback); fences gates.
    pub gen: u32,
    /// Prefix of `merged` that a batch proof passed: main points here.
    pub green: usize,
    /// The batch proof we wait for: (upto, gen).
    pub batch: Option<(usize, u32)>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Event {
    BeadReady { task: TaskId, paths: Paths, review: bool },
    ProcessExited(TaskId),
    TurnDone { task: TaskId, head: u32 },
    TurnEmpty(TaskId),
    Capped(TaskId),
    GateResult { task: TaskId, head: u32, main: u32, pass: bool },
    /// Rebasing onto `main` before the gate hit a conflict.
    RebaseConflict { task: TaskId, main: u32 },
    Pause(TaskId),
    Resume(TaskId),
    /// The conductor restarted; `running` lists harness processes still alive.
    Restart { running: BTreeSet<TaskId> },
    /// The full proof on `fw/next` up to `upto` merges; on red, the culprit's
    /// position in `merged` (found from each bead's own light gate).
    BatchResult { upto: usize, gen: u32, pass: bool, culprit: usize },
    /// `fw send`: a peer, the captain or a consult answer addressed to a task.
    /// `now` ends the current turn early: the conductor stops the harness
    /// process and resumes the session with the message (modelled here as an
    /// early turn end). Nothing is typed.
    Send { to: TaskId, msg: Msg, now: bool },
    /// `fw need`: the session ended its turn to wait for an answer.
    Asked(TaskId),
    ReviewResult { task: TaskId, head: u32, approve: bool, agenda: Msg },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Effect {
    /// Start or resume the session; `msgs` ride in its prompt.
    Launch { task: TaskId, resume: bool, msgs: Vec<Msg> },
    /// Hand messages to a session at its turn boundary (a Stop hook's reply).
    Deliver { task: TaskId, msgs: Vec<Msg> },
    /// End the running turn: stop the process; the session resumes with the message.
    Interrupt(TaskId),
    /// The addressee is finished: return the message to its sender.
    Bounce(Msg),
    RunReview { task: TaskId, head: u32 },
    EndProcess(TaskId),
    RunGate { task: TaskId, head: u32, main: u32 },
    MergeFastForward { task: TaskId, head: u32 },
    RunBatch { upto: usize, gen: u32 },
    /// Point main at the first `upto` merges of `fw/next`.
    AdvanceMain { upto: usize },
    /// Rebuild `fw/next` as its first `keep` merges.
    ResetNext { keep: usize },
    Reprofile(TaskId),
    Notify(TaskId),
}

impl State {
    #[must_use]
    pub fn new(slots: u8) -> Self {
        Self { slots, ..Self::default() }
    }
}

#[must_use]
pub fn step(mut s: State, ev: &Event) -> (State, Vec<Effect>) {
    let mut fx = Vec::new();
    match ev {
        Event::BeadReady { task, paths, review } => {
            s.tasks.entry(*task).or_insert(Task {
                phase: Phase::Ready,
                paths: *paths,
                attempts: 0,
                conflicts: 0,
                process_live: false,
                paused: false,
                head: 0,
                gated: None,
                gate_for: None,
                review: *review,
                approved: None,
                review_for: None,
                reviews: 0,
                inbox: Vec::new(),
                idle: false,
            });
        }
        Event::ProcessExited(id) => {
            if let Some(t) = s.tasks.get_mut(id) {
                t.process_live = false;
                t.idle = false;
            }
        }
        Event::TurnDone { task, head } => {
            let main = s.gen;
            if let Some(t) = live_builder(&mut s, *task) {
                t.head = *head;
                if !t.inbox.is_empty() {
                    // Messages arrived during the turn: the Stop hook hands
                    // them over and the session keeps going.
                    fx.push(Effect::Deliver { task: *task, msgs: std::mem::take(&mut t.inbox) });
                    return finish(s, fx);
                }
                t.phase = Phase::Gating;
                t.gate_for = Some(main);
                fx.push(Effect::EndProcess(*task));
                fx.push(Effect::RunGate { task: *task, head: *head, main });
            }
        }
        Event::TurnEmpty(id) => {
            if let Some(t) = live_builder(&mut s, *id) {
                if t.inbox.is_empty() {
                    fail_attempt(t, *id, &mut fx);
                } else {
                    // An interrupt or a steer ended the turn: not a failure.
                    fx.push(Effect::Deliver { task: *id, msgs: std::mem::take(&mut t.inbox) });
                }
            }
        }
        Event::Capped(id) => {
            if live_builder(&mut s, *id).is_some() {
                fx.push(Effect::EndProcess(*id));
                fx.push(Effect::Reprofile(*id));
            }
        }
        Event::GateResult { task, head, main, pass } => {
            if awaited(&s, *task, Some(*head), *main) {
                let current = s.gen;
                let t = s.tasks.get_mut(task).expect("awaited");
                t.gate_for = None;
                if *main != current {
                    // Main moved while the gate ran: the result proves nothing.
                    t.gated = None;
                    t.phase = Phase::Queued;
                    enqueue(&mut s.queue, *task);
                } else if *pass {
                    t.gated = Some((*head, *main));
                    if t.review && t.approved != Some(*head) {
                        t.phase = Phase::Reviewing;
                        t.review_for = Some(*head);
                        fx.push(Effect::RunReview { task: *task, head: *head });
                        // A review takes minutes: free the queue meanwhile.
                        leave_queue(&mut s, *task);
                    } else {
                        t.phase = Phase::Queued;
                        enqueue(&mut s.queue, *task);
                    }
                } else {
                    t.gated = None;
                    fail_attempt(t, *task, &mut fx);
                    leave_queue(&mut s, *task);
                }
            }
        }
        Event::RebaseConflict { task, main } => {
            if awaited(&s, *task, None, *main) {
                let t = s.tasks.get_mut(task).expect("awaited");
                t.gate_for = None;
                t.gated = None;
                t.conflicts += 1;
                if t.conflicts > MAX_CONFLICTS {
                    t.phase = Phase::Blocked;
                    fx.push(Effect::Notify(*task));
                } else {
                    // The same session resumes with the conflict to resolve.
                    t.phase = Phase::Building;
                }
                leave_queue(&mut s, *task);
            }
        }
        Event::Pause(id) => {
            if let Some(t) = s.tasks.get_mut(id) {
                t.paused = true;
            }
        }
        Event::Resume(id) => {
            if let Some(t) = s.tasks.get_mut(id) {
                t.paused = false;
            }
        }
        Event::Restart { running } => {
            // Gate and batch runs died with the old process; adopt live harnesses.
            let main = s.gen;
            s.batch = None;
            for (id, t) in &mut s.tasks {
                t.process_live = running.contains(id);
                if !t.process_live {
                    t.idle = false;
                }
                if t.phase == Phase::Gating {
                    t.gate_for = Some(main);
                    fx.push(Effect::RunGate { task: *id, head: t.head, main });
                }
                if t.phase == Phase::Reviewing {
                    t.review_for = Some(t.head);
                    fx.push(Effect::RunReview { task: *id, head: t.head });
                }
            }
        }
        Event::Send { to, msg, now } => match s.tasks.get_mut(to) {
            Some(t) if !matches!(t.phase, Phase::Done | Phase::Blocked) => {
                t.inbox.push(*msg);
                if t.phase == Phase::Building && t.process_live {
                    if t.idle {
                        t.idle = false;
                        fx.push(Effect::Deliver { task: *to, msgs: std::mem::take(&mut t.inbox) });
                    } else if *now {
                        fx.push(Effect::Interrupt(*to));
                    }
                }
            }
            _ => fx.push(Effect::Bounce(*msg)),
        },
        Event::Asked(id) => {
            if let Some(t) = live_builder(&mut s, *id) {
                if t.inbox.is_empty() {
                    t.idle = true;
                } else {
                    fx.push(Effect::Deliver { task: *id, msgs: std::mem::take(&mut t.inbox) });
                }
            }
        }
        Event::ReviewResult { task, head, approve, agenda } => {
            if let Some(t) = s.tasks.get_mut(task) {
                if t.phase == Phase::Reviewing && t.review_for == Some(*head) && t.head == *head {
                    t.review_for = None;
                    if *approve {
                        t.approved = Some(*head);
                        t.phase = Phase::Queued;
                        enqueue(&mut s.queue, *task);
                    } else {
                        t.reviews += 1;
                        t.gated = None;
                        if t.reviews > MAX_REVIEWS {
                            // Reviewer and author still disagree: the captain judges.
                            t.phase = Phase::Blocked;
                            fx.push(Effect::Notify(*task));
                        } else {
                            // The author resumes with the reviewer's agenda.
                            t.inbox.push(*agenda);
                            t.phase = Phase::Building;
                        }
                    }
                }
            }
        }
        Event::BatchResult { upto, gen, pass, culprit } => {
            if s.batch == Some((*upto, *gen)) {
                s.batch = None;
                if *pass {
                    for (id, _, _) in &s.merged[s.green..*upto] {
                        s.tasks.get_mut(id).expect("merged").phase = Phase::Done;
                    }
                    s.green = *upto;
                    fx.push(Effect::AdvanceMain { upto: *upto });
                } else {
                    let at = s.green + culprit % (*upto - s.green);
                    roll_back(&mut s, at, &mut fx);
                }
            }
        }
    }
    finish(s, fx)
}

fn finish(mut s: State, mut fx: Vec<Effect>) -> (State, Vec<Effect>) {
    advance_queue(&mut s, &mut fx);
    launch_ready(&mut s, &mut fx);
    if s.batch.is_none() && s.merged.len() > s.green {
        s.batch = Some((s.merged.len(), s.gen));
        fx.push(Effect::RunBatch { upto: s.merged.len(), gen: s.gen });
    }
    // Work that ended for good returns its unread messages.
    for t in s.tasks.values_mut() {
        if matches!(t.phase, Phase::Done | Phase::Blocked) {
            for m in t.inbox.drain(..) {
                fx.push(Effect::Bounce(m));
            }
        }
    }
    (s, fx)
}

/// Drop the culprit and everything merged after it from `fw/next`. The
/// culprit loses an attempt; the others re-enter the queue to re-gate.
fn roll_back(s: &mut State, at: usize, fx: &mut Vec<Effect>) {
    let tail: Vec<(TaskId, u32, u32)> = s.merged.split_off(at);
    s.main = s.merged.len() as u32;
    s.gen += 1;
    fx.push(Effect::ResetNext { keep: at });
    for (i, (id, _, _)) in tail.into_iter().enumerate() {
        let t = s.tasks.get_mut(&id).expect("merged");
        t.gated = None;
        t.gate_for = None;
        if i == 0 {
            fail_attempt(t, id, fx);
        } else {
            t.phase = Phase::Queued;
            enqueue(&mut s.queue, id);
        }
    }
    // Gates in flight ran on the old `fw/next`; their results are fenced out
    // by `gen`. Tasks still gating re-run on the new one.
    let gen = s.gen;
    for (id, t) in &mut s.tasks {
        if t.phase == Phase::Gating {
            t.gate_for = Some(gen);
            fx.push(Effect::RunGate { task: *id, head: t.head, main: gen });
        }
    }
}

fn live_builder(s: &mut State, id: TaskId) -> Option<&mut Task> {
    s.tasks.get_mut(&id).filter(|t| t.phase == Phase::Building && t.process_live)
}

fn awaited(s: &State, id: TaskId, head: Option<u32>, main: u32) -> bool {
    s.tasks.get(&id).is_some_and(|t| {
        t.phase == Phase::Gating && t.gate_for == Some(main) && head.is_none_or(|h| h == t.head)
    })
}

fn enqueue(q: &mut VecDeque<TaskId>, id: TaskId) {
    if !q.contains(&id) {
        q.push_back(id);
    }
}

fn leave_queue(s: &mut State, id: TaskId) {
    s.queue.retain(|q| *q != id);
    if s.holder == Some(id) {
        s.holder = None;
    }
}

fn fail_attempt(t: &mut Task, id: TaskId, fx: &mut Vec<Effect>) {
    t.attempts += 1;
    if t.process_live {
        fx.push(Effect::EndProcess(id));
    }
    if t.attempts >= MAX_ATTEMPTS {
        t.phase = Phase::Blocked;
        fx.push(Effect::Notify(id));
    } else {
        t.phase = Phase::Building;
    }
}

fn advance_queue(s: &mut State, fx: &mut Vec<Effect>) {
    loop {
        if let Some(h) = s.holder {
            let t = &s.tasks[&h];
            if t.phase == Phase::Queued && t.gated == Some((t.head, s.gen)) {
                merge(s, h, fx);
                continue;
            }
            return;
        }
        let Some(&id) = s.queue.front() else { return };
        let t = &s.tasks[&id];
        if t.phase != Phase::Queued {
            s.queue.pop_front();
        } else if t.gated == Some((t.head, s.gen)) {
            merge(s, id, fx);
        } else {
            s.holder = Some(id);
            let main = s.gen;
            let q = s.tasks.get_mut(&id).expect("queued");
            q.phase = Phase::Gating;
            q.gate_for = Some(main);
            fx.push(Effect::RunGate { task: id, head: q.head, main });
            return;
        }
    }
}

fn merge(s: &mut State, id: TaskId, fx: &mut Vec<Effect>) {
    let head = s.tasks[&id].head;
    s.merged.push((id, head, s.gen));
    s.main += 1;
    s.gen += 1;
    s.tasks.get_mut(&id).expect("merging").phase = Phase::Merged;
    leave_queue(s, id);
    fx.push(Effect::MergeFastForward { task: id, head });
}

fn launch_ready(s: &mut State, fx: &mut Vec<Effect>) {
    let live = s.tasks.values().filter(|t| t.process_live).count();
    let mut free = usize::from(s.slots).saturating_sub(live);
    let ids: Vec<TaskId> = s.tasks.keys().copied().collect();
    for id in ids {
        if free == 0 {
            break;
        }
        let t = &s.tasks[&id];
        if t.process_live || t.paused {
            continue;
        }
        let ok = match t.phase {
            Phase::Building => true,
            // A new task starts only if no active task claims its paths.
            Phase::Ready => !s.tasks.iter().any(|(o, u)| *o != id && u.active() && u.paths & t.paths != 0),
            _ => false,
        };
        if ok {
            let t = s.tasks.get_mut(&id).expect("listed");
            let resume = t.phase == Phase::Building;
            t.phase = Phase::Building;
            t.process_live = true;
            t.idle = false;
            free -= 1;
            let msgs = std::mem::take(&mut t.inbox);
            fx.push(Effect::Launch { task: id, resume, msgs });
        }
    }
}
