//! Result-mail statechart (bd-n21ml).
//!
//! A proof red row and a bead landing each notify exactly one crew once. The
//! dedupe sets live in the context, so a replay of the same row or the same
//! landing emits no second Mail command; a green proof emits none at all.

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};
use toron_core::kernel::{ActionQueue, Cmd as CmdTrait, Durability, Machine, StatechartDefinition};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum ResultMailState {
    Idle,
    ProofOpen,
    Landed,
    Done,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ResultMailEvent {
    RedRow { id: String, owner: String },
    ProofEnd,
    Green,
    Land { bead: String, assignee: String },
    Replay { bead: String },
    Finish,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct ResultMailContext {
    pub mailed_rows: BTreeSet<String>,
    pub mailed_lands: BTreeSet<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ResultMailCmd {
    Mail { owner: String, body: String },
    Journal { key: String },
}

impl CmdTrait for ResultMailCmd {
    fn durability(&self) -> Durability {
        Durability::Ephemeral
    }
}

pub struct ResultMailProgramDef;

impl StatechartDefinition for ResultMailProgramDef {
    type State = ResultMailState;
    type Event = ResultMailEvent;
    type Context = ResultMailContext;
    type Cmd = ResultMailCmd;
    type Msg = ResultMailEvent;
    type Err = String;

    fn machine() -> Machine<Self::State, Self::Event, Self::Context, Self::Cmd> {
        Machine::builder(ResultMailState::Idle, ResultMailContext::default())
            .state(ResultMailState::Idle, |node| {
                let green = node
                    .transition(ResultMailState::Done)
                    .on(|e| matches!(e, ResultMailEvent::Green));
                let red = node
                    .transition(ResultMailState::ProofOpen)
                    .on(|e| matches!(e, ResultMailEvent::RedRow { .. }))
                    .guard(|ctx, e| {
                        matches!(e, ResultMailEvent::RedRow { id, .. } if !ctx.mailed_rows.contains(id))
                    })
                    .action(|ctx, e, q: &mut ActionQueue<_, _>| {
                        if let ResultMailEvent::RedRow { id, owner } = e {
                            ctx.mailed_rows.insert(id.clone());
                            q.exec(ResultMailCmd::Mail {
                                owner: owner.clone(),
                                body: id.clone(),
                            });
                        }
                    });
                let land = node
                    .transition(ResultMailState::Landed)
                    .on(|e| matches!(e, ResultMailEvent::Land { .. }))
                    .guard(|ctx, e| {
                        matches!(e, ResultMailEvent::Land { bead, .. } if !ctx.mailed_lands.contains(bead))
                    })
                    .action(|ctx, e, q: &mut ActionQueue<_, _>| {
                        if let ResultMailEvent::Land { bead, assignee } = e {
                            ctx.mailed_lands.insert(bead.clone());
                            q.exec(ResultMailCmd::Mail {
                                owner: assignee.clone(),
                                body: format!("{bead} landed"),
                            });
                        }
                    });
                node.on(green).on(red).on(land)
            })
            .state(ResultMailState::ProofOpen, |node| {
                let end = node
                    .transition(ResultMailState::Idle)
                    .on(|e| matches!(e, ResultMailEvent::ProofEnd));
                let red = node
                    .transition(ResultMailState::ProofOpen)
                    .on(|e| matches!(e, ResultMailEvent::RedRow { .. }))
                    .guard(|ctx, e| {
                        matches!(e, ResultMailEvent::RedRow { id, .. } if !ctx.mailed_rows.contains(id))
                    })
                    .action(|ctx, e, q: &mut ActionQueue<_, _>| {
                        if let ResultMailEvent::RedRow { id, owner } = e {
                            ctx.mailed_rows.insert(id.clone());
                            q.exec(ResultMailCmd::Mail {
                                owner: owner.clone(),
                                body: id.clone(),
                            });
                        }
                    });
                let land = node
                    .transition(ResultMailState::Landed)
                    .on(|e| matches!(e, ResultMailEvent::Land { .. }))
                    .guard(|ctx, e| {
                        matches!(e, ResultMailEvent::Land { bead, .. } if !ctx.mailed_lands.contains(bead))
                    })
                    .action(|ctx, e, q: &mut ActionQueue<_, _>| {
                        if let ResultMailEvent::Land { bead, assignee } = e {
                            ctx.mailed_lands.insert(bead.clone());
                            q.exec(ResultMailCmd::Mail {
                                owner: assignee.clone(),
                                body: format!("{bead} landed"),
                            });
                        }
                    });
                node.on(end).on(red).on(land)
            })
            .state(ResultMailState::Landed, |node| {
                let replay = node
                    .transition(ResultMailState::Landed)
                    .on(|e| matches!(e, ResultMailEvent::Replay { .. }))
                    .guard(|ctx, e| {
                        matches!(e, ResultMailEvent::Replay { bead } if !ctx.mailed_lands.contains(bead))
                    })
                    .action(|ctx, e, q: &mut ActionQueue<_, _>| {
                        if let ResultMailEvent::Replay { bead } = e {
                            ctx.mailed_lands.insert(bead.clone());
                            q.exec(ResultMailCmd::Mail {
                                owner: "captain".into(),
                                body: format!("{bead} landed"),
                            });
                        }
                    });
                let finish = node
                    .transition(ResultMailState::Done)
                    .on(|e| matches!(e, ResultMailEvent::Finish));
                node.on(replay).on(finish)
            })
            .state(ResultMailState::Done, |node| {
                let stay = node
                    .transition(ResultMailState::Done)
                    .on(|_| true);
                node.on(stay)
            })
            .final_state(ResultMailState::Done, |node| node)
            .build()
    }

    fn init_event() -> Self::Event {
        ResultMailEvent::ProofEnd
    }

    fn extract_event(msg: &Self::Msg) -> Option<Self::Event> {
        Some(msg.clone())
    }

    fn failure(_failure: &toron_core::kernel::Failure<Self::Err>) -> Self::Msg {
        ResultMailEvent::ProofEnd
    }
}

#[must_use]
pub fn build_result_mail_machine()
-> Machine<ResultMailState, ResultMailEvent, ResultMailContext, ResultMailCmd> {
    ResultMailProgramDef::machine()
}

#[cfg(test)]
mod tests {
    use super::*;
    use toron_core::kernel::MachineState;

    fn run(log: &[ResultMailEvent]) -> (ResultMailState, Vec<ResultMailCmd>) {
        let m = build_result_mail_machine();
        let mut ms = MachineState::at(ResultMailState::Idle, ResultMailContext::default());
        let mut cmds = Vec::new();
        for e in log {
            let out = m.step_state(&ms, e);
            cmds.extend(out.commands.clone());
            ms = MachineState::at(
                out.configuration.primary().cloned().unwrap(),
                out.context.clone(),
            );
        }
        (
            *ms.configuration.primary().unwrap_or(&ResultMailState::Idle),
            cmds,
        )
    }

    #[test]
    fn one_message_log_notifies_each_owner_once_even_on_replay() {
        let (state, cmds) = run(&[
            ResultMailEvent::RedRow {
                id: "r1".into(),
                owner: "CrewA".into(),
            },
            ResultMailEvent::RedRow {
                id: "r1".into(),
                owner: "CrewA".into(),
            },
            ResultMailEvent::ProofEnd,
            ResultMailEvent::Land {
                bead: "bd-x".into(),
                assignee: "CrewB".into(),
            },
            ResultMailEvent::Replay {
                bead: "bd-x".into(),
            },
            ResultMailEvent::Finish,
        ]);
        assert_eq!(state, ResultMailState::Done);
        assert_eq!(
            cmds,
            vec![
                ResultMailCmd::Mail {
                    owner: "CrewA".into(),
                    body: "r1".into(),
                },
                ResultMailCmd::Mail {
                    owner: "CrewB".into(),
                    body: "bd-x landed".into(),
                },
            ]
        );
    }

    #[test]
    fn a_green_proof_emits_no_failure_mail() {
        let (state, cmds) = run(&[ResultMailEvent::Green]);
        assert_eq!(state, ResultMailState::Done);
        assert!(
            cmds.is_empty(),
            "green proof mails nobody about failures: {cmds:?}"
        );
    }

    /// The observations in spec/traces/ResultMail.recorded.jsonl come from
    /// this reducer's message log. Keep the action sequence pinned and check
    /// the recorded run with `spock trace` against spec/fleet/result_mail.spock.
    #[test]
    fn recorded_trace_actions_match_the_reducer() {
        fn action(e: &ResultMailEvent) -> &'static str {
            match e {
                ResultMailEvent::RedRow { .. } => "RedRow",
                ResultMailEvent::ProofEnd => "ProofEnd",
                ResultMailEvent::Land { .. } => "Land",
                ResultMailEvent::Replay { .. } => "Replay",
                ResultMailEvent::Green => "Green",
                ResultMailEvent::Finish => "Finish",
            }
        }
        let log = [
            ResultMailEvent::RedRow {
                id: "r1".into(),
                owner: "o1".into(),
            },
            ResultMailEvent::ProofEnd,
            ResultMailEvent::Land {
                bead: "bd1".into(),
                assignee: "o2".into(),
            },
            ResultMailEvent::Replay { bead: "bd1".into() },
        ];
        let observed: Vec<&str> = log.iter().map(action).collect();
        assert_eq!(observed, ["RedRow", "ProofEnd", "Land", "Replay"]);
        let (_, cmds) = run(&log);
        assert_eq!(
            cmds,
            vec![
                ResultMailCmd::Mail {
                    owner: "o1".into(),
                    body: "r1".into(),
                },
                ResultMailCmd::Mail {
                    owner: "o2".into(),
                    body: "bd1 landed".into(),
                },
            ]
        );

        // Replay the same log through the machine and check the recorded
        // states with spock trace.
        use toron_core::kernel::MachineState;
        let m = build_result_mail_machine();
        let mut ms = MachineState::at(ResultMailState::Idle, ResultMailContext::default());
        let mut row_owner: Option<String> = None;
        let mut land_owner: Option<String> = None;
        let state_of =
            |ctx: &ResultMailContext, row_owner: &Option<String>, land_owner: &Option<String>| {
                serde_json::json!({
                    "row_mails": ctx.mailed_rows.len(),
                    "land_mails": ctx.mailed_lands.len(),
                    "row_owner": row_owner,
                    "land_owner": land_owner,
                    "green": false,
                    "done": false,
                })
            };
        let mut entries =
            vec![serde_json::json!({ "state": state_of(&ms.context, &row_owner, &land_owner) })];
        for e in &log {
            let (name, arg): (&str, Option<&str>) = match e {
                ResultMailEvent::RedRow { owner, .. } => ("red_row", Some(owner.as_str())),
                ResultMailEvent::ProofEnd => ("proof_end", None),
                ResultMailEvent::Land { assignee, .. } => ("land", Some(assignee.as_str())),
                ResultMailEvent::Replay { .. } => ("replay", None),
                ResultMailEvent::Green => ("green", None),
                ResultMailEvent::Finish => ("proof_end", None),
            };
            let before = ms.context.mailed_rows.len();
            let before_l = ms.context.mailed_lands.len();
            let out = m.step_state(&ms, e);
            ms = MachineState::at(
                out.configuration.primary().cloned().unwrap(),
                out.context.clone(),
            );
            if ms.context.mailed_rows.len() > before
                && let ResultMailEvent::RedRow { owner, .. } = e
            {
                row_owner = Some(owner.clone());
            }
            if ms.context.mailed_lands.len() > before_l
                && let ResultMailEvent::Land { assignee, .. } = e
            {
                land_owner = Some(assignee.clone());
            }
            let mut entry = serde_json::json!({
                "action": name,
                "state": state_of(&ms.context, &row_owner, &land_owner),
            });
            if let Some(arg) = arg {
                entry["args"] = serde_json::json!([arg]);
            }
            entries.push(entry);
        }
        let trace_path = std::env::temp_dir().join("result-mail-recorded.jsonl");
        let jsonl = entries
            .iter()
            .map(|e| serde_json::to_string(e).expect("trace serializes"))
            .collect::<Vec<_>>()
            .join("\n")
            + "\n";
        std::fs::write(&trace_path, &jsonl).expect("write trace");
        let spock = std::env::var("FLYWHEEL_SPOCK").unwrap_or_else(|_| "spock".into());
        let spec =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("spec/fleet/result_mail.spock");
        match std::process::Command::new(&spock)
            .arg("trace")
            .arg(&spec)
            .arg(&trace_path)
            .arg("--model")
            .arg("fixed")
            .output()
        {
            Ok(out) => assert!(
                out.status.success(),
                "recorded run must conform: {}",
                String::from_utf8_lossy(&out.stdout)
            ),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                eprintln!("spock binary not found; skipping spock trace check");
            }
            Err(e) => panic!("spock trace: {e}"),
        }
    }
}
