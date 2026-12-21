//! Records deterministic runs of the prototype reducer as JSON-lines traces
//! of `spec/conductor/conductor.spock` (model `fixed`) and checks them with
//! `spock trace`. The format is described in spec/conductor/README.md.
//!
//!   cargo test --manifest-path spec/conductor/proto/Cargo.toml
//!
//! With RECORD_TRACES=1 the traces are also written to spec/traces/, where
//! scripts/verify-spock.sh checks them: `*.recorded.jsonl` must match the
//! model (exit 0), every other trace must diverge (exit 14).
//!
//! The runs use the model's constants: 2 tasks, 1 slot, task 0 reviewed,
//! disjoint paths, messages 0 (the answer to fw need) and 1. Each task's
//! head counts its own turns, as in the model.

use conductor_core::*;
use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::Command;

const SLOTS: u8 = 1;

fn opt<T>(v: Option<T>, f: impl Fn(T) -> String) -> String {
    match v {
        Some(x) => format!("{{\"Some\":{}}}", f(x)),
        None => "\"None\"".into(),
    }
}

fn phase(p: Phase) -> &'static str {
    match p {
        Phase::Ready => "Ready",
        Phase::Building => "Building",
        Phase::Gating => "Gating",
        Phase::Reviewing => "Reviewing",
        Phase::Queued => "Queued",
        Phase::Merged => "Merged",
        Phase::Done => "Done",
        Phase::Blocked => "Blocked",
    }
}

fn task_json(t: Option<&Task>) -> String {
    let Some(t) = t else {
        return "{\"approved\":\"None\",\"attempts\":0,\"conflicts\":0,\"gate_for\":\"None\",\"gated\":\"None\",\"head\":0,\"idle\":false,\"inbox\":[],\"live\":false,\"paused\":false,\"phase\":\"Absent\",\"review_for\":\"None\",\"reviews\":0}".into();
    };
    let inbox: BTreeSet<Msg> = t.inbox.iter().copied().collect();
    let inbox: Vec<String> = inbox.iter().map(u16::to_string).collect();
    format!(
        "{{\"approved\":{},\"attempts\":{},\"conflicts\":{},\"gate_for\":{},\"gated\":{},\"head\":{},\"idle\":{},\"inbox\":[{}],\"live\":{},\"paused\":{},\"phase\":\"{}\",\"review_for\":{},\"reviews\":{}}}",
        opt(t.approved, |h| h.to_string()),
        t.attempts,
        t.conflicts,
        opt(t.gate_for, |g| g.to_string()),
        opt(t.gated, |(h, g)| format!("{{\"head\":{h},\"gen\":{g}}}")),
        t.head,
        t.idle,
        inbox.join(","),
        t.process_live,
        t.paused,
        phase(t.phase),
        opt(t.review_for, |h| h.to_string()),
        t.reviews,
    )
}

/// The conductor's state as the model's fields. World fields are left out:
/// the model fills them in.
fn state_json(s: &State) -> String {
    let tasks: Vec<String> = (0..2u8).map(|i| format!("[{i},{}]", task_json(s.tasks.get(&i)))).collect();
    let queue: Vec<String> = s.queue.iter().map(u8::to_string).collect();
    let merged: Vec<String> =
        s.merged.iter().map(|(t, h, g)| format!("{{\"task\":{t},\"head\":{h},\"gen\":{g}}}")).collect();
    format!(
        "{{\"tasks\":[{}],\"queue\":[{}],\"holder\":{},\"merged\":[{}],\"gen\":{},\"green\":{},\"batch\":{}}}",
        tasks.join(","),
        queue.join(","),
        opt(s.holder, |h| h.to_string()),
        merged.join(","),
        s.gen,
        s.green,
        opt(s.batch, |(u, g)| format!("{{\"upto\":{u},\"gen\":{g}}}")),
    )
}

/// The runtime as a test double: it keeps what the next event's arguments
/// need and records one trace line per event.
struct Run {
    s: State,
    lines: Vec<String>,
    /// Processes alive; those the conductor ended and whose exit is pending.
    live: BTreeSet<TaskId>,
    ending: BTreeSet<TaskId>,
}

impl Run {
    fn new() -> Self {
        let s = State::new(SLOTS);
        let lines = vec![format!("{{\"state\":{}}}", state_json(&s))];
        Self { s, lines, live: BTreeSet::new(), ending: BTreeSet::new() }
    }

    fn ev(&mut self, action: &str, args: &str, ev: Event) {
        let (s, fx) = step(std::mem::take(&mut self.s), &ev);
        for e in &fx {
            match e {
                Effect::Launch { task, .. } => {
                    assert!(self.live.insert(*task), "two processes on {task}");
                }
                Effect::EndProcess(t) => {
                    self.ending.insert(*t);
                }
                _ => {}
            }
        }
        self.s = s;
        self.lines.push(format!("{{\"action\":\"{action}\",\"args\":[{args}],\"state\":{}}}", state_json(&self.s)));
    }

    fn head(&self, t: TaskId) -> u32 {
        self.s.tasks[&t].head
    }

    fn gate_args(&self, t: TaskId, main: u32) -> String {
        format!("{{\"task\":{t},\"head\":{},\"gen\":{main}}}", self.head(t))
    }

    fn bead_ready(&mut self, t: TaskId, paths: Paths, review: bool) {
        self.ev("bead_ready", &t.to_string(), Event::BeadReady { task: t, paths, review });
    }
    fn exited(&mut self, t: TaskId) {
        self.live.remove(&t);
        self.ending.remove(&t);
        self.ev("process_exited", &t.to_string(), Event::ProcessExited(t));
    }
    fn turn_done(&mut self, t: TaskId) {
        let head = self.head(t) + 1;
        self.ev("turn_done", &t.to_string(), Event::TurnDone { task: t, head });
    }
    fn turn_empty(&mut self, t: TaskId) {
        self.ev("turn_empty", &t.to_string(), Event::TurnEmpty(t));
    }
    fn capped(&mut self, t: TaskId) {
        self.ev("capped", &t.to_string(), Event::Capped(t));
    }
    fn asked(&mut self, t: TaskId) {
        self.ev("asked", &t.to_string(), Event::Asked(t));
    }
    fn pause(&mut self, t: TaskId) {
        self.ev("pause", &t.to_string(), Event::Pause(t));
    }
    fn resume(&mut self, t: TaskId) {
        self.ev("resume", &t.to_string(), Event::Resume(t));
    }
    fn gate(&mut self, t: TaskId, main: u32, pass: bool) {
        let args = format!("{},{pass}", self.gate_args(t, main));
        let head = self.head(t);
        self.ev("gate_result", &args, Event::GateResult { task: t, head, main, pass });
    }
    /// A late duplicate of an answer the runtime already gave.
    fn gate_again(&mut self, t: TaskId, head: u32, main: u32, pass: bool) {
        let args = format!("{{\"task\":{t},\"head\":{head},\"gen\":{main}}},{pass}");
        self.ev("gate_result", &args, Event::GateResult { task: t, head, main, pass });
    }
    fn conflict(&mut self, t: TaskId, main: u32) {
        let args = self.gate_args(t, main);
        self.ev("rebase_conflict", &args, Event::RebaseConflict { task: t, main });
    }
    fn restart(&mut self, lose: bool) {
        if lose {
            for t in std::mem::take(&mut self.ending) {
                self.live.remove(&t);
            }
        }
        let running = self.live.clone();
        self.ev("restart", &lose.to_string(), Event::Restart { running });
    }
    fn batch(&mut self, pass: bool, culprit: usize) {
        let (upto, gen) = self.s.batch.expect("a batch proof runs");
        let args = format!("{{\"upto\":{upto},\"gen\":{gen}}},{pass},{culprit}");
        self.ev("batch_result", &args, Event::BatchResult { upto, gen, pass, culprit });
    }
    fn send(&mut self, msg: Msg, to: TaskId, now: bool) {
        self.ev("send", &format!("{msg},{to},{now}"), Event::Send { to, msg, now });
    }
    fn review(&mut self, t: TaskId, approve: bool, agenda: Msg) {
        let head = self.head(t);
        let args = format!("{{\"task\":{t},\"head\":{head}}},{approve},{agenda}");
        self.ev("review_result", &args, Event::ReviewResult { task: t, head, approve, agenda });
    }

    fn text(&self) -> String {
        let mut out = String::new();
        for l in &self.lines {
            writeln!(out, "{l}").unwrap();
        }
        out
    }
}

const P0: Paths = 1;
const P1: Paths = 2;

/// Both beads build in turn on one slot; task 0 is reviewed while task 1
/// merges, then re-gates on the moved fw/next; two batch proofs move main.
fn happy() -> Run {
    let mut r = Run::new();
    r.bead_ready(0, P0, true);
    r.bead_ready(1, P1, false);
    r.turn_done(0);
    r.exited(0);
    r.gate(0, 0, true);
    r.turn_done(1);
    r.exited(1);
    r.gate(1, 0, true);
    r.gate_again(1, 1, 0, true);
    r.review(0, true, 0);
    r.gate(0, 1, true);
    r.batch(true, 0);
    r.batch(true, 0);
    assert!(r.s.tasks.values().all(|t| t.phase == Phase::Done));
    r
}

/// A --now steer and a consult; a restart that loses an exit event; a red
/// batch that blames task 1 and rolls task 0 back to re-gate; both merge.
fn rollback() -> Run {
    let mut r = Run::new();
    r.bead_ready(0, P0, true);
    r.bead_ready(1, P1, false);
    r.send(1, 0, true);
    r.turn_empty(0);
    r.turn_done(0);
    r.exited(0);
    r.asked(1);
    r.send(0, 1, false);
    r.turn_done(1);
    r.restart(true);
    r.gate(0, 0, true);
    r.gate(1, 0, true);
    r.review(0, true, 0);
    r.gate(0, 1, true);
    r.batch(false, 0);
    r.gate(0, 3, true);
    r.batch(true, 0);
    r.turn_done(1);
    r.exited(1);
    r.gate(1, 4, true);
    r.batch(true, 0);
    assert!(r.s.tasks.values().all(|t| t.phase == Phase::Done));
    r
}

/// A usage cap, a pause, a red gate, a rebase conflict and an empty turn:
/// task 0 blocks on its third failure while task 1 waits paused, then merges.
fn blocked() -> Run {
    let mut r = Run::new();
    r.bead_ready(0, P0, true);
    r.bead_ready(1, P1, false);
    r.pause(1);
    r.capped(0);
    r.exited(0);
    r.turn_done(0);
    r.exited(0);
    r.gate(0, 0, false);
    r.turn_done(0);
    r.exited(0);
    r.conflict(0, 0);
    r.turn_empty(0);
    r.exited(0);
    r.turn_done(0);
    r.exited(0);
    r.gate(0, 0, true);
    r.review(0, false, 1);
    r.turn_empty(0);
    assert_eq!(r.s.tasks[&0].phase, Phase::Blocked);
    r.exited(0);
    r.resume(1);
    r.turn_done(1);
    r.exited(1);
    r.gate(1, 0, true);
    r.batch(true, 0);
    assert_eq!(r.s.tasks[&1].phase, Phase::Done);
    r
}

/// The happy run with one line changed: the worker's own fw done sends the
/// bead to the merge queue without a gate. No behavior of the model does that.
fn trust_done(happy: &Run) -> String {
    let mut lines = happy.lines.clone();
    let i = lines.iter().position(|l| l.contains("\"action\":\"turn_done\"")).expect("a turn ends");
    assert!(lines[i].contains("\"phase\":\"Gating\""));
    lines[i] = lines[i].replacen("\"phase\":\"Gating\"", "\"phase\":\"Queued\"", 1);
    lines.iter().map(|l| format!("{l}\n")).collect()
}

/// The rollback run with the batch proof's red answer dropped: main moves
/// over the culprit.
fn red_ignored(rollback: &Run) -> String {
    let mut lines = rollback.lines.clone();
    let i = lines.iter().position(|l| l.contains("\"action\":\"batch_result\"")).expect("a batch result");
    lines[i] = lines[i].replacen("false,0]", "true,0]", 1);
    lines.iter().map(|l| format!("{l}\n")).collect()
}

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..").canonicalize().unwrap()
}

/// `spock trace` exit code for a trace against model `fixed`, or None when
/// spock is not installed.
fn spock_trace(trace: &Path) -> Option<i32> {
    let spock = std::env::var("SPOCK").unwrap_or_else(|_| "spock".into());
    let spec = root().join("conductor/conductor.spock");
    let out = Command::new(&spock).arg("trace").arg(&spec).arg(trace).args(["--model", "fixed"]).output().ok()?;
    if out.status.code() != Some(0) {
        eprintln!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    }
    out.status.code()
}

#[test]
fn traces_match_the_model() {
    let happy = happy();
    let rollback = rollback();
    let blocked = blocked();
    let traces = [
        ("Conductor.recorded.jsonl", happy.text(), 0),
        ("Conductor.rollback.recorded.jsonl", rollback.text(), 0),
        ("Conductor.blocked.recorded.jsonl", blocked.text(), 0),
        ("Conductor.trust-done.jsonl", trust_done(&happy), 14),
        ("Conductor.red-ignored.jsonl", red_ignored(&rollback), 14),
    ];
    let record = std::env::var("RECORD_TRACES").is_ok_and(|v| v == "1");
    let dir = if record {
        root().join("traces")
    } else {
        let d = std::env::temp_dir().join(format!("conductor-traces-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        d
    };
    for (name, text, want) in traces {
        let path = dir.join(name);
        std::fs::write(&path, text).unwrap();
        match spock_trace(&path) {
            Some(rc) => assert_eq!(rc, want, "spock trace {name}: exit {rc}, want {want}"),
            None => eprintln!("spock not found: wrote {} unchecked", path.display()),
        }
    }
}
