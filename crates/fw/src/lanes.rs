//! Executor lanes: where effects meet processes and git. The conductor
//! thread hands each lane a job and goes on; results come back as
//! [`LaneDone`] messages that the conductor turns into events.
//!
//! - process lane (one thread, in order): open panes, stop process groups;
//! - gate lane (a thread per gate): rebase the task onto its base in its slot
//!   and run the light gate; a hung gate holds only its own thread;
//! - merge lane (one thread, in order): fast-forward `fw/next`, batch proofs,
//!   resets. Order matters: a proof sees exactly the merges queued before it.
//! - tree lane (tree mode, one thread): the one build tree's jobs, see
//!   [`crate::treelane`]. Tree mode has no gate or merge lane.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread;
use std::time::Duration;

use fw_core::{Head, TaskId};
use fw_git::gate::{self, Exec, Gate, GateResult, TestCounter};
use fw_git::queue::{Batch, Merged, Queue, Rebase};
use fw_git::slots::Pool;
use fw_proc::harness::Harness;
use fw_proc::pane::{PaneBackend, PaneRef};

use crate::proto::Response;
use crate::store::TreeGateRow;
use crate::treelane::{TreeJob, TreeLane};

pub type Backend = Arc<dyn PaneBackend + Send + Sync>;

/// Grace between SIGTERM and SIGKILL when a harness is stopped.
const STOP_GRACE: Duration = Duration::from_secs(3);

pub struct LaunchJob {
    pub session: String,
    pub launch: u64,
    pub slot: usize,
    pub name: String,
    /// Check out `fw/<task>` at this base first (a fresh slot for the task).
    pub prepare: Option<(String, String)>,
    pub cwd: PathBuf,
    /// Files to write (the brief, resume notes), relative to `cwd`.
    pub files: Vec<(String, String)>,
    pub harness: Box<dyn Harness + Send>,
    pub argv: Vec<String>,
    pub env: Vec<(String, String)>,
}

pub enum ProcJob {
    Launch(LaunchJob),
    /// End a harness: its process group when known, else its pane.
    Stop {
        pgid: Option<u32>,
        pane: Option<PaneRef>,
    },
}

pub struct GateJob {
    pub task: TaskId,
    pub head: Head,
    pub generation: Head,
    pub slot: usize,
    pub repo: String,
    /// The commit to rebase onto and gate against.
    pub onto: String,
    pub verify: String,
    pub touches: Vec<String>,
    pub exec: Exec,
    pub tests: TestCounter,
    pub require_new_test: bool,
}

pub enum MergeJob {
    Advance {
        from: String,
        to: String,
    },
    Prove {
        upto: usize,
        generation: Head,
        proof: String,
        exec: Exec,
        merged: Vec<Merged>,
    },
    Reset {
        to: String,
    },
}

/// A batch proof's verdict: `culprit` counted from the first merge main
/// lacked, with its light verify's output tail (`None` on green, or when
/// every light verify passed), and the proof run's output tail.
pub struct Proof {
    pub pass: bool,
    pub culprit: Option<(usize, String)>,
    pub tail: String,
}

pub enum GateOutcome {
    Conflict(Vec<String>),
    Ran(GateResult),
    Error(String),
}

pub enum LaneDone {
    Opened {
        session: String,
        launch: u64,
        pane: PaneRef,
    },
    LaunchFailed {
        session: String,
        launch: u64,
        error: String,
    },
    Gated {
        task: TaskId,
        head: Head,
        generation: Head,
        outcome: GateOutcome,
    },
    Batched {
        upto: usize,
        generation: Head,
        outcome: Result<Proof, String>,
    },
    /// A committer job's result, with the gate record it wrote, if any.
    Tree {
        event: fw_core::tree::Event,
        gate: Option<TreeGateRow>,
    },
    /// `fw run`'s answer.
    Ran {
        key: u64,
        response: Response,
    },
    /// A landed session's tasks checked on main, or why the check could not
    /// run (the machine failed it).
    Checked {
        crew: fw_core::tree::Crew,
        verdicts: Result<Vec<crate::treelane::Verdict>, String>,
    },
    Failed(String),
}

/// Where the conductor sends jobs. The real lanes run threads; tests record.
pub trait Lanes {
    fn proc(&self, job: ProcJob);
    fn gate(&self, job: GateJob);
    fn merge(&self, job: MergeJob);
    fn tree(&self, job: TreeJob);
}

/// What runs the work beside the process lane: slots' gate and merge
/// lanes, or the one tree.
pub enum Work {
    Slots { queue: Queue, build_cap: u64 },
    Tree(TreeLane),
}

pub struct RealLanes {
    proc: Sender<ProcJob>,
    gate: Option<Sender<GateJob>>,
    merge: Option<Sender<MergeJob>>,
    tree: Option<TreeLane>,
}

impl RealLanes {
    pub fn start(
        pool: Arc<Pool>,
        work: Work,
        backend: Backend,
        fw_bin: PathBuf,
        done: Sender<LaneDone>,
    ) -> RealLanes {
        let (proc, proc_rx) = mpsc::channel();
        {
            let (pool, done) = (pool.clone(), done.clone());
            thread::spawn(move || process_lane(&pool, &backend, &fw_bin, proc_rx, &done));
        }
        match work {
            Work::Slots { queue, build_cap } => {
                let (gate, gate_rx) = mpsc::channel();
                let (merge, merge_rx) = mpsc::channel();
                {
                    let done = done.clone();
                    thread::spawn(move || gate_lane(pool, build_cap, gate_rx, done));
                }
                thread::spawn(move || merge_lane(&queue, merge_rx, &done));
                RealLanes {
                    proc,
                    gate: Some(gate),
                    merge: Some(merge),
                    tree: None,
                }
            }
            Work::Tree(lane) => RealLanes {
                proc,
                gate: None,
                merge: None,
                tree: Some(lane),
            },
        }
    }
}

impl Lanes for RealLanes {
    fn proc(&self, job: ProcJob) {
        let _ = self.proc.send(job);
    }
    fn gate(&self, job: GateJob) {
        if let Some(gate) = &self.gate {
            let _ = gate.send(job);
        }
    }
    fn merge(&self, job: MergeJob) {
        if let Some(merge) = &self.merge {
            let _ = merge.send(job);
        }
    }
    fn tree(&self, job: TreeJob) {
        if let Some(tree) = &self.tree {
            tree.submit(job);
        }
    }
}

fn process_lane(
    pool: &Pool,
    backend: &Backend,
    fw_bin: &std::path::Path,
    jobs: Receiver<ProcJob>,
    done: &Sender<LaneDone>,
) {
    for job in jobs {
        match job {
            ProcJob::Launch(j) => {
                let (session, launch) = (j.session.clone(), j.launch);
                let msg = match open(pool, backend, fw_bin, j) {
                    Ok(pane) => LaneDone::Opened {
                        session,
                        launch,
                        pane,
                    },
                    Err(error) => LaneDone::LaunchFailed {
                        session,
                        launch,
                        error,
                    },
                };
                let _ = done.send(msg);
            }
            ProcJob::Stop { pgid, pane } => {
                let res = match (pgid, pane) {
                    (Some(pgid), _) => fw_proc::exec::stop(pgid, STOP_GRACE),
                    (None, Some(pane)) => backend.close(&pane),
                    (None, None) => Ok(()),
                };
                if let Err(e) = res {
                    let _ = done.send(LaneDone::Failed(format!("stop: {e}")));
                }
            }
        }
    }
}

fn open(
    pool: &Pool,
    backend: &Backend,
    fw_bin: &std::path::Path,
    j: LaunchJob,
) -> Result<PaneRef, String> {
    if let Some((task, base)) = &j.prepare {
        pool.discard(j.slot).map_err(|e| e.to_string())?;
        let bases = pool.bases(task, base).map_err(|e| e.to_string())?;
        pool.prepare(j.slot, task, &bases)
            .map_err(|e| e.to_string())?;
    }
    for (rel, text) in &j.files {
        let path = j.cwd.join(rel);
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
        }
        std::fs::write(&path, text).map_err(|e| format!("{}: {e}", path.display()))?;
    }
    j.harness
        .install_hooks(&j.cwd, fw_bin)
        .map_err(|e| e.to_string())?;
    backend
        .open(&j.name, &j.cwd, &j.argv, &j.env)
        .map_err(|e| e.to_string())
}

fn gate_lane(pool: Arc<Pool>, build_cap: u64, jobs: Receiver<GateJob>, done: Sender<LaneDone>) {
    let running = Arc::new(AtomicUsize::new(0));
    for job in jobs {
        let (pool, done, running) = (pool.clone(), done.clone(), running.clone());
        running.fetch_add(1, Ordering::SeqCst);
        thread::spawn(move || {
            let (task, head, generation) = (job.task, job.head, job.generation);
            let outcome = run_gate(&pool, &job);
            // The shared build folder is wiped only while no gate builds.
            if running.fetch_sub(1, Ordering::SeqCst) == 1 {
                let _ = fw_git::env::wipe_if_over(&pool.build_dir(), build_cap << 30);
            }
            let _ = done.send(LaneDone::Gated {
                task,
                head,
                generation,
                outcome,
            });
        });
    }
}

fn run_gate(pool: &Pool, j: &GateJob) -> GateOutcome {
    let wt = pool.worktree(j.slot, &j.repo);
    // git refuses to rebase a dirty tree: the crew's uncommitted files are a
    // red reason it can act on.
    match dirty_refusal(&wt, &j.onto) {
        Ok(Some(r)) => return GateOutcome::Ran(r),
        Ok(None) => {}
        Err(e) => return GateOutcome::Error(e.to_string()),
    }
    match pool.rebase(j.slot, &j.repo, &j.onto) {
        Ok(Rebase::Conflict { files }) => return GateOutcome::Conflict(files),
        Ok(Rebase::Clean { .. }) => {}
        Err(e) => return GateOutcome::Error(e.to_string()),
    }
    // Globs re-expanded at the head, so the files a task adds are claimed.
    let globs: Vec<&str> = j.touches.iter().map(String::as_str).collect();
    let mut claim = match gate::expand_globs(&wt, &globs) {
        Ok(c) => c,
        Err(e) => return GateOutcome::Error(e.to_string()),
    };
    claim.extend(
        j.touches
            .iter()
            .filter(|t| !t.contains(['*', '?', '[']))
            .cloned(),
    );
    let mut exec = j.exec.clone();
    exec.env.extend(fw_git::env::lean(
        &pool.target_dir(j.slot),
        &pool.build_dir(),
        fw_git::env::nightly(&wt),
    ));
    let g = Gate {
        verify: &j.verify,
        exec: &exec,
        claim: &claim,
        tests: &j.tests,
        require_new_test: j.require_new_test,
    };
    // A pass is recorded for the commit that lands, the one main will hold.
    let landed = gate::gate(&wt, &j.onto, &g).and_then(|mut r| {
        if r.pass() {
            r.head = fw_git::landing(&wt, &r.base, &r.head)?;
        }
        Ok(r)
    });
    match landed {
        Ok(r) => GateOutcome::Ran(r),
        Err(e) => GateOutcome::Error(e.to_string()),
    }
}

/// A red gate result for uncommitted files in `wt`, if it has any.
fn dirty_refusal(wt: &std::path::Path, onto: &str) -> fw_git::Result<Option<GateResult>> {
    let files = gate::dirty(wt)?;
    if files.is_empty() {
        return Ok(None);
    }
    Ok(Some(GateResult {
        head: fw_git::rev(wt, "HEAD")?,
        base: fw_git::rev(wt, onto)?,
        reason: Some(gate::Refusal::Dirty(files)),
        runs: Vec::new(),
        changed: Vec::new(),
    }))
}

fn merge_lane(queue: &Queue, jobs: Receiver<MergeJob>, done: &Sender<LaneDone>) {
    for job in jobs {
        let msg = match job {
            MergeJob::Advance { from, to } => queue
                .advance(&from, &to)
                .err()
                .map(|e| LaneDone::Failed(format!("advance fw/next: {e}"))),
            MergeJob::Reset { to } => match queue.next() {
                Ok(next) if next == to => None,
                _ => queue
                    .reset(&to)
                    .err()
                    .map(|e| LaneDone::Failed(format!("reset fw/next: {e}"))),
            },
            MergeJob::Prove {
                upto,
                generation,
                proof,
                exec,
                merged,
            } => {
                let tail = |runs: &[gate::RunSummary]| {
                    runs.last().map(|r| r.tail.clone()).unwrap_or_default()
                };
                let outcome = queue
                    .prove(&proof, &exec, &merged)
                    .map(|b| match b {
                        Batch::Green { proof, .. } => Proof {
                            pass: true,
                            culprit: None,
                            tail: tail(&proof),
                        },
                        Batch::Red { proof, culprit, .. } => Proof {
                            pass: false,
                            culprit: culprit.and_then(|(m, light)| {
                                let at = merged.iter().position(|x| x.head == m.head)?;
                                Some((at, tail(&light)))
                            }),
                            tail: tail(&proof),
                        },
                    })
                    .map_err(|e| e.to_string());
                Some(LaneDone::Batched {
                    upto,
                    generation,
                    outcome,
                })
            }
        };
        if let Some(msg) = msg {
            let _ = done.send(msg);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use std::process::Command;

    fn git(dir: &std::path::Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {out:?}");
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    /// A pool of one slot over a fresh repo, with task `a` prepared in it
    /// and one commit of `a.txt` on top.
    fn slot(dir: &std::path::Path) -> (Pool, PathBuf, String) {
        let repo = dir.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        git(&repo, &["init", "-q", "-b", "main"]);
        git(&repo, &["config", "user.name", "t"]);
        git(&repo, &["config", "user.email", "t@t"]);
        std::fs::write(repo.join("README"), "x\n").unwrap();
        std::fs::write(repo.join(".gitignore"), "target/\n").unwrap();
        git(&repo, &["add", "."]);
        git(&repo, &["commit", "-qm", "init"]);
        let main = git(&repo, &["rev-parse", "main"]);
        let repos = vec![fw_git::slots::Repo {
            name: "app".into(),
            path: repo,
        }];
        let pool = Pool::open(&dir.join("state"), repos, 1).unwrap();
        pool.prepare(0, "a", &BTreeMap::from([("app".to_string(), main.clone())]))
            .unwrap();
        let wt = pool.worktree(0, "app");
        git(&wt, &["config", "user.name", "t"]);
        git(&wt, &["config", "user.email", "t@t"]);
        std::fs::write(wt.join("a.txt"), "a\n").unwrap();
        git(&wt, &["add", "a.txt"]);
        git(&wt, &["commit", "-qm", "a"]);
        (pool, wt, main)
    }

    fn job(onto: &str, verify: &str) -> GateJob {
        GateJob {
            task: 0,
            head: 1,
            generation: 0,
            slot: 0,
            repo: "app".into(),
            onto: onto.into(),
            verify: verify.into(),
            touches: vec!["a.txt".into()],
            exec: Exec {
                timeout: Duration::from_secs(20),
                env: Vec::new(),
                log: None,
                cancel: None,
            },
            tests: TestCounter::regex(r"(\d+) passed").unwrap(),
            require_new_test: false,
        }
    }

    /// A tracked file the crew left modified is a red Dirty reason naming
    /// it, never a misleading rebase error.
    #[test]
    fn a_dirty_tree_is_a_red_reason_not_a_rebase_error() {
        let dir = tempfile::tempdir().unwrap();
        let (pool, wt, main) = slot(dir.path());
        std::fs::write(wt.join("README"), "edited\n").unwrap();
        match run_gate(&pool, &job(&main, "echo 1 passed")) {
            GateOutcome::Ran(r) => {
                assert_eq!(r.reason, Some(gate::Refusal::Dirty(vec!["README".into()])));
                assert!(r.runs.is_empty());
            }
            GateOutcome::Error(e) => panic!("gate error: {e}"),
            GateOutcome::Conflict(f) => panic!("conflict: {f:?}"),
        }
    }
}
