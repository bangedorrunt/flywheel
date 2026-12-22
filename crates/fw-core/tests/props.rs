//! The runtime as a test double: it performs the reducer's effects, answers
//! later (or twice, or never, across restarts), and checks every rule after
//! every event through `invariants::Ledger`. A kind world then answers
//! everything, and every task must end merged into main or blocked.

use fw_core::conductor::{NEED_RUNG_MS, STALL_MS};
use fw_core::invariants::Ledger;
use fw_core::*;
use proptest::prelude::*;
use std::collections::{BTreeMap, BTreeSet};

/// Up to 6 tasks over 4 contracts and 4 path groups. `disjoint` gives every
/// task its own path group, so the merge queue fills.
fn plans(disjoint: bool) -> impl Strategy<Value = Vec<TaskSpec>> {
    (1usize..7).prop_flat_map(move |n| {
        prop::collection::vec(
            (
                prop::collection::vec(0u8..4, 0..2),
                prop::collection::vec(0u8..4, 0..3),
                prop::collection::vec(0usize..6, 0..2),
                1u8..4,
                0u8..3,
                0u8..16,
            ),
            n,
        )
        .prop_map(move |raw| {
            let mut owner: BTreeMap<u8, usize> = BTreeMap::new();
            raw.into_iter()
                .enumerate()
                .map(|(i, (gives, needs, after, budget, review, paths))| {
                    let gives: BTreeSet<u8> = gives
                        .into_iter()
                        .filter(|c| *owner.entry(*c).or_insert(i) == i)
                        .collect();
                    let needs: BTreeSet<u8> = needs
                        .into_iter()
                        .filter(|c| owner.get(c).is_some_and(|o| *o < i))
                        .collect();
                    let after: BTreeSet<usize> = after.into_iter().filter(|a| *a < i).collect();
                    spec(
                        i,
                        gives.iter().map(|c| format!("c{c}")).collect(),
                        needs.iter().map(|c| format!("c{c}")).collect(),
                        after.iter().map(|a| format!("t{a}")).collect(),
                        budget,
                        review,
                        if disjoint {
                            BTreeSet::from([format!("p{i}")])
                        } else {
                            groups(paths)
                        },
                    )
                })
                .collect()
        })
    })
}

fn groups(bits: u8) -> BTreeSet<String> {
    (0..4)
        .filter(|b| bits & (1 << b) != 0)
        .map(|b| format!("p{b}"))
        .collect()
}

fn spec(
    i: usize,
    gives: Vec<String>,
    needs: Vec<String>,
    after: Vec<String>,
    budget: u8,
    review: u8,
    paths: BTreeSet<String>,
) -> TaskSpec {
    TaskSpec {
        id: format!("t{i}"),
        gives,
        needs,
        after,
        touches: vec!["src/**".into()],
        paths,
        verify: Some("cargo test".into()),
        review: [Review::Risky, Review::Always, Review::Never][usize::from(review % 3)],
        budget,
        ..TaskSpec::default()
    }
}

#[derive(Default)]
struct Count {
    merges: usize,
    held: usize,
    peer_needs: usize,
    you_needs: usize,
    reopens: usize,
    escalations: usize,
    amendments: usize,
    amended: usize,
    amends_refused: usize,
    rollbacks: usize,
    uncharged: usize,
    blocked: usize,
    deferred_ends: usize,
}

struct World {
    s: State,
    l: Ledger,
    exits: Vec<TaskId>,
    gates: Vec<(TaskId, Head, Head)>,
    gates_done: Vec<(TaskId, Head, Head, bool)>,
    batches: Vec<(usize, Head)>,
    batches_done: Vec<(usize, Head, bool, Option<usize>)>,
    reviews: Vec<(TaskId, Head)>,
    reviews_done: Vec<(TaskId, Head, bool, MsgId)>,
    head: Head,
    msg: MsgId,
    /// (message, addressee) of every send to a known task.
    sent: BTreeSet<(MsgId, TaskId)>,
    now: u64,
    c: Count,
}

impl World {
    fn new(slots: u8, spare: u8, top: u8, plan: Vec<TaskSpec>) -> Self {
        let mut w = Self {
            s: State::new(slots, spare, top),
            l: Ledger::default(),
            exits: vec![],
            gates: vec![],
            gates_done: vec![],
            batches: vec![],
            batches_done: vec![],
            reviews: vec![],
            reviews_done: vec![],
            head: 0,
            msg: 0,
            sent: BTreeSet::new(),
            now: 0,
            c: Count::default(),
        };
        let fx = w.feed(Event::PlanAdded { tasks: plan });
        assert!(!fx.iter().any(|e| matches!(
            e,
            Effect::Notify {
                notice: Notice::PlanRefused(_),
                ..
            }
        )));
        w
    }

    fn feed(&mut self, ev: Event) -> Vec<Effect> {
        let before = self.s.clone();
        let (after, fx) = step(before.clone(), &ev);
        if let Err(e) = self.l.observe(&before, &ev, &after, &fx) {
            panic!("{e}\nbefore: {before:#?}\neffects: {fx:#?}\nafter: {after:#?}");
        }
        for e in &fx {
            match e {
                Effect::EndProcess { task } if !self.exits.contains(task) => self.exits.push(*task),
                Effect::RunGate { task, head, main } => self.gates.push((*task, *head, *main)),
                Effect::RunBatch { upto, generation } => self.batches.push((*upto, *generation)),
                Effect::RunReview { task, head } => self.reviews.push((*task, *head)),
                Effect::MergeFastForward { .. } => self.c.merges += 1,
                Effect::ResetNext { .. } => self.c.rollbacks += 1,
                Effect::Escalate { .. } => self.c.escalations += 1,
                Effect::Notify {
                    to: Party::Task(_), ..
                } => self.c.peer_needs += 1,
                Effect::Notify { to: Party::You, .. } => self.c.you_needs += 1,
                Effect::Notify {
                    notice: Notice::Blocked { .. },
                    ..
                } => self.c.blocked += 1,
                Effect::Notify {
                    notice: Notice::ProofFailed { .. },
                    ..
                } => self.c.uncharged += 1,
                _ => {}
            }
        }
        if let Event::TurnDone {
            task,
            head,
            returns,
        } = &ev
            && before.tasks[*task as usize].head != *head
            && after.tasks[*task as usize].head == *head
        {
            assert_eq!(
                &after.tasks[*task as usize].returns, returns,
                "typed returns not kept"
            );
        }
        if let Event::Send { to, msg, .. } = ev
            && (to as usize) < after.tasks.len()
        {
            self.sent.insert((msg, to));
        }
        self.c.held += after
            .tasks
            .iter()
            .filter(|t| t.phase == Phase::Held)
            .count();
        self.c.deferred_ends += after.tasks.iter().filter(|t| t.end_deferred).count();
        self.s = after;
        fx
    }

    fn pick<T: Copy>(v: &[T], i: u8) -> Option<T> {
        (!v.is_empty()).then(|| v[usize::from(i) % v.len()])
    }

    fn take<T: Copy>(v: &mut Vec<T>, i: u8) -> Option<T> {
        (!v.is_empty()).then(|| v.remove(usize::from(i) % v.len()))
    }

    fn exit(&mut self, t: TaskId) {
        self.exits.retain(|x| *x != t);
        self.feed(Event::ProcessExited { task: t });
    }

    fn fresh_msg(&mut self) -> MsgId {
        self.msg += 1;
        self.msg
    }

    fn answer(&mut self, need: &Need) {
        let msg = self.fresh_msg();
        self.feed(Event::Send {
            from: need.to,
            to: need.from,
            msg,
            now: false,
        });
    }

    fn act(&mut self, kind: u8, i: u8, flag: bool) {
        let n = self.s.tasks.len() as u32;
        let id = u32::from(i) % n.max(1);
        let working: Vec<TaskId> = self.l.working.iter().copied().collect();
        let contract = u32::from(i / 3) % (self.s.contracts.len() as u32).max(1);
        match kind % 22 {
            0 if n < 9 => self.amend(i, flag),
            21 => self.amend_task(i, flag),
            1 => {
                if let Some(t) = Self::pick(&self.exits, i) {
                    self.exit(t);
                }
            }
            2 => {
                if let Some((task, head, main)) = Self::take(&mut self.gates, i) {
                    self.gates_done.push((task, head, main, flag));
                    self.feed(Event::GateResult {
                        task,
                        head,
                        main,
                        pass: flag,
                    });
                }
            }
            3 => {
                if let Some(task) = Self::pick(&working, i) {
                    self.head += 1;
                    let returns = flag.then(|| serde_json::json!({ "findings": i }));
                    self.feed(Event::TurnDone {
                        task,
                        head: self.head,
                        returns,
                    });
                }
            }
            4 => {
                if let Some(task) = Self::pick(&working, i) {
                    self.feed(Event::TurnEmpty { task });
                }
            }
            5 => {
                if let Some(task) = Self::pick(&working, i) {
                    self.feed(Event::Capped {
                        task,
                        reset_at: self.now + 1,
                    });
                }
            }
            6 => drop(self.feed(Event::Pause { task: id })),
            7 => drop(self.feed(Event::Resume { task: id })),
            8 => {
                if let Some((task, head, main, pass)) = Self::pick(&self.gates_done, i) {
                    self.feed(Event::GateResult {
                        task,
                        head,
                        main,
                        pass,
                    });
                }
            }
            9 => {
                if let Some((task, _, main)) = Self::take(&mut self.gates, i) {
                    self.feed(Event::RebaseConflict { task, main });
                }
            }
            10 => {
                // Gate, batch and review runs die; with `flag`, processes that
                // ended while the conductor was down lose their exit events.
                self.gates.clear();
                self.batches.clear();
                self.reviews.clear();
                let lost = if flag {
                    std::mem::take(&mut self.exits)
                } else {
                    vec![]
                };
                let running = self
                    .l
                    .live
                    .iter()
                    .copied()
                    .filter(|t| !lost.contains(t))
                    .collect();
                if i % 4 == 0 {
                    self.feed(Event::Retry { running });
                } else {
                    self.feed(Event::Restart { running });
                }
            }
            11 => {
                if let Some((upto, generation)) = Self::take(&mut self.batches, i) {
                    // Now and then a red proof that no light verify explains.
                    let culprit = (i % 5 != 0).then_some(usize::from(i / 7));
                    self.batches_done.push((upto, generation, flag, culprit));
                    self.feed(Event::BatchResult {
                        upto,
                        generation,
                        pass: flag,
                        culprit,
                    });
                }
            }
            12 => {
                if let Some((upto, generation, pass, culprit)) = Self::pick(&self.batches_done, i) {
                    self.feed(Event::BatchResult {
                        upto,
                        generation,
                        pass,
                        culprit,
                    });
                }
            }
            13 => {
                let from = [
                    Party::Captain,
                    Party::You,
                    Party::Task(u32::from(i / 5) % n.max(1)),
                ][usize::from(i % 3)];
                let msg = self.fresh_msg();
                // Now and then to a task that does not exist.
                let to = if i % 11 == 0 { n } else { id };
                self.feed(Event::Send {
                    from,
                    to,
                    msg,
                    now: flag,
                });
            }
            14 => {
                if let Some(task) = Self::pick(&working, i) {
                    let kind = if flag {
                        NeedKind::Decision(contract)
                    } else {
                        NeedKind::Help
                    };
                    let msg = self.fresh_msg();
                    self.feed(Event::Need { task, kind, msg });
                }
            }
            15 => {
                if flag
                    && let Some((task, head, approve, agenda)) = Self::pick(&self.reviews_done, i)
                {
                    self.feed(Event::ReviewResult {
                        task,
                        head,
                        approve,
                        agenda,
                    });
                } else if let Some((task, head)) = Self::take(&mut self.reviews, i) {
                    let approve = i % 3 != 0;
                    let agenda = self.fresh_msg();
                    self.reviews_done.push((task, head, approve, agenda));
                    self.feed(Event::ReviewResult {
                        task,
                        head,
                        approve,
                        agenda,
                    });
                }
            }
            16 => {
                self.head += 1;
                self.feed(Event::Frozen {
                    task: id,
                    contract,
                    head: self.head,
                });
            }
            17 => {
                let was = self.s.frozen.contains_key(&contract);
                let msg = self.fresh_msg();
                self.feed(Event::Reopen { contract, msg });
                if was && !self.s.frozen.contains_key(&contract) {
                    self.c.reopens += 1;
                }
            }
            18 => {
                self.now += u64::from(i % 12) * 60_000;
                self.feed(Event::Tick { now_ms: self.now });
            }
            19 => {
                // A crash: the pane is lost mid-turn.
                if let Some(task) = Self::pick(&working, i) {
                    self.exit(task);
                }
            }
            20 => {
                let open: Vec<Need> = self.s.needs.values().cloned().collect();
                if let Some(need) = open.get(usize::from(i) % open.len().max(1)) {
                    self.answer(need);
                }
            }
            _ => {}
        }
    }

    /// The captain adds a task mid-run; a refused addition changes nothing.
    fn amend(&mut self, i: u8, flag: bool) {
        let n = self.s.tasks.len();
        let after = if flag {
            vec![format!("t{}", usize::from(i) % n)]
        } else {
            vec![]
        };
        let needs = if i % 3 == 0 {
            vec![format!("c{}", i % 5)]
        } else {
            vec![]
        };
        let gives = if i % 4 == 0 {
            vec![format!("c{}", (i / 4) % 6)]
        } else {
            vec![]
        };
        let t = spec(n, gives, needs, after, 1 + i % 3, i % 3, groups(i / 16));
        let before = self.s.clone();
        let fx = self.feed(Event::PlanAdded { tasks: vec![t] });
        if fx.iter().any(|e| {
            matches!(
                e,
                Effect::Notify {
                    notice: Notice::PlanRefused(_),
                    ..
                }
            )
        }) {
            assert_eq!(before, self.s, "a refused addition changed the run");
        } else {
            self.c.amendments += 1;
        }
    }

    /// The captain amends a task's verify, claim or budget: a refused
    /// amendment changes nothing; an accepted one changes the spec and its
    /// note reaches the session (or returns to the captain).
    fn amend_task(&mut self, i: u8, flag: bool) {
        let n = self.s.tasks.len() as u32;
        if n == 0 {
            return;
        }
        let id = u32::from(i / 2) % n;
        let change = Amendment {
            verify: (i % 5 == 0).then(|| if flag { "cargo test -p x" } else { " " }.to_string()),
            touches: (i % 3 == 0).then(|| (vec!["src/**".to_string()], groups(i / 8))),
            budget: (i % 4 == 0).then_some(i % 5),
        };
        let refused = self.s.amend_refused(id, &change);
        let want = self.s.amended(id, &change);
        let before = self.s.clone();
        let msg = self.fresh_msg();
        let fx = self.feed(Event::Amend {
            task: id,
            change,
            from: Party::Captain,
            msg,
        });
        if refused.is_some() {
            assert_eq!(before, self.s, "a refused amendment changed the run");
            assert!(fx.iter().any(|e| matches!(
                e,
                Effect::Notify {
                    notice: Notice::PlanRefused(_),
                    ..
                }
            )));
            self.c.amends_refused += 1;
        } else {
            assert_eq!(Some(&self.s.specs[id as usize]), want.as_ref());
            self.sent.insert((msg, id));
            self.c.amended += 1;
        }
    }

    /// A kind world: everything is answered and every turn ends with `fw done`.
    fn drain(&mut self) {
        for t in 0..self.s.tasks.len() as u32 {
            self.feed(Event::Resume { task: t });
        }
        for _ in 0..2000 {
            if let Some(t) = self.exits.pop() {
                self.exit(t);
            } else if let Some((task, head, main)) = self.gates.pop() {
                self.feed(Event::GateResult {
                    task,
                    head,
                    main,
                    pass: true,
                });
            } else if let Some((upto, generation)) = self.batches.pop() {
                self.feed(Event::BatchResult {
                    upto,
                    generation,
                    pass: true,
                    culprit: None,
                });
            } else if let Some((task, head)) = self.reviews.pop() {
                let agenda = self.fresh_msg();
                self.feed(Event::ReviewResult {
                    task,
                    head,
                    approve: true,
                    agenda,
                });
            } else if let Some(need) = self.s.needs.values().next().cloned() {
                self.answer(&need);
            } else if let Some(&task) = self.l.working.iter().next() {
                self.head += 1;
                self.feed(Event::TurnDone {
                    task,
                    head: self.head,
                    returns: None,
                });
            } else if !self.s.held.is_empty() && self.s.merged.len() > self.s.green {
                // Batching held after an infrastructure failure: `fw retry`.
                let running = self.l.live.clone();
                self.feed(Event::Retry { running });
            } else {
                return;
            }
        }
    }

    fn settled(&self) -> Result<(), TestCaseError> {
        for (i, t) in self.s.tasks.iter().enumerate() {
            prop_assert!(
                t.phase.finished(),
                "task {} stuck in {:?}: {:#?}",
                i,
                t.phase,
                self.s
            );
            prop_assert!(t.inbox.is_empty());
        }
        prop_assert!(self.s.needs.is_empty());
        for p in &self.sent {
            prop_assert!(self.l.out.contains_key(p), "message {:?} was lost", p);
        }
        Ok(())
    }
}

type Script = Vec<(u8, u8, bool)>;

fn run(
    slots: u8,
    spare: u8,
    top: u8,
    plan: Vec<TaskSpec>,
    script: Script,
) -> Result<World, TestCaseError> {
    let mut w = World::new(slots, spare, top, plan);
    for (k, i, f) in script {
        w.act(k, i, f);
    }
    w.drain();
    w.settled()?;
    Ok(w)
}

fn script() -> impl Strategy<Value = Script> {
    prop::collection::vec((any::<u8>(), any::<u8>(), any::<bool>()), 0..200)
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(6000))]
    /// Broad: overlapping path claims, contracts and chains, any slot count,
    /// no spare worktree up to two.
    #[test]
    fn conductor_invariants(slots in 1u8..4, spare in 0u8..3, top in 0u8..3, plan in plans(false), script in script()) {
        run(slots, spare, top, plan, script)?;
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(20_000))]
    /// Parallel-heavy: disjoint paths and 3 slots, so the merge queue fills.
    #[test]
    fn conductor_invariants_parallel(spare in 0u8..2, top in 0u8..3, plan in plans(true), script in script()) {
        run(3, spare, top, plan, script)?;
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(5000))]
    /// Consults: one contract owner and up to four consumers. A consumer's
    /// question goes to the owner exactly when the owner can answer.
    #[test]
    fn consults_reach_the_owner(consumers in 1usize..5, slots in 2u8..5, script in script()) {
        let mut plan = vec![spec(0, vec!["c0".into()], vec![], vec![], 3, 2, BTreeSet::from(["p0".into()]))];
        for i in 1..=consumers {
            plan.push(spec(i, vec![], vec!["c0".into()], vec![], 3, 2, BTreeSet::from([format!("p{i}")])));
        }
        let mut w = World::new(slots, 1, 2, plan);
        for (k, i, f) in script {
            let asker = w.l.working.iter().copied().find(|t| *t != 0);
            if k % 4 == 0 && let Some(task) = asker {
                let owner_can = w.s.can_answer(0);
                let msg = w.fresh_msg();
                w.feed(Event::Need { task, kind: NeedKind::Decision(0), msg });
                let need = w.s.needs.values().find(|n| n.from == task).expect("raised");
                prop_assert_eq!(need.to == Party::Task(0), owner_can);
            } else {
                w.act(k, i, f);
            }
        }
        w.drain();
        w.settled()?;
    }
}

/// The generators reach every part of the reducer.
#[test]
fn coverage() {
    use proptest::strategy::ValueTree;
    use proptest::test_runner::TestRunner;
    let mut runner = TestRunner::deterministic();
    let strat = (
        1u8..4,
        0u8..3,
        0u8..3,
        prop_oneof![plans(false), plans(true)],
        script(),
    );
    let mut c = Count::default();
    for _ in 0..1500 {
        let (slots, spare, top, plan, script) = strat.new_tree(&mut runner).unwrap().current();
        let w = run(slots, spare, top, plan, script).unwrap();
        c.merges += w.c.merges;
        c.held += w.c.held;
        c.peer_needs += w.c.peer_needs;
        c.you_needs += w.c.you_needs;
        c.reopens += w.c.reopens;
        c.escalations += w.c.escalations;
        c.amendments += w.c.amendments;
        c.amended += w.c.amended;
        c.amends_refused += w.c.amends_refused;
        c.rollbacks += w.c.rollbacks;
        c.uncharged += w.c.uncharged;
        c.blocked += w.c.blocked;
        c.deferred_ends += w.c.deferred_ends;
    }
    let all = [
        ("merges", c.merges),
        ("held consumers", c.held),
        ("needs to a peer", c.peer_needs),
        ("needs to you", c.you_needs),
        ("reopens", c.reopens),
        ("escalations", c.escalations),
        ("accepted additions", c.amendments),
        ("accepted amendments", c.amended),
        ("refused amendments", c.amends_refused),
        ("rollbacks", c.rollbacks),
        ("red proofs that blame no one", c.uncharged),
        ("blocks", c.blocked),
        ("ends deferred by a pause", c.deferred_ends),
    ];
    eprintln!("{all:?}");
    for (what, n) in all {
        assert!(n > 0, "no {what} in 1500 runs");
    }
}

/// The proposal's example plan end to end: contract first, consumers start on
/// the freeze, merge after the owner; a decision need goes to the owner while
/// it builds; a cyclic addition is refused.
#[test]
fn lease_plan_runs_contract_first() {
    let mut plan = parse(include_str!("lease.weave")).unwrap();
    for t in &mut plan.tasks {
        t.paths = t.touches.iter().cloned().collect();
    }
    let mut w = World::new(3, 1, plan.top_tier(), plan.tasks.clone());
    let id = |w: &World, s: &str| w.s.task_id(s).unwrap();
    let (store, cli, caller, docs) = (
        id(&w, "store"),
        id(&w, "cli"),
        id(&w, "caller"),
        id(&w, "docs"),
    );
    // Only the contract owner can start, and it freezes first.
    assert_eq!(w.l.working.iter().copied().collect::<Vec<_>>(), [store]);
    let api = w.s.contract_id("lease_api").unwrap();
    w.feed(Event::Frozen {
        task: store,
        contract: api,
        head: 1,
    });
    assert_eq!(
        w.l.working.iter().copied().collect::<Vec<_>>(),
        [store, cli, caller]
    );
    // caller asks the owner, who still builds; caller's slot frees meanwhile.
    let fx = w.feed(Event::Need {
        task: caller,
        kind: NeedKind::Decision(api),
        msg: 100,
    });
    assert!(fx.contains(&Effect::Notify {
        to: Party::Task(store),
        notice: Notice::Need {
            need: 0,
            task: caller,
            msg: 100
        }
    }));
    w.exit(caller);
    // Unanswered for 10 minutes, it moves to the captain.
    let fx = w.feed(Event::Tick {
        now_ms: NEED_RUNG_MS,
    });
    assert!(fx.iter().any(|e| matches!(
        e,
        Effect::Notify {
            to: Party::Captain,
            ..
        }
    )));
    let fx = w.feed(Event::Send {
        from: Party::Captain,
        to: caller,
        msg: 101,
        now: false,
    });
    assert!(fx.iter().any(
        |e| matches!(e, Effect::Launch { task, msgs, .. } if *task == caller && msgs == &[101])
    ));
    // cli finishes first but waits for store to merge.
    w.feed(Event::TurnDone {
        task: cli,
        head: 10,
        returns: None,
    });
    w.drain_gates();
    assert_eq!(w.s.tasks[cli as usize].phase, Phase::Held);
    // A cycle added mid-run is refused and changes nothing.
    let cyclic = spec(9, vec![], vec![], vec!["t9".into()], 1, 0, BTreeSet::new());
    let fx = w.feed(Event::PlanAdded {
        tasks: vec![cyclic],
    });
    assert!(matches!(
        &fx[..],
        [Effect::Notify {
            notice: Notice::PlanRefused(PlanError::Cycle(_)),
            ..
        }]
    ));
    w.drain();
    w.settled().unwrap();
    let order: Vec<TaskId> = w.s.merged.iter().map(|m| m.task).collect();
    assert_eq!(order[0], store);
    assert_eq!(*order.last().unwrap(), docs);
    assert!(w.s.tasks.iter().all(|t| t.phase == Phase::Done));
}

impl World {
    /// Finish what the turns that ended started: exits, gates and reviews.
    fn drain_gates(&mut self) {
        loop {
            if let Some(t) = self.exits.pop() {
                self.exit(t);
            } else if let Some((task, head, main)) = self.gates.pop() {
                self.feed(Event::GateResult {
                    task,
                    head,
                    main,
                    pass: true,
                });
            } else if let Some((task, head)) = self.reviews.pop() {
                self.feed(Event::ReviewResult {
                    task,
                    head,
                    approve: true,
                    agenda: 0,
                });
            } else {
                return;
            }
        }
    }
}

/// A turn running 20 minutes is reported once; ticks never go back in time.
#[test]
fn a_long_turn_is_reported_stalled_once() {
    let mut w = World::new(
        1,
        1,
        0,
        vec![spec(0, vec![], vec![], vec![], 1, 2, BTreeSet::new())],
    );
    let stalled = |fx: &[Effect]| {
        fx.iter()
            .filter(|e| {
                matches!(
                    e,
                    Effect::Notify {
                        notice: Notice::Stalled { .. },
                        ..
                    }
                )
            })
            .count()
    };
    assert_eq!(
        stalled(&w.feed(Event::Tick {
            now_ms: STALL_MS - 1
        })),
        0
    );
    assert_eq!(stalled(&w.feed(Event::Tick { now_ms: STALL_MS })), 1);
    assert_eq!(stalled(&w.feed(Event::Tick { now_ms: 1 })), 0);
    assert_eq!(w.s.now, STALL_MS);
    assert_eq!(
        stalled(&w.feed(Event::Tick {
            now_ms: 3 * STALL_MS
        })),
        0
    );
}

/// Tree mode: a session whose work the tree landed is done at once, its
/// process ends, an open need is dropped, and main holds it; a repeat
/// changes nothing.
#[test]
fn a_landed_session_is_done_and_ends() {
    let mut w = World::new(2, 253, 0, disjoint_plan(2));
    assert_eq!(working(&w), [0, 1]);
    let fx = w.feed(Event::Landed { task: 1 });
    assert!(fx.contains(&Effect::EndProcess { task: 1 }), "{fx:?}");
    assert_eq!(w.s.tasks[1].phase, Phase::Done);
    assert_eq!((w.s.green, w.s.merged.len()), (1, 1));
    w.exit(1);
    let msg = w.fresh_msg();
    w.feed(Event::Need {
        task: 0,
        kind: NeedKind::Help,
        msg,
    });
    assert_eq!(w.s.needs.len(), 1);
    w.feed(Event::Landed { task: 0 });
    assert!(w.s.needs.is_empty() && w.s.finished());
    assert_eq!(w.s.green, 2);
    assert!(w.feed(Event::Landed { task: 0 }).is_empty());
    assert_eq!(w.s.green, 2);
}

fn disjoint_plan(n: usize) -> Vec<TaskSpec> {
    (0..n)
        .map(|i| {
            spec(
                i,
                vec![],
                vec![],
                vec![],
                3,
                2,
                BTreeSet::from([format!("p{i}")]),
            )
        })
        .collect()
}

fn working(w: &World) -> Vec<TaskId> {
    w.l.working.iter().copied().collect()
}

/// A red proof that names no culprit (every light verify passed: the proof's
/// environment failed) charges no one: `fw/next` goes back to main, its
/// merges re-queue, the captain hears, and no batch runs again until a task
/// outside the failed batch merges or `fw retry`.
#[test]
fn a_red_proof_without_a_culprit_charges_no_one_and_holds_batching() {
    let mut w = World::new(3, 0, 2, disjoint_plan(3));
    let finish = |w: &mut World, task: TaskId| {
        w.head += 1;
        w.feed(Event::TurnDone {
            task,
            head: w.head,
            returns: None,
        });
        w.drain_gates();
    };
    let red = |w: &mut World| {
        let (upto, generation) = w.batches.pop().expect("a batch proof runs");
        w.batches.clear();
        w.feed(Event::BatchResult {
            upto,
            generation,
            pass: false,
            culprit: None,
        })
    };
    finish(&mut w, 0);
    finish(&mut w, 1);
    let fx = red(&mut w);
    assert!(fx.contains(&Effect::ResetNext { keep: 0 }));
    assert!(fx.contains(&Effect::Notify {
        to: Party::Captain,
        notice: Notice::ProofFailed { upto: 1 },
    }));
    assert!(w.s.tasks.iter().all(|t| t.attempts == 0 && t.tier == 0));
    assert_eq!(w.s.held, BTreeSet::from([0, 1]));
    w.drain_gates();
    assert_eq!(w.s.merged.len(), 2, "both re-merged");
    assert!(
        w.batches.is_empty() && w.s.batch.is_none(),
        "batching holds"
    );

    // A new merge proves everything again.
    finish(&mut w, 2);
    assert_eq!(w.batches, [(3, w.s.generation)]);
    assert!(w.s.held.is_empty());
    red(&mut w);
    w.drain_gates();
    assert!(w.batches.is_empty(), "held again");
    assert!(w.s.tasks.iter().all(|t| t.attempts == 0));

    // `fw retry` runs it again.
    let running = w.l.live.clone();
    w.feed(Event::Retry { running });
    let (upto, generation) = w.batches.pop().expect("retried");
    w.feed(Event::BatchResult {
        upto,
        generation,
        pass: true,
        culprit: None,
    });
    w.drain();
    w.settled().unwrap();
    assert!(w.s.tasks.iter().all(|t| t.phase == Phase::Done));
}

/// Two tasks parked on a need keep their worktrees (their diffs) while their
/// processes end: with 2 process slots and 1 spare worktree a third task
/// starts, a fourth waits for a worktree though a process slot is free, and
/// an answered asker resumes before the fourth starts.
#[test]
fn parked_tasks_keep_their_worktrees_and_resume_first() {
    let mut w = World::new(2, 1, 0, disjoint_plan(4));
    assert_eq!(working(&w), [0, 1]);
    for task in [0, 1] {
        let msg = w.fresh_msg();
        w.feed(Event::Need {
            task,
            kind: NeedKind::Help,
            msg,
        });
        w.exit(task);
    }
    assert_eq!(working(&w), [2], "the spare worktree takes one new task");
    assert_eq!(w.s.tasks[3].phase, Phase::Ready, "no worktree for a fourth");
    assert_eq!(w.s.tasks.iter().filter(|t| t.holds_worktree()).count(), 3);
    let need = w.s.needs.values().find(|n| n.from == 0).cloned().unwrap();
    let msg = w.fresh_msg();
    let fx = w.feed(Event::Send {
        from: need.to,
        to: 0,
        msg,
        now: false,
    });
    assert!(fx.contains(&Effect::Launch {
        task: 0,
        resume: true,
        msgs: vec![msg],
        tier: 0,
        freeze_first: false,
    }));
    assert_eq!(w.s.tasks[3].phase, Phase::Ready);
    // Task 2 lands: its worktree frees once main has it, and the fourth starts.
    w.head += 1;
    w.feed(Event::TurnDone {
        task: 2,
        head: w.head,
        returns: None,
    });
    w.drain_gates();
    let batch = w.batches.pop().unwrap();
    w.feed(Event::BatchResult {
        upto: batch.0,
        generation: batch.1,
        pass: true,
        culprit: None,
    });
    assert_eq!(w.s.tasks[2].phase, Phase::Done);
    assert!(working(&w).contains(&3));
    w.drain();
    w.settled().unwrap();
}

/// `fw amend`: a change applies to the spec and reaches the session; a claim
/// that would overlap an active task's, a spent budget or a plan the checker
/// refuses changes nothing.
#[test]
fn amend_applies_from_the_next_gate_or_changes_nothing() {
    let mut w = World::new(2, 1, 0, disjoint_plan(2));
    let claim = |p: &str| Some((vec![p.to_string()], BTreeSet::from([p.to_string()])));
    for (change, why) in [
        (
            Amendment {
                touches: claim("p1"),
                ..Amendment::default()
            },
            "overlap",
        ),
        (
            Amendment {
                budget: Some(0),
                ..Amendment::default()
            },
            "budget",
        ),
        (
            Amendment {
                verify: Some(String::new()),
                ..Amendment::default()
            },
            "verify",
        ),
    ] {
        let before = w.s.clone();
        let msg = w.fresh_msg();
        let fx = w.feed(Event::Amend {
            task: 0,
            change,
            from: Party::Captain,
            msg,
        });
        assert_eq!(before, w.s, "{why}");
        assert!(
            matches!(
                &fx[..],
                [Effect::Notify {
                    notice: Notice::PlanRefused(_),
                    ..
                }]
            ),
            "{why}: {fx:?}"
        );
    }
    let change = Amendment {
        verify: Some("cargo test -p a".into()),
        touches: claim("p9"),
        budget: Some(5),
    };
    let msg = w.fresh_msg();
    w.feed(Event::Amend {
        task: 0,
        change,
        from: Party::Captain,
        msg,
    });
    let spec = &w.s.specs[0];
    assert_eq!(
        (spec.verify.as_deref(), spec.budget, &spec.touches[..]),
        (Some("cargo test -p a"), 5, &["p9".to_string()][..])
    );
    assert_eq!(w.s.tasks[0].inbox, [(msg, Party::Captain)]);
    // The note rides the turn end instead of a gate.
    w.head += 1;
    let fx = w.feed(Event::TurnDone {
        task: 0,
        head: w.head,
        returns: None,
    });
    assert!(fx.contains(&Effect::Deliver {
        task: 0,
        msgs: vec![msg]
    }));
    w.drain();
    w.settled().unwrap();
}
