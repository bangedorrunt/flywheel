// governed-by: ADR-0012
//! Pure converter from ordered doorbell effect-journal rows to `spock trace`
//! observations for the `DeferredQueue` model (bd-uawqo).
//!
//! The journal is already ordered and journaled BEFORE each effect runs, so it
//! is a faithful recording. Each row becomes zero, one or two observations
//! carrying the model's action name and the values of its variables. Nothing
//! here reads a clock, socket or env; the integration test supplies the rows.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::{Value, json};

/// The two abstract messages of `DeferredQueue`: an act-now line is the brief
/// (the only message allowed to preempt a working pane); every other wake is
/// the peer, which queues behind a working pane.
fn message_of(line: &str) -> &'static str {
    if doorbell_core::is_act_now_line(line) {
        "brief"
    } else {
        "peer"
    }
}

/// A running conversion. The first observation is the initial state; each
/// subsequent one names the spec action and the full state after the step.
pub struct DeferredQueueTrace {
    pub observations: Vec<Value>,
    /// The doctored recorder that does not consume the queue on a ring, so
    /// the same mail rings twice (the live double-ring regression).
    ring_twice: bool,
    arrived: BTreeSet<String>,
    queued: BTreeSet<String>,
    rung: BTreeSet<String>,
    audited: BTreeSet<String>,
    working: bool,
    rings: BTreeMap<String, u64>,
}

impl Default for DeferredQueueTrace {
    fn default() -> Self {
        Self::new()
    }
}

impl DeferredQueueTrace {
    pub fn new() -> Self {
        Self::with_ring_twice(false)
    }

    pub fn with_ring_twice(ring_twice: bool) -> Self {
        let mut this = Self {
            observations: Vec::new(),
            ring_twice,
            arrived: BTreeSet::new(),
            queued: BTreeSet::new(),
            rung: BTreeSet::new(),
            audited: BTreeSet::new(),
            working: true, // DeferredQueue Init: the wake lands mid-turn
            rings: BTreeMap::from([("brief".into(), 0), ("peer".into(), 0)]),
        };
        this.push(None);
        this
    }

    fn state(&self) -> Value {
        let set = |s: &BTreeSet<String>| -> Value {
            Value::Array(s.iter().cloned().map(Value::String).collect())
        };
        json!({
            "arrived": set(&self.arrived),
            "queued": set(&self.queued),
            "rung": set(&self.rung),
            "audited": set(&self.audited),
            "working": self.working,
            "preempted": Value::Array(vec![]),
            "rings": self
                .rings
                .iter()
                .map(|(k, v)| json!([k, v]))
                .collect::<Vec<_>>(),
        })
    }

    fn push(&mut self, step: Option<(&str, Option<&str>)>) {
        let mut obs = json!({ "state": self.state() });
        if let Some((action, arg)) = step {
            obs["action"] = json!(action);
            if let Some(arg) = arg {
                obs["args"] = json!([arg]);
            }
        }
        self.observations.push(obs);
    }

    fn ring(&mut self, m: &str) {
        *self.rings.entry(m.to_string()).or_default() += 1;
    }

    /// Convert one journal row. `rt_kind` and the serialized effects are the
    /// only inputs; a row that carries no queue decision is an `Idle` step.
    pub fn observe(&mut self, row: &Value) {
        let rt = row["msg"]["rt_kind"].as_str().unwrap_or("");
        let effects = row["actions"].as_array().cloned().unwrap_or_default();
        let prompts: Vec<&str> = effects
            .iter()
            .filter_map(|e| e.get("Prompt")?.get("line")?.as_str())
            .collect();
        let audits: Vec<(&str, &str)> = effects
            .iter()
            .filter_map(|e| {
                let a = e.get("Audit")?;
                Some((a.get("kind")?.as_str()?, a.get("detail")?.as_str()?))
            })
            .collect();
        let digests: Vec<&str> = effects
            .iter()
            .filter_map(|e| e.get("Digest")?.get("line")?.as_str())
            .collect();

        // A status change to idle is two spec steps: the turn ends
        // (`ReachPrompt`) and then the queue drains in ONE ring.
        if rt == "PlaneStatus" && row["msg"]["status"].as_str() == Some("idle") {
            if self.working {
                self.working = false;
                self.push(Some(("reach_prompt", None)));
            }
            if !prompts.is_empty() {
                for line in &prompts {
                    let m = message_of(line);
                    self.rung.insert(m.to_string());
                    self.queued.remove(m);
                    self.ring(m);
                }
                self.push(Some(("ring", None)));
                if self.ring_twice {
                    // The regression: the queue was not consumed, so the
                    // same mail is rung a second time at the same idle edge.
                    self.push(Some(("ring", None)));
                }
            } else {
                self.push(None);
            }
            return;
        }

        // A wake queued while the pane is working is an arrival.
        for line in &digests {
            let m = message_of(line);
            if self.arrived.insert(m.to_string()) {
                self.queued.insert(m.to_string());
                self.push(Some(("arrive", Some(m))));
            } else {
                self.push(Some(("reread_by_idle_edge", Some(m))));
            }
        }

        // The second producer's copy of an already accounted wake changes
        // nothing observable — the idle-edge re-read / dedup step.
        for (kind, detail) in &audits {
            match *kind {
                // A working pane queues the wake: that is an Arrive in the
                // model (the newer class may supersede, still one arrival).
                "queued" | "merged" | "superseded" => {
                    let m = message_of(detail);
                    if self.arrived.insert(m.to_string()) {
                        self.queued.insert(m.to_string());
                        self.push(Some(("arrive", Some(m))));
                    } else {
                        self.push(Some(("reread_by_idle_edge", Some(m))));
                    }
                }
                "already_rung" | "dedup" | "deferred" => {
                    self.push(Some(("reread_by_idle_edge", Some(message_of(detail)))));
                }
                "system-notice" => {
                    let m = message_of(detail);
                    if self.arrived.insert(m.to_string()) {
                        self.audited.insert(m.to_string());
                        self.push(Some(("audit", Some(m))));
                    } else {
                        self.push(None);
                    }
                }
                _ => self.push(None),
            }
        }

        if digests.is_empty() && audits.is_empty() {
            // Died/RestartWatch, Resume, PlaneStatus working, ...: no queue
            // decision, so the spec is allowed to stutter.
            self.push(None);
        }
    }

    /// All observations as JSON Lines, one per line.
    pub fn to_jsonl(&self) -> String {
        let mut out = String::new();
        for obs in &self.observations {
            out.push_str(&obs.to_string());
            out.push('\n');
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_initial_observation_is_the_models_init_state() {
        let trace = DeferredQueueTrace::new();
        let first = &trace.observations[0];
        assert!(
            first.get("action").is_none(),
            "the first row is the initial state"
        );
        assert_eq!(first["state"]["working"], true);
        assert_eq!(first["state"]["queued"], json!([]));
        assert_eq!(first["state"]["rings"], json!([["brief", 0], ["peer", 0]]));
    }

    #[test]
    fn a_deferral_then_idle_drain_rings_once() {
        let mut trace = DeferredQueueTrace::new();
        trace.observe(&json!({
            "msg":{"rt_kind":"Watch"},
            "actions":[{"Digest":{"pin":"P","line":"[doorbell] kind 9. Pull: toron next","why":"working"}}],
            "executed":{}
        }));
        trace.observe(&json!({
            "msg":{"rt_kind":"PlaneStatus","status":"idle"},
            "actions":[{"Prompt":{"pin":"P","line":"[doorbell] kind 9. Pull: toron next"}}],
            "executed":{}
        }));
        let actions: Vec<&str> = trace
            .observations
            .iter()
            .skip(1)
            .filter_map(|o| o["action"].as_str())
            .collect();
        assert_eq!(
            actions,
            vec!["arrive", "reach_prompt", "ring"],
            "{actions:?}"
        );
        let last = trace.observations.last().unwrap();
        assert_eq!(last["state"]["rings"], json!([["brief", 0], ["peer", 1]]));
        assert_eq!(last["state"]["queued"], json!([]));
        assert_eq!(last["state"]["rung"], json!(["peer"]));
    }

    #[test]
    fn a_second_producers_copy_is_a_no_op_step() {
        let mut trace = DeferredQueueTrace::new();
        trace.observe(&json!({
            "msg":{"rt_kind":"Watch"},
            "actions":[{"Digest":{"pin":"P","line":"[doorbell] kind 9. Pull: toron next","why":"working"}}],
            "executed":{}
        }));
        trace.observe(&json!({
            "msg":{"rt_kind":"Watch"},
            "actions":[{"Audit":{"kind":"already_rung","pin":"P","detail":"[doorbell] kind 9"}}],
            "executed":{}
        }));
        let last = trace.observations.last().unwrap();
        assert_eq!(last["action"], "reread_by_idle_edge");
        assert_eq!(
            last["state"]["rings"],
            json!([["brief", 0], ["peer", 0]]),
            "a repeated wake never rings"
        );
    }
}

// ---- bd-uawqo leg 2: flywheel commit CAS -> TrackerCas observations ----

/// One recorded step of a real `flywheel commit` race. The recorder names the
/// lander and the state it actually read/spliced; the converter is pure.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TrackerEvent<'a> {
    Refresh {
        lander: &'a str,
        ver: u64,
        splice: Vec<&'a str>,
    },
    CasFail {
        lander: &'a str,
    },
    CasOk {
        lander: &'a str,
    },
}

/// Running conversion of a CAS run to `spock trace` observations against
/// `spec/journal/tracker_cas.spock` (bd-82tyn: everystate retired). The
/// initial observation is the model's init; each later one names the action,
/// its lander arg and the full state after the step.
pub struct TrackerCasTrace {
    pub observations: Vec<Value>,
    head_rows: BTreeSet<String>,
    ver: u64,
    phase: BTreeMap<String, String>,
    read_ver: BTreeMap<String, u64>,
    splice_rows: BTreeMap<String, Vec<String>>,
    attempts: BTreeMap<String, u64>,
    done: BTreeMap<String, bool>,
}

impl Default for TrackerCasTrace {
    fn default() -> Self {
        Self::new()
    }
}

impl TrackerCasTrace {
    pub fn new() -> Self {
        let landers = ["l1", "l2"];
        let mut this = Self {
            observations: Vec::new(),
            head_rows: BTreeSet::new(),
            ver: 0,
            phase: landers
                .iter()
                .map(|l| (l.to_string(), "Init".into()))
                .collect(),
            read_ver: landers.iter().map(|l| (l.to_string(), 0)).collect(),
            splice_rows: landers
                .iter()
                .map(|l| (l.to_string(), Vec::new()))
                .collect(),
            attempts: landers.iter().map(|l| (l.to_string(), 0)).collect(),
            done: landers.iter().map(|l| (l.to_string(), false)).collect(),
        };
        this.push(None, None);
        this
    }

    fn push(&mut self, action: Option<&str>, lander: Option<&str>) {
        let mut obs = json!({ "state": {
            "head_rows": self.head_rows.iter().cloned().collect::<Vec<_>>(),
            "ver": self.ver,
            "phase": self.phase,
            "read_ver": self.read_ver,
            "splice_rows": self.splice_rows,
            "attempts": self.attempts,
            "done": self.done,
        }});
        if let Some(action) = action {
            obs["action"] = json!(action);
        }
        if let Some(lander) = lander {
            obs["args"] = json!([lander]);
        }
        self.observations.push(obs);
    }

    pub fn observe(&mut self, event: &TrackerEvent<'_>) {
        match event {
            TrackerEvent::Refresh {
                lander,
                ver,
                splice,
            } => {
                self.read_ver.insert(lander.to_string(), *ver);
                self.splice_rows.insert(
                    lander.to_string(),
                    splice.iter().map(|s| s.to_string()).collect(),
                );
                self.phase.insert(lander.to_string(), "Ready".into());
                self.push(Some("refresh"), Some(lander));
            }
            TrackerEvent::CasFail { lander } => {
                let n = self.attempts.get(*lander).copied().unwrap_or(0) + 1;
                self.attempts.insert(lander.to_string(), n);
                self.phase.insert(lander.to_string(), "Retry".into());
                self.push(Some("cas_fail"), Some(lander));
            }
            TrackerEvent::CasOk { lander } => {
                self.head_rows = self
                    .splice_rows
                    .get(*lander)
                    .cloned()
                    .unwrap_or_default()
                    .into_iter()
                    .collect();
                self.ver += 1;
                self.done.insert(lander.to_string(), true);
                self.phase.insert(lander.to_string(), "Done".into());
                self.push(Some("cas_ok"), Some(lander));
            }
        }
    }

    pub fn to_jsonl(&self) -> String {
        let mut out = String::new();
        for obs in &self.observations {
            out.push_str(&obs.to_string());
            out.push('\n');
        }
        out
    }
}

#[cfg(test)]
mod cas_tests {
    use super::*;

    #[test]
    fn a_retry_resplice_keeps_both_closed_rows() {
        let mut trace = TrackerCasTrace::new();
        trace.observe(&TrackerEvent::Refresh {
            lander: "l1",
            ver: 0,
            splice: vec!["r1"],
        });
        trace.observe(&TrackerEvent::Refresh {
            lander: "l2",
            ver: 0,
            splice: vec!["r2"],
        });
        trace.observe(&TrackerEvent::CasOk { lander: "l2" });
        trace.observe(&TrackerEvent::CasFail { lander: "l1" });
        trace.observe(&TrackerEvent::Refresh {
            lander: "l1",
            ver: 1,
            splice: vec!["r1", "r2"],
        });
        trace.observe(&TrackerEvent::CasOk { lander: "l1" });
        let last = trace.observations.last().unwrap();
        assert_eq!(last["state"]["head_rows"], json!(["r1", "r2"]));
        assert_eq!(last["state"]["ver"], 2);
        assert_eq!(last["state"]["done"]["l1"], true);
        let recorded = trace.to_jsonl();
        if let Ok(path) = std::env::var("CAS_TRACE_OUT") {
            std::fs::write(path, &recorded).expect("write CAS trace");
        }
        // Doctored regression: on retry the lander reused the FIRST splice
        // and did NOT re-read the moved HEAD — so the Refresh step is absent
        // and cas_ok fires from phase Retry. The spec forbids that step.
        let stale: Vec<Value> = trace
            .observations
            .into_iter()
            .filter(|o| {
                !(o["action"] == "refresh"
                    && o["args"] == json!(["l1"])
                    && o["state"]["read_ver"]["l1"] == 1)
            })
            .collect();
        let jsonl = stale
            .iter()
            .map(|o| o.to_string())
            .collect::<Vec<_>>()
            .join("\n")
            + "\n";
        if let Ok(path) = std::env::var("CAS_BAD_TRACE_OUT") {
            std::fs::write(path, &jsonl).expect("write stale-splice trace");
        }
        // bd-82tyn: the checked-in spock fixtures are this run, byte for byte
        // up to JSON key order. spock itself runs in verify-spock and in the
        // real-run test in flywheel's commit.rs.
        let parse = |text: &str| -> Vec<Value> {
            text.lines()
                .filter(|l| !l.trim().is_empty())
                .map(|l| serde_json::from_str(l).expect("trace json"))
                .collect()
        };
        let traces = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../spec/traces");
        assert_eq!(
            parse(&std::fs::read_to_string(traces.join("TrackerCas.recorded.jsonl")).unwrap()),
            parse(&recorded),
            "TrackerCas.recorded.jsonl drifted from the converter"
        );
        assert_eq!(
            parse(&std::fs::read_to_string(traces.join("TrackerCas.stale-splice.jsonl")).unwrap()),
            parse(&jsonl),
            "TrackerCas.stale-splice.jsonl drifted from the converter"
        );
    }
}

/// Ordered effect-journal recording for the WakeClaim model (bd-svw08),
/// as `spock trace` observations against `spec/doorbell/wake_claim.spock`
/// (bd-82tyn: everystate retired). One wake id is tracked (`w1`); `w2` stays
/// at its initial state. Each journal decision becomes the model actions it
/// implies, in order; a row that implies none is a stutter (no `action`).
pub struct WakeClaimTrace {
    pub observations: Vec<Value>,
    stage: &'static str,
    double_ring: bool,
    id: &'static str,
    owner: &'static str,
    pin: String,
    line: String,
    terminal: &'static str,
    ring: u64,
}

impl WakeClaimTrace {
    #[must_use]
    pub fn new() -> Self {
        Self::with_double_ring(false)
    }

    #[must_use]
    pub fn with_double_ring(double_ring: bool) -> Self {
        let mut this = Self {
            observations: Vec::new(),
            stage: "Free",
            double_ring,
            id: "w1",
            owner: "Unowned",
            pin: String::new(),
            line: String::new(),
            terminal: "NoTerminal",
            ring: 0,
        };
        this.push(None);
        this
    }

    fn state(&self) -> Value {
        let other = "w2";
        let phase = |s: &str| json!({ self.id: s, other: "Free" });
        let owner = |s: &str| json!({ self.id: s, other: "Unowned" });
        let flag = |b: bool| json!({ self.id: b, other: false });
        let num = |n: u64| json!({ self.id: n, other: 0 });
        let terminal = |s: &str| json!({ self.id: s, other: "NoTerminal" });
        json!({
            "age": num(0),
            "had_intent": flag(self.stage != "Free"),
            "our_ring": flag(self.ring > 0),
            "owner": owner(self.owner),
            "phase": phase(self.stage),
            "ring": num(self.ring),
            "sent": flag(matches!(self.stage, "Queued" | "DonePhase")),
            "terminal": terminal(self.terminal),
            "their_ring": flag(false),
            "fallback": flag(false),
            "ack_timed_out": flag(false),
            "cursor_unread": flag(false),
        })
    }

    fn push(&mut self, action: Option<&str>) {
        let mut obs = json!({ "state": self.state() });
        if let Some(action) = action {
            obs["action"] = json!(action);
            obs["args"] = json!([self.id]);
        }
        self.observations.push(obs);
    }

    /// Convert one ordered journal row into model observations.
    pub fn observe(&mut self, row: &Value) {
        let stage = row["executed"]["stage"].as_str().unwrap_or("");
        match stage {
            "claim_intent" => {
                self.pin = row["executed"]["pin"].as_str().unwrap_or("p").to_string();
                self.line = row["executed"]["line"]
                    .as_str()
                    .unwrap_or("wake")
                    .to_string();
                self.stage = "Intent";
                self.push(Some("watch_intent"));
            }
            "decided" => {
                self.stage = "Claimed";
                self.owner = "Ours";
                self.push(Some("claim"));
                self.stage = "Decided";
                self.push(Some("journal"));
                self.stage = "Durable";
                self.push(Some("fsync"));
            }
            "delivered" => {
                self.stage = "Queued";
                self.push(Some("queue"));
                self.ring += 1;
                self.push(Some("our_ring_act"));
                if self.double_ring {
                    // Doctored regression: a second ring for the same wake.
                    self.ring += 1;
                    self.push(Some("our_ring_act"));
                }
                self.stage = "DonePhase";
                self.terminal = "Delivered";
                self.push(Some("record_delivered"));
            }
            _ => self.push(None),
        }
    }

    #[must_use]
    pub fn jsonl(&self) -> String {
        self.observations
            .iter()
            .map(|obs| obs.to_string())
            .collect::<Vec<_>>()
            .join("\n")
            + "\n"
    }
}

impl Default for WakeClaimTrace {
    fn default() -> Self {
        Self::new()
    }
}
