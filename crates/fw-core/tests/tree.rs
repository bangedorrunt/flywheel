//! Random runs of the committer against a second, independent account of
//! main (ported from rev 6's prototype tests). The world performs effects;
//! crews, results, crashes, restarts, duplicated calls and replaced sessions
//! interleave in any order; the tree breaks and is retried; a landed crew's
//! task check reopens it. After every step the seven rules hold, and the
//! test re-judges every answer against main itself.

use fw_core::pack::{Pack, pack};
use fw_core::tree::{
    self, Answer, At, Edit, Effect, Event, Gate, Id, Miss, RETURNS, Record, State, rules,
};
use fw_core::weave::TaskSpec;
use proptest::prelude::*;
use std::collections::{BTreeMap, BTreeSet};

const CREWS: u32 = 4;
const PLACES: u8 = 5;

/// A place's text is a number. Text 0 is the start. A text is broken by
/// itself when it ends in 9; two places clash (a red test) when their texts
/// end in 7 and 8 (a changed signature and a call of the old one).
type Code = BTreeMap<u8, u16>;

fn edit(place: u8, old: u16, new: u16) -> Edit {
    Edit {
        path: place.to_string(),
        old: old.to_string(),
        new: new.to_string(),
    }
}

fn parts(e: &Edit) -> (u8, u16, u16) {
    (
        e.path.parse().unwrap(),
        e.old.parse().unwrap(),
        e.new.parse().unwrap(),
    )
}

fn broken(code: &Code) -> Option<&'static str> {
    let has = |d| code.values().any(|t| t % 10 == d);
    if has(9) {
        Some("broken text")
    } else if has(7) && has(8) {
        Some("clash")
    } else {
        None
    }
}

/// Apply what fits; give back what does not.
fn put(code: &mut Code, edits: &[Edit]) -> Vec<Edit> {
    let mut lost = Vec::new();
    for e in edits {
        let (place, old, new) = parts(e);
        if code.get(&place).copied().unwrap_or(0) == old {
            code.insert(place, new);
        } else {
            lost.push(e.clone());
        }
    }
    lost
}

#[derive(Default)]
struct World {
    main: Code,
    head: Option<u64>,
    built: Code,
    wrote: BTreeMap<u8, Id>,
    on: Vec<Id>,
    flaky: u32,
    names_nobody: bool,
    /// Which ids made main, in order.
    landed: Vec<Id>,
    /// Trees a gate (or a rerun) passed.
    passed: BTreeSet<String>,
    gates: u32,
}

impl World {
    fn perform(&mut self, e: &Effect) -> Event {
        match e {
            Effect::Compose { job, programs, .. } => {
                self.built = self.main.clone();
                self.wrote.clear();
                self.on.clear();
                let (mut alone, mut clashed) = (Vec::new(), Vec::new());
                for (id, edits) in programs {
                    let lost = put(&mut self.main.clone(), edits);
                    if !lost.is_empty() {
                        alone.push(Miss {
                            id: *id,
                            why: "does not fit".into(),
                            lost,
                        });
                        continue;
                    }
                    let mut next = self.built.clone();
                    if !put(&mut next, edits).is_empty() {
                        clashed.push(*id);
                        continue;
                    }
                    self.built = next;
                    self.on.push(*id);
                    for e in edits {
                        self.wrote.insert(parts(e).0, *id);
                    }
                }
                Event::Composed {
                    job: *job,
                    alone,
                    clashed,
                }
            }
            Effect::Gate { job, .. } => {
                self.gates += 1;
                let gate = match broken(&self.built) {
                    None if self.flaky > 0 => {
                        self.flaky -= 1;
                        Gate::Red {
                            why: "flaky".into(),
                            tests: vec!["flaky".into()],
                        }
                    }
                    None => {
                        self.passed.insert(format!("{:?}", self.built));
                        Gate::Green
                    }
                    Some("clash") => Gate::Red {
                        why: "clash".into(),
                        tests: vec!["clash".into()],
                    },
                    Some(why) => Gate::Red {
                        why: why.into(),
                        tests: vec![],
                    },
                };
                Event::Gated { job: *job, gate }
            }
            Effect::Rerun { job, .. } => {
                let pass = broken(&self.built).is_none();
                if pass {
                    self.passed.insert(format!("{:?}", self.built));
                }
                Event::Rerun { job: *job, pass }
            }
            Effect::Blame { job, why, .. } => {
                let bad = |t: u16| {
                    if why == "clash" {
                        t % 10 == 8
                    } else {
                        t % 10 == 9
                    }
                };
                let suspects: BTreeSet<Id> = self
                    .built
                    .iter()
                    .filter(|(_, t)| bad(**t))
                    .filter_map(|(p, _)| self.wrote.get(p).copied())
                    .collect();
                let suspects = if self.names_nobody {
                    vec![]
                } else {
                    suspects.into_iter().collect()
                };
                Event::Blamed {
                    job: *job,
                    suspects,
                }
            }
            Effect::Advance { job, group, from } => {
                if self.head == *from {
                    assert!(
                        self.passed.contains(&format!("{:?}", self.built)),
                        "main moved to a tree no gate passed"
                    );
                    self.main = self.built.clone();
                    self.head = Some(*group);
                    self.landed.extend(&self.on);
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

#[derive(Debug, Clone)]
enum Do {
    /// A crew that is working sends edits: (place, last digit of the text).
    Send {
        crew: u32,
        edits: Vec<(u8, u16)>,
        stale: bool,
    },
    /// The same call again.
    Again {
        crew: u32,
    },
    /// A session that was replaced sends once more.
    Ghost {
        crew: u32,
    },
    Launch {
        crew: u32,
    },
    /// The world does the pending job. `dies`: 0 the process dies before it,
    /// 1 after it and before its result is logged.
    Work {
        dies: Option<u8>,
    },
    /// The world does the pending job, but the machine fails it: its result
    /// is lost and the tree reports it broken.
    Break,
    /// `fw retry` after the tree broke.
    Retry,
    /// A landed crew's task check left tasks open.
    Reopen {
        crew: u32,
        progress: bool,
    },
    /// The last result is logged again.
    Echo,
    Restart,
}

fn action() -> impl Strategy<Value = Do> {
    let c = 0..CREWS;
    let c2 = 0..CREWS;
    prop_oneof![
        6 => (c.clone(), prop::collection::vec((0..PLACES, 1..10u16), 1..3), prop::bool::weighted(0.15))
            .prop_map(|(crew, edits, stale)| Do::Send { crew, edits, stale }),
        2 => c.clone().prop_map(|crew| Do::Again { crew }),
        1 => c.clone().prop_map(|crew| Do::Ghost { crew }),
        2 => c.prop_map(|crew| Do::Launch { crew }),
        12 => prop::option::weighted(0.08, 0..2u8).prop_map(|dies| Do::Work { dies }),
        1 => Just(Do::Break),
        1 => Just(Do::Retry),
        2 => (c2, prop::bool::weighted(0.6)).prop_map(|(crew, progress)| Do::Reopen { crew, progress }),
        1 => Just(Do::Echo),
        1 => Just(Do::Restart),
    ]
}

#[derive(Clone, Default)]
struct Mine {
    epoch: u64,
    seq: u64,
    /// The program as the crew believes it stands.
    program: Vec<Edit>,
    out: Option<Id>,
    done: bool,
    stuck: bool,
}

struct Run {
    s: State,
    log: Vec<Record>,
    job: Option<Effect>,
    last: Option<Event>,
    w: World,
    crews: BTreeMap<u32, Mine>,
    /// Every program as it stood when sent, by id.
    sent: BTreeMap<Id, Vec<Edit>>,
    withdrawn: BTreeSet<Id>,
    text: u16,
    returned: usize,
    recovered: usize,
    stuck: usize,
    broke: usize,
    reopened: usize,
    /// Launches asked for and not done yet.
    launches: BTreeSet<u32>,
    replies: Vec<(Id, Answer)>,
}

impl Run {
    fn new(names_nobody: bool, flaky: u32) -> Self {
        let mut r = Run {
            s: State::default(),
            log: Vec::new(),
            job: None,
            last: None,
            w: World {
                names_nobody,
                flaky,
                ..World::default()
            },
            crews: BTreeMap::new(),
            sent: BTreeMap::new(),
            withdrawn: BTreeSet::new(),
            text: 0,
            returned: 0,
            recovered: 0,
            stuck: 0,
            broke: 0,
            reopened: 0,
            launches: BTreeSet::new(),
            replies: Vec::new(),
        };
        r.write(Event::Opened);
        for k in 0..CREWS {
            r.write(Event::Launch { crew: k });
        }
        r
    }

    /// Log one event from this process, fold it, check every rule, and
    /// hand its effects to the crews and the world.
    fn write(&mut self, event: Event) {
        let rec = Record {
            by: if event == Event::Opened {
                self.s.process + 1
            } else {
                self.s.process
            },
            event,
        };
        let before = self.s.clone();
        let (after, fx) = tree::step(before.clone(), &rec);
        rules::check(&before, &rec, &after, &fx).unwrap();
        self.log.push(rec);
        self.s = after;
        for e in fx {
            self.effect(e);
        }
        self.judge();
    }

    fn effect(&mut self, e: Effect) {
        match e {
            Effect::Launch { crew, epoch } => {
                assert!(
                    !self.crews.get(&crew).is_some_and(|m| m.done),
                    "a crew whose work is on main was started again"
                );
                if let Some(id) = self.crews.get(&crew).and_then(|m| m.out) {
                    self.withdrawn.insert(id);
                }
                self.crews.insert(
                    crew,
                    Mine {
                        epoch,
                        ..Mine::default()
                    },
                );
                self.launches.remove(&crew);
            }
            Effect::Tell { id, answer } => self.tell(id, answer),
            Effect::Stuck { crew } => {
                self.crews.get_mut(&crew).unwrap().stuck = true;
                self.stuck += 1;
            }
            Effect::Fenced => panic!("the only process was fenced"),
            Effect::Broken { .. } => self.broke += 1,
            // A new job replaces one a stopped round left behind.
            job => self.job = Some(job),
        }
    }

    /// Hear an answer and judge it against main as it is.
    fn tell(&mut self, id: Id, answer: Answer) {
        let Some(m) = self.crews.get(&id.crew).cloned() else {
            return;
        };
        if m.out != Some(id) {
            self.replies.push((id, answer));
            return;
        }
        let on_main = self.w.landed.contains(&id);
        match answer {
            Answer::Waiting => assert!(!on_main),
            Answer::Landed => {
                assert!(on_main, "told landed, but main lacks it");
                let me = self.crews.get_mut(&id.crew).unwrap();
                (me.out, me.done) = (None, true);
            }
            Answer::Back(why) => {
                assert!(!on_main, "sent back though it landed");
                let mut code = self.w.main.clone();
                let lost = put(&mut code, &m.program);
                if why == "does not fit" {
                    assert!(!lost.is_empty(), "sent back, but every edit fits");
                } else {
                    assert!(lost.is_empty(), "red, but it does not even fit");
                    assert_eq!(
                        broken(&code),
                        Some(why.as_str()),
                        "sent back for a red that is not its own"
                    );
                }
                let me = self.crews.get_mut(&id.crew).unwrap();
                me.out = None;
                me.program.retain(|e| !lost.contains(e));
                self.returned += 1;
            }
            Answer::Withdrawn => assert!(!on_main, "withdrawn but on main"),
            other => panic!("{id:?} answered {other:?}"),
        }
    }

    fn judge(&self) {
        assert!(broken(&self.w.main).is_none(), "main is red");
        let ids: BTreeSet<_> = self.w.landed.iter().collect();
        assert_eq!(ids.len(), self.w.landed.len(), "a program landed twice");
        assert!(
            self.w.landed.iter().all(|i| !self.withdrawn.contains(i)),
            "a withdrawn program landed"
        );
        let mut code = Code::new();
        for id in &self.w.landed {
            assert!(put(&mut code, &self.sent[id]).is_empty());
        }
        assert_eq!(code, self.w.main, "main holds something nobody sent");
    }

    /// The process dies: a new one replays the log and takes over.
    fn restart(&mut self) {
        let mut s = State::default();
        for r in &self.log {
            s = tree::step(s, r).0;
        }
        assert_eq!(s, self.s, "the log does not replay to the state");
        self.job = None;
        self.recovered += 1;
        self.write(Event::Opened);
    }

    /// A send that is not the crew's new program: its one reply.
    fn send(&mut self, id: Id, edits: Vec<Edit>) -> Answer {
        self.replies.clear();
        self.write(Event::Send { id, edits });
        assert_eq!(self.replies.len(), 1);
        self.replies.pop().unwrap().1
    }

    fn act(&mut self, d: Do) {
        match d {
            Do::Send { crew, edits, stale } => {
                let m = self.crews[&crew].clone();
                let id = Id {
                    crew,
                    epoch: m.epoch,
                    seq: m.seq,
                };
                let free = m.out.is_none() && !m.done && !m.stuck;
                let mut at = self.w.main.clone();
                put(&mut at, &m.program);
                let new: Vec<Edit> = edits
                    .into_iter()
                    .map(|(place, digit)| {
                        self.text += 1;
                        let old = at.get(&place).copied().unwrap_or(0) + u16::from(stale) * 10_000;
                        let new = self.text * 10 + digit;
                        if !stale {
                            at.insert(place, new);
                        }
                        edit(place, old, new)
                    })
                    .collect();
                if !free {
                    let a = self.send(
                        Id {
                            seq: m.seq + 1,
                            ..id
                        },
                        new,
                    );
                    assert!(
                        matches!(a, Answer::Refused | Answer::Landed),
                        "a busy crew's program was taken: {a:?}"
                    );
                    return;
                }
                self.crews
                    .get_mut(&crew)
                    .unwrap()
                    .program
                    .extend(new.clone());
                let me = self.crews.get_mut(&crew).unwrap();
                me.seq += 1;
                self.sent.insert(id, me.program.clone());
                self.replies.clear();
                me.out = Some(id);
                self.write(Event::Send { id, edits: new });
            }
            Do::Again { crew } => {
                let m = self.crews[&crew].clone();
                if let Some(id) = m.out {
                    let n = self.s.waiting();
                    self.replies.clear();
                    self.crews.get_mut(&crew).unwrap().out = None;
                    self.write(Event::Send { id, edits: vec![] });
                    self.crews.get_mut(&crew).unwrap().out = Some(id);
                    assert_eq!(self.replies.pop().map(|r| r.1), Some(Answer::Waiting));
                    assert_eq!(n, self.s.waiting(), "a repeated call is a second program");
                } else if m.seq > 0 {
                    let id = Id {
                        crew,
                        epoch: m.epoch,
                        seq: m.seq - 1,
                    };
                    let a = self.send(id, vec![]);
                    assert!(
                        matches!(a, Answer::Landed | Answer::Back(_)),
                        "a repeated call lost its answer: {a:?}"
                    );
                }
            }
            Do::Ghost { crew } => {
                let m = self.crews[&crew].clone();
                if m.epoch > 1 {
                    let id = Id {
                        crew,
                        epoch: m.epoch - 1,
                        seq: 99,
                    };
                    assert_eq!(self.send(id, vec![edit(0, 0, 1)]), Answer::Replaced);
                }
            }
            Do::Launch { crew } => {
                if !self.crews[&crew].done {
                    self.launches.insert(crew);
                }
                self.write(Event::Launch { crew });
            }
            Do::Restart => self.restart(),
            Do::Break => {
                let Some(job) = self.job.take() else { return };
                let Some(n) = job_of(&job) else { return };
                // The work may have been done (main moved) before it failed.
                self.w.perform(&job);
                self.write(Event::Broken {
                    job: n,
                    why: "No space left on device".into(),
                });
            }
            Do::Retry => self.write(Event::Retry),
            Do::Reopen { crew, progress } => {
                if self.s.at(crew) != Some(tree::At::Landed) {
                    return;
                }
                let me = self.crews.get_mut(&crew).unwrap();
                assert!(me.done && me.out.is_none());
                (me.done, me.program) = (false, Vec::new());
                self.reopened += 1;
                self.write(Event::Reopen { crew, progress });
                // A launch asked for while it was landed was held by the
                // conductor (the committer drops it): it goes now.
                if self.launches.contains(&crew) {
                    self.write(Event::Launch { crew });
                }
            }
            Do::Echo => {
                let (job, before) = (self.job.clone(), self.s.clone());
                if let Some(e) = self.last.clone() {
                    self.write(e);
                    assert_eq!(
                        (&self.job, &self.s.stage),
                        (&job, &before.stage),
                        "a result counted twice"
                    );
                }
            }
            Do::Work { dies } => {
                let Some(job) = self.job.take() else { return };
                if dies == Some(0) {
                    return self.restart();
                }
                let result = self.w.perform(&job);
                if dies == Some(1) {
                    return self.restart();
                }
                self.last = Some(result.clone());
                self.write(result);
            }
        }
    }
}

/// The job number of a job effect.
fn job_of(e: &Effect) -> Option<u64> {
    match e {
        Effect::Compose { job, .. }
        | Effect::Gate { job, .. }
        | Effect::Rerun { job, .. }
        | Effect::Blame { job, .. }
        | Effect::Advance { job, .. }
        | Effect::Probe { job } => Some(*job),
        _ => None,
    }
}

/// Run the pending jobs undisturbed, retrying a broken tree.
fn settle(r: &mut Run) {
    let mut n = 0;
    loop {
        if r.s.held.is_some() {
            r.act(Do::Retry);
        }
        if r.job.is_none() {
            return;
        }
        r.act(Do::Work { dies: None });
        n += 1;
        assert!(n < 200, "programs wait for ever");
    }
}

fn runs(names_nobody: bool, flaky: u32, steps: Vec<Do>) -> Run {
    let mut r = Run::new(names_nobody, flaky);
    for d in steps {
        r.act(d);
    }
    // Everything sent is answered once rounds run undisturbed.
    settle(&mut r);
    assert!(rules::all_answered(&r.s), "a program was never answered");
    assert!(
        r.crews.values().all(|m| m.out.is_none()),
        "a crew was never answered"
    );
    assert!(
        r.launches.iter().all(|c| r.crews[c].done),
        "a launch was lost"
    );
    r.restart();
    r
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(cases(50_000)))]
    #[test]
    fn every_answer_is_true_and_main_is_always_green(
        nobody in any::<bool>(),
        flaky in 0..3u32,
        steps in prop::collection::vec(action(), 1..60),
    ) {
        runs(nobody, flaky, steps);
    }
}

/// Fewer cases in a debug build: the release run is the real one.
fn cases(release: u32) -> u32 {
    if cfg!(debug_assertions) {
        release / 20
    } else {
        release
    }
}

/// The random runs reach the cases the rules are about.
#[test]
fn coverage() {
    use proptest::strategy::ValueTree;
    let mut runner = proptest::test_runner::TestRunner::deterministic();
    let strat = (
        any::<bool>(),
        0..3u32,
        prop::collection::vec(action(), 1..60),
    );
    let (mut landed, mut returned, mut recovered, mut stuck, mut shared, mut flaky) =
        (0, 0, 0, 0, 0, 0);
    let (mut broke, mut reopened, mut again) = (0, 0, 0);
    let n = cases(2000);
    for _ in 0..n {
        let (nobody, f, steps) = strat.new_tree(&mut runner).unwrap().current();
        let r = runs(nobody, f, steps);
        landed += r.w.landed.len();
        returned += r.returned;
        recovered += r.recovered;
        stuck += r.stuck;
        shared += usize::from(r.w.landed.len() > r.w.passed.len());
        flaky += usize::from(f > r.w.flaky);
        broke += r.broke;
        reopened += r.reopened;
        let crews: BTreeSet<_> = r.w.landed.iter().map(|i| i.crew).collect();
        again += usize::from(crews.len() < r.w.landed.len());
    }
    println!(
        "landed {landed} returned {returned} recovered {recovered} stuck {stuck} shared gates {shared} flaky {flaky} broke {broke} reopened {reopened} landed again {again}"
    );
    let k = n as usize;
    assert!(
        landed > k / 2
            && returned > k / 2
            && recovered > k / 4
            && stuck > k / 100
            && shared > k / 20
            && flaky > k / 10
            && broke > k / 10
            && reopened > k / 10
            && again > k / 50
    );
}

fn three_sends(r: &mut Run, digits: [u16; 3]) {
    for (crew, digit) in (0..3).zip(digits) {
        r.act(Do::Send {
            crew,
            edits: vec![(crew as u8, digit)],
            stale: false,
        });
    }
}

/// Three crews, one gate; a broken one does not hold the others up.
#[test]
fn one_gate_lands_a_group_and_a_bad_program_goes_back_alone() {
    let mut r = Run::new(false, 0);
    // Crew 0's send starts a round of one; 1 and 2 wait behind it.
    three_sends(&mut r, [1, 9, 2]);
    settle(&mut r);
    assert_eq!(
        r.w.landed.iter().map(|i| i.crew).collect::<Vec<_>>(),
        [0, 2]
    );
    assert_eq!(r.returned, 1);
    assert_eq!(r.s.at(1), Some(At::Working));
    assert_eq!(
        r.w.gates, 4,
        "0 alone; 1 and 2 red together, 2 green, 1 red alone"
    );
}

/// A red test that passes alone is flaky: the group lands.
#[test]
fn a_flaky_red_is_rerun_before_anyone_is_blamed() {
    let mut r = Run::new(false, 1);
    r.act(Do::Send {
        crew: 0,
        edits: vec![(0, 1)],
        stale: false,
    });
    settle(&mut r);
    assert_eq!(r.w.landed.len(), 1);
    assert_eq!(r.returned, 0);
}

/// A red that names nobody: the later half leaves, the first is gated again.
#[test]
fn a_red_that_names_nobody_halves_the_group() {
    let mut r = Run::new(true, 0);
    r.act(Do::Send {
        crew: 3,
        edits: vec![(3, 1)],
        stale: false,
    });
    three_sends(&mut r, [1, 2, 9]);
    settle(&mut r);
    assert_eq!(
        r.w.landed.iter().map(|i| i.crew).collect::<BTreeSet<_>>(),
        BTreeSet::from([0, 1, 3])
    );
    assert_eq!(r.returned, 1);
}

/// Three reds: the crew is stuck for the captain, and sends nothing more.
#[test]
fn three_reds_make_a_crew_stuck() {
    let mut r = Run::new(false, 0);
    for _ in 0..RETURNS {
        r.act(Do::Send {
            crew: 0,
            edits: vec![(0, 9)],
            stale: false,
        });
        settle(&mut r);
    }
    assert_eq!((r.s.at(0), r.stuck), (Some(At::Stuck), 1));
    let id = Id {
        crew: 0,
        epoch: 1,
        seq: 9,
    };
    assert_eq!(r.send(id, vec![edit(1, 0, 11)]), Answer::Refused);
    r.act(Do::Launch { crew: 0 });
    assert_eq!(r.s.at(0), Some(At::Working));
}

/// Main moved, then the process died before the log said so: the next
/// process asks main and lands the group without gating it again.
#[test]
fn a_crash_after_main_moved_lands_without_a_second_gate() {
    let mut r = Run::new(false, 0);
    r.act(Do::Send {
        crew: 0,
        edits: vec![(0, 1)],
        stale: false,
    });
    r.act(Do::Work { dies: None }); // compose
    r.act(Do::Work { dies: None }); // gate
    r.act(Do::Work { dies: Some(1) }); // advance, then death
    assert!(matches!(r.job, Some(Effect::Probe { .. })));
    settle(&mut r);
    assert_eq!((r.w.landed.len(), r.w.gates), (1, 1));
    assert_eq!(
        r.s.answer(&Id {
            crew: 0,
            epoch: 1,
            seq: 0
        }),
        Some(&Answer::Landed)
    );
}

/// A session replaced while its program is on the tree: the round stops, the
/// program is withdrawn, and the others are gated without it.
#[test]
fn a_replaced_session_is_withdrawn_mid_round() {
    let mut r = Run::new(false, 0);
    r.act(Do::Send {
        crew: 0,
        edits: vec![(0, 1)],
        stale: false,
    });
    r.act(Do::Work { dies: None }); // compose: 0 is on the tree
    r.act(Do::Send {
        crew: 1,
        edits: vec![(1, 1)],
        stale: false,
    });
    r.act(Do::Launch { crew: 0 });
    settle(&mut r);
    assert_eq!(
        r.w.landed,
        [Id {
            crew: 1,
            epoch: 1,
            seq: 0
        }]
    );
    assert_eq!(
        r.s.answer(&Id {
            crew: 0,
            epoch: 1,
            seq: 0
        }),
        Some(&Answer::Withdrawn)
    );
}

/// Replay `log` from scratch as process `me` would see it.
fn fold(log: &[Record]) -> State {
    log.iter().fold(State::default(), |s, r| tree::step(s, r).0)
}

/// Two conductors on one log: the older one can write nothing more.
#[test]
fn an_older_conductor_is_fenced() {
    let mut log: Vec<Record> = Vec::new();
    let write = |log: &mut Vec<Record>, by: u64, event: Event| {
        let (_, fx) = tree::step(
            fold(log),
            &Record {
                by,
                event: event.clone(),
            },
        );
        log.push(Record { by, event });
        fx
    };
    write(&mut log, 1, Event::Opened);
    write(&mut log, 1, Event::Launch { crew: 0 });
    let old = fold(&log);
    assert_eq!(write(&mut log, 2, Event::Opened), vec![]);
    let id = Id {
        crew: 0,
        epoch: 1,
        seq: 0,
    };
    let send = Event::Send {
        id,
        edits: vec![edit(0, 0, 11)],
    };
    assert_eq!(
        write(&mut log, old.process, send.clone()),
        vec![Effect::Fenced]
    );
    assert_eq!(write(&mut log, 1, Event::Opened), vec![Effect::Fenced]);
    // Two processes that took the same number: the second is refused.
    assert_eq!(write(&mut log, 2, Event::Opened), vec![Effect::Fenced]);
    let fx = write(&mut log, 2, send);
    assert!(matches!(
        fx.as_slice(),
        [
            Effect::Tell {
                answer: Answer::Waiting,
                ..
            },
            Effect::Compose { .. }
        ]
    ));
    assert_eq!(fold(&log).process, 2);
}

/// Records serialize: the store logs them as JSON and reads them back.
#[test]
fn records_round_trip_through_json() {
    let r = Record {
        by: 3,
        event: Event::Composed {
            job: 4,
            alone: vec![],
            clashed: vec![Id {
                crew: 1,
                epoch: 2,
                seq: 3,
            }],
        },
    };
    let back: Record = serde_json::from_str(&serde_json::to_string(&r).unwrap()).unwrap();
    assert_eq!(back, r);
}

fn spec(id: usize, size: u32, files: &BTreeSet<u8>, after: &[usize]) -> TaskSpec {
    TaskSpec {
        id: format!("t{id}"),
        size: Some(size),
        paths: files.iter().map(|f| format!("f{f}")).collect(),
        after: after.iter().map(|a| format!("t{a}")).collect(),
        gives: vec!["ignored".into()],
        ..TaskSpec::default()
    }
}

fn lines(plan: &[TaskSpec], p: &Pack) -> u32 {
    p.tasks
        .iter()
        .map(|t| fw_core::pack::size(plan.iter().find(|s| s.id == *t).unwrap()))
        .sum()
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(cases(5000)))]
    #[test]
    fn packs_hold_every_ready_task_once_within_the_limit(
        sizes in prop::collection::vec((1..600u32, prop::collection::btree_set(0..6u8, 1..4)), 1..12),
        limit in 200..500u32,
    ) {
        let plan: Vec<TaskSpec> = sizes.iter().enumerate().map(|(i, (size, files))| spec(i, *size, files, &[])).collect();
        let packs = pack(&plan, &BTreeSet::new(), limit);
        let mut all: Vec<&String> = packs.iter().flat_map(|p| &p.tasks).collect();
        all.sort_unstable();
        let mut want: Vec<&String> = plan.iter().map(|t| &t.id).collect();
        want.sort_unstable();
        prop_assert_eq!(all, want);
        for p in &packs {
            prop_assert_eq!(p.lines, lines(&plan, p));
            prop_assert!(p.lines <= limit || p.tasks.len() == 1);
        }
        // No two packs could be one.
        for (i, a) in packs.iter().enumerate() {
            for b in &packs[i + 1..] {
                prop_assert!(a.lines + b.lines > limit);
            }
        }
    }
}

/// Small work gets one crew; a chain follows its first task; tasks that
/// share files go together; done and blocked tasks stay out.
#[test]
fn small_work_is_one_session_and_chains_follow() {
    let f = |v: &[u8]| v.iter().copied().collect::<BTreeSet<u8>>();
    let plan = [
        spec(0, 100, &f(&[0]), &[]),
        spec(1, 100, &f(&[1]), &[0]),
        spec(2, 100, &f(&[2]), &[]),
    ];
    let packs = pack(&plan, &BTreeSet::new(), 450);
    assert_eq!(packs.len(), 1);
    assert_eq!(packs[0].tasks, ["t0", "t2", "t1"]);
    let plan = [
        spec(0, 300, &f(&[0]), &[]),
        spec(1, 300, &f(&[1]), &[]),
        spec(2, 100, &f(&[1]), &[]),
        spec(3, 100, &f(&[9]), &[4]),
    ];
    let packs = pack(&plan, &BTreeSet::from(["t0".to_string()]), 450);
    assert_eq!(
        packs.iter().map(|p| p.tasks.clone()).collect::<Vec<_>>(),
        [vec!["t1".to_string(), "t2".to_string()]]
    );
}

/// The tree breaks mid-round (a full disk at the gate): nobody is charged,
/// the group waits whole and nothing composes until `fw retry`, which runs
/// it again and lands it.
#[test]
fn a_broken_tree_charges_no_one_and_waits_for_a_retry() {
    let mut r = Run::new(false, 0);
    r.act(Do::Send {
        crew: 0,
        edits: vec![(0, 1)],
        stale: false,
    });
    r.act(Do::Work { dies: None }); // compose
    r.act(Do::Break); // the gate
    assert_eq!((r.broke, r.returned, r.s.at(0)), (1, 0, Some(At::Sent)));
    assert!(r.job.is_none(), "a broken tree composes nothing");
    r.act(Do::Send {
        crew: 1,
        edits: vec![(1, 1)],
        stale: false,
    });
    assert!(r.job.is_none(), "nor a program sent while it is broken");
    r.act(Do::Retry);
    settle(&mut r);
    assert_eq!(r.w.landed.len(), 2);
    assert_eq!(r.returned, 0);
}

/// The tree breaks while main moves: after the retry a probe finds the
/// landing, and the group lands once.
#[test]
fn a_tree_broken_at_the_advance_probes_after_the_retry() {
    let mut r = Run::new(false, 0);
    r.act(Do::Send {
        crew: 0,
        edits: vec![(0, 1)],
        stale: false,
    });
    r.act(Do::Work { dies: None }); // compose
    r.act(Do::Work { dies: None }); // gate
    r.act(Do::Break); // advance: main moved, the result was lost
    assert!(r.job.is_none());
    r.act(Do::Retry);
    assert!(matches!(r.job, Some(Effect::Probe { .. })));
    settle(&mut r);
    assert_eq!((r.w.landed.len(), r.w.gates), (1, 1));
    assert_eq!(r.s.at(0), Some(At::Landed));
}

/// A landed crew whose tasks are still open is reopened: it sends and lands
/// a second program from main; checks that find nothing newly done count as
/// red answers, and the third makes it stuck.
#[test]
fn a_reopened_crew_lands_again_and_three_idle_checks_make_it_stuck() {
    let mut r = Run::new(false, 0);
    for n in 1..=2 {
        r.act(Do::Send {
            crew: 0,
            edits: vec![(n, 1)],
            stale: false,
        });
        settle(&mut r);
        assert_eq!(r.s.at(0), Some(At::Landed));
        assert!(r.s.crews[&0].program.is_empty(), "its program is main's");
        r.act(Do::Reopen {
            crew: 0,
            progress: true,
        });
        assert_eq!(r.s.at(0), Some(At::Working));
    }
    assert_eq!(r.w.landed.len(), 2);
    for n in 0..RETURNS {
        r.act(Do::Send {
            crew: 0,
            edits: vec![(3 + n, 1)],
            stale: false,
        });
        settle(&mut r);
        r.act(Do::Reopen {
            crew: 0,
            progress: false,
        });
    }
    assert_eq!((r.s.at(0), r.stuck), (Some(At::Stuck), 1));
    assert_eq!(r.s.crews[&0].returns, RETURNS);
}
