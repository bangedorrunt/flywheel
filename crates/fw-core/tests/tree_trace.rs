//! Records deterministic runs of the committer as traces of
//! `spec/onetree/one_tree.spock` (model `fixed`) and checks them with
//! `spock trace`, plus one corrupted trace that must be rejected. The world
//! here judges programs by the model's own abstraction (sound, broken, or
//! clashing with crew 0's work).
//!
//! spock comes from `SPOCK`, `PATH` or /opt/node22/bin/spock. When it is
//! missing the test prints a line and passes, unless `REQUIRE_SPOCK=1`.
//! `RECORD_TRACES=1` rewrites `spec/traces/OneTree.*.jsonl`.

use fw_core::tree::trace::{Quality, Recorder};
use fw_core::tree::{self, Effect, Event, Gate, Id, Record, State};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::Command;

#[derive(Default)]
struct World {
    quality: BTreeMap<u32, Quality>,
    covers: BTreeSet<u32>,
    main: BTreeSet<u32>,
    head: Option<u64>,
    built: BTreeSet<u32>,
    flaky: u32,
}

impl World {
    fn clashes(&self, c: u32, tree: &BTreeSet<u32>) -> bool {
        self.quality[&c] == Quality::Clashes && tree.contains(&0) && !self.covers.contains(&c)
    }

    fn broken(&self, tree: &BTreeSet<u32>) -> bool {
        tree.iter().any(|c| self.quality[c] == Quality::Broken)
    }

    fn red(&self, tree: &BTreeSet<u32>) -> bool {
        self.broken(tree) || tree.iter().any(|c| self.clashes(*c, tree))
    }

    fn perform(&mut self, e: &Effect) -> Event {
        match e {
            Effect::Compose { job, programs, .. } => {
                self.built = &self.main | &programs.iter().map(|(id, _)| id.crew).collect();
                Event::Composed {
                    job: *job,
                    alone: vec![],
                    clashed: vec![],
                }
            }
            Effect::Gate { job, .. } => {
                let gate = if self.broken(&self.built) {
                    Gate::Red {
                        why: "broken".into(),
                        tests: vec![],
                    }
                } else if self.red(&self.built) {
                    Gate::Red {
                        why: "clash".into(),
                        tests: vec!["clash".into()],
                    }
                } else if self.flaky > 0 {
                    self.flaky -= 1;
                    Gate::Red {
                        why: "flaky".into(),
                        tests: vec!["flaky".into()],
                    }
                } else {
                    Gate::Green
                };
                Event::Gated { job: *job, gate }
            }
            Effect::Rerun { job, .. } => Event::Rerun {
                job: *job,
                pass: !self.red(&self.built),
            },
            Effect::Blame { job, members, .. } => {
                let suspects = members
                    .iter()
                    .copied()
                    .filter(|id| {
                        self.quality[&id.crew] == Quality::Broken
                            || self.clashes(id.crew, &self.built)
                    })
                    .collect();
                Event::Blamed {
                    job: *job,
                    suspects,
                }
            }
            Effect::Advance { job, group, from } => {
                if self.head == *from {
                    self.main.clone_from(&self.built);
                    self.head = Some(*group);
                }
                Event::Head {
                    job: *job,
                    group: self.head,
                }
            }
            Effect::Probe { job } => Event::Head {
                job: *job,
                group: self.head,
            },
            other => panic!("not a job: {other:?}"),
        }
    }
}

struct Run {
    rec: Recorder,
    log: Vec<Record>,
    job: Option<Effect>,
    w: World,
    seq: u64,
}

impl Run {
    fn new(flaky: u32) -> Self {
        let mut log = Vec::new();
        let mut s = State::default();
        for (by, event) in [
            (1, Event::Opened),
            (1, Event::Launch { crew: 0 }),
            (1, Event::Launch { crew: 1 }),
            (1, Event::Launch { crew: 2 }),
        ] {
            let r = Record { by, event };
            s = tree::step(s, &r).0;
            log.push(r);
        }
        Self {
            rec: Recorder::new(s).unwrap(),
            log,
            job: None,
            w: World {
                flaky,
                ..World::default()
            },
            seq: 0,
        }
    }

    fn write(&mut self, event: Event, q: Option<Quality>) {
        let s = self.rec.state();
        let r = Record {
            by: if event == Event::Opened {
                s.process + 1
            } else {
                s.process
            },
            event,
        };
        for e in self.rec.step(&r, q).unwrap() {
            if !matches!(
                e,
                Effect::Tell { .. } | Effect::Launch { .. } | Effect::Stuck { .. }
            ) {
                self.job = Some(e);
            }
        }
        self.log.push(r);
    }

    fn send(&mut self, crew: u32, q: Quality) {
        self.w.quality.insert(crew, q);
        if crew == 0 {
            self.w.covers.clone_from(&self.w.main);
        }
        self.seq += 1;
        let id = Id {
            crew,
            epoch: self.rec.state().epoch(crew),
            seq: self.seq,
        };
        self.write(Event::Send { id, edits: vec![] }, Some(q));
    }

    fn work(&mut self) {
        let job = self.job.take().expect("a job");
        let result = self.w.perform(&job);
        self.write(result, None);
    }

    fn settle(&mut self) {
        while self.job.is_some() {
            self.work();
        }
    }

    /// The world does the job, then the process dies before it logs the
    /// result; a new one replays the log and takes over.
    fn work_and_crash(&mut self) {
        let job = self.job.take().expect("a job");
        self.w.perform(&job);
        let s = self
            .log
            .iter()
            .fold(State::default(), |s, r| tree::step(s, r).0);
        assert_eq!(&s, self.rec.state());
        self.write(Event::Opened, None);
    }
}

/// Sound programs and a flaky red; a clash blamed, shrunk and sent back
/// alone, then fixed.
fn happy() -> Run {
    let mut r = Run::new(1);
    r.send(0, Quality::Sound);
    r.send(1, Quality::Clashes);
    r.send(2, Quality::Sound);
    r.settle();
    r.send(1, Quality::Sound);
    r.settle();
    assert_eq!(r.w.main, BTreeSet::from([0, 1, 2]));
    r
}

/// A crash after main moved, a broken program blamed and sent back, its
/// session replaced, and its new program landed.
fn crash() -> Run {
    let mut r = Run::new(0);
    r.send(0, Quality::Sound);
    r.send(1, Quality::Broken);
    r.send(2, Quality::Sound);
    r.work(); // composed
    r.work(); // gated green
    r.work_and_crash(); // main moved, then death: the new process probes
    r.settle();
    assert_eq!(r.w.main, BTreeSet::from([0, 2]));
    r.write(Event::Launch { crew: 1 }, None);
    r.send(1, Quality::Sound);
    r.settle();
    assert_eq!(r.w.main, BTreeSet::from([0, 1, 2]));
    r
}

/// The happy trace with its first green gate answered red.
fn red_for_green(happy: &str) -> String {
    happy.replacen("\"action\":\"pass\"", "\"action\":\"fail\"", 1)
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
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../spec");
    let happy = happy().rec.jsonl();
    let traces = [
        ("OneTree.recorded", happy.clone(), 0),
        ("OneTree.crash.recorded", crash().rec.jsonl(), 0),
        ("OneTree.red-for-green", red_for_green(&happy), 14),
    ];
    assert_ne!(traces[2].1, happy, "the corruption found nothing to change");
    if std::env::var_os("RECORD_TRACES").is_some_and(|v| v == "1") {
        for (name, text, _) in &traces {
            std::fs::write(root.join(format!("traces/{name}.jsonl")), text).unwrap();
        }
    }
    let Some(spock) = spock() else {
        assert!(
            std::env::var_os("REQUIRE_SPOCK").is_none_or(|v| v != "1"),
            "spock is required but missing"
        );
        println!("skipped: spock not found (set SPOCK, or REQUIRE_SPOCK=1 to fail)");
        return;
    };
    let dir = std::env::temp_dir().join(format!("fw-core-tree-trace-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    for (name, text, want) in traces {
        let path = dir.join(format!("{name}.jsonl"));
        std::fs::write(&path, text).unwrap();
        let out = Command::new(&spock)
            .arg("trace")
            .arg(root.join("onetree/one_tree.spock"))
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
fn records_outside_the_model_are_refused() {
    let mut r = Run::new(0);
    let id = Id {
        crew: 0,
        epoch: 1,
        seq: 1,
    };
    let fx = r
        .rec
        .step(
            &Record {
                by: 1,
                event: Event::Send { id, edits: vec![] },
            },
            Some(Quality::Sound),
        )
        .unwrap();
    let Some(Effect::Compose { job, .. }) = fx.last().cloned() else {
        panic!("no compose: {fx:?}")
    };
    let miss = tree::Miss {
        id,
        why: "does not fit".into(),
        lost: vec![],
    };
    assert!(
        r.rec
            .step(
                &Record {
                    by: 1,
                    event: Event::Composed {
                        job,
                        alone: vec![miss],
                        clashed: vec![]
                    }
                },
                None
            )
            .is_err()
    );
    let mut r = Run::new(0);
    assert!(
        r.rec
            .step(
                &Record {
                    by: 1,
                    event: Event::Launch { crew: 3 }
                },
                None
            )
            .is_err()
    );
}
