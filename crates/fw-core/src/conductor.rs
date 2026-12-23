//! The conductor reducer: `step(State, &Event) -> (State, Vec<Effect>)`.
//! One record per task, the path claims, the merge queue into `fw/next`, the
//! batch proof that moves main, rollback, the inboxes and need routing, all
//! driven by the accepted Weave plan. Effects are returned for the runtime to
//! perform; their results come back as events.

use crate::weave::{self, PlanError, Review, TaskSpec};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, VecDeque};

/// A task, by its place in the plan (tasks are numbered as they are added).
pub type TaskId = u32;
/// A contract name, numbered in the order contracts are first named.
pub type ContractId = u32;
/// Opaque handle of a commit: a task head, or a `fw/next` generation.
pub type Head = u32;
/// A message; its body lives in the runtime's store.
pub type MsgId = u64;
pub type NeedId = u32;

pub const MAX_CONFLICTS: u8 = 2;
pub const MAX_REVIEWS: u8 = 2;
/// An unanswered need moves one rung up after this long.
pub const NEED_RUNG_MS: u64 = 10 * 60 * 1000;
/// A turn running this long is reported as stalled.
pub const STALL_MS: u64 = 20 * 60 * 1000;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum Phase {
    /// Added, not started: waits for its chains, contracts, paths and a slot.
    Ready,
    /// A session works on it, waits for a slot to resume, or is parked on a need.
    Building,
    Gating,
    /// Gate passed; a reviewer on another model family reads the diff.
    Reviewing,
    Queued,
    /// Gate passed, but the owner of a contract it builds against has not
    /// merged: consumers merge after owners, so `fw/next` never holds a stub.
    Held,
    /// In `fw/next`, waiting for a batch proof.
    Merged,
    /// Covered by a passing batch proof: main has it.
    Done,
    Blocked,
}

impl Phase {
    #[must_use]
    pub fn finished(self) -> bool {
        matches!(self, Self::Done | Self::Blocked)
    }

    /// Holds work main does not have yet: its path claim stands.
    #[must_use]
    pub fn active(self) -> bool {
        !matches!(self, Self::Ready | Self::Done | Self::Blocked)
    }
}

/// Who sends, answers or is notified.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum Party {
    Task(TaskId),
    Captain,
    You,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum NeedKind {
    /// `fw need decision <contract>`: the contract's owner while it builds.
    Decision(ContractId),
    /// `fw need help`: the captain.
    Help,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Need {
    pub from: TaskId,
    pub kind: NeedKind,
    /// The question.
    pub msg: MsgId,
    pub to: Party,
    /// When it reached `to` (ms, from the last `Tick`).
    pub since: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Why {
    /// The plan's budget of attempts ran out.
    Attempts,
    Conflicts,
    /// Reviewer and author still disagree after the review rounds: judge it.
    Reviews,
    /// A task it waits on blocked.
    Upstream(TaskId),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Notice {
    Blocked {
        task: TaskId,
        why: Why,
    },
    /// A need for this party to answer (with `fw send <task>`).
    Need {
        need: NeedId,
        task: TaskId,
        msg: MsgId,
    },
    Stalled {
        task: TaskId,
    },
    PlanRefused(PlanError),
    /// A red batch proof of `upto` merges that no light verify explains: the
    /// merges went back to the queue uncharged and batching holds.
    ProofFailed {
        upto: usize,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Task {
    pub phase: Phase,
    pub gives: Vec<ContractId>,
    pub needs: Vec<ContractId>,
    pub after: Vec<TaskId>,
    pub attempts: u8,
    pub conflicts: u8,
    pub reviews: u8,
    /// Model tier on the build ladder: one up with each failed attempt.
    pub tier: u8,
    /// A harness process runs (or was asked to end and its exit is pending).
    pub live: bool,
    /// You took over the pane: never launched, ended or interrupted.
    pub paused: bool,
    /// An end came due while paused: it happens on resume.
    pub end_deferred: bool,
    /// Waiting on this need: its process ends and its slot is free.
    pub parked: Option<NeedId>,
    pub head: Head,
    /// (head, `fw/next` generation) the gate passed.
    pub gated: Option<(Head, Head)>,
    /// Generation of the one gate run we wait for (fencing).
    pub gate_for: Option<Head>,
    /// Head the reviewer approved, and head of the review we wait for.
    pub approved: Option<Head>,
    pub review_for: Option<Head>,
    /// Messages for this session with their senders, handed over only at a
    /// turn boundary or in its next launch prompt.
    pub inbox: Vec<(MsgId, Party)>,
    /// When the running turn started (cleared once reported stalled).
    pub turn_since: Option<u64>,
    /// The typed result of the last `fw done --json`.
    pub returns: Option<serde_json::Value>,
}

impl Task {
    /// Its worktree holds work main lacks, or its process still runs there.
    #[must_use]
    pub fn holds_worktree(&self) -> bool {
        self.phase.active() || self.live
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Merge {
    pub task: TaskId,
    pub head: Head,
    pub generation: Head,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct State {
    /// Harness processes that may run at once.
    pub slots: u8,
    /// Slot worktrees: `slots` plus spares, so a task parked on a need keeps
    /// its diff while a new task builds beside it.
    pub worktrees: u8,
    pub top_tier: u8,
    /// Latest time seen (ms), from `Tick`.
    pub now: u64,
    /// The accepted plan's tasks; a `TaskId` indexes `specs` and `tasks`.
    pub specs: Vec<TaskSpec>,
    pub contracts: Vec<String>,
    pub tasks: Vec<Task>,
    /// Frozen contracts and the owner's head that froze them.
    pub frozen: BTreeMap<ContractId, Head>,
    pub needs: BTreeMap<NeedId, Need>,
    pub next_need: NeedId,
    pub queue: VecDeque<TaskId>,
    /// The queue's head while it re-gates on the current `fw/next`.
    pub holder: Option<TaskId>,
    /// Every merge into `fw/next`, in order.
    pub merged: Vec<Merge>,
    /// Bumped on every change to `fw/next`; fences gates.
    pub generation: Head,
    /// Prefix of `merged` a batch proof passed: main points here.
    pub green: usize,
    /// The batch proof we wait for: (upto, generation).
    pub batch: Option<(usize, Head)>,
    /// Tasks rolled back by a red proof that blamed no one (an
    /// infrastructure failure): no batch runs again until `fw retry` or a
    /// merge of a task outside this set.
    pub held: BTreeSet<TaskId>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Event {
    /// Tasks for the plan: the first stage, or additions mid-run.
    PlanAdded {
        tasks: Vec<TaskSpec>,
    },
    /// A harness process ended (asked to, or crashed: the pane was lost).
    ProcessExited {
        task: TaskId,
    },
    /// `fw done`: the turn ended with a new head and the typed result.
    TurnDone {
        task: TaskId,
        head: Head,
        returns: Option<serde_json::Value>,
    },
    /// The turn ended with no `fw done` or `fw need` (after the hook's retries).
    TurnEmpty {
        task: TaskId,
    },
    /// A usage limit: costs no attempt; another profile takes over.
    Capped {
        task: TaskId,
        reset_at: u64,
    },
    GateResult {
        task: TaskId,
        head: Head,
        main: Head,
        pass: bool,
    },
    /// Rebasing onto `fw/next` before the gate hit a conflict.
    RebaseConflict {
        task: TaskId,
        main: Head,
    },
    Pause {
        task: TaskId,
    },
    Resume {
        task: TaskId,
    },
    /// The conductor restarted; `running` lists harness processes still alive.
    Restart {
        running: BTreeSet<TaskId>,
    },
    /// `fw retry`: a restart's re-runs, and batching held after an
    /// infrastructure failure goes again.
    Retry {
        running: BTreeSet<TaskId>,
    },
    /// The full proof on `fw/next` up to `upto` merges. On red, `culprit`
    /// picks the merge to drop (the first whose own light verify fails,
    /// counted from the first merge main lacks); `None` when every light
    /// verify passed: the proof's environment failed, and no one is charged.
    BatchResult {
        upto: usize,
        generation: Head,
        pass: bool,
        culprit: Option<usize>,
    },
    /// `fw send`. With `now` from the captain or you, a running turn is
    /// interrupted. A send to a task parked on a need is its answer.
    Send {
        from: Party,
        to: TaskId,
        msg: MsgId,
        now: bool,
    },
    /// `fw need`: the session ended its turn to wait for an answer.
    Need {
        task: TaskId,
        kind: NeedKind,
        msg: MsgId,
    },
    ReviewResult {
        task: TaskId,
        head: Head,
        approve: bool,
        agenda: MsgId,
    },
    /// The owner froze a contract (signatures and contract test) at `head`.
    Frozen {
        task: TaskId,
        contract: ContractId,
        head: Head,
    },
    /// The captain reopens a frozen contract while its owner still builds;
    /// `msg` tells the consumers that started what changed.
    Reopen {
        contract: ContractId,
        msg: MsgId,
    },
    Tick {
        now_ms: u64,
    },
    /// `fw amend` from the captain or you: the task's verify, claim or budget
    /// change from its next gate on, and `msg` tells its session what
    /// changed. Refused, changing nothing, when [`State::amend_refused`] says so.
    Amend {
        task: TaskId,
        change: Amendment,
        from: Party,
        msg: MsgId,
    },
    /// Tree mode: the one tree landed the session's work on main, past every
    /// gate. Main has it: the task is done and its session ends.
    Landed {
        task: TaskId,
    },
}

/// What `fw amend` changes; `None` keeps the plan's value.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Amendment {
    pub verify: Option<String>,
    /// New `touches` globs, with the claim the runtime expanded from them.
    pub touches: Option<(Vec<String>, BTreeSet<String>)>,
    pub budget: Option<u8>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Effect {
    /// Start or resume the session; `msgs` ride in its prompt. `freeze_first`:
    /// it gives contracts that are not frozen yet.
    Launch {
        task: TaskId,
        resume: bool,
        msgs: Vec<MsgId>,
        tier: u8,
        freeze_first: bool,
    },
    /// Hand messages over at the turn boundary (the Stop hook's reply).
    Deliver {
        task: TaskId,
        msgs: Vec<MsgId>,
    },
    /// End the running turn now; the session resumes with the message first.
    Interrupt {
        task: TaskId,
    },
    /// The addressee is finished or unknown: return the message to its sender.
    Bounce {
        msg: MsgId,
        task: TaskId,
        to: Party,
    },
    RunReview {
        task: TaskId,
        head: Head,
    },
    EndProcess {
        task: TaskId,
    },
    RunGate {
        task: TaskId,
        head: Head,
        main: Head,
    },
    MergeFastForward {
        task: TaskId,
        head: Head,
    },
    RunBatch {
        upto: usize,
        generation: Head,
    },
    /// Point main at the first `upto` merges of `fw/next`.
    AdvanceMain {
        upto: usize,
    },
    /// Rebuild `fw/next` as its first `keep` merges.
    ResetNext {
        keep: usize,
    },
    /// Usage cap: the same tier on another profile.
    Reprofile {
        task: TaskId,
        reset_at: u64,
    },
    /// A failed attempt: the next one runs one model tier up.
    Escalate {
        task: TaskId,
        tier: u8,
    },
    Notify {
        to: Party,
        notice: Notice,
    },
}

fn ix(id: TaskId) -> usize {
    id as usize
}

impl State {
    /// An empty run with `slots` process slots and `slots + spare` worktrees.
    #[must_use]
    pub fn new(slots: u8, spare: u8, top_tier: u8) -> Self {
        Self {
            slots,
            worktrees: slots.saturating_add(spare),
            top_tier,
            ..Self::default()
        }
    }

    #[must_use]
    pub fn task_id(&self, id: &str) -> Option<TaskId> {
        self.specs
            .iter()
            .position(|t| t.id == id)
            .map(|i| i as TaskId)
    }

    #[must_use]
    pub fn contract_id(&self, name: &str) -> Option<ContractId> {
        self.contracts
            .iter()
            .position(|c| c == name)
            .map(|i| i as ContractId)
    }

    #[must_use]
    pub fn task(&self, id: TaskId) -> Option<&Task> {
        self.tasks.get(ix(id))
    }

    #[must_use]
    pub fn owner(&self, c: ContractId) -> Option<TaskId> {
        self.tasks
            .iter()
            .position(|t| t.gives.contains(&c))
            .map(|i| i as TaskId)
    }

    /// A session that can answer a decision now: building, live, not parked.
    #[must_use]
    pub fn can_answer(&self, id: TaskId) -> bool {
        self.task(id)
            .is_some_and(|t| t.phase == Phase::Building && t.live && t.parked.is_none())
    }

    /// `review always`, or by default while a cheap model builds it.
    #[must_use]
    pub fn needs_review(&self, id: TaskId) -> bool {
        match self.specs[ix(id)].review {
            Review::Always => true,
            Review::Never => false,
            Review::Risky => self.tasks[ix(id)].tier < self.top_tier,
        }
    }

    /// Every contract it needs has an owner merged into `fw/next` (or on main).
    #[must_use]
    pub fn owners_merged(&self, id: TaskId) -> bool {
        self.tasks[ix(id)].needs.iter().all(|c| {
            self.owner(*c).is_some_and(|o| {
                o == id || matches!(self.tasks[ix(o)].phase, Phase::Merged | Phase::Done)
            })
        })
    }

    /// Ready to start: chains on main, needed contracts frozen, paths free.
    #[must_use]
    pub fn startable(&self, id: TaskId) -> bool {
        let t = &self.tasks[ix(id)];
        let paths = &self.specs[ix(id)].paths;
        t.phase == Phase::Ready
            && !t.paused
            && t.after
                .iter()
                .all(|a| self.tasks[ix(*a)].phase == Phase::Done)
            && t.needs
                .iter()
                .all(|c| t.gives.contains(c) || self.frozen.contains_key(c))
            && !self.tasks.iter().enumerate().any(|(o, u)| {
                o != ix(id) && u.phase.active() && !self.specs[o].paths.is_disjoint(paths)
            })
    }

    #[must_use]
    pub fn finished(&self) -> bool {
        self.tasks.iter().all(|t| t.phase.finished())
    }

    /// Task `id`'s spec with `change` applied.
    #[must_use]
    pub fn amended(&self, id: TaskId, change: &Amendment) -> Option<TaskSpec> {
        let mut spec = self.specs.get(ix(id))?.clone();
        if let Some(v) = &change.verify {
            spec.verify = Some(v.clone());
        }
        if let Some((touches, paths)) = &change.touches {
            spec.touches.clone_from(touches);
            spec.paths.clone_from(paths);
        }
        if let Some(b) = change.budget {
            spec.budget = b;
        }
        Some(spec)
    }

    /// Why `change` to task `id` is refused: the task merged or ended, the
    /// budget leaves no attempt, the whole plan with it fails the checker, or
    /// the task holds a claim that would overlap another active task's.
    #[must_use]
    pub fn amend_refused(&self, id: TaskId, change: &Amendment) -> Option<PlanError> {
        let Some(spec) = self.amended(id, change) else {
            return Some(PlanError::Closed(id.to_string()));
        };
        let t = &self.tasks[ix(id)];
        if matches!(t.phase, Phase::Merged | Phase::Done | Phase::Blocked) {
            return Some(PlanError::Closed(spec.id));
        }
        if spec.budget <= t.attempts {
            return Some(PlanError::BudgetSpent {
                task: spec.id,
                attempts: t.attempts,
            });
        }
        let mut plan = weave::Plan {
            tasks: self.specs.clone(),
            ..weave::Plan::default()
        };
        plan.tasks[ix(id)] = spec.clone();
        if let Err(e) = weave::check(&plan) {
            return Some(e);
        }
        let other = (0..self.tasks.len()).find(|o| {
            *o != ix(id)
                && t.phase.active()
                && self.tasks[*o].phase.active()
                && !self.specs[*o].paths.is_disjoint(&spec.paths)
        });
        other.map(|o| PlanError::Overlap {
            task: spec.id,
            with: self.specs[o].id.clone(),
        })
    }

    fn intern(&mut self, c: &str) -> ContractId {
        self.contract_id(c).unwrap_or_else(|| {
            self.contracts.push(c.to_string());
            (self.contracts.len() - 1) as ContractId
        })
    }

    /// Tasks waiting on `id`'s merge (chains) or freeze (needs): most first.
    fn dependents(&self, id: TaskId) -> usize {
        let gives = &self.tasks[ix(id)].gives;
        self.tasks
            .iter()
            .filter(|t| t.after.contains(&id) || t.needs.iter().any(|c| gives.contains(c)))
            .count()
    }
}

#[must_use]
pub fn step(mut s: State, ev: &Event) -> (State, Vec<Effect>) {
    let mut fx = Vec::new();
    let (generation, now) = (s.generation, s.now);
    match ev {
        Event::PlanAdded { tasks } => add_tasks(&mut s, tasks, &mut fx),
        Event::ProcessExited { task } => {
            if let Some(t) = s.tasks.get_mut(ix(*task)) {
                t.live = false;
                t.end_deferred = false;
                t.turn_since = None;
            }
        }
        Event::TurnDone {
            task,
            head,
            returns,
        } => {
            if let Some(t) = live_builder(&mut s, *task) {
                t.head = *head;
                t.returns.clone_from(returns);
                if t.inbox.is_empty() {
                    t.phase = Phase::Gating;
                    t.gate_for = Some(generation);
                    t.turn_since = None;
                    end_process(t, *task, &mut fx);
                    fx.push(Effect::RunGate {
                        task: *task,
                        head: *head,
                        main: generation,
                    });
                    // Done work carries its contracts: anything not frozen yet freezes here.
                    for c in t.gives.clone() {
                        s.frozen.entry(c).or_insert(*head);
                    }
                } else {
                    // Messages arrived during the turn: hand them over and go on.
                    deliver(t, *task, now, &mut fx);
                }
            }
        }
        Event::TurnEmpty { task } => {
            if let Some(t) = live_builder(&mut s, *task) {
                if t.inbox.is_empty() {
                    fail_attempt(&mut s, *task, &mut fx);
                } else {
                    // A steer's interrupt or a message ended the turn: no failure.
                    deliver(t, *task, now, &mut fx);
                }
            }
        }
        Event::Capped { task, reset_at } => {
            if let Some(t) = live_builder(&mut s, *task) {
                t.turn_since = None;
                end_process(t, *task, &mut fx);
                fx.push(Effect::Reprofile {
                    task: *task,
                    reset_at: *reset_at,
                });
            }
        }
        Event::GateResult {
            task,
            head,
            main,
            pass,
        } => {
            if awaited(&s, *task, Some(*head), *main) {
                let t = &mut s.tasks[ix(*task)];
                t.gate_for = None;
                t.gated = None;
                if *main != generation {
                    // `fw/next` moved while the gate ran: the result proves nothing.
                    t.phase = Phase::Queued;
                    enqueue(&mut s.queue, *task);
                } else if *pass {
                    t.gated = Some((*head, *main));
                    if s.needs_review(*task) && s.tasks[ix(*task)].approved != Some(*head) {
                        let t = &mut s.tasks[ix(*task)];
                        t.phase = Phase::Reviewing;
                        t.review_for = Some(*head);
                        fx.push(Effect::RunReview {
                            task: *task,
                            head: *head,
                        });
                    } else {
                        to_queue(&mut s, *task);
                    }
                } else {
                    fail_attempt(&mut s, *task, &mut fx);
                }
            }
        }
        Event::RebaseConflict { task, main } => {
            if awaited(&s, *task, None, *main) {
                let t = &mut s.tasks[ix(*task)];
                t.gate_for = None;
                t.gated = None;
                t.conflicts += 1;
                if t.conflicts > MAX_CONFLICTS {
                    block(t, *task, Why::Conflicts, &mut fx);
                } else {
                    // The same session resumes with the conflict to resolve.
                    t.phase = Phase::Building;
                }
            }
        }
        Event::Pause { task } => {
            if let Some(t) = s.tasks.get_mut(ix(*task)) {
                t.paused = true;
            }
        }
        Event::Resume { task } => {
            if let Some(t) = s.tasks.get_mut(ix(*task)) {
                t.paused = false;
                if std::mem::take(&mut t.end_deferred) && t.live {
                    fx.push(Effect::EndProcess { task: *task });
                }
            }
        }
        Event::Restart { running } => restart(&mut s, running, &mut fx),
        Event::Retry { running } => {
            s.held.clear();
            restart(&mut s, running, &mut fx);
        }
        Event::BatchResult {
            upto,
            generation: g,
            pass,
            culprit,
        } => {
            if s.batch == Some((*upto, *g)) {
                s.batch = None;
                if *pass {
                    for m in &s.merged[s.green..*upto] {
                        s.tasks[ix(m.task)].phase = Phase::Done;
                    }
                    s.green = *upto;
                    fx.push(Effect::AdvanceMain { upto: *upto });
                } else if let Some(c) = culprit {
                    let at = s.green + c % (*upto - s.green);
                    roll_back(&mut s, at, true, &mut fx);
                } else {
                    s.held = s.merged[s.green..].iter().map(|m| m.task).collect();
                    let green = s.green;
                    roll_back(&mut s, green, false, &mut fx);
                    fx.push(Effect::Notify {
                        to: Party::Captain,
                        notice: Notice::ProofFailed { upto: *upto },
                    });
                }
            }
        }
        Event::Send {
            from,
            to,
            msg,
            now: urgent,
        } => match s.tasks.get_mut(ix(*to)) {
            Some(t) if !t.phase.finished() => {
                t.inbox.push((*msg, *from));
                if let Some(n) = t.parked.take() {
                    // The answer: the first one wins; the session resumes with it.
                    s.needs.remove(&n);
                } else if *urgent
                    && t.phase == Phase::Building
                    && t.live
                    && !t.paused
                    && !matches!(from, Party::Task(_))
                {
                    fx.push(Effect::Interrupt { task: *to });
                }
            }
            _ => fx.push(Effect::Bounce {
                msg: *msg,
                task: *to,
                to: *from,
            }),
        },
        Event::Need { task, kind, msg } => {
            if live_builder(&mut s, *task).is_some() {
                let to = match kind {
                    NeedKind::Decision(c) => match s.owner(*c) {
                        Some(o) if o != *task && s.can_answer(o) => Party::Task(o),
                        _ => Party::Captain,
                    },
                    NeedKind::Help => Party::Captain,
                };
                let n = s.next_need;
                s.next_need += 1;
                s.needs.insert(
                    n,
                    Need {
                        from: *task,
                        kind: *kind,
                        msg: *msg,
                        to,
                        since: now,
                    },
                );
                let t = &mut s.tasks[ix(*task)];
                t.parked = Some(n);
                t.turn_since = None;
                end_process(t, *task, &mut fx);
                fx.push(Effect::Notify {
                    to,
                    notice: Notice::Need {
                        need: n,
                        task: *task,
                        msg: *msg,
                    },
                });
            }
        }
        Event::ReviewResult {
            task,
            head,
            approve,
            agenda,
        } => {
            if let Some(t) = s.tasks.get_mut(ix(*task))
                && t.phase == Phase::Reviewing
                && t.review_for == Some(*head)
                && t.head == *head
            {
                t.review_for = None;
                if *approve {
                    t.approved = Some(*head);
                    to_queue(&mut s, *task);
                } else {
                    t.reviews += 1;
                    t.gated = None;
                    if t.reviews > MAX_REVIEWS {
                        block(t, *task, Why::Reviews, &mut fx);
                    } else {
                        // The author resumes with the reviewer's agenda.
                        t.inbox.push((*agenda, Party::Captain));
                        t.phase = Phase::Building;
                    }
                }
            }
        }
        Event::Frozen {
            task,
            contract,
            head,
        } => {
            if s.owner(*contract) == Some(*task) && s.tasks[ix(*task)].phase == Phase::Building {
                s.frozen.entry(*contract).or_insert(*head);
            }
        }
        Event::Reopen { contract, msg } => reopen(&mut s, *contract, *msg),
        Event::Tick { now_ms } => tick(&mut s, *now_ms, &mut fx),
        Event::Landed { task } => {
            if let Some(t) = s.tasks.get_mut(ix(*task))
                && !t.phase.finished()
            {
                t.phase = Phase::Done;
                t.turn_since = None;
                if let Some(n) = t.parked.take() {
                    s.needs.remove(&n);
                }
                let head = t.head;
                end_process(t, *task, &mut fx);
                // Main has it: a merge main already holds, and main changed.
                s.generation += 1;
                s.merged.insert(
                    s.green,
                    Merge {
                        task: *task,
                        head,
                        generation: s.generation,
                    },
                );
                s.green += 1;
            }
        }
        Event::Amend {
            task,
            change,
            from,
            msg,
        } => match s.amend_refused(*task, change) {
            Some(e) => fx.push(Effect::Notify {
                to: Party::Captain,
                notice: Notice::PlanRefused(e),
            }),
            None => {
                s.specs[ix(*task)] = s.amended(*task, change).expect("checked");
                s.tasks[ix(*task)].inbox.push((*msg, *from));
            }
        },
    }
    finish(s, fx)
}

/// Check the whole plan with the additions; a refused addition changes nothing.
fn add_tasks(s: &mut State, new: &[TaskSpec], fx: &mut Vec<Effect>) {
    let mut plan = weave::Plan {
        tasks: s.specs.clone(),
        ..weave::Plan::default()
    };
    plan.tasks.extend(new.iter().cloned());
    if let Err(e) = weave::check(&plan) {
        fx.push(Effect::Notify {
            to: Party::Captain,
            notice: Notice::PlanRefused(e),
        });
        return;
    }
    s.specs = plan.tasks;
    for spec in new {
        let gives = spec.gives.iter().map(|c| s.intern(c)).collect();
        let needs = spec.needs.iter().map(|c| s.intern(c)).collect();
        let after = spec
            .after
            .iter()
            .map(|a| s.task_id(a).expect("checked"))
            .collect();
        s.tasks.push(Task {
            phase: Phase::Ready,
            gives,
            needs,
            after,
            attempts: 0,
            conflicts: 0,
            reviews: 0,
            tier: 0,
            live: false,
            paused: false,
            end_deferred: false,
            parked: None,
            head: 0,
            gated: None,
            gate_for: None,
            approved: None,
            review_for: None,
            inbox: Vec::new(),
            turn_since: None,
            returns: None,
        });
    }
}

fn restart(s: &mut State, running: &BTreeSet<TaskId>, fx: &mut Vec<Effect>) {
    // Gate, batch and review runs died with the old process; live harnesses
    // are adopted, and any that should have ended are ended again.
    s.batch = None;
    let generation = s.generation;
    for (i, t) in s.tasks.iter_mut().enumerate() {
        let id = i as TaskId;
        t.live = running.contains(&id);
        if !t.live {
            t.end_deferred = false;
            t.turn_since = None;
        }
        match t.phase {
            Phase::Gating => {
                t.gate_for = Some(generation);
                fx.push(Effect::RunGate {
                    task: id,
                    head: t.head,
                    main: generation,
                });
            }
            Phase::Reviewing => {
                t.review_for = Some(t.head);
                fx.push(Effect::RunReview {
                    task: id,
                    head: t.head,
                });
            }
            _ => {}
        }
        if t.live && (t.phase != Phase::Building || t.parked.is_some()) {
            end_process(t, id, fx);
        }
    }
}

/// The owner rewrites the contract; consumers that started hear what changed,
/// and any whose gate or review ran against the old version builds again.
fn reopen(s: &mut State, c: ContractId, msg: MsgId) {
    let Some(o) = s.owner(c) else { return };
    if !s.frozen.contains_key(&c) || s.tasks[ix(o)].phase != Phase::Building {
        return;
    }
    s.frozen.remove(&c);
    for i in 0..s.tasks.len() {
        let id = i as TaskId;
        let t = &mut s.tasks[i];
        if id == o || !t.needs.contains(&c) {
            continue;
        }
        match t.phase {
            Phase::Building => t.inbox.push((msg, Party::Captain)),
            Phase::Gating | Phase::Reviewing | Phase::Queued | Phase::Held => {
                t.inbox.push((msg, Party::Captain));
                t.phase = Phase::Building;
                t.gated = None;
                t.gate_for = None;
                t.approved = None;
                t.review_for = None;
            }
            _ => {}
        }
    }
}

fn tick(s: &mut State, now_ms: u64, fx: &mut Vec<Effect>) {
    s.now = s.now.max(now_ms);
    let now = s.now;
    for (n, need) in &mut s.needs {
        if need.to != Party::You && now - need.since >= NEED_RUNG_MS {
            // One rung up: owner -> captain -> you. You never time out.
            need.to = if need.to == Party::Captain {
                Party::You
            } else {
                Party::Captain
            };
            need.since = now;
            fx.push(Effect::Notify {
                to: need.to,
                notice: Notice::Need {
                    need: *n,
                    task: need.from,
                    msg: need.msg,
                },
            });
        }
    }
    for (i, t) in s.tasks.iter_mut().enumerate() {
        if t.turn_since.is_some_and(|since| now - since >= STALL_MS) {
            t.turn_since = None;
            fx.push(Effect::Notify {
                to: Party::Captain,
                notice: Notice::Stalled { task: i as TaskId },
            });
        }
    }
}

fn finish(mut s: State, mut fx: Vec<Effect>) -> (State, Vec<Effect>) {
    while settle(&mut s, &mut fx) | advance_queue(&mut s, &mut fx) {}
    reroute(&mut s, &mut fx);
    launch_ready(&mut s, &mut fx);
    let fresh = s.merged[s.green..]
        .iter()
        .any(|m| !s.held.contains(&m.task));
    if s.batch.is_none() && fresh {
        s.held.clear();
        s.batch = Some((s.merged.len(), s.generation));
        fx.push(Effect::RunBatch {
            upto: s.merged.len(),
            generation: s.generation,
        });
    }
    // Work that ended for good returns its unread messages.
    for (i, t) in s.tasks.iter_mut().enumerate() {
        if t.phase.finished() {
            for (msg, to) in t.inbox.drain(..) {
                fx.push(Effect::Bounce {
                    msg,
                    task: i as TaskId,
                    to,
                });
            }
        }
    }
    (s, fx)
}

/// Held consumers move on once their owners merged, or block with them; a
/// task waiting to start on a blocked task blocks too. True if anything moved.
fn settle(s: &mut State, fx: &mut Vec<Effect>) -> bool {
    let mut moved = false;
    loop {
        let mut changed = false;
        for i in 0..s.tasks.len() {
            let id = i as TaskId;
            let t = &s.tasks[i];
            let held = t.phase == Phase::Held;
            if !held && t.phase != Phase::Ready {
                continue;
            }
            let owners = t
                .needs
                .iter()
                .filter_map(|c| s.owner(*c))
                .filter(|o| *o != id);
            let chains = if held { Vec::new() } else { t.after.clone() };
            let upstream = owners
                .chain(chains)
                .find(|u| s.tasks[ix(*u)].phase == Phase::Blocked);
            if let Some(u) = upstream {
                block(&mut s.tasks[i], id, Why::Upstream(u), fx);
                changed = true;
            } else if held && s.owners_merged(id) {
                s.tasks[i].phase = Phase::Queued;
                enqueue(&mut s.queue, id);
                changed = true;
            }
        }
        if !changed {
            return moved;
        }
        moved = true;
    }
}

/// Needs addressed to a task that can no longer answer move to the captain.
fn reroute(s: &mut State, fx: &mut Vec<Effect>) {
    let stale: Vec<NeedId> = s
        .needs
        .iter()
        .filter(|(_, n)| matches!(n.to, Party::Task(o) if !s.can_answer(o)))
        .map(|(k, _)| *k)
        .collect();
    for k in stale {
        let n = s.needs.get_mut(&k).expect("listed");
        n.to = Party::Captain;
        n.since = s.now;
        fx.push(Effect::Notify {
            to: Party::Captain,
            notice: Notice::Need {
                need: k,
                task: n.from,
                msg: n.msg,
            },
        });
    }
}

/// Drop the merge at `at` and everything after it from `fw/next`. With
/// `charge`, that first merge is the culprit and loses an attempt; every
/// other one re-enters the queue to re-gate.
fn roll_back(s: &mut State, at: usize, charge: bool, fx: &mut Vec<Effect>) {
    let tail = s.merged.split_off(at);
    s.generation += 1;
    fx.push(Effect::ResetNext { keep: at });
    for (i, m) in tail.into_iter().enumerate() {
        let t = &mut s.tasks[ix(m.task)];
        t.gated = None;
        t.gate_for = None;
        if charge && i == 0 {
            fail_attempt(s, m.task, fx);
        } else {
            t.phase = Phase::Queued;
            enqueue(&mut s.queue, m.task);
        }
    }
    // Gates in flight ran on the old `fw/next`: tasks still gating re-run.
    let generation = s.generation;
    for (i, t) in s.tasks.iter_mut().enumerate() {
        if t.phase == Phase::Gating {
            t.gate_for = Some(generation);
            fx.push(Effect::RunGate {
                task: i as TaskId,
                head: t.head,
                main: generation,
            });
        }
    }
}

fn live_builder(s: &mut State, id: TaskId) -> Option<&mut Task> {
    s.tasks
        .get_mut(ix(id))
        .filter(|t| t.phase == Phase::Building && t.live && t.parked.is_none())
}

fn awaited(s: &State, id: TaskId, head: Option<Head>, main: Head) -> bool {
    s.task(id).is_some_and(|t| {
        t.phase == Phase::Gating && t.gate_for == Some(main) && head.is_none_or(|h| h == t.head)
    })
}

fn deliver(t: &mut Task, id: TaskId, now: u64, fx: &mut Vec<Effect>) {
    t.turn_since = Some(now);
    fx.push(Effect::Deliver {
        task: id,
        msgs: t.inbox.drain(..).map(|(m, _)| m).collect(),
    });
}

/// Ask the process to end, unless you hold the pane: then it ends on resume.
fn end_process(t: &mut Task, id: TaskId, fx: &mut Vec<Effect>) {
    if t.live && t.paused {
        t.end_deferred = true;
    } else if t.live {
        fx.push(Effect::EndProcess { task: id });
    }
}

fn block(t: &mut Task, id: TaskId, why: Why, fx: &mut Vec<Effect>) {
    t.phase = Phase::Blocked;
    fx.push(Effect::Notify {
        to: Party::Captain,
        notice: Notice::Blocked { task: id, why },
    });
}

fn fail_attempt(s: &mut State, id: TaskId, fx: &mut Vec<Effect>) {
    let (budget, top) = (s.specs[ix(id)].budget, s.top_tier);
    let t = &mut s.tasks[ix(id)];
    t.attempts += 1;
    end_process(t, id, fx);
    if t.attempts >= budget {
        block(t, id, Why::Attempts, fx);
    } else {
        t.phase = Phase::Building;
        if t.tier < top {
            t.tier += 1;
            fx.push(Effect::Escalate {
                task: id,
                tier: t.tier,
            });
        }
    }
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

/// Gate passed (and approved): queue it, or hold it until its owners merged.
fn to_queue(s: &mut State, id: TaskId) {
    if s.owners_merged(id) {
        s.tasks[ix(id)].phase = Phase::Queued;
        enqueue(&mut s.queue, id);
    } else {
        s.tasks[ix(id)].phase = Phase::Held;
    }
}

/// Merge the queue's head when its gate is current, else hold `fw/next` while
/// it re-gates. A holder or head that left the queue's phases (merged, held,
/// failed, in review) is dropped here. True if anything merged or was held,
/// so a held task whose owner blocked is settled in the same step.
fn advance_queue(s: &mut State, fx: &mut Vec<Effect>) -> bool {
    let mut moved = false;
    loop {
        let Some(id) = s.holder.or_else(|| s.queue.front().copied()) else {
            return moved;
        };
        let t = &s.tasks[ix(id)];
        match t.phase {
            Phase::Gating if s.holder == Some(id) => return moved,
            Phase::Queued if !s.owners_merged(id) => {
                to_queue(s, id);
                moved = true;
            }
            Phase::Queued if t.gated == Some((t.head, s.generation)) => {
                let head = t.head;
                s.merged.push(Merge {
                    task: id,
                    head,
                    generation: s.generation,
                });
                s.generation += 1;
                s.tasks[ix(id)].phase = Phase::Merged;
                fx.push(Effect::MergeFastForward { task: id, head });
                moved = true;
            }
            Phase::Queued => {
                s.holder = Some(id);
                let generation = s.generation;
                let t = &mut s.tasks[ix(id)];
                t.phase = Phase::Gating;
                t.gate_for = Some(generation);
                fx.push(Effect::RunGate {
                    task: id,
                    head: t.head,
                    main: generation,
                });
                return moved;
            }
            _ => leave_queue(s, id),
        }
    }
}

/// Answered and failed tasks resume before anything new starts; new tasks
/// start most-unblocking first. A resume needs a process slot (its worktree
/// is its own); a start needs a process slot and a free worktree.
fn launch_ready(s: &mut State, fx: &mut Vec<Effect>) {
    let live = s.tasks.iter().filter(|t| t.live).count();
    let held = s.tasks.iter().filter(|t| t.holds_worktree()).count();
    let mut procs = usize::from(s.slots).saturating_sub(live);
    let mut trees = usize::from(s.worktrees).saturating_sub(held);
    let mut order: Vec<TaskId> = (0..s.tasks.len() as TaskId).collect();
    order.sort_by_key(|id| {
        (
            s.tasks[ix(*id)].phase != Phase::Building,
            std::cmp::Reverse(s.dependents(*id)),
            *id,
        )
    });
    for id in order {
        if procs == 0 {
            return;
        }
        let t = &s.tasks[ix(id)];
        let resume = t.phase == Phase::Building && !t.live && !t.paused && t.parked.is_none();
        if !resume && (trees == 0 || !s.startable(id)) {
            continue;
        }
        let freeze_first = t.gives.iter().any(|c| !s.frozen.contains_key(c));
        let now = s.now;
        let t = &mut s.tasks[ix(id)];
        t.phase = Phase::Building;
        t.live = true;
        t.turn_since = Some(now);
        procs -= 1;
        if !resume {
            trees -= 1;
        }
        let msgs = t.inbox.drain(..).map(|(m, _)| m).collect();
        fx.push(Effect::Launch {
            task: id,
            resume,
            msgs,
            tier: t.tier,
            freeze_first,
        });
    }
}
