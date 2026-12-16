// governed-by: ADR-0012
//! Pure converter from a recorded `flywheel commit` CAS race to `spock trace`
//! observations for the `TrackerCas` model (bd-uawqo). Nothing here reads a
//! clock, socket or env; the caller supplies the recorded steps.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::{Value, json};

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
