//! Export a run of the committer as JSON lines for `spock trace` against
//! `spec/onetree/one_tree.spock` (model `fixed`: crews `a`, `b`, `c`, crew 0
//! is `CLASH`). One record is one line. The world's steps (main moving, a
//! crash) are the model's hidden actions and get no line, and main itself is
//! left for spock to fill in: the fold sees only what landed. A program's
//! quality is the caller's to say, since the fold cannot see it. Records the
//! model cannot express are refused: edits that do not fit, a stuck crew, a
//! launch that waits for a verdict, a fourth crew, a broken tree, a crew
//! reopened by its task check.

use super::{At, Crew, Effect, Event, Gate, Record, Stage, State, step};
use serde_json::{Value, json};

/// Crews in the model.
pub const MODEL_CREWS: Crew = 3;

/// What a program is, as the model abstracts it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Quality {
    Sound,
    Broken,
    /// Fine alone, red under crew 0's work unless that work covered it.
    Clashes,
}

pub struct Recorder {
    state: State,
    lines: Vec<String>,
}

fn crew(c: Crew) -> Result<Value, String> {
    let names = ["a", "b", "c"];
    names
        .get(c as usize)
        .map(|n| json!(n))
        .ok_or_else(|| format!("crew {c} is not in the model"))
}

fn crews(cs: impl IntoIterator<Item = Crew>) -> Result<Value, String> {
    let mut v = cs.into_iter().collect::<Vec<_>>();
    v.sort_unstable();
    v.dedup();
    v.into_iter()
        .map(crew)
        .collect::<Result<Vec<_>, _>>()
        .map(Value::from)
}

impl Recorder {
    /// Start from a state whose crews are launched and idle.
    pub fn new(state: State) -> Result<Self, String> {
        let s = Self::state_json(&state)?;
        Ok(Self {
            state,
            lines: vec![json!({ "state": s }).to_string()],
        })
    }

    #[must_use]
    pub fn state(&self) -> &State {
        &self.state
    }

    #[must_use]
    pub fn jsonl(&self) -> String {
        self.lines.iter().map(|l| format!("{l}\n")).collect()
    }

    /// Step the fold and record the record as one line. `quality` goes with
    /// a send that the fold takes.
    pub fn step(&mut self, r: &Record, quality: Option<Quality>) -> Result<Vec<Effect>, String> {
        let before = self.state.clone();
        let (after, fx) = step(before.clone(), r);
        let action = Self::action(&before, r, &after, quality)?;
        let s = Self::state_json(&after)?;
        self.lines.push(
            match action {
                Some((name, args)) => json!({ "action": name, "args": args, "state": s }),
                None => json!({ "state": s }),
            }
            .to_string(),
        );
        self.state = after;
        Ok(fx)
    }

    fn action(
        b: &State,
        r: &Record,
        a: &State,
        q: Option<Quality>,
    ) -> Result<Option<(&'static str, Value)>, String> {
        if a == b {
            return Ok(None);
        }
        Ok(Some(match &r.event {
            Event::Opened => ("opened", json!([])),
            Event::Launch { crew: c } if a.deferred.contains(c) => {
                return Err("a launch that waits is not in the model".into());
            }
            Event::Launch { crew: c } => ("launch", json!([crew(*c)?])),
            Event::Send { id, .. } => {
                let q = match q.ok_or("a send the fold takes needs its quality")? {
                    Quality::Sound => "Sound",
                    Quality::Broken => "Broken",
                    Quality::Clashes => "Clashes",
                };
                ("send", json!([crew(id.crew)?, q]))
            }
            Event::Composed { alone, clashed, .. } if !alone.is_empty() || !clashed.is_empty() => {
                return Err("edits that do not fit are not in the model".into());
            }
            Event::Composed { .. } => ("composed", json!([])),
            Event::Gated {
                gate: Gate::Green, ..
            } => ("pass", json!([])),
            Event::Gated {
                gate: Gate::Red { tests, .. },
                ..
            } if tests.is_empty() => ("fail", json!([])),
            Event::Gated { .. } => ("red_tests", json!([])),
            Event::Rerun { .. } => ("rerun", json!([])),
            Event::Blamed { .. } => match &a.stage {
                Stage::Composing { members, .. } => {
                    ("blamed", json!([crews(members.iter().map(|id| id.crew))?]))
                }
                _ => return Err("blame left no smaller group".into()),
            },
            Event::Broken { .. } | Event::Retry => {
                return Err("a broken tree is not in the model".into());
            }
            Event::Reopen { .. } => return Err("a reopened crew is not in the model".into()),
            Event::Head { .. } if b.stage == Stage::Probing => ("probed", json!([])),
            Event::Head { .. } => ("head", json!([])),
        }))
    }

    fn state_json(s: &State) -> Result<Value, String> {
        let mut at = Vec::new();
        for c in 0..MODEL_CREWS {
            let v = match s.at(c).unwrap_or(At::Working) {
                At::Working => "Working",
                At::Sent => "Sent",
                At::Landed => "Landed",
                At::Stuck => return Err("a stuck crew is not in the model".into()),
            };
            at.push(json!([crew(c)?, v]));
        }
        if let Some(c) = s.crews.keys().find(|c| **c >= MODEL_CREWS) {
            return Err(format!("crew {c} is not in the model"));
        }
        let (phase, group): (&str, Vec<Crew>) = match &s.stage {
            Stage::Idle => ("Idle", vec![]),
            Stage::Composing { members, .. } => {
                ("Composing", members.iter().map(|id| id.crew).collect())
            }
            Stage::Gating => ("Gating", vec![]),
            Stage::Rerunning { .. } => ("Rerunning", vec![]),
            Stage::Blaming => ("Blaming", vec![]),
            Stage::Advancing => ("Advancing", vec![]),
            Stage::Probing => ("Probing", vec![]),
        };
        let open = s
            .open
            .as_ref()
            .map(|(_, m)| m.iter().map(|id| id.crew).collect::<Vec<_>>());
        Ok(json!({
            "at": at,
            "queue": crews(s.queue.iter().map(|id| id.crew))?,
            "phase": phase,
            "group": crews(open.clone().unwrap_or(group))?,
            "open": open.is_some(),
        }))
    }
}
