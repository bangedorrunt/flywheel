//! Bead-optional work unit statechart (bd-ihiqo.3).
//!
//! One work unit from unbound to closed: bind a bead id or an ad-hoc
//! objective plus its verify command, verify green, then close exactly one
//! way (ship land for a bead, commit plus journal receipt without one). A
//! handoff mints the bead, and only a handoff does. Pure fold; commands are
//! descriptive only. Mirrors `spec/fleet/work_unit.spock` (event names match the spec
//! actions one for one so the conformance trace is a direct reading).

use serde::{Deserialize, Serialize};
use toron_core::kernel::{ActionQueue, Cmd as CmdTrait, Durability, Machine, StatechartDefinition};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum UnitState {
    Unbound,
    Bound,
    Verified,
    Closed,
    Retired,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum UnitEvent {
    BindBead { id: String },
    BindAdHoc { objective: String },
    Verify,
    Handoff,
    CloseBead { id: String },
    CloseAdHoc,
    Retire,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct UnitContext {
    pub bead: Option<String>,
    pub objective: Option<String>,
    pub verified: bool,
    pub handed_off: bool,
    pub bead_created: bool,
    pub closed: Option<String>,
    pub closed_count: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum UnitCmd {
    CloseBead { id: String },
    CloseCommit { key: String },
    CreateBead { objective: String },
    Journal { key: String },
}

impl CmdTrait for UnitCmd {
    fn durability(&self) -> Durability {
        Durability::Ephemeral
    }
}

pub struct UnitProgramDef;

impl StatechartDefinition for UnitProgramDef {
    type State = UnitState;
    type Event = UnitEvent;
    type Context = UnitContext;
    type Cmd = UnitCmd;
    type Msg = UnitEvent;
    type Err = String;

    fn machine() -> Machine<Self::State, Self::Event, Self::Context, Self::Cmd> {
        Machine::builder(UnitState::Unbound, UnitContext::default())
            .state(UnitState::Unbound, |node| {
                let bind_bead = node
                    .transition(UnitState::Bound)
                    .on(|e| matches!(e, UnitEvent::BindBead { .. }))
                    .action(|ctx, e, q: &mut ActionQueue<_, _>| {
                        if let UnitEvent::BindBead { id } = e {
                            ctx.bead = Some(id.clone());
                            q.exec(UnitCmd::Journal {
                                key: format!("unit:bind:{id}"),
                            });
                        }
                    });
                let bind_adhoc = node
                    .transition(UnitState::Bound)
                    .on(|e| matches!(e, UnitEvent::BindAdHoc { .. }))
                    .action(|ctx, e, q: &mut ActionQueue<_, _>| {
                        if let UnitEvent::BindAdHoc { objective } = e {
                            ctx.objective = Some(objective.clone());
                            q.exec(UnitCmd::Journal {
                                key: "unit:bind:adhoc".into(),
                            });
                        }
                    });
                let retire = node
                    .transition(UnitState::Retired)
                    .on(|e| matches!(e, UnitEvent::Retire));
                node.on(bind_bead).on(bind_adhoc).on(retire)
            })
            .state(UnitState::Bound, |node| {
                let verify = node
                    .transition(UnitState::Verified)
                    .on(|e| matches!(e, UnitEvent::Verify))
                    .action(|ctx, _, q: &mut ActionQueue<_, _>| {
                        ctx.verified = true;
                        q.exec(UnitCmd::Journal {
                            key: "unit:verify:green".into(),
                        });
                    });
                let handoff = node
                    .transition(UnitState::Bound)
                    .on(|e| matches!(e, UnitEvent::Handoff))
                    .action(|ctx, _, q: &mut ActionQueue<_, _>| {
                        ctx.handed_off = true;
                        if ctx.bead.is_none()
                            && !ctx.bead_created
                            && let Some(objective) = ctx.objective.clone()
                        {
                            ctx.bead_created = true;
                            q.exec(UnitCmd::CreateBead { objective });
                        }
                        q.exec(UnitCmd::Journal {
                            key: "unit:handoff".into(),
                        });
                    });
                let close_bead = node
                    .transition(UnitState::Closed)
                    .on(|e| matches!(e, UnitEvent::CloseBead { .. }))
                    .guard(|ctx, _| ctx.verified && ctx.bead.is_some() && ctx.closed.is_none())
                    .action(|ctx, e, q: &mut ActionQueue<_, _>| {
                        if let UnitEvent::CloseBead { id } = e {
                            ctx.closed = Some("ship".into());
                            ctx.closed_count += 1;
                            q.exec(UnitCmd::CloseBead { id: id.clone() });
                        }
                    });
                let close_adhoc = node
                    .transition(UnitState::Closed)
                    .on(|e| matches!(e, UnitEvent::CloseAdHoc))
                    .guard(|ctx, _| ctx.verified && ctx.bead.is_none() && ctx.closed.is_none())
                    .action(|ctx, _, q: &mut ActionQueue<_, _>| {
                        ctx.closed = Some("commit".into());
                        ctx.closed_count += 1;
                        q.exec(UnitCmd::CloseCommit {
                            key: "unit:commit".into(),
                        });
                    });
                let retire = node
                    .transition(UnitState::Retired)
                    .on(|e| matches!(e, UnitEvent::Retire));
                node.on(verify)
                    .on(handoff)
                    .on(close_bead)
                    .on(close_adhoc)
                    .on(retire)
            })
            .state(UnitState::Verified, |node| {
                let handoff = node
                    .transition(UnitState::Verified)
                    .on(|e| matches!(e, UnitEvent::Handoff))
                    .action(|ctx, _, q: &mut ActionQueue<_, _>| {
                        ctx.handed_off = true;
                        if ctx.bead.is_none()
                            && !ctx.bead_created
                            && let Some(objective) = ctx.objective.clone()
                        {
                            ctx.bead_created = true;
                            q.exec(UnitCmd::CreateBead { objective });
                        }
                        q.exec(UnitCmd::Journal {
                            key: "unit:handoff".into(),
                        });
                    });
                let close_bead = node
                    .transition(UnitState::Closed)
                    .on(|e| matches!(e, UnitEvent::CloseBead { .. }))
                    .guard(|ctx, _| ctx.verified && ctx.bead.is_some() && ctx.closed.is_none())
                    .action(|ctx, e, q: &mut ActionQueue<_, _>| {
                        if let UnitEvent::CloseBead { id } = e {
                            ctx.closed = Some("ship".into());
                            ctx.closed_count += 1;
                            q.exec(UnitCmd::CloseBead { id: id.clone() });
                        }
                    });
                let close_adhoc = node
                    .transition(UnitState::Closed)
                    .on(|e| matches!(e, UnitEvent::CloseAdHoc))
                    .guard(|ctx, _| ctx.verified && ctx.bead.is_none() && ctx.closed.is_none())
                    .action(|ctx, _, q: &mut ActionQueue<_, _>| {
                        ctx.closed = Some("commit".into());
                        ctx.closed_count += 1;
                        q.exec(UnitCmd::CloseCommit {
                            key: "unit:commit".into(),
                        });
                    });
                let retire = node
                    .transition(UnitState::Retired)
                    .on(|e| matches!(e, UnitEvent::Retire));
                node.on(handoff).on(close_bead).on(close_adhoc).on(retire)
            })
            .state(UnitState::Closed, |node| {
                let retire = node
                    .transition(UnitState::Retired)
                    .on(|e| matches!(e, UnitEvent::Retire));
                node.on(retire)
            })
            .final_state(UnitState::Retired, |node| node)
            .build()
    }

    fn init_event() -> Self::Event {
        UnitEvent::Retire
    }

    fn extract_event(msg: &Self::Msg) -> Option<Self::Event> {
        Some(msg.clone())
    }

    fn failure(_failure: &toron_core::kernel::Failure<Self::Err>) -> Self::Msg {
        UnitEvent::Retire
    }
}

#[must_use]
pub fn build_work_unit_machine() -> Machine<UnitState, UnitEvent, UnitContext, UnitCmd> {
    UnitProgramDef::machine()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One message log per route: a bead closes by ship, an ad-hoc unit
    /// closes by commit, and a handoff mints the bead exactly once.
    #[test]
    fn one_message_log_per_close_route_plus_handoff() {
        use toron_core::kernel::MachineState;

        let m = build_work_unit_machine();
        let mut ms = MachineState::at(UnitState::Unbound, UnitContext::default());
        let mut cmds = Vec::new();
        let feed = |ms: &MachineState<UnitState, UnitContext>,
                    event: &UnitEvent,
                    cmds: &mut Vec<UnitCmd>| {
            let out = m.step_state(ms, event);
            cmds.extend(out.commands.clone());
            MachineState::at(
                out.configuration
                    .primary()
                    .cloned()
                    .unwrap_or(UnitState::Unbound),
                out.context,
            )
        };

        // Bead route: bind, verify, close by ship.
        ms = feed(&ms, &UnitEvent::BindBead { id: "bd-1".into() }, &mut cmds);
        ms = feed(&ms, &UnitEvent::Verify, &mut cmds);
        ms = feed(&ms, &UnitEvent::CloseBead { id: "bd-1".into() }, &mut cmds);
        assert_eq!(ms.configuration.primary(), Some(&UnitState::Closed));
        assert!(!ms.context.bead_created, "no handoff, no mint");
        assert!(
            cmds.iter()
                .any(|c| matches!(c, UnitCmd::CloseBead { id } if id == "bd-1")),
            "a bead closes by ship land: {cmds:?}"
        );

        // Ad-hoc route with a handoff: the handoff mints exactly one bead,
        // and the close goes by commit.
        let mut ms = MachineState::at(UnitState::Unbound, UnitContext::default());
        ms = feed(
            &ms,
            &UnitEvent::BindAdHoc {
                objective: "o".into(),
            },
            &mut cmds,
        );
        let before: usize = cmds
            .iter()
            .filter(|c| matches!(c, UnitCmd::CreateBead { .. }))
            .count();
        ms = feed(&ms, &UnitEvent::Handoff, &mut cmds);
        ms = feed(&ms, &UnitEvent::Verify, &mut cmds);
        ms = feed(&ms, &UnitEvent::Handoff, &mut cmds);
        assert_eq!(
            cmds.iter()
                .filter(|c| matches!(c, UnitCmd::CreateBead { .. }))
                .count(),
            before + 1,
            "one handoff mints one bead, a second handoff mints none: {cmds:?}"
        );
        ms = feed(&ms, &UnitEvent::CloseAdHoc, &mut cmds);
        assert_eq!(ms.configuration.primary(), Some(&UnitState::Closed));
        assert!(
            cmds.iter()
                .any(|c| matches!(c, UnitCmd::CloseCommit { .. }))
        );
    }

    /// An unverified close never fires: the guard holds the transition shut.
    #[test]
    fn an_unverified_close_does_not_fire() {
        use toron_core::kernel::MachineState;

        let m = build_work_unit_machine();
        let ms = MachineState::at(UnitState::Unbound, UnitContext::default());
        let mut cmds = Vec::new();
        let out = m.step_state(
            &ms,
            &UnitEvent::BindAdHoc {
                objective: "o".into(),
            },
        );
        let ms = MachineState::at(
            out.configuration
                .primary()
                .cloned()
                .unwrap_or(UnitState::Unbound),
            out.context,
        );
        cmds.extend(out.commands.clone());
        let before = ms.clone();
        let out = m.step_state(&ms, &UnitEvent::CloseAdHoc);
        assert_eq!(
            out.configuration.primary(),
            before.configuration.primary(),
            "no verify, no close"
        );
        assert!(
            cmds.iter()
                .all(|c| !matches!(c, UnitCmd::CloseCommit { .. })),
            "no close command without green verify: {cmds:?}"
        );
    }

    /// bd-ihiqo.3: the conformance trace is a real chart run — once with a
    /// bead (bind, verify, close by ship) and once ad-hoc (bind, handoff,
    /// verify, close by commit). The test checks both recorded traces with
    /// `spock trace` against spec/fleet/work_unit.spock.
    #[test]
    fn conformance_traces_match_the_model() {
        use toron_core::kernel::MachineState;

        fn run(events: &[UnitEvent]) -> Vec<serde_json::Value> {
            let m = build_work_unit_machine();
            let mut ms = MachineState::at(UnitState::Unbound, UnitContext::default());
            let mut trace = vec![serde_json::json!({
                "state": {
                    "kind": "Unbound", "verified": false, "handed_off": false,
                    "bead_created": false, "closed": "Open", "close_count": 0,
                }
            })];
            for e in events {
                let out = m.step_state(&ms, e);
                let name = match e {
                    UnitEvent::BindBead { .. } => "bind_bead",
                    UnitEvent::BindAdHoc { .. } => "bind_adhoc",
                    UnitEvent::Verify => "verify",
                    UnitEvent::Handoff => "handoff",
                    UnitEvent::CloseBead { .. } => "close_bead",
                    UnitEvent::CloseAdHoc => "close_adhoc",
                    UnitEvent::Retire => "idle",
                };
                ms = MachineState::at(
                    out.configuration
                        .primary()
                        .cloned()
                        .unwrap_or(UnitState::Unbound),
                    out.context.clone(),
                );
                trace.push(serde_json::json!({
                    "action": name,
                    "state": {
                        "kind": match ms.context.bead {
                            Some(_) => "Bead",
                            None if ms.context.objective.is_some() => "Adhoc",
                            None => "Unbound",
                        },
                        "verified": ms.context.verified,
                        "handed_off": ms.context.handed_off,
                        "bead_created": ms.context.bead_created,
                        "closed": match ms.context.closed.as_deref() {
                            None => "Open",
                            Some("ship") => "Ship",
                            Some("commit") => "Commit",
                            Some(other) => other,
                        },
                        "close_count": ms.context.closed_count,
                    }
                }));
            }
            trace
        }
        fn to_jsonl(trace: &[serde_json::Value]) -> String {
            trace
                .iter()
                .map(|o| serde_json::to_string(o).expect("trace serializes"))
                .collect::<Vec<_>>()
                .join("\n")
                + "\n"
        }
        let bead_run = run(&[
            UnitEvent::BindBead { id: "bd-1".into() },
            UnitEvent::Verify,
            UnitEvent::CloseBead { id: "bd-1".into() },
        ]);
        assert_eq!(
            bead_run
                .last()
                .and_then(|o| o.get("action"))
                .and_then(|a| a.as_str()),
            Some("close_bead")
        );
        let adhoc_run = run(&[
            UnitEvent::BindAdHoc {
                objective: "o".into(),
            },
            UnitEvent::Handoff,
            UnitEvent::Verify,
            UnitEvent::CloseAdHoc,
        ]);
        assert_eq!(
            adhoc_run
                .last()
                .and_then(|o| o["state"].get("closed"))
                .and_then(|c| c.as_str()),
            Some("Commit")
        );
        let mut bad = bead_run.clone();
        let last = bad.last().expect("bead run").clone();
        bad.push(last);
        let out_path = |var: &str, fallback: &str| {
            std::env::var(var)
                .map(std::path::PathBuf::from)
                .unwrap_or_else(|_| std::env::temp_dir().join(fallback))
        };
        let parse_jsonl = |text: &str| -> Vec<serde_json::Value> {
            text.lines()
                .filter(|l| !l.trim().is_empty())
                .map(|l| serde_json::from_str(l).expect("trace json"))
                .collect()
        };
        let check_in = |var: &str, fallback: &str, want: &str, fixture: &str| {
            let path = out_path(var, fallback);
            if std::env::var(var).is_err() {
                let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("spec/traces");
                assert_eq!(
                    parse_jsonl(
                        &std::fs::read_to_string(root.join(fixture)).expect("checked-in trace")
                    ),
                    parse_jsonl(want),
                    "the recorded trace drifted from the real run; regenerate the fixture"
                );
            }
            std::fs::write(&path, want).expect("write trace");
            path
        };
        let good_path = check_in(
            "CONFORM_TRACE_OUT",
            "wu-recorded.jsonl",
            &to_jsonl(&bead_run),
            "WorkUnit.recorded.jsonl",
        );
        let adhoc_path = check_in(
            "CONFORM_ADHOC_TRACE_OUT",
            "wu-adhoc.jsonl",
            &to_jsonl(&adhoc_run),
            "WorkUnit.adhoc.recorded.jsonl",
        );
        let bad_path = check_in(
            "CONFORM_BAD_TRACE_OUT",
            "wu-double-close.jsonl",
            &to_jsonl(&bad),
            "WorkUnit.double-close.jsonl",
        );
        let spock = std::env::var("FLYWHEEL_SPOCK").unwrap_or_else(|_| "spock".into());
        let spec =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("spec/fleet/work_unit.spock");
        let run = |trace: &std::path::Path| {
            std::process::Command::new(&spock)
                .arg("trace")
                .arg(&spec)
                .arg(trace)
                .arg("--model")
                .arg("fixed")
                .output()
        };
        for good in [&good_path, &adhoc_path] {
            let out = match run(good) {
                Ok(out) => out,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    eprintln!("spock binary not found; skipping spock trace check");
                    return;
                }
                Err(e) => panic!("spock trace: {e}"),
            };
            assert!(
                out.status.success(),
                "recorded trace must conform: {}",
                String::from_utf8_lossy(&out.stdout)
            );
        }
        let bad_out = run(&bad_path).expect("spock trace");
        assert_eq!(bad_out.status.code(), Some(14), "a double close must fail");
    }
}
