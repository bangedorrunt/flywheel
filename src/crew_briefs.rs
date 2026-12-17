//! Crew briefs (bd-0uzrq.4): a dispatch that expects ONE structured reply.
//!
//! Live failure: crews piled up unread backlogs, "ack" meant read rather than
//! handled, and a done mail was free text matched by eye. A brief carries an
//! id; the crew's `crew done <brief> --receipt` references it, which closes the
//! brief and wakes the captain exactly once. Open briefs stay visible with
//! their age, so a silent crew is a row, not a memory.
//!
//! The reducer is pure: `(book, msg) -> effects`. The CLI owns persistence and
//! the wake, so a replayed reply closes nothing twice and rings no one twice.

use serde::{Deserialize, Serialize};

/// One brief: the id the crew replies with, who it went to, and when.
/// A brief sent on a bead thread carries `bead` plus the id it replaces
/// in `supersedes`; the replaced brief is marked `withdrawn_ts_us` and
/// leaves the open list so a crew never acts on a stale instruction.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Brief {
    pub id: String,
    pub pin: String,
    pub subject: String,
    pub opened_ts_us: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub closed_ts_us: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub receipt: Option<String>,
    /// bd-bi0mv: true when `receipt` is canonical typed JSON rather than prose.
    #[serde(default, skip_serializing_if = "is_false")]
    pub receipt_typed: bool,
    /// The bead thread this brief was sent on, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bead: Option<String>,
    /// The older brief on the same bead this one replaces, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supersedes: Option<String>,
    /// When this brief was withdrawn by a newer one on the same bead.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub withdrawn_ts_us: Option<u64>,
}

fn is_false(v: &bool) -> bool {
    !*v
}

/// The book, keyed by id in order of opening.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BriefBook {
    #[serde(default)]
    pub briefs: Vec<Brief>,
}

/// What can happen to the book.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Msg {
    Opened {
        brief: Brief,
        now_us: u64,
    },
    /// The crew's structured reply. `receipt` is what proved the work.
    Done {
        id: String,
        receipt: String,
        now_us: u64,
    },
}

/// What the interpreter must do after a message. The captain wake is the only
/// effect: closing a brief is the moment the captain must look.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Effect {
    WakeCaptain { id: String, pin: String },
}

/// One open brief as `crew inbox --open` reports it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct OpenBrief {
    pub id: String,
    pub pin: String,
    pub subject: String,
    pub age_secs: u64,
}

impl BriefBook {
    pub fn reduce(&mut self, msg: Msg) -> Vec<Effect> {
        match msg {
            Msg::Opened { brief, now_us } => {
                if self.briefs.iter().any(|b| b.id == brief.id) {
                    // A replayed open is not a second brief.
                    return Vec::new();
                }
                if let Some(bead) = brief.bead.as_deref() {
                    for b in self.briefs.iter_mut() {
                        if b.bead.as_deref() == Some(bead)
                            && b.closed_ts_us.is_none()
                            && b.withdrawn_ts_us.is_none()
                        {
                            b.withdrawn_ts_us = Some(now_us);
                        }
                    }
                }
                self.briefs.push(brief);
                Vec::new()
            }
            Msg::Done {
                id,
                receipt,
                now_us,
            } => {
                let Some(brief) = self.briefs.iter_mut().find(|b| b.id == id) else {
                    return Vec::new();
                };
                // A replayed done reply (or one for an already-closed brief)
                // closes nothing twice and rings no one twice.
                if brief.closed_ts_us.is_some() {
                    return Vec::new();
                }
                brief.closed_ts_us = Some(now_us);
                brief.receipt = Some(receipt);
                vec![Effect::WakeCaptain {
                    id: brief.id.clone(),
                    pin: brief.pin.clone(),
                }]
            }
        }
    }

    /// Every brief with no reply yet that no newer brief withdrew,
    /// oldest first, with its age. `pin` narrows to one crew.
    pub fn open_for(&self, pin: Option<&str>, now_us: u64) -> Vec<OpenBrief> {
        let mut rows: Vec<OpenBrief> = self
            .briefs
            .iter()
            .filter(|b| pin.is_none_or(|p| b.pin == p))
            .filter(|b| b.closed_ts_us.is_none() && b.withdrawn_ts_us.is_none())
            .map(|b| OpenBrief {
                id: b.id.clone(),
                pin: b.pin.clone(),
                subject: b.subject.clone(),
                age_secs: now_us.saturating_sub(b.opened_ts_us) / 1_000_000,
            })
            .collect();
        rows.sort_by_key(|r| std::cmp::Reverse(r.age_secs));
        rows
    }

    pub fn get(&self, id: &str) -> Option<&Brief> {
        self.briefs.iter().find(|b| b.id == id)
    }

    /// The live brief on a bead thread, if any: not closed, not withdrawn.
    pub fn live_for_bead(&self, bead: &str) -> Option<&Brief> {
        self.briefs.iter().find(|b| {
            b.bead.as_deref() == Some(bead)
                && b.closed_ts_us.is_none()
                && b.withdrawn_ts_us.is_none()
        })
    }
}

/// The identity line a fresh crew pane reads first: its pin, the toron tools
/// to use with it, and the one action to take now.
pub fn identity_prime(name: &str, mail_identity: &str, project: &str) -> String {
    format!(
        "MODE crew. You are {name}; your mail pin is {mail_identity} (project {project}). Use the toron MCP tools with project {project} and your pin {mail_identity}, never the pane name; only if those tools are missing, run the same toron command with --project {project} --as {mail_identity}. First action now: call presence_publish (pin {mail_identity}, state idle), then reply ready and wait. Do not run flywheel briefing (you are crew, not captain). Guard blocks unattributed or unreserved commits."
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn brief(id: &str, pin: &str, opened_ts_us: u64) -> Brief {
        Brief {
            id: id.to_string(),
            pin: pin.to_string(),
            subject: format!("brief {id}"),
            opened_ts_us,
            closed_ts_us: None,
            receipt: None,
            receipt_typed: false,
            bead: None,
            supersedes: None,
            withdrawn_ts_us: None,
        }
    }

    /// A brief with no reply ages into the open list — that is how a silent
    /// crew becomes a row the captain can see instead of a memory.
    #[test]
    fn an_unanswered_brief_ages_into_the_open_list() {
        let mut book = BriefBook::default();
        book.reduce(Msg::Opened {
            brief: brief("b1", "FrostyCreek", 1_000_000_000),
            now_us: 1_000_000_000,
        });
        let open = book.open_for(None, 1_000_000_000 + 90 * 1_000_000);
        assert_eq!(open.len(), 1, "{open:?}");
        assert_eq!(open[0].pin, "FrostyCreek");
        assert_eq!(open[0].age_secs, 90);
    }

    /// The structured reply closes the brief and emits EXACTLY ONE captain
    /// wake.
    #[test]
    fn a_done_reply_closes_the_brief_and_wakes_the_captain_once() {
        let mut book = BriefBook::default();
        book.reduce(Msg::Opened {
            brief: brief("b1", "FrostyCreek", 1),
            now_us: 1,
        });
        let effects = book.reduce(Msg::Done {
            id: "b1".into(),
            receipt: "commit abc123, proof green".into(),
            now_us: 5,
        });
        assert_eq!(
            effects,
            vec![Effect::WakeCaptain {
                id: "b1".into(),
                pin: "FrostyCreek".into()
            }]
        );
        assert!(
            book.open_for(None, 10).is_empty(),
            "a closed brief leaves the open list"
        );
        assert_eq!(
            book.get("b1").and_then(|b| b.receipt.as_deref()),
            Some("commit abc123, proof green")
        );
    }

    /// A replayed reply closes nothing twice and rings no one twice.
    #[test]
    fn a_replayed_reply_emits_nothing() {
        let mut book = BriefBook::default();
        book.reduce(Msg::Opened {
            brief: brief("b1", "FrostyCreek", 1),
            now_us: 1,
        });
        let first = book.reduce(Msg::Done {
            id: "b1".into(),
            receipt: "once".into(),
            now_us: 5,
        });
        assert_eq!(first.len(), 1);
        let replay = book.reduce(Msg::Done {
            id: "b1".into(),
            receipt: "again".into(),
            now_us: 9,
        });
        assert!(
            replay.is_empty(),
            "a replay must not ring the captain again"
        );
        // The first receipt is the record; a replay never rewrites it.
        assert_eq!(
            book.get("b1").and_then(|b| b.receipt.as_deref()),
            Some("once")
        );
        assert_eq!(book.get("b1").and_then(|b| b.closed_ts_us), Some(5));
    }

    /// A reply for an id nobody dispatched is not a close (and not a wake).
    #[test]
    fn a_reply_for_an_unknown_brief_does_nothing() {
        let mut book = BriefBook::default();
        let effects = book.reduce(Msg::Done {
            id: "nope".into(),
            receipt: "x".into(),
            now_us: 5,
        });
        assert!(effects.is_empty());
        assert!(book.open_for(None, 5).is_empty());
    }

    /// `crew inbox --pin` answers "what is outstanding for THIS crew" and
    /// nothing else.
    #[test]
    fn the_open_list_filters_to_one_pin() {
        let mut book = BriefBook::default();
        book.reduce(Msg::Opened {
            brief: brief("a1", "FrostyCreek", 1),
            now_us: 1,
        });
        book.reduce(Msg::Opened {
            brief: brief("a2", "BoldBay", 1),
            now_us: 1,
        });
        book.reduce(Msg::Opened {
            brief: brief("a3", "FrostyCreek", 1),
            now_us: 1,
        });
        assert_eq!(
            book.open_for(None, 2).len(),
            3,
            "no filter lists every crew"
        );
        let only = book.open_for(Some("FrostyCreek"), 2);
        assert_eq!(
            only.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(),
            vec!["a1", "a3"]
        );
        assert!(
            book.open_for(Some("Nobody"), 2).is_empty(),
            "an unknown pin has no briefs"
        );
    }

    fn bead_brief(id: &str, pin: &str, bead: &str, opened: u64) -> Brief {
        Brief {
            id: id.to_string(),
            pin: pin.to_string(),
            subject: format!("brief {id}"),
            opened_ts_us: opened,
            closed_ts_us: None,
            receipt: None,
            receipt_typed: false,
            bead: Some(bead.to_string()),
            supersedes: None,
            withdrawn_ts_us: None,
        }
    }

    /// A newer brief on the same bead withdraws the live one, so the crew
    /// only ever sees one live instruction per bead.
    #[test]
    fn a_newer_brief_on_the_same_bead_withdraws_the_live_one() {
        let mut book = BriefBook::default();
        book.reduce(Msg::Opened {
            brief: bead_brief("old", "FrostyCreek", "bd-x", 1),
            now_us: 1,
        });
        book.reduce(Msg::Opened {
            brief: bead_brief("new", "BoldBay", "bd-x", 2),
            now_us: 2,
        });
        let open = book.open_for(None, 3);
        assert_eq!(
            open.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(),
            vec!["new"],
            "the older brief leaves the open list: {open:?}"
        );
        assert_eq!(
            book.get("old").and_then(|b| b.withdrawn_ts_us),
            Some(2),
            "the older brief is marked withdrawn"
        );
        assert_eq!(
            book.live_for_bead("bd-x").map(|b| b.id.as_str()),
            Some("new")
        );
    }

    /// Briefs on different beads never withdraw each other.
    #[test]
    fn briefs_on_different_beads_stay_live_together() {
        let mut book = BriefBook::default();
        book.reduce(Msg::Opened {
            brief: bead_brief("one", "FrostyCreek", "bd-1", 1),
            now_us: 1,
        });
        book.reduce(Msg::Opened {
            brief: bead_brief("two", "BoldBay", "bd-2", 2),
            now_us: 2,
        });
        assert_eq!(book.open_for(None, 3).len(), 2);
    }

    /// bd-vk0do: a real book run (open, supersede, done) conforms to
    /// `spec/fleet/assign_brief.spock`; briefing the live id twice is
    /// rejected. bd-82tyn: checked with `spock trace` (everystate retired).
    /// The book owns the live and retired briefs, so each observation carries
    /// `live` and `retired` and leaves the grant and notice sets (cmd_assign's
    /// and the mail's) to the model; `spock trace` treats an absent field as
    /// unknown. Superseding b1 with p2's brief retires b1 and withdraws no
    /// one: p1 was told to stand down by the reassign, never p2. The test
    /// runs `spock` itself when it is on PATH (override with `FLYWHEEL_SPOCK`).
    #[test]
    fn a_recorded_open_supersede_done_conforms() {
        use serde_json::json;

        fn live_of(book: &BriefBook) -> Vec<&str> {
            let mut live: Vec<&str> = book
                .briefs
                .iter()
                .filter(|b| b.closed_ts_us.is_none() && b.withdrawn_ts_us.is_none())
                .filter(|b| b.bead.as_deref() == Some("bd-x"))
                .map(|b| b.id.as_str())
                .collect();
            live.sort();
            live
        }
        fn retired_of(book: &BriefBook) -> Vec<&str> {
            let mut retired: Vec<&str> = book
                .briefs
                .iter()
                .filter(|b| b.withdrawn_ts_us.is_some())
                .filter(|b| b.bead.as_deref() == Some("bd-x"))
                .map(|b| b.id.as_str())
                .collect();
            retired.sort();
            retired
        }
        fn state_of(book: &BriefBook) -> serde_json::Value {
            json!({ "live": live_of(book), "retired": retired_of(book) })
        }
        fn obs(book: &BriefBook, action: &str, args: serde_json::Value) -> serde_json::Value {
            json!({ "action": action, "args": args, "state": state_of(book) })
        }

        let mut book = BriefBook::default();
        let mut trace = vec![json!({ "state": state_of(&book) })];
        // Open for A: the grant, then the brief.
        trace.push(obs(&book, "assign", json!(["p1", false])));
        book.reduce(Msg::Opened {
            brief: bead_brief("b1", "p1", "bd-x", 1),
            now_us: 1,
        });
        trace.push(obs(&book, "brief", json!(["b1", "p1"])));
        // Open for B: a re-grant, then the superseding brief withdraws b1.
        trace.push(obs(&book, "assign", json!(["p2", true])));
        book.reduce(Msg::Opened {
            brief: bead_brief("b2", "p2", "bd-x", 2),
            now_us: 2,
        });
        assert!(
            book.briefs
                .iter()
                .any(|b| b.id == "b1" && b.withdrawn_ts_us.is_some()),
            "the superseding brief must withdraw b1"
        );
        trace.push(obs(&book, "brief", json!(["b2", "p2"])));
        // Close the live brief.
        book.reduce(Msg::Done {
            id: "b2".into(),
            receipt: "done".into(),
            now_us: 3,
        });
        trace.push(obs(&book, "done", json!(["b2"])));

        let to_jsonl = |trace: &[serde_json::Value]| {
            trace
                .iter()
                .map(|o| serde_json::to_string(o).expect("json"))
                .collect::<Vec<_>>()
                .join("\n")
                + "\n"
        };
        // The checked-in fixture is the model's full trace; the real run must
        // agree with it on every action and on the live set.
        let project = |text: &str| -> Vec<serde_json::Value> {
            text.lines()
                .filter(|l| !l.trim().is_empty())
                .map(|l| {
                    let v: serde_json::Value = serde_json::from_str(l).expect("trace json");
                    let mut o = json!({
                        "state": { "live": v["state"]["live"], "retired": v["state"]["retired"] }
                    });
                    if let Some(action) = v.get("action") {
                        o["action"] = action.clone();
                        o["args"] = v["args"].clone();
                    }
                    o
                })
                .collect()
        };
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let good_jsonl = to_jsonl(&trace);
        assert_eq!(
            project(
                &std::fs::read_to_string(root.join("spec/traces/AssignBrief.recorded.jsonl"))
                    .expect("checked-in recorded trace")
            ),
            project(&good_jsonl),
            "the recorded trace drifted from the real run; regenerate the fixture"
        );
        // Doctored: brief the live id twice. The spec forbids it.
        let mut bad = trace[..3].to_vec();
        bad.push(trace[2].clone());
        let bad_jsonl = to_jsonl(&bad);
        assert_eq!(
            project(
                &std::fs::read_to_string(root.join("spec/traces/AssignBrief.double-brief.jsonl"))
                    .expect("checked-in doctored trace")
            ),
            project(&bad_jsonl),
            "the doctored trace drifted; regenerate the fixture"
        );

        let dir = std::env::temp_dir().join(format!("assign-brief-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("trace dir");
        let good = dir.join("recorded.jsonl");
        let bad_path = dir.join("double-brief.jsonl");
        std::fs::write(&good, &good_jsonl).expect("write trace");
        std::fs::write(&bad_path, &bad_jsonl).expect("write bad trace");
        let spock = std::env::var("FLYWHEEL_SPOCK").unwrap_or_else(|_| "spock".into());
        let spec = root.join("spec/fleet/assign_brief.spock");
        let run = |trace: &std::path::Path| {
            std::process::Command::new(&spock)
                .arg("trace")
                .arg(&spec)
                .arg(trace)
                .arg("--model")
                .arg("fixed")
                .output()
        };
        let ok = match run(&good) {
            Ok(out) => out,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                eprintln!("spock binary not found; skipping spock trace check");
                let _ = std::fs::remove_dir_all(&dir);
                return;
            }
            Err(e) => panic!("spock trace: {e}"),
        };
        assert!(
            ok.status.success(),
            "recorded trace must conform: {}{}",
            String::from_utf8_lossy(&ok.stdout),
            String::from_utf8_lossy(&ok.stderr)
        );
        let bad_out = run(&bad_path).expect("spock trace");
        assert_eq!(
            bad_out.status.code(),
            Some(14),
            "double brief must fail: {}",
            String::from_utf8_lossy(&bad_out.stdout)
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
