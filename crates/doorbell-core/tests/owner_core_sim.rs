// governed-by: ADR-0012
//! Random-order simulation of the owner core. Each case drives a seeded
//! message log through `tick` with an oracle that watches only the messages
//! and the effects, never the model's own counters. `PROPTEST_CASES` digs
//! deeper (default 64).

mod owner_core_sim {

    use std::collections::{BTreeMap, BTreeSet};

    use doorbell_core::owner_core::*;

    const REX: Plane = Plane::Rex;
    const HC: Plane = Plane::Hc;

    struct Rng(u64);

    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 >> 12;
            self.0 ^= self.0 << 25;
            self.0 ^= self.0 >> 27;
            self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
        }

        fn below(&mut self, n: u64) -> u64 {
            self.next() % n
        }

        fn pick<'a, T>(&mut self, items: &'a [T]) -> &'a T {
            &items[self.below(items.len() as u64) as usize]
        }
    }

    fn cases() -> u64 {
        std::env::var("PROPTEST_CASES")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(64)
    }

    fn registry() -> Registry {
        let pins = [
            ("BlueRidge", "alpha"),
            ("GreenFalcon", "beta"),
            ("AmberLake", "gamma"),
        ];
        Registry {
            pins: pins
                .iter()
                .map(|(pin, project)| (pin.to_string(), BTreeSet::from([project.to_string()])))
                .collect(),
            dirs: ["alpha", "beta", "gamma", "hcp1", "hcp2"]
                .iter()
                .map(|p| (p.to_string(), format!("/work/{p}")))
                .collect(),
        }
    }

    fn rex_key(n: usize) -> WsKey {
        WsKey::new(REX, format!("session:s{n}"))
    }

    fn hc_key(n: usize) -> WsKey {
        WsKey::new(HC, format!("hcw{n}"))
    }

    fn rex_rows(alive: &[bool; 3]) -> Vec<SeatRow> {
        let pins = ["BlueRidge", "GreenFalcon", "AmberLake"];
        (1..=3)
            .filter(|n| alive[n - 1])
            .map(|n| SeatRow {
                session: format!("s{n}"),
                block: format!("b{n}"),
                pin: pins[n - 1].into(),
                project: None,
                ws: format!("session:s{n}"),
            })
            .collect()
    }

    fn hc_rows(alive: &[bool; 2]) -> Vec<SeatRow> {
        (1..=2)
            .filter(|n| alive[n - 1])
            .map(|n| SeatRow {
                session: format!("w{n}"),
                block: format!("t{n}"),
                pin: format!("HcPin{n}"),
                project: Some(format!("hcp{n}")),
                ws: format!("hcw{n}"),
            })
            .collect()
    }

    fn snapshot(plane: Plane, rows: Vec<SeatRow>) -> MsgBody {
        let sessions: Vec<String> = rows.iter().map(|r| r.session.clone()).collect();
        MsgBody::PlaneSnapshot {
            plane,
            result: Snapshot::Authoritative {
                sessions: sessions.clone(),
                scanned: sessions,
                seats: rows,
            },
        }
    }

    #[derive(Default)]
    struct Oracle {
        live: BTreeMap<WsKey, u64>,
        absent: BTreeMap<WsKey, (u32, Ms, Ms)>,
        not_found: BTreeMap<WsKey, u32>,
    }

    struct Harness {
        seed: u64,
        rng: Rng,
        now: Ms,
        model: Model,
        oracle: Oracle,
        rex_alive: [bool; 3],
        hc_alive: [bool; 2],
        pending_spawn: Vec<(WsKey, u64)>,
        running: Vec<(WsKey, u64)>,
        pending_stop: Vec<(WsKey, u64)>,
        pending_probe: Vec<String>,
        log: Vec<(Msg, Vec<Effect>)>,
        last: Option<MsgBody>,
        checked: bool,
    }

    impl Harness {
        fn new(seed: u64, checked: bool) -> Self {
            let mut h = Self {
                seed,
                rng: Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1),
                now: 0,
                model: Model::default(),
                oracle: Oracle::default(),
                rex_alive: [true, true, false],
                hc_alive: [true, false],
                pending_spawn: Vec::new(),
                running: Vec::new(),
                pending_stop: Vec::new(),
                pending_probe: Vec::new(),
                log: Vec::new(),
                last: None,
                checked,
            };
            h.step(MsgBody::Boot(Boot {
                owner_id: "owner".into(),
                exe: "exe".into(),
                rows: vec![],
                temp_home: false,
                no_ensure: false,
            }));
            h.step(MsgBody::OwnerLease(OwnerLease::Held { epoch: 1 }));
            h.step(MsgBody::StreamOpened { plane: REX });
            h.step(MsgBody::StreamOpened { plane: HC });
            h.step(MsgBody::RegistrySnapshot(registry()));
            h
        }

        fn truth(&self, plane: Plane) -> MsgBody {
            match plane {
                REX => snapshot(REX, rex_rows(&self.rex_alive)),
                HC => snapshot(HC, hc_rows(&self.hc_alive)),
            }
        }

        fn step(&mut self, body: MsgBody) {
            let msg = Msg::new(self.now, body.clone());
            let before = self.model.clone();
            self.observe_oracle(&body);
            let (after, effects) = tick(&before, &msg);
            if self.checked {
                self.check(&before, &after, &body, &effects);
            }
            for e in &effects {
                match e {
                    Effect::SpawnChild(s) => self.pending_spawn.push((s.key.clone(), s.generation)),
                    Effect::StopChild {
                        key, generation, ..
                    } => self.pending_stop.push((key.clone(), *generation)),
                    Effect::ProbeSession { session, .. } => {
                        self.pending_probe.push(session.clone())
                    }
                    _ => {}
                }
            }
            self.model = after;
            self.log.push((msg, effects));
            self.last = Some(body);
        }

        fn observe_oracle(&mut self, body: &MsgBody) {
            match body {
                MsgBody::ChildExited { ws, generation, .. }
                | MsgBody::SpawnFailed { ws, generation, .. }
                | MsgBody::ChildStopped { ws, generation } => {
                    if self.oracle.live.get(ws) == Some(generation) {
                        self.oracle.live.remove(ws);
                    }
                }
                MsgBody::PlaneSnapshot { plane, result } => {
                    let keys: Vec<WsKey> = match *plane {
                        REX => (1..=3).map(rex_key).collect(),
                        HC => (1..=2).map(hc_key).collect(),
                    };
                    let listed: BTreeSet<String> = match result {
                        Snapshot::Authoritative { sessions, .. } if !sessions.is_empty() => {
                            sessions.iter().cloned().collect()
                        }
                        _ => {
                            for k in keys {
                                self.oracle.absent.remove(&k);
                            }
                            return;
                        }
                    };
                    let present = |k: &WsKey| {
                        let session = match k.plane {
                            REX => k.id.replace("session:", ""),
                            HC => k.id.replace("hcw", "w"),
                        };
                        listed.contains(&session)
                    };
                    for k in keys {
                        if present(&k) {
                            self.oracle.absent.remove(&k);
                        } else {
                            let now = self.now;
                            let e = self.oracle.absent.entry(k).or_insert((0, now, now));
                            e.0 += 1;
                            e.2 = now;
                        }
                    }
                }
                MsgBody::SessionProbe {
                    session, result, ..
                } => {
                    let k = WsKey::new(REX, format!("session:{session}"));
                    match result {
                        Probe::NotFound => *self.oracle.not_found.entry(k).or_insert(0) += 1,
                        _ => {
                            self.oracle.not_found.remove(&k);
                        }
                    }
                }
                _ => {}
            }
        }

        fn check(&mut self, before: &Model, after: &Model, body: &MsgBody, effects: &[Effect]) {
            let ctx = |what: &str| {
                format!(
                    "seed {} step {}: {what}: {effects:?}",
                    self.seed,
                    self.log.len()
                )
            };
            for (i, e) in effects.iter().enumerate() {
                match e {
                    Effect::SpawnChild(spec) => {
                        assert!(
                            !self.oracle.live.contains_key(&spec.key),
                            "{}",
                            ctx("second live generation")
                        );
                        self.oracle.live.insert(spec.key.clone(), spec.generation);
                        assert!(
                            effects[..i].iter().any(|p| matches!(p,
                            Effect::Journal(JournalOp::Start { key, generation, .. })
                                if *key == spec.key && *generation == spec.generation)),
                            "{}",
                            ctx("spawn without a journaled start")
                        );
                        assert_eq!(after.workspaces[&spec.key].generation, spec.generation);
                        assert!(
                            healthy(after, spec.key.plane),
                            "{}",
                            ctx("start on an unhealthy plane")
                        );
                    }
                    Effect::StopChild { key, .. } | Effect::RetireWorkspace { key, .. } => {
                        assert!(
                            healthy(after, key.plane),
                            "{}",
                            ctx("stop on an unhealthy plane")
                        );
                        assert!(
                            matches!(
                                after.workspaces[key].state,
                                WsState::Retiring | WsState::Retired
                            ),
                            "{}",
                            ctx("stop without retiring")
                        );
                    }
                    _ => {}
                }
            }
            for (key, now_ws) in &after.workspaces {
                let was = before.workspaces.get(key);
                if now_ws.state == WsState::Retiring
                    && was.is_none_or(|w| w.state != WsState::Retiring)
                {
                    let by_snapshots = self
                        .oracle
                        .absent
                        .get(key)
                        .is_some_and(|(n, first, last)| *n >= 3 && last - first >= 90_000);
                    let by_probes = self.oracle.not_found.get(key).is_some_and(|n| *n >= 2);
                    assert!(
                        by_snapshots || by_probes,
                        "{}",
                        ctx(&format!("retire without evidence for {key:?}"))
                    );
                }
                if matches!(now_ws.state, WsState::Running | WsState::Starting) {
                    assert!(now_ws.live, "{}", ctx("running without a live child"));
                }
                if matches!(
                    now_ws.state,
                    WsState::Backoff | WsState::Parked | WsState::Refused(_) | WsState::Retired
                ) {
                    assert!(!now_ws.live, "{}", ctx("idle state with a live child"));
                }
                if let Some(w) = was {
                    assert!(
                        now_ws.generation >= w.generation,
                        "{}",
                        ctx("generation went back")
                    );
                    let reset_ok = matches!(body, MsgBody::Nudge)
                        || matches!(
                            body,
                            MsgBody::ChildExited {
                                code: Some(0 | 76),
                                ..
                            }
                        )
                        || w.state == WsState::Retired;
                    assert!(
                        now_ws.attempts >= w.attempts || reset_ok,
                        "{}",
                        ctx("attempts shrank")
                    );
                }
            }
            let (again, extra) = tick(after, &Msg::new(self.now, MsgBody::Tick));
            assert!(
                extra.iter().all(|e| matches!(e, Effect::ArmTimer { .. })),
                "{}",
                ctx(&format!("decide is not idempotent: {extra:?}"))
            );
            drop(again);
        }

        fn random_body(&mut self, children: bool) -> MsgBody {
            let r = self.rng.below(100);
            let plane = *self.rng.pick(&[REX, HC]);
            match r {
                0..10 => {
                    let i = self.rng.below(3) as usize;
                    self.rex_alive[i] = !self.rex_alive[i];
                    let j = self.rng.below(2) as usize;
                    self.hc_alive[j] = !self.hc_alive[j];
                    MsgBody::Tick
                }
                10..30 => self.truth(plane),
                30..36 => MsgBody::PlaneSnapshot {
                    plane,
                    result: Snapshot::Unreadable { reason: "x".into() },
                },
                36..46 => {
                    let session = match plane {
                        REX => format!("s{}", 1 + self.rng.below(4)),
                        HC => format!("w{}", 1 + self.rng.below(3)),
                    };
                    let hint = match self.rng.below(4) {
                        0 => Hint::SessionCreated { session },
                        1 => Hint::SessionDestroyed { session },
                        2 => Hint::BlockChanged { session },
                        _ => Hint::ProgramStatusChanged { session },
                    };
                    MsgBody::PlaneHint { plane, hint }
                }
                46..50 => MsgBody::StreamEnded {
                    plane,
                    reason: *self.rng.pick(&[StreamEnd::Closed, StreamEnd::Unavailable]),
                },
                50..54 => MsgBody::StreamOpened { plane },
                54..58 => MsgBody::RegistrySnapshot(registry()),
                58..62 => MsgBody::Nudge,
                62..64 => self.last.clone().unwrap_or(MsgBody::Tick),
                64..95 if !children => MsgBody::Tick,
                64..80 => self.child_feedback(),
                80..86 => {
                    if self.running.is_empty() {
                        return MsgBody::Tick;
                    }
                    let i = self.rng.below(self.running.len() as u64) as usize;
                    let (ws, generation) = self.running.remove(i);
                    let code =
                        *self
                            .rng
                            .pick(&[Some(0), Some(1), Some(75), Some(76), Some(137), None]);
                    MsgBody::ChildExited {
                        ws,
                        generation,
                        code,
                    }
                }
                86..89 => {
                    let (ws, generation) = self
                        .running
                        .first()
                        .cloned()
                        .unwrap_or((rex_key(1), self.rng.below(5)));
                    MsgBody::ChildExited {
                        ws,
                        generation: generation.saturating_sub(1),
                        code: Some(1),
                    }
                }
                89..93 => match self.pending_probe.pop() {
                    Some(session) => {
                        let n: usize = session.trim_start_matches('s').parse().unwrap_or(1);
                        let alive = (1..=3).contains(&n) && self.rex_alive[n - 1];
                        let result = match self.rng.below(5) {
                            0 => Probe::Unreadable,
                            _ if alive => Probe::Present,
                            _ => Probe::NotFound,
                        };
                        MsgBody::SessionProbe {
                            plane: REX,
                            session,
                            result,
                        }
                    }
                    None => MsgBody::Tick,
                },
                93..96 => match self.pending_stop.pop() {
                    Some((ws, generation)) => {
                        self.running
                            .retain(|(k, g)| !(*k == ws && *g == generation));
                        MsgBody::ChildStopped { ws, generation }
                    }
                    None => MsgBody::Tick,
                },
                _ => MsgBody::Tick,
            }
        }

        fn child_feedback(&mut self) -> MsgBody {
            if self.pending_spawn.is_empty() {
                return MsgBody::Tick;
            }
            let i = self.rng.below(self.pending_spawn.len() as u64) as usize;
            let (ws, generation) = self.pending_spawn.remove(i);
            match self.rng.below(10) {
                0 | 1 => MsgBody::SpawnFailed {
                    ws,
                    generation,
                    reason: "x".into(),
                },
                _ => {
                    self.running.push((ws.clone(), generation));
                    MsgBody::ChildSpawned {
                        ws,
                        generation,
                        pid: 1000 + self.rng.below(9000) as u32,
                    }
                }
            }
        }

        fn run(&mut self, steps: usize, children: bool) {
            for _ in 0..steps {
                let advance = match self.rng.below(4) {
                    0 => 0,
                    1 => self.rng.below(3_000),
                    2 => self.rng.below(40_000),
                    _ => self.rng.below(120_000),
                };
                self.now += advance;
                let body = self.random_body(children);
                self.step(body);
            }
        }
    }

    fn healthy(model: &Model, plane: Plane) -> bool {
        !matches!(
            model.planes[&plane].state,
            PlaneState::Degraded | PlaneState::Absent
        )
    }

    #[test]
    fn random_logs_keep_every_invariant() {
        let mut seen: BTreeMap<&str, u32> = BTreeMap::new();
        for seed in 1..=cases() {
            let mut h = Harness::new(seed, true);
            h.run(160, true);
            for (_, effects) in &h.log {
                for e in effects {
                    let name = match e {
                        Effect::SpawnChild(_) => "spawn",
                        Effect::StopChild { .. } => "stop",
                        Effect::RetireWorkspace { .. } => "retire",
                        Effect::ProbeSession { .. } => "probe",
                        Effect::Journal(JournalOp::DeadLetter { .. }) => "dead-letter",
                        Effect::Journal(JournalOp::RetryAfter { .. }) => "retry",
                        Effect::Audit(a) if a.kind == AuditKind::PlaneDegraded => "degraded",
                        _ => continue,
                    };
                    *seen.entry(name).or_insert(0) += 1;
                }
            }
        }
        for name in [
            "spawn",
            "stop",
            "retire",
            "probe",
            "dead-letter",
            "retry",
            "degraded",
        ] {
            assert!(
                cases() < 16 || seen.contains_key(name),
                "the generator never reached {name}: {seen:?}"
            );
        }
    }

    #[test]
    fn replaying_a_log_gives_the_same_effects() {
        for seed in 1..=cases().min(32) {
            let mut h = Harness::new(seed, false);
            h.run(120, true);
            let mut model = Model::default();
            for (msg, effects) in &h.log {
                let (next, again) = tick(&model, msg);
                assert_eq!(&again, effects, "seed {seed}");
                model = next;
            }
            assert_eq!(model, h.model, "seed {seed}");
        }
    }

    #[test]
    fn the_same_final_snapshots_give_the_same_wanted_set_for_any_event_order() {
        for seed in 1..=cases() {
            let mut a = Harness::new(seed, false);
            let mut b = Harness::new(seed, false);
            b.rng = Rng(seed.wrapping_mul(0xD1B5_4A32_D192_ED03) | 1);
            a.run(40, false);
            b.run(90, false);
            let mut finals = Rng(seed ^ 0xABCD);
            let rex = [finals.below(2) == 0, finals.below(2) == 0, true];
            let hc = [finals.below(2) == 0, true];
            for h in [&mut a, &mut b] {
                h.rex_alive = rex;
                h.hc_alive = hc;
                h.now += 1_000_000;
                h.step(MsgBody::RegistrySnapshot(registry()));
                h.now += 10;
                let t = h.truth(REX);
                h.step(t);
                h.now += 10;
                let t = h.truth(HC);
                h.step(t);
            }
            assert_eq!(
                wanted_set(&a.model),
                wanted_set(&b.model),
                "seed {seed}: wanted set depends on event order"
            );
            assert!(!wanted_set(&a.model).is_empty());
        }
    }
}
