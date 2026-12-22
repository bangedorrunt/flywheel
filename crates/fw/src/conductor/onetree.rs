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
//! the committer's own `Launch` starts the pane. A landing tells the reducer
//! `Landed`; a crew stuck after three red answers raises a need for the
//! captain, which climbs to you as any need does.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::PathBuf;
use std::sync::mpsc::Sender;

use fw_core::pack::{SESSION_LINES, pack};
use fw_core::tree::{self, Answer, Crew, Edit, Id, Record, Stage};
use fw_core::{Event, MsgId, NeedKind, Phase, Review, TaskId, TaskSpec, weave};
use fw_git::program::outside_claim;
use fw_proc::brief::{TreeBrief, TreeTask};
use fw_proc::harness::Launch;
use serde_json::{Value, json};

use super::{BUILD, CAPTAIN, Conductor, LEFT_OFF, MESSAGES, OrDie, Turn, harness, new_session};
use crate::config::{Config, HarnessKind};
use crate::lanes::{LaneDone, LaunchJob, ProcJob};
use crate::proto::Response;
use crate::store::{Pane, ResultRow, Store, now_ms};
use crate::treelane::{EPOCH_ENV, TreeJob, TreeLane, kill_at, to_git};

/// Characters of a red answer kept in its result row.
const REASON_CHARS: usize = 2000;
/// How long a landed crew's session may take to end its turn before it is
/// ended (after a restart its `fw try` asks again first).
const ENDING_GRACE_MS: u64 = 10_000;

/// Open the one tree and the crews' checkout, and start their lane.
pub fn lane(
    cfg: &Config,
    repos: &[fw_git::slots::Repo],
    done: Sender<LaneDone>,
) -> Result<TreeLane, String> {
    let (format, lint, test) = cfg.tree_checks();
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
            env: vec![(
                "CARGO_TARGET_DIR".into(),
                cfg.state.join("tree").join("target").display().to_string(),
            )],
            log: Some(cfg.state.join("logs").join("tree.log")),
            cancel: None,
        },
    };
    let tree = fw_git::tree::Tree::open(&cfg.state.join("tree"), repos.to_vec(), checks)
        .map_err(|e| e.to_string())?;
    let reader = fw_git::reader::Reader::open(&cfg.state.join("reader"), repos.to_vec())
        .map_err(|e| e.to_string())?;
    Ok(TreeLane::start(tree, reader, done))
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
    /// Model calls each program's crew reported.
    calls: BTreeMap<Id, u64>,
    runs: VecDeque<RunCall>,
    ran: BTreeMap<u64, Sender<Response>>,
    next_run: u64,
    /// A reducer launch's resume flag, messages and tier, until the
    /// committer starts the crew.
    launches: BTreeMap<Crew, (bool, Vec<MsgId>, u8)>,
    /// Landed crews whose turn has not ended yet: since when, and whether
    /// their session's end waits for it.
    ending: BTreeMap<Crew, (u64, bool)>,
    /// The plan's tasks as written (the reducer holds sessions).
    plan: Vec<TaskSpec>,
    /// Session name -> its tasks, in order.
    packs: BTreeMap<String, Vec<TreeTask>>,
    /// The crews' working folder: the checkout of the first repo.
    reader: PathBuf,
    /// The group's tests: each session's verify.
    test: String,
}

fn task_json(t: &TreeTask) -> Value {
    json!({"id": t.id, "goal": t.goal, "claim": t.claim})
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
        let packs = store
            .packs()
            .or_die()
            .into_iter()
            .map(|(name, tasks)| {
                let tasks = tasks
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(task_of)
                    .collect();
                (name, tasks)
            })
            .collect();
        TreeRun {
            s,
            tries: BTreeMap::new(),
            calls: BTreeMap::new(),
            runs: VecDeque::new(),
            ran: BTreeMap::new(),
            next_run: 0,
            launches: BTreeMap::new(),
            ending: BTreeMap::new(),
            plan,
            packs,
            reader: cfg.state.join("reader").join(&cfg.repos[0].name),
            test: cfg.tree_checks().2,
        }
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
                    .map(|t| t.id.clone())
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
    /// older conductor, and an open group is settled by probing main.
    pub(super) fn tree_open(&mut self) {
        self.tree_post(tree::Event::Opened);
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
            eprintln!("fw: fenced: a newer conductor owns the store; this one stops");
            std::process::exit(3);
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
            tree::Effect::Fenced => {
                eprintln!("fw: fenced: a newer conductor owns the store; this one stops");
                std::process::exit(3);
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
    fn tell_crew(&mut self, before: &tree::State, id: Id, answer: &Answer) {
        if *answer == Answer::Waiting {
            return;
        }
        let response = Response::ok(answer_json(answer));
        for reply in self.run_mut().tries.remove(&id).unwrap_or_default() {
            let _ = reply.send(response.clone());
        }
        if *answer == Answer::Landed {
            // The session ends once its turn ends, so its `fw try` (waiting,
            // or asking again after a restart) hears the answer first.
            self.run_mut()
                .ending
                .entry(id.crew)
                .or_insert((now_ms(), false));
        }
        let first = match answer {
            Answer::Replaced | Answer::Refused => true,
            _ => before.answer(&id) == Some(&Answer::Waiting),
        };
        if !first {
            return;
        }
        let group = match &before.stage {
            Stage::Composing { group, members } if members.contains(&id) => Some(*group),
            _ => before
                .open
                .as_ref()
                .filter(|(_, m)| m.contains(&id))
                .map(|(g, _)| *g),
        };
        self.tree_result(id, answer, group);
        if *answer == Answer::Landed {
            self.pending.push_back(Event::Landed { task: id.crew });
        }
    }

    /// One result row per program answer: who sent it, with what, how it
    /// ended and in which group. It takes the session's tokens so far.
    fn tree_result(&mut self, id: Id, answer: &Answer, group: Option<u64>) {
        self.store.hold().or_die();
        let t = id.crew;
        let name = self.name(t);
        let mut pane = self.panes.get(&(name.clone(), BUILD.into())).cloned();
        let (harness, model, secs, (tin, tout)) = match &mut pane {
            Some(p) => (
                p.harness.clone(),
                p.model.clone(),
                now_ms().saturating_sub(p.started_ms) as f64 / 1000.0,
                std::mem::take(&mut p.tokens),
            ),
            None => {
                let rung = self.cfg.rung(self.s.tasks[t as usize].tier);
                (rung.harness_name().into(), rung.model.clone(), 0.0, (0, 0))
            }
        };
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
            tokens_in: tin,
            tokens_out: tout,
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
            calls: self.run_mut().calls.remove(&id),
        };
        self.store.add_result(&row).or_die();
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
            .and_then(|(_, a)| match a {
                Answer::Back(why) => Some(why.clone()),
                _ => None,
            })
            .unwrap_or_default();
        let text = format!(
            "Session `{name}` is stuck: its program came back {} times. The last answer:\n{last}",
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

    /// Whether ending landed crew `t`'s session waits for its turn to end
    /// (it hears `landed` first); the end is then held until that, or the
    /// grace.
    pub(super) fn hold_end(&mut self, t: TaskId) -> bool {
        match self.tree.as_mut().and_then(|r| r.ending.get_mut(&t)) {
            Some(held) => {
                held.1 = true;
                true
            }
            None => false,
        }
    }

    /// A landed crew's turn ended: an end held for it is due now.
    pub(super) fn turn_ended(&mut self, t: TaskId) {
        if self
            .tree
            .as_mut()
            .and_then(|r| r.ending.remove(&t))
            .is_some_and(|(_, due)| due)
        {
            self.stop_process(t);
        }
    }

    /// At a tick: ends held past the grace are due.
    pub(super) fn ends_past_grace(&mut self) {
        let Some(run) = self.tree.as_mut() else {
            return;
        };
        let now = now_ms();
        let late: Vec<Crew> = run
            .ending
            .iter()
            .filter(|(_, (since, _))| now.saturating_sub(*since) >= ENDING_GRACE_MS)
            .map(|(c, _)| *c)
            .collect();
        for crew in late {
            self.turn_ended(crew);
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
            if self
                .capped
                .get(&task)
                .is_some_and(|until| now_ms() < *until)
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
        let prev = self.panes.get(&(name.clone(), BUILD.into())).cloned();
        let same = prev
            .as_ref()
            .filter(|p| p.harness == rung.harness_name())
            .map(|p| p.session.clone());
        let session = same.clone().unwrap_or_else(new_session);
        let resume_session =
            resume && same.is_some() && prev.as_ref().is_some_and(|p| p.pid.is_some());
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
        let h = harness(&self.cfg, &rung, &name, &self.fw_bin);
        let model = (rung.harness != HarnessKind::Stub).then_some(rung.model.as_str());
        let mut argv = self.exec_argv(&name, &session, epoch);
        argv.extend(h.launch_argv(&Launch {
            session: &session,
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
            tokens: (0, 0),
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
        calls: Option<u64>,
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
        if let Some(c) = calls {
            run.calls.insert(id, c);
        }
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
                    }
                })
                .collect();
            let json: Vec<Value> = tasks.iter().map(task_json).collect();
            self.store.put_pack(&name, &json!(json)).or_die();
            self.run_mut().packs.insert(name.clone(), tasks);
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
