//! Records deterministic 2-task runs of the reducer as traces of
//! `spec/conductor/conductor.spock` (model `fixed`: 2 tasks, 1 slot, task 0
//! reviewed, disjoint paths, 3 attempts) and checks them with `spock trace`,
//! plus one corrupted trace that must be rejected.
//!
//! spock comes from `SPOCK`, `PATH` or /opt/node22/bin/spock. When it is
//! missing the test prints a line and passes, unless `REQUIRE_SPOCK=1`.

use fw_core::trace::Recorder;
use fw_core::*;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::Command;

fn task(id: &str, review: Review) -> TaskSpec {
    TaskSpec {
        id: id.into(),
        touches: vec![id.into()],
        paths: BTreeSet::from([id.to_string()]),
        verify: Some("cargo test".into()),
        review,
        budget: 3,
        ..TaskSpec::default()
    }
}

struct Run(Recorder);

impl Run {
    fn new() -> Self {
        let mut r = Self(Recorder::new(State::new(1, 1, 2)).unwrap());
        r.ev(Event::PlanAdded {
            tasks: vec![task("a", Review::Always)],
        });
        r.ev(Event::PlanAdded {
            tasks: vec![task("b", Review::Never)],
        });
        r
    }
    fn ev(&mut self, ev: Event) {
        self.0.step(&ev).unwrap();
    }
    fn s(&self) -> &State {
        self.0.state()
    }
    fn head(&self, t: TaskId) -> Head {
        self.s().tasks[t as usize].head
    }
    fn exited(&mut self, task: TaskId) {
        self.ev(Event::ProcessExited { task });
    }
    /// The turn ends with `fw done`; the process exits as asked.
    fn done(&mut self, task: TaskId) {
        let head = self.head(task) + 1;
        self.ev(Event::TurnDone {
            task,
            head,
            returns: None,
        });
        self.exited(task);
    }
    fn gate(&mut self, task: TaskId, main: Head, pass: bool) {
        let head = self.head(task);
        self.ev(Event::GateResult {
            task,
            head,
            main,
            pass,
        });
    }
    fn review(&mut self, task: TaskId, approve: bool, agenda: MsgId) {
        let head = self.head(task);
        self.ev(Event::ReviewResult {
            task,
            head,
            approve,
            agenda,
        });
    }
    fn batch(&mut self, pass: bool) {
        let (upto, generation) = self.s().batch.expect("a batch proof runs");
        self.ev(Event::BatchResult {
            upto,
            generation,
            pass,
            culprit: (!pass).then_some(0),
        });
    }
}

/// Both tasks build in turn on one slot; task 0 is reviewed while task 1
/// merges, then re-gates on the moved fw/next; a late duplicate gate answer
/// is ignored; two batch proofs move main.
fn happy() -> Run {
    let mut r = Run::new();
    r.done(0);
    r.gate(0, 0, true);
    r.done(1);
    r.gate(1, 0, true);
    r.ev(Event::GateResult {
        task: 1,
        head: 1,
        main: 0,
        pass: true,
    });
    r.review(0, true, 0);
    r.gate(0, 1, true);
    r.batch(true);
    r.batch(true);
    assert!(r.s().tasks.iter().all(|t| t.phase == Phase::Done));
    r
}

/// A cap, a pause, a red gate, a rebase conflict, an empty turn and review
/// changes: task 0 blocks on its third failure while task 1 waits paused,
/// then merges.
fn blocked() -> Run {
    let mut r = Run::new();
    r.ev(Event::Pause { task: 1 });
    r.ev(Event::Capped {
        task: 0,
        reset_at: 1,
    });
    r.exited(0);
    r.done(0);
    r.gate(0, 0, false);
    r.done(0);
    r.ev(Event::RebaseConflict { task: 0, main: 0 });
    r.ev(Event::TurnEmpty { task: 0 });
    r.exited(0);
    r.done(0);
    r.gate(0, 0, true);
    r.review(0, false, 7);
    r.ev(Event::TurnEmpty { task: 0 });
    assert_eq!(r.s().tasks[0].phase, Phase::Blocked);
    r.exited(0);
    r.ev(Event::Resume { task: 1 });
    r.done(1);
    r.gate(1, 0, true);
    r.batch(true);
    assert_eq!(r.s().tasks[1].phase, Phase::Done);
    r
}

/// The happy run with the first turn end sent straight to the merge queue,
/// with no gate. No behavior of the model does that.
fn trust_done(happy: &str) -> String {
    let mut lines: Vec<String> = happy.lines().map(String::from).collect();
    let i = lines
        .iter()
        .position(|l| l.contains("\"action\":\"turn_done\""))
        .unwrap();
    assert!(lines[i].contains("\"phase\":\"Gating\""));
    lines[i] = lines[i].replacen("\"phase\":\"Gating\"", "\"phase\":\"Queued\"", 1);
    lines.iter().map(|l| format!("{l}\n")).collect()
}

fn spock() -> Option<PathBuf> {
    let found = |p: PathBuf| {
        Command::new(&p)
            .arg("--version")
            .output()
            .is_ok_and(|o| o.status.success())
            .then_some(p)
    };
    std::env::var_os("SPOCK")
        .map(PathBuf::from)
        .and_then(found)
        .or_else(|| found("spock".into()))
        .or_else(|| found("/opt/node22/bin/spock".into()))
}

#[test]
fn traces_match_the_model() {
    let Some(spock) = spock() else {
        assert!(
            std::env::var_os("REQUIRE_SPOCK").is_none_or(|v| v != "1"),
            "spock is required but missing"
        );
        println!("skipped: spock not found (set SPOCK, or REQUIRE_SPOCK=1 to fail)");
        return;
    };
    let spec = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../spec/conductor/conductor.spock");
    let dir = std::env::temp_dir().join(format!("fw-core-trace-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let happy = happy().0.jsonl();
    let traces = [
        ("happy", happy.clone(), 0),
        ("blocked", blocked().0.jsonl(), 0),
        ("trust-done", trust_done(&happy), 14),
    ];
    for (name, text, want) in traces {
        let path = dir.join(format!("{name}.jsonl"));
        std::fs::write(&path, text).unwrap();
        let out = Command::new(&spock)
            .arg("trace")
            .arg(&spec)
            .arg(&path)
            .args(["--model", "fixed"])
            .output()
            .unwrap();
        let log = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(out.status.code(), Some(want), "trace {name}: {log}");
    }
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn events_outside_the_model_are_refused() {
    let mut r = Recorder::new(State::new(1, 1, 2)).unwrap();
    let mut contract = task("a", Review::Never);
    contract.gives = vec!["api".into()];
    assert!(
        r.step(&Event::PlanAdded {
            tasks: vec![contract]
        })
        .is_err()
    );
    assert!(r.step(&Event::Tick { now_ms: 1 }).is_err());
    assert!(
        r.step(&Event::PlanAdded {
            tasks: vec![task("a", Review::Never), task("b", Review::Never)]
        })
        .is_err()
    );
}
