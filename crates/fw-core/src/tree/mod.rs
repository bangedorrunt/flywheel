//! One tree: the committer as a pure fold. Crews read plain main and send
//! programs of edits; they hold no files. The committer owns the only build
//! tree: it composes every waiting program onto main, gates the group once,
//! moves main in one ref update named after the group, and tells each crew
//! only what is wrong with its own program.
//!
//! [`step`]`(State, &Record) -> (State, Vec<Effect>)`, like the conductor's
//! reducer: no IO, the runtime performs the effects and logs their results as
//! events. Every record goes to fw's SQLite event log (the store), so the
//! conductor keeps one log and replaying it through `step` rebuilds the state.
//! (The rev 6 prototype logged six entry kinds on elm-effect-rs's
//! `durable_log`; here the log holds inputs and effect results instead, which
//! is fw's existing style. The fold is the same.)
//!
//! One fact the log cannot hold: whether main moved just before a crash. Main
//! answers it, because its head names the group it was made from: after
//! [`Event::Opened`] an open group is settled by [`Effect::Probe`].
//!
//! Fencing: a record carries the process that wrote it. `Opened` by a newer
//! process fences every older one; their records change nothing and answer
//! [`Effect::Fenced`]. Effect results carry the job they answer, so a late or
//! repeated result changes nothing either. [`Effect::Advance`] names the group
//! main must still be at (`from`), so the runtime's ref update is a
//! compare-and-swap.

pub mod rules;
pub mod trace;

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, VecDeque};

pub type Crew = u32;
/// Red answers a session may get before the captain looks.
pub const RETURNS: u8 = 3;

/// One program: the crew, which launch (epoch) of it, and which program of
/// that launch.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct Id {
    pub crew: Crew,
    pub epoch: u64,
    pub seq: u64,
}

/// Replace `old`, which must match exactly one place in `path`, with `new`.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Edit {
    pub path: String,
    pub old: String,
    pub new: String,
}

/// A session's state (the proposal's table).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum At {
    /// Reading and writing: the model is thinking.
    Working,
    /// Its program is with the tree; the session is idle and costs nothing.
    Sent,
    /// Came back red [`RETURNS`] times: the captain decides.
    Stuck,
    /// Its program is on main. The session is over, unless the conductor's
    /// check of its tasks reopens it ([`Event::Reopen`]).
    Landed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Move {
    Send,
    /// Red or did not fit; `returns` counts this one.
    Back {
        returns: u8,
    },
    Land,
    /// The session died or was replaced.
    Relaunch,
    /// Its program landed but tasks are still open; `returns` counts a
    /// check that found none newly done.
    Reopen {
        returns: u8,
    },
}

/// The session chart. `None` when the move is not allowed from `from`.
#[must_use]
pub fn chart(from: At, mv: Move) -> Option<At> {
    match (from, mv) {
        (At::Working, Move::Send) => Some(At::Sent),
        (At::Sent, Move::Land) => Some(At::Landed),
        (At::Sent, Move::Back { returns }) if returns >= RETURNS => Some(At::Stuck),
        (At::Sent, Move::Back { .. }) => Some(At::Working),
        (At::Working | At::Sent | At::Stuck, Move::Relaunch) => Some(At::Working),
        (At::Landed, Move::Reopen { returns }) if returns >= RETURNS => Some(At::Stuck),
        (At::Landed, Move::Reopen { .. }) => Some(At::Working),
        _ => None,
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Answer {
    Waiting,
    Landed,
    /// Red, or edits that do not fit main; the crew's program keeps the rest.
    Back(String),
    /// Its session was replaced before it landed.
    Withdrawn,
    /// From a session that has been replaced: nothing was taken.
    Replaced,
    /// Not now: its last program is out, or the crew is stuck or done.
    Refused,
}

/// What the gate says of the composed tree.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Gate {
    Green,
    /// `tests` names the red tests, which run again alone before anyone is
    /// blamed; empty for a red that is not a test (format, lint, build).
    Red {
        why: String,
        tests: Vec<String>,
    },
}

/// A program, or some of its edits, that does not fit main as it is.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Miss {
    pub id: Id,
    pub why: String,
    pub lost: Vec<Edit>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Event {
    /// A conductor process took over; every older one is fenced.
    Opened,
    /// Start or replace a crew's session.
    Launch {
        crew: Crew,
    },
    /// `fw try`: the edits that are new since the crew's last program. The
    /// same id again asks for its answer and changes nothing.
    Send {
        id: Id,
        edits: Vec<Edit>,
    },
    /// [`Effect::Compose`] done: `alone` did not fit main by themselves;
    /// `clashed` fit alone but not on top of an earlier member.
    Composed {
        job: u64,
        alone: Vec<Miss>,
        clashed: Vec<Id>,
    },
    Gated {
        job: u64,
        gate: Gate,
    },
    /// [`Effect::Rerun`]: did every red test pass alone?
    Rerun {
        job: u64,
        pass: bool,
    },
    /// [`Effect::Blame`]: the members whose lines the errors point at.
    Blamed {
        job: u64,
        suspects: Vec<Id>,
    },
    /// [`Effect::Advance`] or [`Effect::Probe`]: the group main's head names.
    Head {
        job: u64,
        group: Option<u64>,
    },
    /// The job could not be done for the machine, not the work (a full
    /// disk, a killed gate, a missing toolchain, an I/O error). No crew is
    /// charged: the group waits, whole, until [`Event::Retry`].
    Broken {
        job: u64,
        why: String,
    },
    /// `fw retry`: the tree is fixed; what [`Event::Broken`] held goes on.
    Retry,
    /// The conductor checked a landed crew's tasks and some are still open:
    /// the session works on. `progress`: the check found a task newly done;
    /// one that found none counts as a red answer.
    Reopen {
        crew: Crew,
        progress: bool,
    },
}

/// A logged event and the conductor process that wrote it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Record {
    pub by: u64,
    pub event: Event,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Effect {
    /// Start the crew's session with this epoch (edit tools off).
    Launch { crew: Crew, epoch: u64 },
    /// Answer the crew's `fw try`.
    Tell { id: Id, answer: Answer },
    /// Red [`RETURNS`] times: the captain looks.
    Stuck { crew: Crew },
    /// Reset the tree to main. Check each program alone against main, then
    /// put the ones that fit on main in order, one commit per crew, leaving
    /// out any that clash with an earlier one. Answer [`Event::Composed`].
    Compose {
        job: u64,
        group: u64,
        programs: Vec<(Id, Vec<Edit>)>,
    },
    /// Format, lint, test the composed tree once. Answer [`Event::Gated`].
    Gate { job: u64, group: u64 },
    /// Run these red tests again alone. Answer [`Event::Rerun`].
    Rerun { job: u64, tests: Vec<String> },
    /// `git blame` each error's line. Answer [`Event::Blamed`].
    Blame {
        job: u64,
        why: String,
        members: Vec<Id>,
    },
    /// Move main to the composed tree in one ref update whose head names
    /// `group`, only if main's head still names `from`. Answer [`Event::Head`].
    Advance {
        job: u64,
        group: u64,
        from: Option<u64>,
    },
    /// Read the group main's head names. Answer [`Event::Head`].
    Probe { job: u64 },
    /// The tree broke ([`Event::Broken`]): the captain fixes it, then retries.
    Broken { why: String },
    /// This process is not the newest: stop writing.
    Fenced,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Session {
    pub epoch: u64,
    pub at: Option<At>,
    pub returns: u8,
    /// The program so far: every edit sent that still fits.
    pub program: Vec<Edit>,
}

/// Where the round is. Every stage but `Idle` waits for the result of job
/// [`State::job`].
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Stage {
    #[default]
    Idle,
    /// Composing these members (still in the queue) as `group`.
    Composing {
        group: u64,
        members: Vec<Id>,
    },
    Gating,
    Rerunning {
        why: String,
    },
    Blaming,
    Advancing,
    /// After a restart: does main have the open group?
    Probing,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct State {
    /// The newest conductor process; 0 until the first `Opened`.
    pub process: u64,
    pub crews: BTreeMap<Crew, Session>,
    /// Programs that wait, in order.
    pub queue: VecDeque<Id>,
    /// The group on the tree now (logged before its gate): number, members.
    pub open: Option<(u64, Vec<Id>)>,
    pub answers: BTreeMap<Id, Answer>,
    /// The last group number given out.
    pub groups: u64,
    /// The group main's head named when last seen.
    pub main: Option<u64>,
    /// The last job number given out.
    pub job: u64,
    pub stage: Stage,
    /// Launches that wait for the open group's verdict.
    pub deferred: BTreeSet<Crew>,
    /// Why the tree is broken: nothing composes until [`Event::Retry`].
    pub held: Option<String>,
}

impl State {
    #[must_use]
    pub fn at(&self, crew: Crew) -> Option<At> {
        self.crews.get(&crew).and_then(|s| s.at)
    }

    #[must_use]
    pub fn epoch(&self, crew: Crew) -> u64 {
        self.crews.get(&crew).map_or(0, |s| s.epoch)
    }

    #[must_use]
    pub fn answer(&self, id: &Id) -> Option<&Answer> {
        self.answers.get(id)
    }

    /// Programs sent and not answered yet.
    #[must_use]
    pub fn waiting(&self) -> usize {
        self.answers
            .values()
            .filter(|a| **a == Answer::Waiting)
            .count()
    }

    #[must_use]
    pub fn idle(&self) -> bool {
        self.stage == Stage::Idle
    }

    /// The record to write when this process takes over.
    #[must_use]
    pub fn open_record(&self) -> Record {
        Record {
            by: self.process + 1,
            event: Event::Opened,
        }
    }

    fn in_open(&self, crew: Crew) -> bool {
        self.open
            .as_ref()
            .is_some_and(|(_, m)| m.iter().any(|id| id.crew == crew))
    }

    fn program(&self, id: Id) -> Vec<Edit> {
        self.crews[&id.crew].program.clone()
    }

    fn go(&mut self, crew: Crew, mv: Move) {
        let s = self.crews.get_mut(&crew).expect("a launched crew");
        s.at = Some(chart(s.at.unwrap_or(At::Working), mv).expect("an allowed move"));
    }

    fn next_job(&mut self) -> u64 {
        self.job += 1;
        self.job
    }

    /// The open group is off the tree; what is left of it waits at the front.
    fn reopen(&mut self) {
        for id in self.open.take().into_iter().flat_map(|(_, m)| m).rev() {
            self.queue.push_front(id);
        }
    }

    fn back(&mut self, id: Id, why: &str, lost: &[Edit], fx: &mut Vec<Effect>) {
        self.queue.retain(|q| *q != id);
        let s = self.crews.get_mut(&id.crew).expect("a launched crew");
        s.program.retain(|e| !lost.contains(e));
        s.returns += 1;
        let returns = s.returns;
        self.go(id.crew, Move::Back { returns });
        self.answers.insert(id, Answer::Back(why.to_string()));
        fx.push(Effect::Tell {
            id,
            answer: Answer::Back(why.to_string()),
        });
        if self.at(id.crew) == Some(At::Stuck) {
            fx.push(Effect::Stuck { crew: id.crew });
        }
    }

    fn compose(&mut self, members: Vec<Id>, fx: &mut Vec<Effect>) {
        self.groups += 1;
        let job = self.next_job();
        let programs = members.iter().map(|id| (*id, self.program(*id))).collect();
        fx.push(Effect::Compose {
            job,
            group: self.groups,
            programs,
        });
        self.stage = Stage::Composing {
            group: self.groups,
            members,
        };
    }

    fn launch(&mut self, crew: Crew, fx: &mut Vec<Effect>) {
        if self.at(crew) == Some(At::Landed) {
            return;
        }
        if self.in_open(crew) && matches!(self.stage, Stage::Advancing | Stage::Probing) {
            self.deferred.insert(crew);
            return;
        }
        let involved = self.in_open(crew)
            || matches!(&self.stage, Stage::Composing { members, .. } if members.iter().any(|id| id.crew == crew));
        if involved {
            self.reopen();
            self.stage = Stage::Idle;
        }
        let mine: Vec<Id> = self
            .queue
            .iter()
            .copied()
            .filter(|id| id.crew == crew)
            .collect();
        for id in mine {
            self.answers.insert(id, Answer::Withdrawn);
            fx.push(Effect::Tell {
                id,
                answer: Answer::Withdrawn,
            });
        }
        self.queue.retain(|id| id.crew != crew);
        let s = self.crews.entry(crew).or_default();
        s.epoch += 1;
        s.returns = 0;
        s.program.clear();
        let epoch = s.epoch;
        self.go(crew, Move::Relaunch);
        fx.push(Effect::Launch { crew, epoch });
    }

    fn send(&mut self, id: Id, edits: &[Edit], fx: &mut Vec<Effect>) {
        let answer = match self.crews.get(&id.crew) {
            None => Answer::Refused,
            Some(s) if s.epoch != id.epoch => match self.answers.get(&id) {
                Some(Answer::Landed) => Answer::Landed,
                _ => Answer::Replaced,
            },
            Some(_) if self.answers.contains_key(&id) => self.answers[&id].clone(),
            Some(s) if s.at != Some(At::Working) => Answer::Refused,
            Some(_) => {
                self.crews
                    .get_mut(&id.crew)
                    .expect("known")
                    .program
                    .extend_from_slice(edits);
                self.go(id.crew, Move::Send);
                self.answers.insert(id, Answer::Waiting);
                self.queue.push_back(id);
                Answer::Waiting
            }
        };
        fx.push(Effect::Tell { id, answer });
    }

    /// Main has the open group: its members landed, and their programs
    /// are main's now.
    fn landed(&mut self, group: u64, fx: &mut Vec<Effect>) {
        self.main = Some(group);
        for id in self.open.take().map(|(_, m)| m).unwrap_or_default() {
            self.go(id.crew, Move::Land);
            self.crews
                .get_mut(&id.crew)
                .expect("a launched crew")
                .program
                .clear();
            self.answers.insert(id, Answer::Landed);
            fx.push(Effect::Tell {
                id,
                answer: Answer::Landed,
            });
        }
    }

    /// The verdict is in: run deferred launches, start the next round.
    fn settle(&mut self, fx: &mut Vec<Effect>) {
        self.stage = Stage::Idle;
        for crew in std::mem::take(&mut self.deferred) {
            self.launch(crew, fx);
        }
    }

    fn red(&mut self, why: String, fx: &mut Vec<Effect>) {
        let members = self.open.as_ref().expect("a group is open").1.clone();
        if let [one] = members.as_slice() {
            self.open = None;
            self.back(*one, &why, &[], fx);
            self.settle(fx);
        } else {
            let job = self.next_job();
            fx.push(Effect::Blame { job, why, members });
            self.stage = Stage::Blaming;
        }
    }

    fn advance(&mut self, fx: &mut Vec<Effect>) {
        let group = self.open.as_ref().expect("a group is open").0;
        let job = self.next_job();
        fx.push(Effect::Advance {
            job,
            group,
            from: self.main,
        });
        self.stage = Stage::Advancing;
    }

    /// The job this event answers, if it is a result.
    fn result_job(ev: &Event) -> Option<u64> {
        match ev {
            Event::Composed { job, .. }
            | Event::Gated { job, .. }
            | Event::Rerun { job, .. }
            | Event::Blamed { job, .. }
            | Event::Head { job, .. }
            | Event::Broken { job, .. } => Some(*job),
            Event::Opened
            | Event::Launch { .. }
            | Event::Send { .. }
            | Event::Retry
            | Event::Reopen { .. } => None,
        }
    }

    fn apply(&mut self, ev: &Event, fx: &mut Vec<Effect>) {
        if Self::result_job(ev).is_some_and(|j| j != self.job || self.stage == Stage::Idle) {
            return;
        }
        match ev {
            Event::Opened => {
                self.stage = Stage::Idle;
                if self.open.is_some() {
                    let job = self.next_job();
                    fx.push(Effect::Probe { job });
                    self.stage = Stage::Probing;
                }
            }
            Event::Launch { crew } => self.launch(*crew, fx),
            Event::Send { id, edits } => self.send(*id, edits, fx),
            Event::Composed { alone, clashed, .. } => {
                let Stage::Composing { group, mut members } = self.stage.clone() else {
                    return;
                };
                for m in alone {
                    if members.contains(&m.id) {
                        self.back(m.id, &m.why, &m.lost, fx);
                    }
                }
                members.retain(|id| !alone.iter().any(|m| m.id == *id) && !clashed.contains(id));
                if members.is_empty() {
                    self.settle(fx);
                } else {
                    self.queue.retain(|id| !members.contains(id));
                    self.open = Some((group, members));
                    let job = self.next_job();
                    fx.push(Effect::Gate { job, group });
                    self.stage = Stage::Gating;
                }
            }
            Event::Gated {
                gate: Gate::Green, ..
            } if self.stage == Stage::Gating => self.advance(fx),
            Event::Gated {
                gate: Gate::Red { why, tests },
                ..
            } if self.stage == Stage::Gating => {
                if tests.is_empty() {
                    self.red(why.clone(), fx);
                } else {
                    let job = self.next_job();
                    fx.push(Effect::Rerun {
                        job,
                        tests: tests.clone(),
                    });
                    self.stage = Stage::Rerunning { why: why.clone() };
                }
            }
            Event::Rerun { pass, .. } => {
                let Stage::Rerunning { why } = self.stage.clone() else {
                    return;
                };
                if *pass {
                    self.advance(fx);
                } else {
                    self.red(why, fx);
                }
            }
            Event::Blamed { suspects, .. } if self.stage == Stage::Blaming => {
                let members = self.open.as_ref().expect("a group is open").1.clone();
                let left: Vec<Id> = members
                    .iter()
                    .copied()
                    .filter(|id| !suspects.contains(id))
                    .collect();
                let keep = if left.is_empty() || left.len() == members.len() {
                    members[..members.len().div_ceil(2)].to_vec()
                } else {
                    left
                };
                self.reopen();
                self.compose(keep, fx);
            }
            Event::Head { group, .. }
                if matches!(self.stage, Stage::Advancing | Stage::Probing) =>
            {
                match self.open.as_ref().map(|(n, _)| *n) {
                    Some(n) if *group == Some(n) => self.landed(n, fx),
                    _ => {
                        self.main = *group;
                        self.reopen();
                    }
                }
                self.settle(fx);
            }
            Event::Broken { why, .. } => {
                if matches!(self.stage, Stage::Advancing | Stage::Probing) {
                    // Main may have moved: only a probe after the retry knows.
                    self.stage = Stage::Probing;
                } else {
                    self.reopen();
                    self.settle(fx);
                }
                self.held = Some(why.clone());
                fx.push(Effect::Broken { why: why.clone() });
            }
            Event::Retry => {
                if self.held.take().is_some() && self.stage == Stage::Probing {
                    let job = self.next_job();
                    fx.push(Effect::Probe { job });
                }
            }
            Event::Reopen { crew, progress } => {
                if self.at(*crew) == Some(At::Landed) {
                    let s = self.crews.get_mut(crew).expect("a landed crew");
                    s.returns += u8::from(!progress);
                    let returns = s.returns;
                    self.go(*crew, Move::Reopen { returns });
                    if self.at(*crew) == Some(At::Stuck) {
                        fx.push(Effect::Stuck { crew: *crew });
                    }
                }
            }
            Event::Gated { .. } | Event::Blamed { .. } | Event::Head { .. } => {}
        }
    }
}

/// The committer's reducer. A record from an older process, or an `Opened`
/// that is not newer, changes nothing and answers [`Effect::Fenced`].
#[must_use]
pub fn step(mut s: State, r: &Record) -> (State, Vec<Effect>) {
    let fresh = match r.event {
        Event::Opened => r.by > s.process,
        _ => r.by == s.process && s.process > 0,
    };
    if !fresh {
        return (s, vec![Effect::Fenced]);
    }
    s.process = r.by;
    let mut fx = Vec::new();
    s.apply(&r.event, &mut fx);
    if s.stage == Stage::Idle && s.held.is_none() && !s.queue.is_empty() {
        let members = s.queue.iter().copied().collect();
        s.compose(members, &mut fx);
    }
    (s, fx)
}
