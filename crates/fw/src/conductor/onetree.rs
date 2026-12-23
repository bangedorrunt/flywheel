//! Tree mode in the conductor. Crews read one checkout of main with their
//! edit tools off and send programs with `fw try`; the one tree's committer
//! ([`fw_core::tree`]) composes waiting programs onto main, gates the group
//! once and lands it.
//!
//! The reducer keeps doing what it does for every session: launches and
//! relaunches, needs and their rungs, usage caps, turn ends, messages. Its
//! tasks are crew sessions: `fw plan` packs the plan's ready tasks into
//! sessions ([`fw_core::pack`]) and adds one reducer task per session, whose
//! brief lists its tasks. The committer records go to the same log, written
//! by this process (fenced at the store). A reducer launch becomes the
//! committer's `Launch` (a relaunch withdraws what the old session sent);
//! the committer's own `Launch` starts the pane. A landing completes a task
//! only if the conductor says so: each open task's own verify runs on the new
//! main in the tree lane, and the task is done when it passes and ran a test
//! the session's own commits added or changed. Until every task is done the
//! session works on ([`tree::Event::Reopen`]), hearing which are open and
//! why; then the reducer hears `Landed`. A crew stuck after three red answers
//! (a check with no task newly done counts as one) raises a need for the
//! captain, which climbs to you as any need does. A job the machine fails
//! breaks the tree: nobody is charged, the captain hears, `fw retry` goes on.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::PathBuf;
use std::sync::mpsc::Sender;

use fw_core::pack::{SESSION_LINES, pack};
use fw_core::tree::{self, Answer, At, Crew, Edit, Id, Record, Stage};
use fw_core::{Event, MsgId, NeedKind, Party, Phase, Review, TaskId, TaskSpec, weave};
use fw_git::program::outside_claim;
use fw_proc::brief::{TreeBrief, TreeTask};
use fw_proc::harness::Launch;
use serde_json::{Value, json};

use super::{BUILD, CAPTAIN, Conductor, LEFT_OFF, MESSAGES, OrDie, Turn, build_session, harness};
use crate::config::{Config, HarnessKind};
use crate::lanes::{LaneDone, LaunchJob, ProcJob};
use crate::proto::Response;
use crate::store::{Pane, ResultRow, Spent, Store, now_ms};
use crate::treelane::{Build, EPOCH_ENV, TaskCheck, TreeJob, TreeLane, Verdict, kill_at, to_git};

/// Characters of a red answer kept in its result row.
const REASON_CHARS: usize = 2000;
/// The outcomes of a task's check after its session landed.
const TASK_DONE: &str = "task done";
const TASK_OPEN: &str = "task open";

/// Open the one tree and the crews' checkout, and start their lane.
pub fn lane(
    cfg: &Config,
    repos: &[fw_git::slots::Repo],
    done: Sender<LaneDone>,
) -> Result<TreeLane, String> {
    let (format, lint, test) = cfg.tree_checks();
    let target = cfg.state.join("tree").join("target");
    let tests = match &cfg.tests {
        Some(re) => fw_git::gate::TestCounter::regex(re).map_err(|e| e.to_string())?,
        None => fw_git::gate::TestCounter::cargo(),
    };
    let checks = fw_git::tree::Checks {
        format,
        lint,
        test,
        tests,
        // The tree is the only build folder: its build output stays beside
        // it, whatever the environment says.
        exec: fw_git::gate::Exec {
            timeout: cfg.gate_timeout(),
            env: vec![("CARGO_TARGET_DIR".into(), target.display().to_string())],
            log: Some(cfg.state.join("logs").join("tree.log")),
            cancel: None,
        },
    };
    let tree = fw_git::tree::Tree::open(&cfg.state.join("tree"), repos.to_vec(), checks)
        .map_err(|e| e.to_string())?;
    let reader = fw_git::reader::Reader::open(&cfg.state.join("reader"), repos.to_vec())
        .map_err(|e| e.to_string())?;
    let build = Build {
        dir: target,
        cap: cfg.build_cap_gb << 30,
    };
    Ok(TreeLane::start(tree, reader, build, done))
}

/// A `fw run` waiting for the tree to be idle.
struct RunCall {
    key: u64,
    crew: String,
    edits: Vec<Edit>,
    cmd: String,
}

pub struct TreeRun {
    s: tree::State,
    /// `fw try` calls waiting for their program's answer.
    tries: BTreeMap<Id, Vec<Sender<Response>>>,
    runs: VecDeque<RunCall>,
    ran: BTreeMap<u64, Sender<Response>>,
    next_run: u64,
    /// A reducer launch's resume flag, messages and tier, until the
    /// committer starts the crew.
    launches: BTreeMap<Crew, (bool, Vec<MsgId>, u8)>,
    /// The plan's tasks as written (the reducer holds sessions).
    plan: Vec<TaskSpec>,
    /// Session name -> its tasks, in order.
    packs: BTreeMap<String, Vec<TreeTask>>,
    /// The crews' working folder: the checkout of the first repo.
    reader: PathBuf,
    /// The group's tests: each session's verify.
    test: String,
    /// Session name -> main when its tasks were packed: the tests its work
    /// adds or changes count from there.
    bases: BTreeMap<String, String>,
    /// Task -> its last check: done, or why it is still open.
    checks: BTreeMap<String, (bool, String)>,
    /// Landed sessions whose tasks are being checked, with the `fw try`
    /// calls waiting for the outcome.
    checking: BTreeMap<Crew, Vec<Sender<Response>>>,
    /// Checks the machine failed: `fw retry` runs them again.
    broken: BTreeSet<Crew>,
}

fn task_json(t: &TreeTask) -> Value {
    json!({"id": t.id, "goal": t.goal, "claim": t.claim, "verify": t.verify})
}

fn task_of(v: &Value) -> TreeTask {
    let strings = |v: &Value| -> Vec<String> {
        v.as_array()
            .into_iter()
            .flatten()
            .filter_map(|s| s.as_str().map(str::to_string))
            .collect()
    };
    TreeTask {
        id: v["id"].as_str().unwrap_or("").to_string(),
        goal: v["goal"].as_str().unwrap_or("").to_string(),
        acceptance: Vec::new(),
        claim: strings(&v["claim"]),
        verify: v["verify"].as_str().unwrap_or("").to_string(),
    }
}

/// What `fw try` prints for an answer.
fn answer_json(a: &Answer) -> Value {
    let (kind, text) = match a {
        Answer::Waiting => ("waiting", String::new()),
        Answer::Landed => ("landed", "landed".to_string()),
        Answer::Back(why) => (
            "back",
            format!("{why}\nThe rest of your program is kept; send only the correction."),
        ),
        Answer::Withdrawn => (
            "withdrawn",
            "withdrawn: your session was started again, and this program with it.".into(),
        ),
        Answer::Replaced => (
            "replaced",
            "replaced: a newer launch of your session runs; nothing was taken.".into(),
        ),
        Answer::Refused => (
            "refused",
            "refused: your last program is still out, or your session is stuck or done.".into(),
        ),
    };
    json!({"answer": kind, "text": text})
}

fn outcome(a: &Answer) -> &'static str {
    match a {
        Answer::Waiting => "waiting",
        Answer::Landed => "landed",
        Answer::Back(_) => "back",
        Answer::Withdrawn => "withdrawn",
        Answer::Replaced => "replaced",
        Answer::Refused => "refused",
    }
}

impl TreeRun {
    /// The committer as the log left it, and the plan and its sessions.
    pub fn replay(cfg: &Config, store: &Store) -> TreeRun {
        let s = store
            .tree_records()
            .or_die()
            .iter()
            .fold(tree::State::default(), |s, r| tree::step(s, r).0);
        let mut plan = Vec::new();
        for text in store.plan_texts().or_die() {
            if let Ok(p) = weave::parse(&text) {
                plan.extend(p.tasks);
            }
        }
        let mut bases = BTreeMap::new();
        let packs = store
            .packs()
            .or_die()
            .into_iter()
            .map(|(name, pack)| {
                let tasks = pack["tasks"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(task_of)
                    .collect();
                bases.insert(name.clone(), pack["base"].as_str().unwrap_or("").into());
                (name, tasks)
            })
            .collect();
        let checks = store
            .results()
            .or_die()
            .into_iter()
            .filter(|r| r.outcome == TASK_DONE || r.outcome == TASK_OPEN)
            .map(|r| (r.task, (r.outcome == TASK_DONE, r.reason)))
            .collect();
        TreeRun {
            s,
            tries: BTreeMap::new(),
            runs: VecDeque::new(),
            ran: BTreeMap::new(),
            next_run: 0,
            launches: BTreeMap::new(),
            plan,
            packs,
            reader: cfg.state.join("reader").join(&cfg.repos[0].name),
            test: cfg.tree_checks().2,
            bases,
            checks,
            checking: BTreeMap::new(),
            broken: BTreeSet::new(),
        }
    }

    /// A task's state inside its session: done, open (and why), or being
    /// checked.
    fn task_state(&self, crew: Crew, task: &str) -> Value {
        let (state, why) = match self.checks.get(task) {
            Some((true, _)) => ("done", ""),
            _ if self.checking.contains_key(&crew) => ("checking", ""),
            Some((false, why)) => ("open", why.as_str()),
            None => ("open", ""),
        };
        json!({"id": task, "state": state, "why": why})
    }

    /// `fw status`'s view of the tree.
    pub fn status(&self) -> Value {
        json!({
            "stage": match &self.s.stage {
                Stage::Idle => "idle",
                Stage::Composing { .. } => "composing",
                Stage::Gating => "gating",
                Stage::Rerunning { .. } => "rerunning",
                Stage::Blaming => "blaming",
                Stage::Advancing => "advancing",
                Stage::Probing => "probing",
            },
            "group": self.s.open.as_ref().map(|o| o.0),
            "main_group": self.s.main,
            "groups": self.s.groups,
            "queue": self.s.queue.len(),
            "waiting": self.s.waiting(),
            "broken": self.s.held,
        })
    }

    /// Each session's crew state, launch and tasks on its status row.
    pub fn annotate(&self, tasks: &mut [Value]) {
        for (i, t) in tasks.iter_mut().enumerate() {
            let crew = i as Crew;
            let session = self.s.crews.get(&crew);
            let name = t["id"].as_str().unwrap_or("").to_string();
            t["at"] = json!(session.and_then(|c| c.at).map(|a| format!("{a:?}")));
            t["epoch"] = json!(session.map_or(0, |c| c.epoch));
            t["returns"] = json!(session.map_or(0, |c| c.returns));
            t["tasks"] = json!(
                self.packs
                    .get(&name)
                    .into_iter()
                    .flatten()
                    .map(|t| self.task_state(crew, &t.id))
                    .collect::<Vec<_>>()
            );
        }
    }
}

impl Conductor {
    fn run_mut(&mut self) -> &mut TreeRun {
        self.tree.as_mut().expect("tree mode")
    }

    fn run_ref(&self) -> &TreeRun {
        self.tree.as_ref().expect("tree mode")
    }

    /// This process takes over the committer: its `Opened` fences every
    /// older conductor, and an open group is settled by probing main. A
    /// session that landed and was not done yet has its tasks checked again.
    pub(super) fn tree_open(&mut self) {
        self.tree_post(tree::Event::Opened);
        let landed: Vec<Crew> = (0..self.s.tasks.len() as TaskId)
            .filter(|t| {
                !self.s.tasks[*t as usize].phase.finished()
                    && self.run_ref().s.at(*t) == Some(At::Landed)
            })
            .collect();
        for crew in landed {
            self.check_tasks(crew);
        }
    }

    /// `fw retry`: a broken tree goes on, and broken checks run again.
    pub(super) fn tree_retry(&mut self) {
        if self.run_ref().s.held.is_some() {
            self.tree_post(tree::Event::Retry);
        }
        for crew in std::mem::take(&mut self.run_mut().broken) {
            self.check_tasks(crew);
        }
    }

    /// Log a committer event as this process, step, act on the effects.
    fn tree_post(&mut self, event: tree::Event) {
        let s = &self.run_ref().s;
        let record = if event == tree::Event::Opened {
            s.open_record()
        } else {
            Record {
                by: s.process,
                event,
            }
        };
        if self.store.append_tree(&record).or_die().is_none() {
            crate::fatal::exit(
                3,
                "fenced: a newer conductor owns the store; this one stops",
            );
        }
        let before = std::mem::take(&mut self.run_mut().s);
        let (s, fx) = tree::step(before.clone(), &record);
        self.run_mut().s = s;
        let mut landed = false;
        for e in fx {
            landed |= matches!(
                e,
                tree::Effect::Tell {
                    answer: Answer::Landed,
                    ..
                }
            );
            self.tree_effect(&before, e);
        }
        self.dispatch_runs();
        self.drain();
        if landed {
            self.repack();
        }
    }

    fn tree_effect(&mut self, before: &tree::State, e: tree::Effect) {
        match e {
            tree::Effect::Launch { crew, epoch } => self.tree_launch(crew, epoch),
            tree::Effect::Tell { id, answer } => self.tell_crew(before, id, &answer),
            tree::Effect::Stuck { crew } => self.stuck(crew),
            tree::Effect::Broken { why } => {
                eprintln!("fw: the one tree is broken: {why}");
                let text = format!(
                    "The one tree is broken: {why}. This is the machine's failure, not the crews': \
                     nobody was charged and their programs wait. Fix it (disk, memory, toolchain), \
                     then `fw retry` goes on."
                );
                self.tell(CAPTAIN, &text);
            }
            tree::Effect::Fenced => {
                crate::fatal::exit(
                    3,
                    "fenced: a newer conductor owns the store; this one stops",
                );
            }
            job => {
                if matches!(job, tree::Effect::Advance { .. }) {
                    kill_at("advance");
                }
                let names = (0..self.s.tasks.len() as TaskId)
                    .map(|t| (t, self.name(t)))
                    .collect();
                self.lanes.tree(TreeJob::Step { effect: job, names });
            }
        }
    }

    /// An answer reaches the crew's waiting `fw try`, and each program's
    /// first answer gets a result row. A landing tells the reducer.
    /// A landing first checks the session's tasks: its `fw try` calls
    /// hear the outcome once the check is in.
    fn tell_crew(&mut self, before: &tree::State, id: Id, answer: &Answer) {
        if *answer == Answer::Waiting {
            return;
        }
        let replies = self.run_mut().tries.remove(&id).unwrap_or_default();
        let first = match answer {
            Answer::Replaced | Answer::Refused => true,
            _ => before.answer(&id) == Some(&Answer::Waiting),
        };
        if first {
            let group = match &before.stage {
                Stage::Composing { group, members } if members.contains(&id) => Some(*group),
                _ => before
                    .open
                    .as_ref()
                    .filter(|(_, m)| m.contains(&id))
                    .map(|(g, _)| *g),
            };
            self.tree_result(id, answer, group);
        }
        let response = if *answer == Answer::Landed {
            if first {
                self.check_tasks(id.crew);
            }
            if let Some(waiting) = self.run_mut().checking.get_mut(&id.crew) {
                waiting.extend(replies);
                return;
            }
            Response::ok(json!({"answer": "landed", "text": self.landed_text(id.crew)}))
        } else {
            Response::ok(answer_json(answer))
        };
        for reply in replies {
            let _ = reply.send(response.clone());
        }
    }

    /// The session's tasks not done yet, with their verify and files.
    fn open_tasks(&self, name: &str) -> Vec<TaskCheck> {
        let run = self.run_ref();
        run.packs
            .get(name)
            .into_iter()
            .flatten()
            .filter(|t| !run.checks.get(&t.id).is_some_and(|c| c.0))
            .map(|t| TaskCheck {
                task: t.id.clone(),
                verify: t.verify.clone(),
                claim: t.claim.clone(),
            })
            .collect()
    }

    /// Check a landed session's open tasks on main, in the tree lane.
    fn check_tasks(&mut self, crew: Crew) {
        let name = self.name(crew);
        let tasks = self.open_tasks(&name);
        let require_new_test = self.cfg.require_new_test;
        let run = self.run_mut();
        run.checking.entry(crew).or_default();
        run.broken.remove(&crew);
        let base = run.bases.get(&name).cloned().unwrap_or_default();
        self.lanes.tree(TreeJob::Check {
            crew,
            name,
            base,
            tasks,
            require_new_test,
        });
    }

    /// A landed session's tasks were checked: each gets a result row; the
    /// session is done when every task is, else it works on.
    fn tree_checked(&mut self, crew: Crew, verdicts: Result<Vec<Verdict>, String>) {
        let name = self.name(crew);
        let verdicts = match verdicts {
            Ok(v) => v,
            Err(why) => {
                eprintln!("fw: the check of session `{name}` could not run: {why}");
                self.run_mut().broken.insert(crew);
                let text = format!(
                    "The check of session `{name}`'s tasks could not run: {why}. This is the \
                     machine's failure, not the crew's. Fix it, then `fw retry` runs the check again."
                );
                self.tell(CAPTAIN, &text);
                return;
            }
        };
        let Some(waiting) = self.run_mut().checking.remove(&crew) else {
            return;
        };
        self.store.hold().or_die();
        let mut progress = false;
        for v in &verdicts {
            progress |= v.done;
            self.task_row(crew, v);
            self.run_mut()
                .checks
                .insert(v.task.clone(), (v.done, v.why.clone()));
        }
        let open = !self.open_tasks(&name).is_empty();
        if open {
            self.tree_post(tree::Event::Reopen { crew, progress });
        } else {
            // Its session ends once its turn ends, so its `fw try` hears
            // the answer first.
            self.end_after_turn(crew);
            self.pending.push_back(Event::Landed { task: crew });
        }
        let text = self.landed_text(crew);
        if waiting.is_empty() && self.run_ref().s.at(crew) == Some(At::Working) {
            // Nobody waits to hear: it hears at its next turn boundary, or
            // in its notes when it starts again.
            let msg = self
                .store
                .add_message("fw", &name, &text, "queued")
                .or_die();
            self.pending.push_back(Event::Send {
                from: Party::Captain,
                to: crew,
                msg,
                now: false,
            });
        }
        let response = Response::ok(json!({"answer": "landed", "text": text}));
        for reply in waiting {
            let _ = reply.send(response.clone());
        }
        self.drain();
    }

    /// One result row per task check, under the task's own id.
    fn task_row(&mut self, crew: Crew, v: &Verdict) {
        let name = self.name(crew);
        let (harness, model) = self
            .panes
            .get(&(name, BUILD.into()))
            .map(|p| (p.harness.clone(), p.model.clone()))
            .unwrap_or_default();
        let main = self.git_rev("main");
        let row = ResultRow {
            task: v.task.clone(),
            attempt: u32::try_from(self.run_ref().s.epoch(crew)).unwrap_or(u32::MAX),
            harness,
            model,
            effort: String::new(),
            tokens_in: 0,
            tokens_out: 0,
            outcome: if v.done { TASK_DONE } else { TASK_OPEN }.into(),
            verify_cmd: v.verify.clone(),
            exit: v.exit,
            head: main.clone(),
            main,
            secs: v.secs,
            reason: v.why.chars().take(REASON_CHARS).collect(),
            tail: v.tail.clone(),
            changed: Vec::new(),
            log: String::new(),
            group: None,
            calls: None,
        };
        self.store.add_result(&row).or_die();
    }

    /// What a landed session's `fw try` says: done, or which tasks are
    /// still open and why.
    fn landed_text(&self, crew: Crew) -> String {
        let name = self.name(crew);
        let run = self.run_ref();
        let tasks = run.packs.get(&name).cloned().unwrap_or_default();
        let open: Vec<String> = tasks
            .iter()
            .filter_map(|t| match run.checks.get(&t.id) {
                Some((true, _)) => None,
                Some((false, why)) => Some(format!("- `{}`: {why}", t.id)),
                None => Some(format!("- `{}`: not done yet", t.id)),
            })
            .collect();
        if open.is_empty() {
            return format!(
                "landed: every task of your session is done ({}). End your turn.",
                tasks
                    .iter()
                    .map(|t| t.id.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            );
        }
        let next = if run.s.at(crew) == Some(At::Stuck) {
            "Your session is stuck: the captain decides. End your turn and wait for the answer."
        } else {
            "Main moved: read again what you change, then send a program for the open tasks with `fw try`."
        };
        format!(
            "landed, but your session is not done: {} of {} tasks are still open. A task is done \
             when its own verify passes on main and runs a test your work added or changed.\n{}\n{next}",
            open.len(),
            tasks.len(),
            open.join("\n")
        )
    }

    /// While a landed session's tasks are checked, its turn goes on: it
    /// hears the outcome from `fw try`.
    pub(super) fn tree_checking(&self, t: TaskId) -> Option<String> {
        self.run_ref().checking.contains_key(&t).then(|| {
            "Your program landed; the conductor is checking each of your tasks on main now. \
             Run `fw try` again (the same program is fine): it answers once the check is in, \
             with the tasks still open."
                .to_string()
        })
    }

    /// One result row per program answer: who sent it, with what, how it
    /// ended and in which group. It takes the session's tokens so far.
    fn tree_result(&mut self, id: Id, answer: &Answer, group: Option<u64>) {
        self.store.hold().or_die();
        let t = id.crew;
        let name = self.name(t);
        let mut pane = self.panes.get(&(name.clone(), BUILD.into())).cloned();
        let (harness, model, secs, spent) = match &mut pane {
            Some(p) => (
                p.harness.clone(),
                p.model.clone(),
                now_ms().saturating_sub(p.started_ms) as f64 / 1000.0,
                std::mem::take(&mut p.spent),
            ),
            None => {
                let rung = self.cfg.rung(self.s.tasks[t as usize].tier);
                let none = Spent::default();
                (rung.harness_name().into(), rung.model.clone(), 0.0, none)
            }
        };
        let session = pane.as_ref().map(|p| p.session.clone());
        if let Some(p) = pane {
            self.put_pane(p);
        }
        let reason = match answer {
            Answer::Back(why) => why.chars().take(REASON_CHARS).collect(),
            _ => String::new(),
        };
        let main = self.git_rev("main");
        let row = ResultRow {
            task: name,
            attempt: u32::try_from(id.epoch).unwrap_or(u32::MAX),
            harness,
            model,
            effort: String::new(),
            tokens_in: spent.tokens_in,
            tokens_out: spent.tokens_out,
            outcome: outcome(answer).into(),
            verify_cmd: self.run_ref().test.clone(),
            exit: None,
            head: if *answer == Answer::Landed {
                main.clone()
            } else {
                String::new()
            },
            main,
            secs,
            reason,
            tail: String::new(),
            changed: Vec::new(),
            log: String::new(),
            group,
            calls: spent.calls(),
        };
        let id = self.store.add_result(&row).or_die();
        self.decided(session, id);
    }

    /// Three red answers: the captain decides, through a need that climbs to
    /// you after the usual rungs. Its answer starts the session again.
    fn stuck(&mut self, crew: Crew) {
        let name = self.name(crew);
        let last = self
            .run_ref()
            .s
            .answers
            .iter()
            .filter(|(id, _)| id.crew == crew)
            .max_by_key(|(id, _)| (id.epoch, id.seq))
            .map(|(_, a)| a.clone());
        let last = match last {
            Some(Answer::Back(why)) => why,
            Some(Answer::Landed) => self.landed_text(crew),
            _ => String::new(),
        };
        let text = format!(
            "Session `{name}` is stuck: it came back red {} times. The last answer:\n{last}",
            tree::RETURNS
        );
        if self.live_builder(crew) {
            // Its turn ends on the need, as a `fw need` would end it.
            if let Some(p) = self.panes.get(&(name.clone(), BUILD.into())) {
                let session = p.session.clone();
                self.settle(&session);
            }
            let msg = self
                .store
                .add_message(&name, "need", &text, "note")
                .or_die();
            self.pending.push_back(Event::Tick {
                now_ms: self.clock(),
            });
            self.pending.push_back(Event::Need {
                task: crew,
                kind: NeedKind::Help,
                msg,
            });
        } else {
            self.tell(CAPTAIN, &text);
        }
    }

    /// Reducer launches go to the committer, which starts the crew (or
    /// holds the start until the open group's verdict).
    pub(super) fn tree_place_launches(&mut self) {
        let mut waiting = VecDeque::new();
        for e in std::mem::take(&mut self.deferred) {
            let fw_core::Effect::Launch {
                task,
                resume,
                msgs,
                tier,
                ..
            } = e
            else {
                continue;
            };
            // A landed session's launch waits for its check: it goes once
            // the check reopens it.
            if self
                .capped
                .get(&task)
                .is_some_and(|until| now_ms() < *until)
                || self.run_ref().s.at(task) == Some(At::Landed)
            {
                waiting.push_back(fw_core::Effect::Launch {
                    task,
                    resume,
                    msgs,
                    tier,
                    freeze_first: false,
                });
                continue;
            }
            self.run_mut().launches.insert(task, (resume, msgs, tier));
            self.tree_post(tree::Event::Launch { crew: task });
        }
        self.deferred.extend(waiting);
    }

    /// Start a crew session in the reader checkout, edit tools off, as
    /// launch `epoch` of its session.
    fn tree_launch(&mut self, t: Crew, epoch: u64) {
        self.stopping.remove(&t);
        let name = self.name(t);
        let tier = self.s.tasks[t as usize].tier;
        let (resume, msgs, tier) =
            self.run_mut()
                .launches
                .remove(&t)
                .unwrap_or((false, Vec::new(), tier));
        let rung = self.cfg.rung(tier).clone();
        let h = harness(&self.cfg, &rung, &name, &self.fw_bin);
        let prev = self.panes.get(&(name.clone(), BUILD.into())).cloned();
        let (session, native, resume_session) = build_session(prev.as_ref(), &rung, &*h, resume);
        let notes = self.tree_notes(t, &msgs);
        let files = if resume_session {
            vec![(TreeBrief::resume_path(&name), notes)]
        } else {
            let mut brief = self.tree_brief(t).render();
            if resume {
                brief.push_str(LEFT_OFF);
                brief.push_str(&notes);
            } else if !msgs.is_empty() {
                brief.push_str(MESSAGES);
                brief.push_str(&notes);
            }
            vec![(TreeBrief::path(&name), brief)]
        };
        let first_prompt = if resume_session {
            TreeBrief::resume_prompt(&name)
        } else {
            TreeBrief::first_prompt(&name)
        };
        let model = (rung.harness != HarnessKind::Stub).then_some(rung.model.as_str());
        let mut argv = self.exec_argv(&name, &session, epoch);
        argv.extend(h.launch_argv(&Launch {
            session: native.as_deref().unwrap_or(&session),
            model,
            resume: resume_session,
            first_prompt: &first_prompt,
            edits_off: true,
        }));
        let pane_name = self.pane_name(&format!("crew-{t}"), &name, epoch);
        let row = Pane {
            task: name.clone(),
            role: BUILD.into(),
            session: session.clone(),
            launch: epoch,
            slot: 0,
            pane: None,
            pid: None,
            harness: rung.harness_name().into(),
            model: rung.model.clone(),
            exited: false,
            started_ms: now_ms(),
            spent: Spent::default(),
            native,
        };
        self.put_pane(row);
        self.turns.insert(session.clone(), Turn::default());
        let mut env = self.pane_env(&name, &session);
        env.push((EPOCH_ENV.into(), epoch.to_string()));
        let cwd = self.run_ref().reader.clone();
        self.lanes.proc(ProcJob::Launch(LaunchJob {
            session,
            launch: epoch,
            slot: 0,
            name: pane_name,
            prepare: None,
            cwd,
            files,
            harness: h,
            argv,
            env,
        }));
    }

    /// A started-again session's notes: its messages (now delivered), and
    /// that what it sent before was withdrawn.
    fn tree_notes(&mut self, t: TaskId, msgs: &[MsgId]) -> String {
        let mut out = String::new();
        for m in msgs {
            if let Some(msg) = self.store.message(*m).or_die() {
                out.push_str(&format!("Message from {}:\n{}\n\n", msg.from, msg.body));
                self.store.set_message_state(*m, "delivered").or_die();
            }
        }
        let name = self.name(t);
        out.push_str(&format!(
            "Your session started again: nothing you sent before is kept, and main may have \
             moved. Read again what you change, then send your whole program with `fw try`. \
             Your tasks are in {}.\n",
            TreeBrief::path(&name)
        ));
        out
    }

    /// A session's brief: its tasks with their goals and files.
    pub(super) fn tree_brief(&self, t: TaskId) -> TreeBrief {
        let name = self.name(t);
        TreeBrief {
            tasks: self.run_ref().packs.get(&name).cloned().unwrap_or_default(),
            name,
            lessons: Vec::new(),
        }
    }

    /// The crew a session runs, if it is a build session.
    fn crew_of(&self, session: &str) -> Option<Crew> {
        let row = self.row(session).filter(|r| r.role == BUILD)?;
        self.s.task_id(&row.task)
    }

    /// `fw try`: the program goes to the committer, and the call waits for
    /// its answer. Edits outside the session's files are refused at once.
    pub(super) fn tree_try(
        &mut self,
        session: &str,
        epoch: u64,
        seq: u64,
        edits: Vec<Edit>,
        reply: Sender<Response>,
    ) {
        if self.tree.is_none() {
            let _ = reply.send(Response::err("`fw try` is for tree mode"));
            return;
        }
        let Some(crew) = self.crew_of(session) else {
            let _ = reply.send(Response::err(format!("no crew session `{session}`")));
            return;
        };
        if let Some(waiting) = self.run_mut().checking.get_mut(&crew) {
            // Its last program landed and its tasks are being checked: this
            // call hears the outcome; send the next program after it.
            waiting.push(reply);
            return;
        }
        let claim: Vec<String> = self
            .tree_brief(crew)
            .tasks
            .iter()
            .flat_map(|t| t.claim.clone())
            .collect();
        let git: Vec<_> = edits.iter().map(to_git).collect();
        let outside = outside_claim(&git, &claim);
        if !outside.is_empty() {
            let text = format!(
                "nothing sent: these files are outside your tasks' files: {}",
                outside.join(", ")
            );
            let _ = reply.send(Response::ok(json!({"answer": "refused", "text": text})));
            return;
        }
        let id = Id { crew, epoch, seq };
        let run = self.run_mut();
        run.tries.entry(id).or_default().push(reply);
        self.tree_post(tree::Event::Send { id, edits });
    }

    /// `fw run`: queued until the tree is idle, then run on main plus the
    /// crew's program and `edits`.
    pub(super) fn tree_run(
        &mut self,
        session: &str,
        epoch: u64,
        cmd: String,
        edits: Vec<Edit>,
        reply: Sender<Response>,
    ) {
        if self.tree.is_none() {
            let _ = reply.send(Response::err("`fw run` is for tree mode"));
            return;
        }
        let Some(crew) = self.crew_of(session) else {
            let _ = reply.send(Response::err(format!("no crew session `{session}`")));
            return;
        };
        if self.run_ref().s.epoch(crew) != epoch {
            let _ = reply.send(Response::err(
                "replaced: a newer launch of your session runs",
            ));
            return;
        }
        let name = self.name(crew);
        let run = self.run_mut();
        let mut program = run
            .s
            .crews
            .get(&crew)
            .map(|c| c.program.clone())
            .unwrap_or_default();
        program.extend(edits);
        run.next_run += 1;
        let key = run.next_run;
        run.ran.insert(key, reply);
        run.runs.push_back(RunCall {
            key,
            crew: name,
            edits: program,
            cmd,
        });
        self.dispatch_runs();
    }

    /// Hand the waiting `fw run`s to the lane while the committer has no job
    /// out.
    fn dispatch_runs(&mut self) {
        let run = self.run_mut();
        if !run.s.idle() || !run.s.queue.is_empty() {
            return;
        }
        let calls: Vec<RunCall> = run.runs.drain(..).collect();
        for c in calls {
            self.lanes.tree(TreeJob::Run {
                key: c.key,
                crew: c.crew,
                edits: c.edits,
                cmd: c.cmd,
            });
        }
    }

    /// The tree lane's results: a committer event (logged with its gate
    /// record), or a `fw run` answer.
    pub(super) fn tree_lane(&mut self, done: LaneDone) {
        match done {
            LaneDone::Tree { event, gate } => {
                if let Some(row) = gate {
                    self.store.hold().or_die();
                    self.store.put_tree_gate(&row).or_die();
                }
                self.tree_post(event);
            }
            LaneDone::Ran { key, response } => {
                if let Some(reply) = self.run_mut().ran.remove(&key) {
                    let _ = reply.send(response);
                }
            }
            LaneDone::Checked { crew, verdicts } => self.tree_checked(crew, verdicts),
            _ => {}
        }
    }

    /// `fw plan` in tree mode: the plan's tasks join the run's, checked
    /// whole, and the ready ones are packed into sessions.
    pub(super) fn tree_plan(&mut self, text: &str, goals: BTreeMap<String, String>) -> Response {
        let mut plan = match weave::parse(text) {
            Ok(p) => p,
            Err(e) => return Response::err(e.to_string()),
        };
        for t in &mut plan.tasks {
            if t.verify.is_none() {
                t.verify = Some(self.run_ref().test.clone());
            }
        }
        let whole = weave::Plan {
            tasks: self
                .run_ref()
                .plan
                .iter()
                .chain(&plan.tasks)
                .cloned()
                .collect(),
            ..weave::Plan::default()
        };
        if let Err(e) = weave::check(&whole) {
            return Response::err(e.to_string());
        }
        self.store.add_plan(text, &json!(goals)).or_die();
        let ids: Vec<String> = plan.tasks.iter().map(|t| t.id.clone()).collect();
        self.goals.extend(goals);
        self.run_mut().plan.extend(plan.tasks);
        self.repack();
        let sessions: Vec<&String> = self.run_ref().packs.keys().collect();
        Response::ok(json!({ "added": ids, "sessions": sessions }))
    }

    /// Pack the plan's tasks that no session holds and that can start (what
    /// they wait on landed) into new sessions, one reducer task each.
    fn repack(&mut self) {
        let landed: BTreeSet<String> = (0..self.s.tasks.len() as TaskId)
            .filter(|t| self.s.tasks[*t as usize].phase == Phase::Done)
            .flat_map(|t| {
                self.run_ref()
                    .packs
                    .get(&self.name(t))
                    .into_iter()
                    .flatten()
                    .map(|x| x.id.clone())
                    .collect::<Vec<_>>()
            })
            .collect();
        let held: BTreeSet<&String> = self
            .run_ref()
            .packs
            .values()
            .flatten()
            .map(|t| &t.id)
            .collect();
        let todo: Vec<TaskSpec> = self
            .run_ref()
            .plan
            .iter()
            .filter(|t| !held.contains(&t.id))
            .cloned()
            .collect();
        let packs = pack(&todo, &landed, SESSION_LINES);
        if packs.is_empty() {
            return;
        }
        self.store.hold().or_die();
        let base = self.git_rev("main");
        let mut specs = Vec::new();
        for p in packs {
            let name = p.tasks.join("+");
            let mut touches: Vec<String> = Vec::new();
            let mut budget = 1;
            let tasks: Vec<TreeTask> = p
                .tasks
                .iter()
                .filter_map(|id| todo.iter().find(|t| t.id == *id))
                .map(|t| {
                    for g in &t.touches {
                        if !touches.contains(g) {
                            touches.push(g.clone());
                        }
                    }
                    budget = budget.max(t.budget);
                    TreeTask {
                        id: t.id.clone(),
                        goal: self.goals.get(&t.id).cloned().unwrap_or_else(|| {
                            format!("Do task `{}`. It touches: {}.", t.id, t.touches.join(", "))
                        }),
                        acceptance: Vec::new(),
                        claim: t.touches.clone(),
                        verify: t
                            .verify
                            .clone()
                            .unwrap_or_else(|| self.run_ref().test.clone()),
                    }
                })
                .collect();
            let json: Vec<Value> = tasks.iter().map(task_json).collect();
            let pack = json!({"base": base, "tasks": json});
            self.store.put_pack(&name, &pack).or_die();
            let run = self.run_mut();
            run.packs.insert(name.clone(), tasks);
            run.bases.insert(name.clone(), base.clone());
            specs.push(TaskSpec {
                id: name,
                touches,
                verify: Some(self.run_ref().test.clone()),
                review: Review::Never,
                budget,
                size: Some(p.lines),
                ..TaskSpec::default()
            });
        }
        self.post(Event::PlanAdded { tasks: specs });
    }
}
