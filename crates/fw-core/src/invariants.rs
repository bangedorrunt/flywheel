//! The conductor's rules as functions, named after the properties in
//! `spec/conductor/conductor.spock`, plus the Weave rules. A [`Ledger`] plays
//! the world's side of a run (processes, turn boundaries, `fw/next`, main,
//! gate / review / batch answers, message hand-overs) and [`Ledger::observe`]
//! checks every rule after each step.

use crate::conductor::{
    Effect, Event, Head, MAX_CONFLICTS, MAX_REVIEWS, Merge, MsgId, NEED_RUNG_MS, NeedKind, Notice,
    Party, Phase, State, TaskId,
};
use crate::weave::Review;
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone, Debug, Default)]
pub struct Ledger {
    /// Harness processes alive (one asked to end still holds its slot).
    pub live: BTreeSet<TaskId>,
    /// Tasks holding a slot worktree: from their first launch until they
    /// finished and their process exited.
    pub trees: BTreeSet<TaskId>,
    /// Processes in the middle of a turn.
    pub working: BTreeSet<TaskId>,
    /// Turns interrupted by a steer that have not ended yet.
    pub stopped: BTreeSet<TaskId>,
    pub gate_passes: BTreeSet<(TaskId, Head, Head)>,
    /// (task, head) a review was started for, and the approvals given.
    pub must_review: BTreeSet<(TaskId, Head)>,
    pub approvals: BTreeSet<(TaskId, Head)>,
    pub batch_passes: BTreeSet<(usize, Head)>,
    /// Merges a red proof of unchanged code named as the culprit.
    pub blamed: BTreeSet<Merge>,
    /// `fw/next` as the world holds it, its change count, the count just
    /// after the last rollback, and how much of it main holds.
    pub next: Vec<TaskId>,
    pub wgen: Head,
    pub reset_at: Head,
    pub main: usize,
    /// Hand-overs (in a prompt, at a boundary, or back to the sender) per
    /// (message, addressee); every pair seen waiting in an inbox; pairs sent
    /// to a building task; pairs returned.
    pub out: BTreeMap<(MsgId, TaskId), u8>,
    pub seen: BTreeSet<(MsgId, TaskId)>,
    pub must_read: BTreeSet<(MsgId, TaskId)>,
    pub bounced: BTreeSet<(MsgId, TaskId)>,
}

impl Ledger {
    /// Apply one step to the world and check every rule. `l` must have seen
    /// every earlier step of the run, starting from `State::new`.
    pub fn observe(
        &mut self,
        before: &State,
        ev: &Event,
        after: &State,
        fx: &[Effect],
    ) -> Result<(), String> {
        let fail = |rule: &str| Err(format!("{rule} broken by {ev:?}"));
        let steps: [(&str, bool); 8] = [
            (
                "cap_costs_no_attempt",
                cap_costs_no_attempt(before, ev, after),
            ),
            (
                "no_attempt_without_culprit",
                no_attempt_without_culprit(before, ev, after),
            ),
            (
                "steer_costs_no_attempt",
                steer_costs_no_attempt(self, before, ev, after),
            ),
            ("main_moves_on_proof", main_moves_on_proof(self, ev, fx)),
            ("rollback_on_red", rollback_on_red(self, before, ev, fx)),
            (
                "start_after_chains_and_freeze",
                start_after_chains_and_freeze(after, fx),
            ),
            (
                "reopen_reaches_consumers",
                reopen_reaches_consumers(before, ev, after, fx),
            ),
            ("resume_before_start", resume_before_start(after, fx)),
        ];
        if let Some((rule, _)) = steps.iter().find(|(_, ok)| !ok) {
            return fail(rule);
        }
        self.event(before, ev);
        for e in fx {
            if !one_process(self, e) {
                return fail("one_process");
            }
            if !no_paused_launch(after, e) {
                return fail("no_paused_launch");
            }
            if !turn_boundary_only(self, e) {
                return fail("turn_boundary_only");
            }
            if !need_to_an_answerer(after, e) {
                return fail("need_to_an_answerer");
            }
            self.effect(e);
        }
        for (i, t) in after.tasks.iter().enumerate() {
            self.seen
                .extend(t.inbox.iter().map(|(m, _)| (*m, i as TaskId)));
        }
        let live = &self.live;
        self.trees
            .retain(|t| !after.tasks[*t as usize].phase.finished() || live.contains(t));
        let rules: [(&str, bool); 20] = [
            ("procs_within_slots", procs_within_slots(self, after)),
            ("worktrees_within_pool", worktrees_within_pool(self, after)),
            ("path_claims_disjoint", path_claims_disjoint(after)),
            ("merge_on_passed_gate", merge_on_passed_gate(self, after)),
            ("merges_in_order", merges_in_order(after)),
            ("gen_tracks_next", gen_tracks_next(self, after)),
            ("holder_only_while_gating", holder_only_while_gating(after)),
            ("queue_hold", queue_hold(after)),
            ("main_kept", main_kept(after)),
            (
                "main_never_holds_blamed",
                main_never_holds_blamed(self, after),
            ),
            ("next_consistent", next_consistent(self, after)),
            ("bounded", bounded(after)),
            ("delivered_once", delivered_once(self, after)),
            ("no_message_lost", no_message_lost(self, after)),
            ("building_msgs_read", building_msgs_read(self)),
            ("finished_inbox_empty", finished_inbox_empty(after)),
            ("review_before_merge", review_before_merge(self, after)),
            ("consumer_after_owner", consumer_after_owner(after)),
            ("need_routing", need_routing(after)),
            ("tier_tracks_attempts", tier_tracks_attempts(after)),
        ];
        match rules.iter().find(|(_, ok)| !ok) {
            Some((rule, _)) => fail(rule),
            None => Ok(()),
        }
    }

    fn event(&mut self, before: &State, ev: &Event) {
        match ev {
            Event::ProcessExited { task } => {
                self.live.remove(task);
                self.working.remove(task);
                self.stopped.remove(task);
            }
            Event::TurnDone { task, .. }
            | Event::TurnEmpty { task }
            | Event::Need { task, .. }
            | Event::Capped { task, .. } => {
                self.working.remove(task);
                self.stopped.remove(task);
            }
            Event::Restart { running } | Event::Retry { running } => {
                self.live.retain(|t| running.contains(t));
                self.working.retain(|t| running.contains(t));
                self.stopped.retain(|t| running.contains(t));
            }
            Event::GateResult {
                task,
                head,
                main,
                pass: true,
            } => {
                self.gate_passes.insert((*task, *head, *main));
            }
            Event::ReviewResult {
                task,
                head,
                approve: true,
                ..
            } => {
                self.approvals.insert((*task, *head));
            }
            Event::BatchResult {
                upto,
                generation,
                pass,
                culprit,
            } => {
                if *pass {
                    self.batch_passes.insert((*upto, *generation));
                } else if let Some(culprit) = culprit
                    && *generation >= self.reset_at
                    && *upto > self.main
                    && *upto <= before.merged.len()
                {
                    self.blamed
                        .insert(before.merged[self.main + culprit % (upto - self.main)]);
                }
            }
            // Tree mode: the tree gated the session's work and put it on
            // main, past what main held.
            Event::Landed { task } if before.task(*task).is_some_and(|t| !t.phase.finished()) => {
                let head = before.tasks[*task as usize].head;
                self.gate_passes
                    .insert((*task, head, before.generation + 1));
                self.next.insert(self.main, *task);
                self.wgen += 1;
                self.main += 1;
                self.working.remove(task);
            }
            Event::Send { to, msg, .. }
                if before.task(*to).is_some_and(|t| t.phase == Phase::Building) =>
            {
                self.must_read.insert((*msg, *to));
            }
            _ => {}
        }
    }

    fn effect(&mut self, e: &Effect) {
        let mut hand = |m: MsgId, t: TaskId| *self.out.entry((m, t)).or_default() += 1;
        match e {
            Effect::Launch { task, msgs, .. } => {
                msgs.iter().for_each(|m| hand(*m, *task));
                self.live.insert(*task);
                self.working.insert(*task);
                self.trees.insert(*task);
            }
            Effect::Deliver { task, msgs } => {
                msgs.iter().for_each(|m| hand(*m, *task));
                self.working.insert(*task);
            }
            Effect::Interrupt { task } => {
                self.stopped.insert(*task);
            }
            Effect::Bounce { msg, task, .. } => {
                hand(*msg, *task);
                self.bounced.insert((*msg, *task));
            }
            Effect::RunReview { task, head } => {
                self.must_review.insert((*task, *head));
            }
            Effect::MergeFastForward { task, .. } => {
                self.next.push(*task);
                self.wgen += 1;
            }
            Effect::AdvanceMain { upto } => self.main = *upto,
            Effect::ResetNext { keep } => {
                self.next.truncate(*keep);
                self.wgen += 1;
                self.reset_at = self.wgen;
            }
            _ => {}
        }
    }
}

fn task_of(e: &Effect) -> Option<TaskId> {
    match e {
        Effect::Launch { task, .. } | Effect::EndProcess { task } | Effect::Interrupt { task } => {
            Some(*task)
        }
        _ => None,
    }
}

// ------------------------------------------------------------ effect rules

/// Never two harness processes on one task's session.
#[must_use]
pub fn one_process(l: &Ledger, e: &Effect) -> bool {
    !matches!(e, Effect::Launch { task, .. } if l.live.contains(task))
}

/// A paused task (you took over its pane) is never launched, ended or interrupted.
#[must_use]
pub fn no_paused_launch(after: &State, e: &Effect) -> bool {
    task_of(e).is_none_or(|t| !after.task(t).is_some_and(|t| t.paused))
}

/// A message reaches a session only at a turn boundary or in its launch
/// prompt; an interrupt only goes to a live process.
#[must_use]
pub fn turn_boundary_only(l: &Ledger, e: &Effect) -> bool {
    match e {
        Effect::Deliver { task, msgs } => {
            !msgs.is_empty() && l.live.contains(task) && !l.working.contains(task)
        }
        Effect::Interrupt { task } => l.live.contains(task),
        _ => true,
    }
}

/// Weave: a need is put to a task only while that task can answer it.
#[must_use]
pub fn need_to_an_answerer(after: &State, e: &Effect) -> bool {
    !matches!(e, Effect::Notify { to: Party::Task(o), notice: Notice::Need { .. } } if !after.can_answer(*o))
}

// ------------------------------------------------------------ step rules

/// A usage cap never costs an attempt.
#[must_use]
pub fn cap_costs_no_attempt(before: &State, ev: &Event, after: &State) -> bool {
    !matches!(ev, Event::Capped { .. })
        || before
            .tasks
            .iter()
            .zip(&after.tasks)
            .all(|(a, b)| a.attempts == b.attempts)
}

/// A batch result charges an attempt only to the culprit of a red proof we
/// wait for: a red proof that names none (its environment failed) charges no one.
#[must_use]
pub fn no_attempt_without_culprit(before: &State, ev: &Event, after: &State) -> bool {
    let Event::BatchResult {
        upto,
        generation,
        pass,
        culprit,
    } = ev
    else {
        return true;
    };
    let awaited = before.batch == Some((*upto, *generation));
    let blamed = culprit
        .filter(|_| awaited && !pass)
        .map(|c| before.merged[before.green + c % (upto - before.green)].task);
    before
        .tasks
        .iter()
        .zip(&after.tasks)
        .enumerate()
        .all(|(i, (a, b))| a.attempts == b.attempts || blamed == Some(i as TaskId))
}

/// A steer interrupt (stop, then resume with the message) never costs an attempt.
#[must_use]
pub fn steer_costs_no_attempt(l: &Ledger, before: &State, ev: &Event, after: &State) -> bool {
    match ev {
        Event::TurnEmpty { task } if l.stopped.contains(task) => {
            before.task(*task).map(|t| t.attempts) == after.task(*task).map(|t| t.attempts)
        }
        _ => true,
    }
}

/// Main only moves forward, within `fw/next`, over merges that a batch proof
/// passed on unchanged code (a pass for (upto, generation) with no rollback since generation).
#[must_use]
pub fn main_moves_on_proof(l: &Ledger, ev: &Event, fx: &[Effect]) -> bool {
    fx.iter().all(|e| match e {
        Effect::AdvanceMain { upto } => {
            let proven = |u: usize, g: Head| u == *upto && g >= l.reset_at && g <= l.wgen;
            let now = matches!(ev, Event::BatchResult { upto: u, generation: g, pass: true, .. } if proven(*u, *g));
            *upto > l.main && *upto <= l.next.len() && (now || l.batch_passes.iter().any(|(u, g)| proven(*u, *g)))
        }
        _ => true,
    })
}

/// `fw/next` is rolled back only on a red proof of the batch we wait for, and
/// never below what main holds.
#[must_use]
pub fn rollback_on_red(l: &Ledger, before: &State, ev: &Event, fx: &[Effect]) -> bool {
    fx.iter().all(|e| match e {
        Effect::ResetNext { keep } => {
            *keep >= l.main
                && matches!(ev, Event::BatchResult { upto, generation, pass: false, .. } if before.batch == Some((*upto, *generation)))
        }
        _ => true,
    })
}

/// Weave: no task starts before its chains are on main and the contracts it
/// needs are frozen.
#[must_use]
pub fn start_after_chains_and_freeze(after: &State, fx: &[Effect]) -> bool {
    fx.iter().all(|e| match e {
        Effect::Launch {
            task,
            resume: false,
            ..
        } => {
            let t = &after.tasks[*task as usize];
            t.after
                .iter()
                .all(|a| after.tasks[*a as usize].phase == Phase::Done)
                && t.needs
                    .iter()
                    .all(|c| t.gives.contains(c) || after.frozen.contains_key(c))
        }
        _ => true,
    })
}

/// Weave: a task parked on a need that was answered (or any task waiting to
/// resume) launches before a new task starts.
#[must_use]
pub fn resume_before_start(after: &State, fx: &[Effect]) -> bool {
    let starts = fx
        .iter()
        .any(|e| matches!(e, Effect::Launch { resume: false, .. }));
    !starts
        || after
            .tasks
            .iter()
            .all(|t| !(t.phase == Phase::Building && !t.live && !t.paused && t.parked.is_none()))
}

/// Weave: a reopen while the owner builds unfreezes the contract, and reaches
/// every consumer that started: each hears what changed, and none keeps a
/// gate or review against the old version.
#[must_use]
pub fn reopen_reaches_consumers(before: &State, ev: &Event, after: &State, fx: &[Effect]) -> bool {
    let Event::Reopen { contract, msg } = ev else {
        return true;
    };
    let owner = before.owner(*contract);
    let building = owner.is_some_and(|o| before.tasks[o as usize].phase == Phase::Building);
    if !before.frozen.contains_key(contract) || !building {
        return after.frozen == before.frozen;
    }
    if after.frozen.contains_key(contract) {
        return false;
    }
    let told = |id: TaskId| {
        after.tasks[id as usize].inbox.iter().any(|(m, _)| m == msg)
            || fx.iter().any(|e| {
                matches!(e, Effect::Launch { task, msgs, .. } | Effect::Deliver { task, msgs }
                    if *task == id && msgs.contains(msg))
            })
    };
    before.tasks.iter().enumerate().all(|(i, t)| {
        let id = i as TaskId;
        let started = matches!(
            t.phase,
            Phase::Building | Phase::Gating | Phase::Reviewing | Phase::Queued | Phase::Held
        );
        !started
            || owner == Some(id)
            || !t.needs.contains(contract)
            || (after.tasks[i].phase == Phase::Building
                && after.tasks[i].gated.is_none()
                && told(id))
    })
}

// ------------------------------------------------------------ state rules

/// Never more harness processes than slots (an ending one still holds its slot).
#[must_use]
pub fn procs_within_slots(l: &Ledger, s: &State) -> bool {
    l.live.len() <= usize::from(s.slots)
        && s.tasks.iter().filter(|t| t.live).count() <= usize::from(s.slots)
}

/// Never more tasks holding a slot worktree than the pool has: a parked task
/// keeps its worktree (and its diff) while its process slot runs another.
#[must_use]
pub fn worktrees_within_pool(l: &Ledger, s: &State) -> bool {
    l.trees.len() <= usize::from(s.worktrees)
        && s.tasks.iter().filter(|t| t.holds_worktree()).count() <= usize::from(s.worktrees)
}

/// Never two active tasks claiming the same paths; a merged task keeps its
/// claim until main has it.
#[must_use]
pub fn path_claims_disjoint(s: &State) -> bool {
    let active: Vec<usize> = (0..s.tasks.len())
        .filter(|i| s.tasks[*i].phase.active())
        .collect();
    active.iter().enumerate().all(|(k, a)| {
        active[k + 1..]
            .iter()
            .all(|b| s.specs[*a].paths.is_disjoint(&s.specs[*b].paths))
    })
}

/// Every merge into `fw/next` is on a gate that passed for that exact head
/// and `fw/next` generation.
#[must_use]
pub fn merge_on_passed_gate(l: &Ledger, s: &State) -> bool {
    s.merged
        .iter()
        .all(|m| l.gate_passes.contains(&(m.task, m.head, m.generation)))
}

/// Merges are in strict order: no two share a `fw/next` generation.
#[must_use]
pub fn merges_in_order(s: &State) -> bool {
    s.merged
        .windows(2)
        .all(|m| m[0].generation < m[1].generation)
}

/// The fencing token changes with every change to `fw/next`.
#[must_use]
pub fn gen_tracks_next(l: &Ledger, s: &State) -> bool {
    s.generation == l.wgen
}

/// The queue's holder keeps `fw/next` only while it gates (or merges).
#[must_use]
pub fn holder_only_while_gating(s: &State) -> bool {
    s.holder
        .is_none_or(|h| matches!(s.tasks[h as usize].phase, Phase::Gating | Phase::Queued))
}

/// `fw/next` never moves under the holder's gate run.
#[must_use]
pub fn queue_hold(s: &State) -> bool {
    s.holder.is_none_or(|h| {
        let t = &s.tasks[h as usize];
        t.phase != Phase::Gating || t.gate_for == Some(s.generation)
    })
}

/// A rollback never drops work main holds: main is a prefix of `fw/next`, and
/// every done task is in it.
#[must_use]
pub fn main_kept(s: &State) -> bool {
    s.green <= s.merged.len()
        && s.tasks.iter().enumerate().all(|(i, t)| {
            t.phase != Phase::Done || s.merged[..s.green].iter().any(|m| m.task as usize == i)
        })
}

/// Main never holds a merge that a red batch proof named as the culprit.
#[must_use]
pub fn main_never_holds_blamed(l: &Ledger, s: &State) -> bool {
    s.merged[..s.green].iter().all(|m| !l.blamed.contains(m))
}

/// `fw/next` holds exactly the merged and done tasks, each once, the merged
/// ones past main; the world's `fw/next` and main agree with the conductor.
#[must_use]
pub fn next_consistent(l: &Ledger, s: &State) -> bool {
    let tasks: Vec<TaskId> = s.merged.iter().map(|m| m.task).collect();
    l.next == tasks
        && l.main == s.green
        && s.tasks.iter().enumerate().all(|(i, t)| {
            let at: Vec<usize> = (0..tasks.len())
                .filter(|k| tasks[*k] as usize == i)
                .collect();
            match t.phase {
                Phase::Merged => at.len() == 1 && at[0] >= s.green,
                Phase::Done => at.len() == 1,
                _ => at.is_empty(),
            }
        })
}

/// Attempts stay within the plan's budget; conflicts and review rounds are bounded.
#[must_use]
pub fn bounded(s: &State) -> bool {
    s.tasks.iter().zip(&s.specs).all(|(t, spec)| {
        t.attempts <= spec.budget
            && t.conflicts <= MAX_CONFLICTS + 1
            && t.reviews <= MAX_REVIEWS + 1
    })
}

/// Every message is handed over or returned at most once per addressee, and
/// one handed over no longer waits in that inbox.
#[must_use]
pub fn delivered_once(l: &Ledger, s: &State) -> bool {
    l.out.values().all(|n| *n <= 1)
        && s.tasks.iter().enumerate().all(|(i, t)| {
            let ids: BTreeSet<MsgId> = t.inbox.iter().map(|(m, _)| *m).collect();
            ids.len() == t.inbox.len()
                && ids.iter().all(|m| !l.out.contains_key(&(*m, i as TaskId)))
        })
}

/// No message is lost: it waits in an inbox or reached its end.
#[must_use]
pub fn no_message_lost(l: &Ledger, s: &State) -> bool {
    l.seen.iter().all(|(m, t)| {
        l.out.contains_key(&(*m, *t))
            || s.task(*t)
                .is_some_and(|x| x.inbox.iter().any(|(id, _)| id == m))
    })
}

/// A message sent to a task that is still building is never returned unread.
#[must_use]
pub fn building_msgs_read(l: &Ledger) -> bool {
    l.must_read.is_disjoint(&l.bounced)
}

/// No task ends holding unread messages.
#[must_use]
pub fn finished_inbox_empty(s: &State) -> bool {
    s.tasks
        .iter()
        .all(|t| !t.phase.finished() || t.inbox.is_empty())
}

/// A task reviewed by policy merges only with an approval of that exact head.
#[must_use]
pub fn review_before_merge(l: &Ledger, s: &State) -> bool {
    s.merged.iter().all(|m| {
        let must = s.specs[m.task as usize].review == Review::Always
            || l.must_review.contains(&(m.task, m.head));
        !must || l.approvals.contains(&(m.task, m.head))
    })
}

/// Weave: a consumer merges into `fw/next` only after the owner of every
/// contract it needs.
#[must_use]
pub fn consumer_after_owner(s: &State) -> bool {
    s.merged.iter().enumerate().all(|(k, m)| {
        s.tasks[m.task as usize].needs.iter().all(|c| {
            s.owner(*c)
                .is_some_and(|o| o == m.task || s.merged[..k].iter().any(|x| x.task == o))
        })
    })
}

/// Weave: every open need comes from a parked, building task; a decision goes
/// to its contract's owner only while that owner can answer, help never to a
/// task; nothing sits on a rung below you for 10 minutes.
#[must_use]
pub fn need_routing(s: &State) -> bool {
    let parked = s.tasks.iter().filter(|t| t.parked.is_some()).count();
    parked == s.needs.len()
        && s.needs.iter().all(|(k, n)| {
            let from = &s.tasks[n.from as usize];
            let to_ok = match (n.to, n.kind) {
                (Party::Task(o), NeedKind::Decision(c)) => {
                    s.owner(c) == Some(o) && o != n.from && s.can_answer(o)
                }
                (Party::Task(_), NeedKind::Help) => false,
                _ => true,
            };
            from.phase == Phase::Building
                && from.parked == Some(*k)
                && to_ok
                && (n.to == Party::You || s.now - n.since < NEED_RUNG_MS)
        })
}

/// Each failed attempt moves the model one tier up, to the ladder's top.
#[must_use]
pub fn tier_tracks_attempts(s: &State) -> bool {
    s.tasks
        .iter()
        .all(|t| t.phase == Phase::Blocked || t.tier == t.attempts.min(s.top_tier))
}
