//! Tree mode's lane: one thread owns the one build tree and the crews'
//! read-only checkout, and runs the committer's jobs (compose, gate, rerun
//! alone, blame, advance, probe), the checks of a landed session's tasks
//! and `fw run`'s commands one at a time. A newer committer job cancels the
//! one before it: the committer only waits for its latest job, so a stale
//! one's result would be dropped anyway. Results come back as [`LaneDone`]s
//! the conductor logs as records. A job the machine fails (a full disk, a
//! killed gate, a missing toolchain, an I/O error on the tree) answers
//! [`Event::Broken`]: no crew is charged. The build folder is wiped before a
//! round when it holds more than its cap.
//!
//! The edit forms differ: the committer's [`tree::Edit`] has an `old` text
//! always, the tree's [`program::Edit`] none for a whole new file. An empty
//! `old` stands for a new file (an empty anchor never fits anyway).

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, Sender};
use std::time::Instant;

use fw_core::tree::{self, Crew, Effect, Event, Gate, Id, Miss};
use fw_git::gate::Cancel;
use fw_git::program::{self, Fit};
use fw_git::reader::Reader;
use fw_git::tree::{Advance, Composed, Outcome, Red, Submission, Tree, failing_tests};

use crate::lanes::LaneDone;
use crate::proto::Response;
use crate::store::TreeGateRow;

/// Characters of a red reason a crew hears (and blame reads).
const WHY_CHARS: usize = 8000;
/// Characters of `fw run` output returned: its head and its tail.
const RUN_HEAD: usize = 4000;
const RUN_TAIL: usize = 8000;

/// The launch a tree crew's process runs as: its program ids carry it, so a
/// replaced session's programs are refused.
pub const EPOCH_ENV: &str = "FW_EPOCH";

/// Fault injection for tests (`FW_KILL_AT`): `advance` kills the conductor
/// with SIGKILL when an Advance is due, before it runs; `landed` right after
/// main moved, before the result is logged; `panic:<point>` panics there
/// instead (`panic:compose`: the lane, as a round starts).
pub const KILL_AT: &str = "FW_KILL_AT";

pub fn kill_at(point: &str) {
    let Ok(at) = std::env::var(KILL_AT) else {
        return;
    };
    if at == point {
        // SAFETY: kill takes plain integers and touches no memory.
        unsafe { libc::kill(libc::getpid(), libc::SIGKILL) };
    }
    if at.strip_prefix("panic:") == Some(point) {
        panic!("fault injected at {point}");
    }
}

/// A job for the one tree.
pub enum TreeJob {
    /// A committer effect. `names` names each crew (its session) for the
    /// commits compose writes and the crews blame finds.
    Step {
        effect: Effect,
        names: BTreeMap<Crew, String>,
    },
    /// `fw run`: compose `edits` alone onto main, run `cmd`, put it back.
    Run {
        key: u64,
        crew: String,
        edits: Vec<tree::Edit>,
        cmd: String,
    },
    /// A session's work landed: run each open task's verify on main. A task
    /// is done when its verify passes and, with `require_new_test`, ran a
    /// test the session's own commits since `base` add or change in the
    /// task's own files.
    Check {
        crew: Crew,
        name: String,
        base: String,
        tasks: Vec<TaskCheck>,
        require_new_test: bool,
    },
}

/// A task to check: its verify and its files (`touches` globs).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TaskCheck {
    pub task: String,
    pub verify: String,
    pub claim: Vec<String>,
}

/// One task's check on main.
#[derive(Clone, Debug, PartialEq)]
pub struct Verdict {
    pub task: String,
    pub verify: String,
    pub done: bool,
    /// Why it is still open; empty when done.
    pub why: String,
    pub exit: Option<i32>,
    pub tail: String,
    pub secs: f64,
}

/// The build folder and the bytes it may hold before a round wipes it.
pub struct Build {
    pub dir: PathBuf,
    pub cap: u64,
}

/// The conductor's end of the lane.
pub struct TreeLane {
    tx: Sender<(TreeJob, Option<Cancel>)>,
    /// Committer jobs numbered up to here are cancelled.
    upto: Arc<AtomicU64>,
    next: AtomicU64,
}

impl TreeLane {
    pub fn start(tree: Tree, reader: Reader, build: Build, done: Sender<LaneDone>) -> TreeLane {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::Builder::new()
            .name("tree lane".into())
            .spawn(move || run(tree, &reader, &build, &rx, &done))
            .expect("a thread for the tree lane");
        TreeLane {
            tx,
            upto: Arc::new(AtomicU64::new(0)),
            next: AtomicU64::new(0),
        }
    }

    /// Hand over a job; a committer job cancels the committer job before it.
    pub fn submit(&self, job: TreeJob) {
        let cancel = matches!(job, TreeJob::Step { .. }).then(|| {
            let n = self.next.fetch_add(1, Ordering::SeqCst) + 1;
            self.upto.store(n - 1, Ordering::SeqCst);
            Cancel {
                upto: self.upto.clone(),
                job: n,
            }
        });
        let _ = self.tx.send((job, cancel));
    }
}

pub fn to_git(e: &tree::Edit) -> program::Edit {
    program::Edit {
        path: e.path.clone(),
        old: (!e.old.is_empty()).then(|| e.old.clone()),
        new: e.new.clone(),
    }
}

pub fn from_git(e: program::Edit) -> tree::Edit {
    tree::Edit {
        path: e.path,
        old: e.old.unwrap_or_default(),
        new: e.new,
    }
}

/// The group on the tree: its number, the composed result, and which
/// program each crew's commit carries.
struct Last {
    group: u64,
    composed: Composed,
    ids: BTreeMap<String, Id>,
}

fn run(
    mut tree: Tree,
    reader: &Reader,
    build: &Build,
    jobs: &Receiver<(TreeJob, Option<Cancel>)>,
    done: &Sender<LaneDone>,
) {
    let mut last: Option<Last> = None;
    for (job, cancel) in jobs {
        let stale = |c: &Option<Cancel>| c.as_ref().is_some_and(Cancel::cancelled);
        if stale(&cancel) {
            continue;
        }
        tree.set_cancel(cancel.clone());
        let msg = match job {
            TreeJob::Step { effect, names } => {
                if matches!(effect, Effect::Compose { .. }) {
                    kill_at("compose");
                    // Between gates: nothing builds now.
                    match fw_git::env::wipe_if_over(&build.dir, build.cap) {
                        Ok(true) => eprintln!(
                            "fw: the tree's build folder was over {} GB: wiped",
                            build.cap >> 30
                        ),
                        Ok(false) => {}
                        Err(e) => eprintln!("fw: wipe the tree's build folder: {e}"),
                    }
                }
                step(&tree, reader, &mut last, effect, &names)
            }
            TreeJob::Check {
                crew,
                name,
                base,
                tasks,
                require_new_test,
            } => Some(LaneDone::Checked {
                crew,
                verdicts: check(&tree, &name, &base, &tasks, require_new_test)
                    .map_err(|e| e.to_string()),
            }),
            TreeJob::Run {
                key,
                crew,
                edits,
                cmd,
            } => Some(LaneDone::Ran {
                key,
                response: command(&tree, &crew, &edits, &cmd),
            }),
        };
        if stale(&cancel) {
            continue;
        }
        if let Some(msg) = msg {
            let _ = done.send(msg);
        }
    }
}

fn result(event: Event) -> Option<LaneDone> {
    Some(LaneDone::Tree { event, gate: None })
}

/// The machine failed job `job`: no crew is charged, the group waits.
fn broken(job: u64, what: &str, e: &fw_git::Error) -> Option<LaneDone> {
    result(Event::Broken {
        job,
        why: format!("{what}: {e}"),
    })
}

/// Each task's verify on main, judged by the conductor's rules: a test
/// counts for a task when the session's commits added or changed it in one
/// of the task's own files, so one task's test never completes another.
fn check(
    tree: &Tree,
    crew: &str,
    base: &str,
    tasks: &[TaskCheck],
    require_new_test: bool,
) -> fw_git::Result<Vec<Verdict>> {
    let changed = tree.crew_tests(base, fw_git::MAIN, crew)?;
    let mut out = Vec::new();
    for TaskCheck {
        task,
        verify,
        claim,
    } in tasks
    {
        let start = Instant::now();
        let run = tree.verify_at(fw_git::MAIN, verify)?;
        let globs: Vec<&str> = claim.iter().map(String::as_str).collect();
        let mut files = fw_git::gate::expand_globs(&tree.path(), &globs)?;
        files.extend(
            claim
                .iter()
                .filter(|g| !g.contains(['*', '?', '[']))
                .cloned(),
        );
        let mine: std::collections::BTreeSet<String> = changed
            .iter()
            .filter(|(file, _)| files.contains(*file))
            .flat_map(|(_, names)| names.iter().cloned())
            .collect();
        let why = if !run.ok() {
            format!("its verify is red (`{verify}`):\n{}", run.tail)
        } else if run.tests == Some(0) {
            format!("its verify ran zero tests (`{verify}`)")
        } else if require_new_test && !fw_git::gate::ran_new_test(&run.passed, &mine) {
            format!(
                "{} (in this task's files: {}; verify `{verify}`)",
                fw_git::gate::NO_NEW_TEST,
                claim.join(", ")
            )
        } else {
            String::new()
        };
        out.push(Verdict {
            task: task.clone(),
            verify: verify.clone(),
            done: why.is_empty(),
            why,
            exit: run.exit,
            tail: run.tail,
            secs: start.elapsed().as_secs_f64(),
        });
    }
    Ok(out)
}

fn step(
    tree: &Tree,
    reader: &Reader,
    last: &mut Option<Last>,
    effect: Effect,
    names: &BTreeMap<Crew, String>,
) -> Option<LaneDone> {
    let name = |id: &Id| names.get(&id.crew).cloned().unwrap_or(id.crew.to_string());
    match effect {
        Effect::Compose {
            job,
            group,
            programs,
        } => {
            let crews: Vec<(String, String, Vec<program::Edit>)> = programs
                .iter()
                .map(|(id, edits)| {
                    let crew = name(id);
                    let label = format!("{crew}: program {}.{}", id.epoch, id.seq);
                    (crew, label, edits.iter().map(to_git).collect())
                })
                .collect();
            let subs: Vec<Submission> = crews
                .iter()
                .map(|(crew, id, edits)| Submission { crew, id, edits })
                .collect();
            let composed = match tree.compose(fw_git::MAIN, &subs) {
                Ok(c) => c,
                Err(e) => return broken(job, "compose", &e),
            };
            let (mut alone, mut clashed) = (Vec::new(), Vec::new());
            for ((id, edits), (_, outcome)) in programs.iter().zip(&composed.outcomes) {
                match outcome {
                    Outcome::Committed(_) => {}
                    Outcome::Clashed => clashed.push(*id),
                    Outcome::Missed(fits) => {
                        let git: Vec<program::Edit> = edits.iter().map(to_git).collect();
                        let lost = edits
                            .iter()
                            .zip(fits)
                            .filter(|(_, f)| **f != Fit::Fits)
                            .map(|(e, _)| e.clone())
                            .collect();
                        alone.push(Miss {
                            id: *id,
                            why: format!(
                                "These edits do not fit main as it is now; the others are kept. Send only these again:\n{}",
                                program::misfits(&git, fits)
                            ),
                            lost,
                        });
                    }
                    Outcome::Unformatted(text) => alone.push(Miss {
                        id: *id,
                        why: format!("Your program does not parse:\n{}", cut(text)),
                        lost: Vec::new(),
                    }),
                }
            }
            let ids = programs.iter().map(|(id, _)| (name(id), *id)).collect();
            *last = Some(Last {
                group,
                composed,
                ids,
            });
            result(Event::Composed {
                job,
                alone,
                clashed,
            })
        }
        Effect::Gate { job, group } => {
            let Some(l) = on_tree(last.as_ref(), group) else {
                return Some(LaneDone::Failed(format!(
                    "tree gate: group {group} is not on the tree"
                )));
            };
            let start = Instant::now();
            let gate = match tree.gate(&l.composed) {
                Ok(None) => Gate::Green,
                Ok(Some(red)) => why(&red),
                Err(e) => return broken(job, "gate", &e),
            };
            let (reason, tail) = match &gate {
                Gate::Green => (String::new(), String::new()),
                Gate::Red { why, .. } => {
                    (why.lines().next().unwrap_or("").to_string(), why.clone())
                }
            };
            let row = TreeGateRow {
                group,
                sha: l.composed.head.clone(),
                base: l.composed.base.clone(),
                pass: gate == Gate::Green,
                reason,
                secs: start.elapsed().as_secs_f64(),
                tail,
            };
            Some(LaneDone::Tree {
                event: Event::Gated { job, gate },
                gate: Some(row),
            })
        }
        Effect::Rerun { job, tests } => {
            let start = Instant::now();
            // Each red test twice alone: a flake passes both, a real break
            // rarely does.
            let mut pass = true;
            'tests: for t in &tests {
                for _ in 0..2 {
                    match tree.rerun_alone(t) {
                        Ok(true) => {}
                        Ok(false) => {
                            pass = false;
                            break 'tests;
                        }
                        Err(e) => return broken(job, "rerun", &e),
                    }
                }
            }
            let row = last.as_ref().filter(|_| pass).map(|l| TreeGateRow {
                group: l.group,
                sha: l.composed.head.clone(),
                base: l.composed.base.clone(),
                pass,
                reason: format!("red tests passed alone: {}", tests.join(", ")),
                secs: start.elapsed().as_secs_f64(),
                tail: String::new(),
            });
            Some(LaneDone::Tree {
                event: Event::Rerun { job, pass },
                gate: row,
            })
        }
        Effect::Blame { job, why, members } => {
            let crews = match last.as_ref().map(|l| tree.blame(&why, &l.composed)) {
                Some(Ok(crews)) => crews,
                Some(Err(e)) => return broken(job, "blame", &e),
                None => Vec::new(),
            };
            let suspects = last.as_ref().map_or_else(Vec::new, |l| {
                crews
                    .iter()
                    .filter_map(|c| l.ids.get(c).copied())
                    .filter(|id| members.contains(id))
                    .collect()
            });
            result(Event::Blamed { job, suspects })
        }
        Effect::Advance { job, group, from } => {
            let Some(l) = on_tree(last.as_ref(), group) else {
                return probe(tree, job);
            };
            match tree.probe(&l.composed.base) {
                Ok(at) if at == from => {}
                Ok(_) => return probe(tree, job),
                Err(e) => return broken(job, "probe", &e),
            }
            match tree.advance(&l.composed.base, &l.composed.head, group) {
                Ok(Advance::Landed(_)) => {
                    kill_at("landed");
                    if let Err(e) = reader.refresh() {
                        eprintln!("fw: refresh the crews' checkout: {e}");
                    }
                    result(Event::Head {
                        job,
                        group: Some(group),
                    })
                }
                Ok(Advance::Moved(_)) | Err(_) => probe(tree, job),
            }
        }
        Effect::Probe { job } => probe(tree, job),
        Effect::Launch { .. }
        | Effect::Tell { .. }
        | Effect::Stuck { .. }
        | Effect::Broken { .. }
        | Effect::Fenced => None,
    }
}

/// The group on the tree, if it is `group`.
fn on_tree(last: Option<&Last>, group: u64) -> Option<&Last> {
    last.filter(|l| l.group == group)
}

fn probe(tree: &Tree, job: u64) -> Option<LaneDone> {
    match tree.probe(fw_git::MAIN) {
        Ok(group) => result(Event::Head { job, group }),
        Err(e) => broken(job, "probe", &e),
    }
}

/// What a crew hears of a red group, and the red tests to run alone.
fn why(red: &Red) -> Gate {
    let (why, tests) = match red {
        Red::TestsRemoved(crews) => (
            crews
                .iter()
                .map(|(c, files)| format!("{c} removes tests: {}", files.join(", ")))
                .collect::<Vec<_>>()
                .join("\n"),
            Vec::new(),
        ),
        Red::Format(files) => (
            format!("formatting changed: {}", files.join(", ")),
            Vec::new(),
        ),
        Red::Lint(out) => (format!("lint red:\n{}", errors(&out.text)), Vec::new()),
        Red::Tests(out) => (
            format!("tests red:\n{}", errors(&out.text)),
            failing_tests(&out.text),
        ),
        Red::ZeroTests(_) => ("the tests ran zero tests".to_string(), Vec::new()),
    };
    Gate::Red {
        why: cut(&why),
        tests,
    }
}

/// A check's output without its noise: progress, passing tests, blank lines.
fn errors(text: &str) -> String {
    text.lines()
        .filter(|l| {
            let t = l.trim();
            !(t.is_empty()
                || t.starts_with("Compiling ")
                || t.starts_with("Checking ")
                || t.starts_with("Finished ")
                || t.starts_with("Running ")
                || t.starts_with("Doc-tests ")
                || t.starts_with("running ")
                || t.starts_with("test result: ok")
                || (t.starts_with("test ") && t.ends_with(" ok")))
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn cut(text: &str) -> String {
    match text.char_indices().nth(WHY_CHARS) {
        Some((at, _)) => format!("{}\n[... cut]", &text[..at]),
        None => text.to_string(),
    }
}

/// `fw run`: the crew's program alone on main, the command, then main again.
fn command(tree: &Tree, crew: &str, edits: &[tree::Edit], cmd: &str) -> Response {
    let edits: Vec<program::Edit> = edits.iter().map(to_git).collect();
    let id = format!("{crew}: fw run");
    let sub = Submission {
        crew,
        id: &id,
        edits: &edits,
    };
    let composed = match tree.compose(fw_git::MAIN, &[sub]) {
        Ok(c) => c,
        Err(e) => return Response::err(format!("the tree could not compose: {e}")),
    };
    let said = match &composed.outcomes[0].1 {
        Outcome::Committed(_) => None,
        Outcome::Missed(fits) => Some(format!(
            "Your program does not fit main:\n{}",
            program::misfits(&edits, fits)
        )),
        Outcome::Unformatted(text) => Some(format!("Your program does not parse:\n{}", cut(text))),
        Outcome::Clashed => Some("Your program clashed with itself.".into()),
    };
    if let Some(said) = said {
        return Response::ok(serde_json::json!({"exit": null, "output": said}));
    }
    match tree.command(cmd) {
        Ok(out) => {
            let text = &out.text;
            let output = if text.len() <= RUN_HEAD + RUN_TAIL {
                text.clone()
            } else {
                let head = text.floor_char_boundary(RUN_HEAD);
                let tail = text.ceil_char_boundary(text.len() - RUN_TAIL);
                format!("{}\n[... cut ...]\n{}", &text[..head], &text[tail..])
            };
            Response::ok(serde_json::json!({"exit": out.summary.exit, "output": output}))
        }
        Err(e) => Response::err(format!("the command could not run: {e}")),
    }
}
