//! Export a run of the reducer as JSON lines in the trace format of
//! `spec/conductor/conductor.spock` (see `spec/conductor/README.md`), for
//! `spock trace` to check against a model. The model is a small instance: two
//! tasks with no contracts, one message besides the answer to a `fw need`, a
//! few heads per task. Heads and messages map to the model's by order of
//! first appearance; events and states the model cannot express are refused.

use crate::conductor::{self, Effect, Event, Head, MsgId, Phase, State, Task, TaskId};
use serde_json::{Value, json};

/// Tasks in the model.
pub const MODEL_TASKS: usize = 2;

pub struct Recorder {
    state: State,
    lines: Vec<String>,
    /// Per task, the head handles in the order seen (model head = place).
    heads: Vec<Vec<Head>>,
    /// Message ids in the order seen (model message = place + 1; 0 is the
    /// model's answer to a `fw need`).
    msgs: Vec<MsgId>,
}

impl Recorder {
    /// Start from a state with no tasks yet.
    pub fn new(state: State) -> Result<Self, String> {
        let mut r = Self {
            state,
            lines: Vec::new(),
            heads: vec![vec![0]; MODEL_TASKS],
            msgs: Vec::new(),
        };
        let s = r.state_json(&r.state.clone())?;
        r.lines.push(json!({ "state": s }).to_string());
        Ok(r)
    }

    #[must_use]
    pub fn state(&self) -> &State {
        &self.state
    }

    #[must_use]
    pub fn jsonl(&self) -> String {
        self.lines.iter().map(|l| format!("{l}\n")).collect()
    }

    /// Step the reducer and record the event as one line.
    pub fn step(&mut self, ev: &Event) -> Result<Vec<Effect>, String> {
        let before = self.state.clone();
        let (action, args) = self.action(&before, ev)?;
        let (after, fx) = conductor::step(before, ev);
        let s = self.state_json(&after)?;
        self.lines
            .push(json!({ "action": action, "args": args, "state": s }).to_string());
        self.state = after;
        Ok(fx)
    }

    fn head(&mut self, task: TaskId, h: Head) -> Result<usize, String> {
        let seen = self
            .heads
            .get_mut(task as usize)
            .ok_or("task outside the model")?;
        Ok(seen.iter().position(|x| *x == h).unwrap_or_else(|| {
            seen.push(h);
            seen.len() - 1
        }))
    }

    fn msg(&mut self, m: MsgId) -> Result<usize, String> {
        let at = self.msgs.iter().position(|x| *x == m).unwrap_or_else(|| {
            self.msgs.push(m);
            self.msgs.len() - 1
        });
        if at == 0 {
            Ok(1)
        } else {
            Err("the model has one message besides the answer".into())
        }
    }

    fn action(&mut self, s: &State, ev: &Event) -> Result<(&'static str, Value), String> {
        Ok(match ev {
            Event::PlanAdded { tasks } => {
                let [t] = tasks.as_slice() else {
                    return Err("one task per bead_ready".into());
                };
                if !t.gives.is_empty()
                    || !t.needs.is_empty()
                    || !t.after.is_empty()
                    || s.tasks.len() >= MODEL_TASKS
                {
                    return Err("contracts, chains and a third task are not in the model".into());
                }
                ("bead_ready", json!([s.tasks.len()]))
            }
            Event::ProcessExited { task } => ("process_exited", json!([task])),
            Event::TurnDone { task, head, .. } => {
                self.head(*task, *head)?;
                ("turn_done", json!([task]))
            }
            Event::TurnEmpty { task } => ("turn_empty", json!([task])),
            Event::Capped { task, .. } => ("capped", json!([task])),
            Event::Pause { task } => ("pause", json!([task])),
            Event::Resume { task } => ("resume", json!([task])),
            Event::GateResult {
                task,
                head,
                main,
                pass,
            } => {
                let h = self.head(*task, *head)?;
                (
                    "gate_result",
                    json!([{ "task": task, "head": h, "gen": main }, pass]),
                )
            }
            Event::RebaseConflict { task, main } => {
                let h = self.head(*task, s.task(*task).ok_or("unknown task")?.head)?;
                (
                    "rebase_conflict",
                    json!([{ "task": task, "head": h, "gen": main }]),
                )
            }
            Event::Retry { .. } if !s.held.is_empty() => {
                return Err("a retry of a held batch is not in the model".into());
            }
            Event::Restart { running } | Event::Retry { running } => {
                let lose = s
                    .tasks
                    .iter()
                    .enumerate()
                    .any(|(i, t)| t.live && !running.contains(&(i as TaskId)));
                ("restart", json!([lose]))
            }
            Event::BatchResult {
                pass: false,
                culprit: None,
                ..
            } => {
                return Err("a red proof that blames no one is not in the model".into());
            }
            Event::BatchResult {
                upto,
                generation,
                pass,
                culprit,
            } => (
                "batch_result",
                json!([{ "upto": upto, "gen": generation }, pass, culprit.unwrap_or(0) % 2]),
            ),
            Event::Send { to, msg, now, .. } => ("send", json!([self.msg(*msg)?, to, now])),
            Event::ReviewResult {
                task,
                head,
                approve,
                agenda,
            } => {
                let h = self.head(*task, *head)?;
                let ag = if *approve { 0 } else { self.msg(*agenda)? };
                (
                    "review_result",
                    json!([{ "task": task, "head": h }, approve, ag]),
                )
            }
            Event::Need { .. }
            | Event::Frozen { .. }
            | Event::Reopen { .. }
            | Event::Tick { .. }
            | Event::Amend { .. }
            | Event::Landed { .. } => {
                return Err(format!("not in the model: {ev:?}"));
            }
        })
    }

    fn state_json(&mut self, s: &State) -> Result<Value, String> {
        let mut tasks = Vec::new();
        for i in 0..MODEL_TASKS {
            tasks.push(json!([
                i,
                self.task_json(i as TaskId, s.task(i as TaskId))?
            ]));
        }
        let mut merged = Vec::new();
        for m in &s.merged {
            merged.push(
                json!({ "task": m.task, "head": self.head(m.task, m.head)?, "gen": m.generation }),
            );
        }
        Ok(json!({
            "tasks": tasks,
            "queue": s.queue,
            "holder": opt(s.holder.map(Value::from)),
            "merged": merged,
            "gen": s.generation,
            "green": s.green,
            "batch": opt(s.batch.map(|(u, g)| json!({ "upto": u, "gen": g }))),
        }))
    }

    fn task_json(&mut self, i: TaskId, t: Option<&Task>) -> Result<Value, String> {
        let Some(t) = t else {
            return Ok(json!({
                "phase": "Absent", "attempts": 0, "conflicts": 0, "reviews": 0, "live": false, "paused": false,
                "idle": false, "head": 0, "gated": "None", "gate_for": "None", "approved": "None",
                "review_for": "None", "inbox": [],
            }));
        };
        let phase = match t.phase {
            Phase::Ready => "Ready",
            Phase::Building => "Building",
            Phase::Gating => "Gating",
            Phase::Reviewing => "Reviewing",
            Phase::Queued => "Queued",
            Phase::Merged => "Merged",
            Phase::Done => "Done",
            Phase::Blocked => "Blocked",
            Phase::Held => return Err("Held is not in the model".into()),
        };
        let gated = match t.gated {
            Some((h, g)) => Some(json!({ "head": self.head(i, h)?, "gen": g })),
            None => None,
        };
        let approved = t.approved.map(|h| self.head(i, h)).transpose()?;
        let review_for = t.review_for.map(|h| self.head(i, h)).transpose()?;
        let mut inbox = t
            .inbox
            .iter()
            .map(|(m, _)| self.msg(*m))
            .collect::<Result<Vec<_>, _>>()?;
        inbox.sort_unstable();
        inbox.dedup();
        Ok(json!({
            "phase": phase,
            "attempts": t.attempts,
            "conflicts": t.conflicts,
            "reviews": t.reviews,
            "live": t.live,
            "paused": t.paused,
            "idle": false,
            "head": self.head(i, t.head)?,
            "gated": opt(gated),
            "gate_for": opt(t.gate_for.map(Value::from)),
            "approved": opt(approved.map(Value::from)),
            "review_for": opt(review_for.map(Value::from)),
            "inbox": inbox,
        }))
    }
}

fn opt(v: Option<Value>) -> Value {
    v.map_or_else(|| json!("None"), |x| json!({ "Some": x }))
}
