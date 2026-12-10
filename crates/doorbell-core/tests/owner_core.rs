// governed-by: ADR-0012
//! Edge tests for the doorbell owner core: one message log in, effects and model out.

mod owner_core {

    use doorbell_core::owner_core::*;

    const REX: Plane = Plane::Rex;
    const HC: Plane = Plane::Hc;

    fn key(plane: Plane, id: &str) -> WsKey {
        WsKey::new(plane, id)
    }

    fn rex_key(n: u32) -> WsKey {
        key(REX, &format!("session:s{n}"))
    }

    fn world_registry() -> Registry {
        Registry {
            pins: BTreeMap::from([
                (
                    "BlueRidge".to_string(),
                    BTreeSet::from(["alpha".to_string()]),
                ),
                (
                    "GreenFalcon".to_string(),
                    BTreeSet::from(["beta".to_string()]),
                ),
                (
                    "AmberLake".to_string(),
                    BTreeSet::from(["gamma".to_string()]),
                ),
            ]),
            dirs: BTreeMap::from([
                ("alpha".to_string(), "/work/alpha".to_string()),
                ("beta".to_string(), "/work/beta".to_string()),
                ("gamma".to_string(), "/work/gamma".to_string()),
            ]),
        }
    }

    use std::collections::{BTreeMap, BTreeSet};

    fn rex_seat(n: u32) -> SeatRow {
        let pin = ["BlueRidge", "GreenFalcon", "AmberLake"][(n as usize - 1) % 3];
        SeatRow {
            session: format!("s{n}"),
            block: format!("b{n}"),
            pin: pin.to_string(),
            project: None,
            ws: format!("session:s{n}"),
        }
    }

    fn rex_snapshot(live: &[u32]) -> MsgBody {
        let sessions: Vec<String> = live.iter().map(|n| format!("s{n}")).collect();
        MsgBody::PlaneSnapshot {
            plane: REX,
            result: Snapshot::Authoritative {
                seats: live.iter().map(|n| rex_seat(*n)).collect(),
                scanned: sessions.clone(),
                sessions,
            },
        }
    }

    fn unreadable(plane: Plane) -> MsgBody {
        MsgBody::PlaneSnapshot {
            plane,
            result: Snapshot::Unreadable {
                reason: "down".into(),
            },
        }
    }

    fn hc_seat(w: u32, project: &str) -> SeatRow {
        SeatRow {
            session: format!("w{w}"),
            block: format!("t{w}"),
            pin: format!("HcPin{w}"),
            project: Some(project.to_string()),
            ws: format!("hcw{w}"),
        }
    }

    fn hc_snapshot(seats: Vec<SeatRow>) -> MsgBody {
        let sessions: Vec<String> = seats.iter().map(|s| s.session.clone()).collect();
        MsgBody::PlaneSnapshot {
            plane: HC,
            result: Snapshot::Authoritative {
                seats,
                scanned: sessions.clone(),
                sessions,
            },
        }
    }

    fn boot_body(rows: Vec<JournalRow>) -> MsgBody {
        MsgBody::Boot(Boot {
            owner_id: "owner-1".into(),
            exe: "exe-1".into(),
            rows,
            temp_home: false,
            no_ensure: false,
        })
    }

    struct Sim {
        m: Model,
    }

    impl Sim {
        fn new() -> Self {
            Self {
                m: Model::default(),
            }
        }

        fn send(&mut self, at: Ms, body: MsgBody) -> Vec<Effect> {
            let (next, effects) = tick(&self.m, &Msg::new(at, body));
            self.m = next;
            effects
        }

        fn ws(&self, k: &WsKey) -> &Ws {
            self.m
                .workspaces
                .get(k)
                .unwrap_or_else(|| panic!("no workspace {k:?}"))
        }

        fn state(&self, k: &WsKey) -> WsState {
            self.ws(k).state
        }

        fn plane_state(&self, plane: Plane) -> PlaneState {
            self.m.planes[&plane].state
        }

        fn ack_spawn(&mut self, at: Ms, k: &WsKey, generation: u64, pid: u32) {
            self.send(
                at,
                MsgBody::ChildSpawned {
                    ws: k.clone(),
                    generation,
                    pid,
                },
            );
        }

        fn exit(&mut self, at: Ms, k: &WsKey, generation: u64, code: Option<i32>) -> Vec<Effect> {
            self.send(
                at,
                MsgBody::ChildExited {
                    ws: k.clone(),
                    generation,
                    code,
                },
            )
        }
    }

    /// Boot, lease, rex stream, registry and a first snapshot of sessions
    /// `live`; spawns acknowledged with pid 100 + n. Time is 1_500 afterwards.
    fn started(live: &[u32]) -> Sim {
        let mut sim = Sim::new();
        sim.send(0, boot_body(vec![]));
        sim.send(0, MsgBody::OwnerLease(OwnerLease::Held { epoch: 1 }));
        sim.send(0, MsgBody::StreamOpened { plane: REX });
        sim.send(0, MsgBody::RegistrySnapshot(world_registry()));
        sim.send(1_000, rex_snapshot(live));
        for n in live {
            sim.ack_spawn(1_500, &rex_key(*n), 1, 100 + n);
        }
        sim
    }

    fn spawns(effects: &[Effect]) -> Vec<&SpawnSpec> {
        effects
            .iter()
            .filter_map(|e| match e {
                Effect::SpawnChild(s) => Some(s),
                _ => None,
            })
            .collect()
    }

    fn journal(effects: &[Effect]) -> Vec<&JournalOp> {
        effects
            .iter()
            .filter_map(|e| match e {
                Effect::Journal(op) => Some(op),
                _ => None,
            })
            .collect()
    }

    fn lists(effects: &[Effect], plane: Plane, scope: ListScope) -> Vec<Option<&str>> {
        effects
            .iter()
            .filter_map(|e| match e {
                Effect::ListPlane {
                    plane: p,
                    scope: s,
                    session,
                } if *p == plane && *s == scope => Some(session.as_deref()),
                _ => None,
            })
            .collect()
    }

    fn stops(effects: &[Effect]) -> Vec<(&WsKey, StopHow)> {
        effects
            .iter()
            .filter_map(|e| match e {
                Effect::StopChild { key, how, .. } => Some((key, *how)),
                _ => None,
            })
            .collect()
    }

    fn audits(effects: &[Effect], kind: AuditKind) -> usize {
        effects
            .iter()
            .filter(|e| matches!(e, Effect::Audit(a) if a.kind == kind))
            .count()
    }

    fn only_timer(effects: &[Effect]) -> bool {
        effects.iter().all(|e| matches!(e, Effect::ArmTimer { .. }))
    }

    #[test]
    fn boot_asks_for_the_owner_lease_and_waits_for_it() {
        let mut sim = Sim::new();
        let effects = sim.send(0, boot_body(vec![]));
        assert!(effects.contains(&Effect::AcquireOwnerLease), "{effects:?}");
        assert!(
            !effects
                .iter()
                .any(|e| matches!(e, Effect::Subscribe { .. })),
            "no stream before the lease: {effects:?}"
        );
        let effects = sim.send(10, MsgBody::OwnerLease(OwnerLease::Held { epoch: 4 }));
        assert!(
            effects.contains(&Effect::Subscribe { plane: REX }),
            "{effects:?}"
        );
        assert!(
            effects.contains(&Effect::Subscribe { plane: HC }),
            "{effects:?}"
        );
        assert_eq!(sim.m.owner.epoch, Some(4));
    }

    #[test]
    fn lost_owner_lease_exits_zero_and_touches_no_child() {
        let mut sim = started(&[1]);
        let effects = sim.send(5_000, MsgBody::OwnerLease(OwnerLease::Lost));
        assert!(
            effects.contains(&Effect::ExitOwner { code: EXIT_OK }),
            "{effects:?}"
        );
        assert!(stops(&effects).is_empty());
        assert_eq!(sim.m.owner.mode, Mode::Draining);
        let again = sim.send(6_000, MsgBody::Tick);
        assert!(
            !again.iter().any(|e| matches!(e, Effect::ExitOwner { .. })),
            "exit once"
        );
    }

    #[test]
    fn temp_home_boot_exits_without_the_lease() {
        let mut sim = Sim::new();
        let effects = sim.send(
            0,
            MsgBody::Boot(Boot {
                owner_id: "o".into(),
                exe: "e".into(),
                rows: vec![],
                temp_home: true,
                no_ensure: false,
            }),
        );
        assert!(
            effects.contains(&Effect::ExitOwner { code: EXIT_OK }),
            "{effects:?}"
        );
        assert!(!effects.contains(&Effect::AcquireOwnerLease));
    }

    #[test]
    fn owner_is_booting_until_a_snapshot_or_the_grace_period() {
        let mut sim = Sim::new();
        sim.send(0, boot_body(vec![]));
        sim.send(0, MsgBody::OwnerLease(OwnerLease::Held { epoch: 1 }));
        sim.send(29_999, MsgBody::Tick);
        assert_eq!(sim.m.owner.mode, Mode::Booting);
        sim.send(30_000, MsgBody::Tick);
        assert_eq!(sim.m.owner.mode, Mode::Active);
    }

    #[test]
    fn first_authoritative_snapshot_activates_and_starts_the_seat() {
        let mut sim = Sim::new();
        sim.send(0, boot_body(vec![]));
        sim.send(0, MsgBody::OwnerLease(OwnerLease::Held { epoch: 1 }));
        sim.send(0, MsgBody::RegistrySnapshot(world_registry()));
        let effects = sim.send(500, rex_snapshot(&[1]));
        assert_eq!(sim.m.owner.mode, Mode::Active);
        assert_eq!(spawns(&effects).len(), 1, "{effects:?}");
    }

    #[test]
    fn owner_heartbeats_its_lease_on_schedule() {
        let mut sim = started(&[]);
        let early = sim.send(29_000, MsgBody::Tick);
        assert!(!early.contains(&Effect::HeartbeatOwnerLease));
        let due = sim.send(30_000, MsgBody::Tick);
        assert!(due.contains(&Effect::HeartbeatOwnerLease), "{due:?}");
    }

    #[test]
    fn shutdown_exits_zero_and_leaves_children_alone() {
        let mut sim = started(&[1]);
        let effects = sim.send(9_000, MsgBody::Shutdown);
        assert!(effects.contains(&Effect::ExitOwner { code: EXIT_OK }));
        assert!(stops(&effects).is_empty());
    }

    #[test]
    fn changed_executable_exits_with_the_stale_code() {
        let mut sim = started(&[1]);
        let effects = sim.send(9_000, MsgBody::ExeChanged);
        assert!(
            effects.contains(&Effect::ExitOwner {
                code: EXIT_STALE_EXE
            }),
            "{effects:?}"
        );
        assert!(stops(&effects).is_empty());
    }

    #[test]
    fn start_journals_the_generation_before_the_spawn() {
        let mut sim = Sim::new();
        sim.send(0, boot_body(vec![]));
        sim.send(0, MsgBody::OwnerLease(OwnerLease::Held { epoch: 1 }));
        sim.send(0, MsgBody::RegistrySnapshot(world_registry()));
        let effects = sim.send(500, rex_snapshot(&[1]));
        let k = rex_key(1);
        let at_journal = effects
        .iter()
        .position(|e| matches!(e, Effect::Journal(JournalOp::Start { key, generation: 1, .. }) if *key == k))
        .unwrap_or_else(|| panic!("no start row: {effects:?}"));
        let at_spawn = effects
            .iter()
            .position(|e| matches!(e, Effect::SpawnChild(_)))
            .unwrap_or_else(|| panic!("no spawn: {effects:?}"));
        assert!(at_journal < at_spawn, "intent first: {effects:?}");
        let spec = spawns(&effects)[0];
        assert_eq!(spec.key, k);
        assert_eq!(spec.state_key, "session:s1");
        assert_eq!(spec.project, "alpha");
        assert_eq!(spec.cwd, "/work/alpha");
        assert_eq!(spec.generation, 1);
        assert_eq!(spec.exe, "exe-1");
        assert_eq!(sim.state(&k), WsState::Starting);
    }

    #[test]
    fn child_spawned_moves_starting_to_running_with_its_pid() {
        let sim = started(&[1]);
        assert_eq!(sim.state(&rex_key(1)), WsState::Running);
        assert_eq!(sim.ws(&rex_key(1)).pid, Some(101));
    }

    #[test]
    fn a_seat_without_a_registry_project_is_unjoined_and_never_starts() {
        let mut sim = Sim::new();
        sim.send(0, boot_body(vec![]));
        sim.send(0, MsgBody::OwnerLease(OwnerLease::Held { epoch: 1 }));
        let effects = sim.send(500, rex_snapshot(&[1]));
        assert!(spawns(&effects).is_empty());
        assert_eq!(audits(&effects, AuditKind::UnjoinedSeat), 1, "{effects:?}");
        assert!(sim.m.workspaces.is_empty());
        let again = sim.send(600, MsgBody::Tick);
        assert_eq!(audits(&again, AuditKind::UnjoinedSeat), 0, "noted once");
        let joined = sim.send(700, MsgBody::RegistrySnapshot(world_registry()));
        assert_eq!(
            spawns(&joined).len(),
            1,
            "registry join starts it: {joined:?}"
        );
    }

    fn scans(effects: &[Effect]) -> usize {
        effects
            .iter()
            .filter(|e| matches!(e, Effect::ScanRegistries))
            .count()
    }

    #[test]
    fn a_fresh_unjoined_seat_rescans_the_registry_every_few_seconds_then_gives_up() {
        let mut sim = Sim::new();
        sim.send(0, boot_body(vec![]));
        sim.send(0, MsgBody::OwnerLease(OwnerLease::Held { epoch: 1 }));
        sim.send(0, MsgBody::RegistrySnapshot(Registry::default()));
        sim.send(500, rex_snapshot(&[1]));
        let soon = sim.send(5_600, MsgBody::Tick);
        assert_eq!(scans(&soon), 1, "{soon:?}");
        let joined = sim.send(5_700, MsgBody::RegistrySnapshot(world_registry()));
        assert_eq!(spawns(&joined).len(), 1, "{joined:?}");

        let mut stuck = Sim::new();
        stuck.send(0, boot_body(vec![]));
        stuck.send(0, MsgBody::OwnerLease(OwnerLease::Held { epoch: 1 }));
        stuck.send(0, MsgBody::RegistrySnapshot(Registry::default()));
        stuck.send(500, rex_snapshot(&[1]));
        let mut at = 500;
        let mut total = 0;
        while at < 300_000 {
            at += 1_000;
            let n = scans(&stuck.send(at, MsgBody::Tick));
            if at > 70_000 {
                total += n;
            }
        }
        assert!(
            total <= 4,
            "one scan a minute after the window, got {total}"
        );
    }

    /// bd-0jaqn wake-B: a project with no known directory is stale test
    /// debris (cleaned tmpdirs, dead runs), never a vote. It cannot join,
    /// so nothing spawns for it and there is nothing to explain with a
    /// NoProjectDir — the seat stays audibly unjoined instead. Restoring
    /// the directory re-joins and spawns: staleness is observed, not stuck.
    #[test]
    fn a_project_without_a_directory_never_joins() {
        let mut reg = world_registry();
        reg.dirs.clear();
        let mut sim = Sim::new();
        sim.send(0, boot_body(vec![]));
        sim.send(0, MsgBody::OwnerLease(OwnerLease::Held { epoch: 1 }));
        sim.send(0, MsgBody::RegistrySnapshot(reg));
        let effects = sim.send(500, rex_snapshot(&[1]));
        assert!(spawns(&effects).is_empty());
        assert_eq!(audits(&effects, AuditKind::UnjoinedSeat), 1, "{effects:?}");
        assert_eq!(audits(&effects, AuditKind::NoProjectDir), 0, "{effects:?}");
        let fixed = sim.send(700, MsgBody::RegistrySnapshot(world_registry()));
        assert_eq!(spawns(&fixed).len(), 1, "{fixed:?}");
    }

    #[test]
    fn one_project_gets_one_host_however_many_sessions_hold_its_seats() {
        let mut sim = Sim::new();
        sim.send(0, boot_body(vec![]));
        sim.send(0, MsgBody::OwnerLease(OwnerLease::Held { epoch: 1 }));
        sim.send(0, MsgBody::StreamOpened { plane: REX });
        sim.send(0, MsgBody::RegistrySnapshot(world_registry()));
        let effects = sim.send(1_000, rex_snapshot(&[1, 4]));
        let started = spawns(&effects);
        assert_eq!(
            started.len(),
            1,
            "two sessions of project alpha: {effects:?}"
        );
        assert_eq!(started[0].key, rex_key(1));
        sim.ack_spawn(1_500, &rex_key(1), 1, 101);
        let later = sim.send(60_000, rex_snapshot(&[1, 4]));
        assert!(spawns(&later).is_empty(), "{later:?}");
        assert_eq!(sim.state(&rex_key(4)), WsState::Discovered);
    }

    #[test]
    fn the_second_session_hosts_the_project_once_the_first_session_is_gone() {
        let mut sim = Sim::new();
        sim.send(0, boot_body(vec![]));
        sim.send(0, MsgBody::OwnerLease(OwnerLease::Held { epoch: 1 }));
        sim.send(0, MsgBody::StreamOpened { plane: REX });
        sim.send(0, MsgBody::RegistrySnapshot(world_registry()));
        sim.send(1_000, rex_snapshot(&[1, 4]));
        sim.ack_spawn(1_500, &rex_key(1), 1, 101);
        let mut at = 1_500;
        let mut started = Vec::new();
        for _ in 0..40 {
            at += 15_000;
            let effects = sim.send(at, rex_snapshot(&[4]));
            if effects
                .iter()
                .any(|e| matches!(e, Effect::StopChild { .. }))
            {
                started.extend(
                    spawns(&sim.exit(at + 1, &rex_key(1), 1, Some(0)))
                        .into_iter()
                        .map(|s| s.key.clone()),
                );
            }
            started.extend(spawns(&effects).into_iter().map(|s| s.key.clone()));
            if !started.is_empty() {
                break;
            }
        }
        assert_eq!(started, vec![rex_key(4)]);
    }

    #[test]
    fn a_pin_in_two_projects_stays_unjoined() {
        let mut reg = world_registry();
        reg.pins
            .get_mut("BlueRidge")
            .expect("pin")
            .insert("delta".into());
        reg.dirs.insert("delta".into(), "/work/delta".into());
        let mut sim = Sim::new();
        sim.send(0, boot_body(vec![]));
        sim.send(0, MsgBody::OwnerLease(OwnerLease::Held { epoch: 1 }));
        sim.send(0, MsgBody::RegistrySnapshot(reg));
        let effects = sim.send(500, rex_snapshot(&[1]));
        assert!(spawns(&effects).is_empty(), "{effects:?}");
        assert_eq!(audits(&effects, AuditKind::UnjoinedSeat), 1);
    }

    /// bd-0jaqn wake-B: a stale claim does not veto the live one. BlueRidge
    /// is claimed by alpha (directory known) and delta (cleaned tmpdir):
    /// delta is not a project, so alpha is the single project and the seat
    /// joins it.
    #[test]
    fn a_stale_project_claim_does_not_block_the_live_one() {
        let mut reg = world_registry();
        reg.pins
            .get_mut("BlueRidge")
            .expect("pin")
            .insert("delta".into());
        let mut sim = Sim::new();
        sim.send(0, boot_body(vec![]));
        sim.send(0, MsgBody::OwnerLease(OwnerLease::Held { epoch: 1 }));
        sim.send(0, MsgBody::RegistrySnapshot(reg));
        let effects = sim.send(500, rex_snapshot(&[1]));
        let started = spawns(&effects);
        assert_eq!(started.len(), 1, "the live project wins: {effects:?}");
        assert_eq!(started[0].project, "alpha");
        assert_eq!(started[0].cwd, "/work/alpha");
    }

    /// bd-0jaqn wake-B: a live session is never retired for losing its join.
    /// The registry rots (project dir cleaned) while the pane stays live:
    /// absence must not accrue, the stale project is dropped, and no
    /// Retiring effect fires. Identical session strings throughout:
    /// production keeps seat.session == ws id.
    #[test]
    fn a_live_session_is_not_retired_when_its_seats_unjoin() {
        fn live_session_snapshot(session: &str, pin: &str, block: &str) -> MsgBody {
            MsgBody::PlaneSnapshot {
                plane: REX,
                result: Snapshot::Authoritative {
                    seats: vec![SeatRow {
                        session: session.into(),
                        block: block.into(),
                        pin: pin.into(),
                        project: None,
                        ws: session.into(),
                    }],
                    scanned: vec![session.into()],
                    sessions: vec![session.into()],
                },
            }
        }

        let mut sim = started(&[1]);
        let ws = rex_key(1);
        assert_eq!(sim.state(&ws), WsState::Running);
        // The project dir is cleaned: every pin mapping goes stale.
        let mut reg = world_registry();
        reg.dirs.clear();
        sim.send(2_000, MsgBody::RegistrySnapshot(reg));
        // Across the full absence window the session stays listed WITH a
        // live block.
        for at in [10_000, 55_000, 100_000] {
            sim.send(at, live_session_snapshot("session:s1", "BlueRidge", "b1"));
        }
        let effects = sim.send(
            101_000,
            live_session_snapshot("session:s1", "BlueRidge", "b1"),
        );
        assert!(
            !effects.iter().any(|e| matches!(
                e,
                Effect::StopChild { .. } | Effect::Journal(JournalOp::DeadLetter { .. })
            )),
            "a live session is never retired for unjoining: {effects:?}"
        );
        assert_eq!(sim.state(&ws), WsState::Running, "still live");
        assert_eq!(sim.ws(&ws).project, None, "stale project dropped");
    }

    #[test]
    fn an_hc_seat_project_label_wins_over_the_registry() {
        let mut sim = started(&[]);
        sim.send(2_000, MsgBody::StreamOpened { plane: HC });
        let effects = sim.send(2_100, hc_snapshot(vec![hc_seat(1, "alpha")]));
        let spec = spawns(&effects)[0];
        assert_eq!(spec.key, key(HC, "hcw1"));
        assert_eq!(spec.project, "alpha");
    }

    #[test]
    fn one_workspace_key_on_both_planes_refuses_both() {
        let mut sim = started(&[]);
        sim.send(100, MsgBody::StreamOpened { plane: HC });
        let mut shared = rex_seat(1);
        shared.ws = "shared".into();
        sim.send(
            200,
            MsgBody::PlaneSnapshot {
                plane: REX,
                result: Snapshot::Authoritative {
                    sessions: vec!["s1".into()],
                    seats: vec![shared],
                    scanned: vec!["s1".into()],
                },
            },
        );
        let mut other = hc_seat(1, "alpha");
        other.ws = "shared".into();
        let effects = sim.send(300, hc_snapshot(vec![other]));
        assert!(spawns(&effects).is_empty(), "{effects:?}");
        assert_eq!(audits(&effects, AuditKind::Refused), 1);
        assert_eq!(
            sim.state(&key(HC, "shared")),
            WsState::Refused(Refusal::KeyOnBothPlanes)
        );
        let rex = key(REX, "shared");
        sim.exit(400, &rex, 1, Some(1));
        let later = sim.send(5_000, MsgBody::Tick);
        assert!(spawns(&later).is_empty(), "{later:?}");
        assert_eq!(sim.state(&rex), WsState::Refused(Refusal::KeyOnBothPlanes));
    }

    #[test]
    fn refusal_predicate_table() {
        let cases: &[(&str, bool, Option<Refusal>)] = &[
            ("alpha", false, None),
            ("", false, Some(Refusal::EmptySlug)),
            ("12345", false, Some(Refusal::NumericSlug)),
            ("e2e-live-five", false, None),
            ("pumpscratch9", false, None),
            ("scratchy", false, None),
            ("alpha", true, Some(Refusal::EnvOptOut)),
            ("a1", false, None),
        ];
        for (project, no_ensure, want) in cases {
            assert_eq!(refusal(project, *no_ensure), *want, "{project} {no_ensure}");
        }
    }

    #[test]
    fn a_scratch_named_project_in_a_temp_dir_gets_a_child() {
        let mut reg = world_registry();
        reg.pins.insert(
            "BlueRidge".into(),
            BTreeSet::from(["e2e-live-five-matrix".to_string()]),
        );
        reg.dirs.insert(
            "e2e-live-five-matrix".into(),
            "/tmp/e2e-sandbox.x/proj".into(),
        );
        let mut sim = Sim::new();
        sim.send(0, boot_body(vec![]));
        sim.send(0, MsgBody::OwnerLease(OwnerLease::Held { epoch: 1 }));
        sim.send(0, MsgBody::RegistrySnapshot(reg));
        let effects = sim.send(500, rex_snapshot(&[1]));
        assert_eq!(spawns(&effects).len(), 1, "{effects:?}");
        assert_eq!(audits(&effects, AuditKind::Refused), 0);
    }

    #[test]
    fn a_refused_workspace_starts_when_its_seat_changes() {
        let mut reg = world_registry();
        reg.pins
            .insert("BlueRidge".into(), BTreeSet::from(["12345".to_string()]));
        reg.dirs.insert("12345".into(), "/work/12345".into());
        let mut sim = Sim::new();
        sim.send(0, boot_body(vec![]));
        sim.send(0, MsgBody::OwnerLease(OwnerLease::Held { epoch: 1 }));
        sim.send(0, MsgBody::RegistrySnapshot(reg));
        sim.send(500, rex_snapshot(&[1]));
        assert_eq!(
            sim.state(&rex_key(1)),
            WsState::Refused(Refusal::NumericSlug)
        );
        let effects = sim.send(600, MsgBody::RegistrySnapshot(world_registry()));
        assert_eq!(spawns(&effects).len(), 1, "{effects:?}");
    }

    #[test]
    fn the_no_ensure_opt_out_refuses_every_workspace() {
        let mut sim = Sim::new();
        sim.send(
            0,
            MsgBody::Boot(Boot {
                owner_id: "o".into(),
                exe: "e".into(),
                rows: vec![],
                temp_home: false,
                no_ensure: true,
            }),
        );
        sim.send(0, MsgBody::OwnerLease(OwnerLease::Held { epoch: 1 }));
        sim.send(0, MsgBody::RegistrySnapshot(world_registry()));
        let effects = sim.send(500, rex_snapshot(&[1]));
        assert!(spawns(&effects).is_empty());
        assert_eq!(sim.state(&rex_key(1)), WsState::Refused(Refusal::EnvOptOut));
    }

    #[test]
    fn backoff_doubles_from_two_seconds_to_the_cap() {
        let p = Policy::default();
        let got: Vec<Ms> = [1, 2, 3, 4, 8, 9, 10, 100, u32::MAX]
            .iter()
            .map(|a| backoff_ms(&p, *a))
            .collect();
        assert_eq!(
            got,
            vec![
                2_000, 4_000, 8_000, 16_000, 256_000, 300_000, 300_000, 300_000, 300_000
            ]
        );
        let flat = Policy {
            backoff_factor: 1,
            ..Policy::default()
        };
        assert_eq!(backoff_ms(&flat, u32::MAX), 2_000);
    }

    #[test]
    fn a_crash_backs_off_then_restarts_the_next_generation() {
        let mut sim = started(&[1]);
        let k = rex_key(1);
        let effects = sim.exit(10_000, &k, 1, Some(1));
        assert_eq!(sim.state(&k), WsState::Backoff);
        assert!(
            journal(&effects).contains(&&JournalOp::RetryAfter {
                key: k.clone(),
                generation: 1,
                attempts: 1,
                until_ms: 12_000,
            }),
            "{effects:?}"
        );
        assert!(
            spawns(&sim.send(11_999, MsgBody::Tick)).is_empty(),
            "too early"
        );
        let effects = sim.send(12_000, MsgBody::Tick);
        assert_eq!(spawns(&effects).len(), 1, "{effects:?}");
        assert_eq!(spawns(&effects)[0].generation, 2);
        assert!(
            journal(&effects)
                .iter()
                .any(|op| matches!(op, JournalOp::Start { generation: 2, .. }))
        );
        sim.ack_spawn(12_100, &k, 2, 555);
        let effects = sim.exit(20_000, &k, 2, Some(1));
        assert!(
            journal(&effects).iter().any(|op| matches!(
                op,
                JournalOp::RetryAfter {
                    attempts: 2,
                    until_ms: 24_000,
                    ..
                }
            )),
            "second crash waits four seconds: {effects:?}"
        );
    }

    #[test]
    fn the_eighth_crash_parks_with_one_dead_letter_and_one_captain_fact() {
        let mut sim = started(&[1]);
        let k = rex_key(1);
        let mut now = 10_000;
        for generation in 1..8u64 {
            let effects = sim.exit(now, &k, generation, Some(2));
            assert_eq!(
                sim.state(&k),
                WsState::Backoff,
                "crash {generation}: {effects:?}"
            );
            let until = sim.ws(&k).until_ms.expect("backoff end");
            let effects = sim.send(until, MsgBody::Tick);
            assert_eq!(
                spawns(&effects).len(),
                1,
                "restart {generation}: {effects:?}"
            );
            sim.ack_spawn(until + 1, &k, generation + 1, 600);
            now = until + 10;
        }
        let effects = sim.exit(now, &k, 8, Some(2));
        assert_eq!(sim.state(&k), WsState::Parked);
        assert_eq!(sim.ws(&k).attempts, 8);
        assert!(
            journal(&effects)
                .iter()
                .any(|op| matches!(op, JournalOp::DeadLetter { attempts: 8, .. })),
            "{effects:?}"
        );
        assert!(
            !journal(&effects)
                .iter()
                .any(|op| matches!(op, JournalOp::RetryAfter { .. }))
        );
        let facts = effects
            .iter()
            .filter(|e| matches!(e, Effect::CaptainFact { .. }))
            .count();
        assert_eq!(facts, 1, "{effects:?}");
        let later = sim.send(now + 3_600_000, MsgBody::Tick);
        assert!(spawns(&later).is_empty(), "parked stays parked");
    }

    #[test]
    fn a_nudge_unparks_and_resets_the_attempts() {
        let mut sim = started(&[1]);
        let k = rex_key(1);
        let mut now = 10_000;
        for generation in 1..8u64 {
            sim.exit(now, &k, generation, Some(2));
            let until = sim.ws(&k).until_ms.expect("backoff end");
            sim.send(until, MsgBody::Tick);
            sim.ack_spawn(until + 1, &k, generation + 1, 600);
            now = until + 10;
        }
        sim.exit(now, &k, 8, Some(2));
        assert_eq!(sim.state(&k), WsState::Parked);
        let effects = sim.send(now + 100, MsgBody::Nudge);
        assert_eq!(spawns(&effects).len(), 1, "{effects:?}");
        assert_eq!(spawns(&effects)[0].generation, 9);
        assert_eq!(sim.ws(&k).attempts, 0);
    }

    #[test]
    fn an_exit_for_an_older_generation_changes_nothing() {
        let mut sim = started(&[1]);
        let k = rex_key(1);
        sim.exit(10_000, &k, 1, Some(1));
        sim.send(12_000, MsgBody::Tick);
        sim.ack_spawn(12_100, &k, 2, 700);
        let before = sim.ws(&k).clone();
        let effects = sim.exit(13_000, &k, 1, Some(1));
        assert_eq!(
            *sim.ws(&k),
            before,
            "stale exit must not touch the live generation"
        );
        assert!(journal(&effects).is_empty(), "{effects:?}");
        assert_eq!(audits(&effects, AuditKind::StaleChildMessage), 1);
    }

    #[test]
    fn a_second_exit_for_the_same_generation_counts_once() {
        let mut sim = started(&[1]);
        let k = rex_key(1);
        sim.exit(10_000, &k, 1, Some(1));
        let effects = sim.exit(10_001, &k, 1, Some(1));
        assert_eq!(sim.ws(&k).attempts, 1);
        assert!(journal(&effects).is_empty(), "{effects:?}");
    }

    #[test]
    fn exit_codes_map_to_classes() {
        assert_eq!(ExitClass::of(Some(0)), ExitClass::Retired);
        assert_eq!(ExitClass::of(Some(75)), ExitClass::LeaseHeld);
        assert_eq!(ExitClass::of(Some(76)), ExitClass::StaleBinary);
        assert_eq!(ExitClass::of(Some(1)), ExitClass::Crash);
        assert_eq!(ExitClass::of(Some(101)), ExitClass::Crash);
        assert_eq!(ExitClass::of(None), ExitClass::Crash);
    }

    #[test]
    fn a_self_retired_child_settles_succeeded_and_is_not_restarted() {
        let mut sim = started(&[1]);
        let k = rex_key(1);
        let effects = sim.exit(10_000, &k, 1, Some(0));
        assert_eq!(sim.state(&k), WsState::Retired);
        assert!(
            journal(&effects).iter().any(|op| matches!(
                op,
                JournalOp::Settle {
                    outcome: Settle::Succeeded,
                    generation: 1,
                    ..
                }
            )),
            "{effects:?}"
        );
        assert!(spawns(&sim.send(10_001, MsgBody::Tick)).is_empty());
    }

    #[test]
    fn a_stale_binary_exit_restarts_at_once_without_counting_an_attempt() {
        let mut sim = started(&[1]);
        let k = rex_key(1);
        let effects = sim.exit(10_000, &k, 1, Some(76));
        assert_eq!(sim.ws(&k).attempts, 0);
        assert_eq!(spawns(&effects).len(), 1, "{effects:?}");
        assert_eq!(spawns(&effects)[0].generation, 2);
    }

    #[test]
    fn a_lease_held_exit_counts_as_a_crash() {
        let mut sim = started(&[1]);
        let k = rex_key(1);
        sim.exit(10_000, &k, 1, Some(75));
        assert_eq!(sim.state(&k), WsState::Backoff);
        assert_eq!(sim.ws(&k).attempts, 1);
    }

    #[test]
    fn a_failed_spawn_is_a_crash() {
        let mut sim = Sim::new();
        sim.send(0, boot_body(vec![]));
        sim.send(0, MsgBody::OwnerLease(OwnerLease::Held { epoch: 1 }));
        sim.send(0, MsgBody::RegistrySnapshot(world_registry()));
        sim.send(500, rex_snapshot(&[1]));
        let k = rex_key(1);
        let effects = sim.send(
            600,
            MsgBody::SpawnFailed {
                ws: k.clone(),
                generation: 1,
                reason: "no exe".into(),
            },
        );
        assert_eq!(sim.state(&k), WsState::Backoff);
        assert!(
            journal(&effects)
                .iter()
                .any(|op| matches!(op, JournalOp::RetryAfter { attempts: 1, .. })),
            "{effects:?}"
        );
    }

    #[test]
    fn a_fresh_child_lease_heartbeats_the_journal_every_thirty_seconds() {
        let mut sim = started(&[1]);
        let k = rex_key(1);
        let lease = |at: Ms| MsgBody::LeaseObserved {
            ws: k.clone(),
            lease: Some(ChildLease {
                pid: 101,
                heartbeat_ms: at,
            }),
            pid_alive: true,
        };
        let first = sim.send(2_000, lease(2_000));
        assert!(journal(&first).is_empty(), "{first:?}");
        let early = sim.send(31_000, lease(31_000));
        assert!(journal(&early).is_empty(), "{early:?}");
        let due = sim.send(31_500, lease(31_500));
        assert!(
            journal(&due).contains(&&JournalOp::Heartbeat {
                key: k.clone(),
                generation: 1
            }),
            "{due:?}"
        );
        let again = sim.send(31_600, lease(31_600));
        assert!(journal(&again).is_empty(), "{again:?}");
    }

    #[test]
    fn a_dead_lease_on_a_running_child_is_a_crash() {
        let mut sim = started(&[1]);
        let k = rex_key(1);
        sim.send(
            200_000,
            MsgBody::LeaseObserved {
                ws: k.clone(),
                lease: None,
                pid_alive: false,
            },
        );
        assert_eq!(sim.state(&k), WsState::Backoff);
    }

    #[test]
    fn leases_are_read_for_running_children_on_the_heartbeat_period() {
        let mut sim = started(&[1]);
        let effects = sim.send(40_000, MsgBody::Tick);
        assert!(
            effects
                .iter()
                .any(|e| matches!(e, Effect::ReadLeases { keys } if keys.contains(&rex_key(1)))),
            "{effects:?}"
        );
    }

    fn two_running() -> Sim {
        started(&[1, 2])
    }

    #[test]
    fn retire_needs_three_own_plane_absences_spanning_ninety_seconds() {
        let mut sim = two_running();
        let gone = rex_key(2);
        sim.send(10_000, rex_snapshot(&[1]));
        sim.send(55_000, rex_snapshot(&[1]));
        assert_eq!(
            sim.state(&gone),
            WsState::Running,
            "two absences are not enough"
        );
        let effects = sim.send(100_000, rex_snapshot(&[1]));
        assert_eq!(sim.state(&gone), WsState::Retiring, "{effects:?}");
        assert_eq!(stops(&effects), vec![(&gone, StopHow::Term)]);
    }

    #[test]
    fn two_absences_never_retire_however_far_apart() {
        let mut sim = two_running();
        sim.send(10_000, rex_snapshot(&[1]));
        sim.send(400_000, rex_snapshot(&[1]));
        sim.send(900_000, MsgBody::Tick);
        assert_eq!(sim.state(&rex_key(2)), WsState::Running);
    }

    #[test]
    fn three_quick_absences_do_not_retire() {
        let mut sim = two_running();
        let gone = rex_key(2);
        sim.send(10_000, rex_snapshot(&[1]));
        sim.send(15_000, rex_snapshot(&[1]));
        sim.send(20_000, rex_snapshot(&[1]));
        sim.send(200_000, MsgBody::Tick);
        assert_eq!(sim.state(&gone), WsState::Running);
        assert_eq!(sim.ws(&gone).absent_snapshots, 3);
    }

    #[test]
    fn a_present_snapshot_resets_the_streak() {
        let mut sim = two_running();
        let gone = rex_key(2);
        sim.send(10_000, rex_snapshot(&[1]));
        sim.send(50_000, rex_snapshot(&[1]));
        sim.send(60_000, rex_snapshot(&[1, 2]));
        sim.send(120_000, rex_snapshot(&[1]));
        sim.send(180_000, rex_snapshot(&[1]));
        assert_eq!(sim.state(&gone), WsState::Running);
        assert_eq!(sim.ws(&gone).absent_snapshots, 2);
    }

    #[test]
    fn an_unreadable_snapshot_resets_the_streak() {
        let mut sim = two_running();
        let gone = rex_key(2);
        sim.send(10_000, rex_snapshot(&[1]));
        sim.send(50_000, rex_snapshot(&[1]));
        sim.send(60_000, unreadable(REX));
        assert_eq!(sim.ws(&gone).absent_snapshots, 0);
        sim.send(120_000, rex_snapshot(&[1]));
        sim.send(180_000, rex_snapshot(&[1]));
        assert_eq!(sim.state(&gone), WsState::Running);
    }

    #[test]
    fn an_empty_plane_list_is_unreadable_and_never_retires() {
        let mut sim = started(&[1]);
        let k = rex_key(1);
        let empty = MsgBody::PlaneSnapshot {
            plane: REX,
            result: Snapshot::Authoritative {
                sessions: vec![],
                seats: vec![],
                scanned: vec![],
            },
        };
        for i in 1..=10u64 {
            let effects = sim.send(i * 40_000, empty.clone());
            assert!(stops(&effects).is_empty(), "{effects:?}");
        }
        assert_eq!(sim.state(&k), WsState::Running);
        assert_eq!(sim.ws(&k).absent_snapshots, 0);
        assert_eq!(sim.plane_state(REX), PlaneState::Degraded);
    }

    #[test]
    fn an_hc_snapshot_cannot_retire_a_rex_workspace() {
        let mut sim = two_running();
        sim.send(100, MsgBody::StreamOpened { plane: HC });
        for i in 1..=6u64 {
            sim.send(i * 40_000, hc_snapshot(vec![hc_seat(9, "alpha")]));
        }
        assert_eq!(sim.state(&rex_key(1)), WsState::Running);
        assert_eq!(sim.state(&rex_key(2)), WsState::Running);
        assert_eq!(sim.ws(&rex_key(2)).absent_snapshots, 0);
    }

    #[test]
    fn a_rex_snapshot_cannot_retire_an_hc_workspace() {
        let mut sim = two_running();
        sim.send(100, MsgBody::StreamOpened { plane: HC });
        sim.send(200, hc_snapshot(vec![hc_seat(1, "alpha")]));
        let hc = key(HC, "hcw1");
        for i in 1..=6u64 {
            sim.send(i * 40_000, rex_snapshot(&[1, 2]));
        }
        assert_ne!(sim.state(&hc), WsState::Retiring);
        assert_eq!(sim.ws(&hc).absent_snapshots, 0);
    }

    #[test]
    fn a_degraded_plane_starts_and_stops_nothing() {
        let mut sim = two_running();
        let gone = rex_key(2);
        sim.send(10_000, rex_snapshot(&[1]));
        sim.send(50_000, rex_snapshot(&[1]));
        for i in 0..3 {
            sim.send(60_000 + i, unreadable(REX));
        }
        assert_eq!(sim.plane_state(REX), PlaneState::Degraded);
        let k = rex_key(1);
        sim.exit(61_000, &k, 1, Some(1));
        let effects = sim.send(1_000_000, MsgBody::Tick);
        assert!(
            spawns(&effects).is_empty(),
            "no restart while degraded: {effects:?}"
        );
        assert!(stops(&effects).is_empty());
        assert_eq!(sim.state(&gone), WsState::Running);
        assert_eq!(sim.state(&k), WsState::Backoff);
    }

    #[test]
    fn recovery_from_degraded_resumes_starts() {
        let mut sim = two_running();
        let k = rex_key(1);
        for i in 0..3 {
            sim.send(60_000 + i, unreadable(REX));
        }
        sim.exit(61_000, &k, 1, Some(1));
        let effects = sim.send(1_000_000, rex_snapshot(&[1, 2]));
        assert_ne!(sim.plane_state(REX), PlaneState::Degraded);
        assert_eq!(spawns(&effects).len(), 1, "{effects:?}");
    }

    #[test]
    fn retiring_stops_then_kills_then_retires_on_exit() {
        let mut sim = two_running();
        let gone = rex_key(2);
        sim.send(10_000, rex_snapshot(&[1]));
        sim.send(55_000, rex_snapshot(&[1]));
        let effects = sim.send(100_000, rex_snapshot(&[1]));
        assert_eq!(stops(&effects), vec![(&gone, StopHow::Term)]);
        assert!(
            journal(&effects).contains(&&JournalOp::Cancel {
                key: gone.clone(),
                generation: 1
            }),
            "{effects:?}"
        );
        let quiet = sim.send(105_000, MsgBody::Tick);
        assert!(stops(&quiet).is_empty(), "term is sent once");
        let kill = sim.send(110_000, MsgBody::Tick);
        assert_eq!(stops(&kill), vec![(&gone, StopHow::Kill)]);
        let done = sim.send(
            111_000,
            MsgBody::ChildStopped {
                ws: gone.clone(),
                generation: 1,
            },
        );
        assert_eq!(sim.state(&gone), WsState::Retired);
        assert!(
            done.contains(&Effect::RetireWorkspace {
                key: gone.clone(),
                state_key: "session:s2".into()
            }),
            "{done:?}"
        );
        assert!(journal(&done).iter().any(|op| matches!(
            op,
            JournalOp::Settle {
                outcome: Settle::Cancelled,
                ..
            }
        )));
    }

    #[test]
    fn a_workspace_without_a_child_retires_without_a_stop() {
        let mut sim = two_running();
        let gone = rex_key(2);
        sim.send(10_000, rex_snapshot(&[1]));
        sim.send(55_000, rex_snapshot(&[1]));
        sim.exit(99_000, &gone, 1, Some(1));
        let effects = sim.send(100_000, rex_snapshot(&[1]));
        assert!(stops(&effects).is_empty(), "{effects:?}");
        assert_eq!(sim.state(&gone), WsState::Retired);
        assert!(
            effects
                .iter()
                .any(|e| matches!(e, Effect::RetireWorkspace { key, .. } if *key == gone))
        );
    }

    #[test]
    fn a_retired_workspace_that_reappears_starts_again() {
        let mut sim = two_running();
        let gone = rex_key(2);
        sim.send(10_000, rex_snapshot(&[1]));
        sim.send(55_000, rex_snapshot(&[1]));
        sim.exit(99_000, &gone, 1, Some(1));
        sim.send(100_000, rex_snapshot(&[1]));
        assert_eq!(sim.state(&gone), WsState::Retired);
        let effects = sim.send(130_000, rex_snapshot(&[1, 2]));
        assert!(
            spawns(&effects)
                .iter()
                .any(|s| s.key == gone && s.generation == 2),
            "{effects:?}"
        );
    }

    fn probe(session: &str, result: Probe) -> MsgBody {
        MsgBody::SessionProbe {
            plane: REX,
            session: session.into(),
            result,
        }
    }

    fn destroyed(session: &str) -> MsgBody {
        MsgBody::PlaneHint {
            plane: REX,
            hint: Hint::SessionDestroyed {
                session: session.into(),
            },
        }
    }

    #[test]
    fn the_last_workspace_retires_after_two_typed_not_found_probes() {
        let mut sim = started(&[1]);
        let k = rex_key(1);
        sim.send(10_000, destroyed("s1"));
        let effects = sim.send(12_000, MsgBody::Tick);
        assert!(
            effects.contains(&Effect::ProbeSession {
                plane: REX,
                session: "s1".into()
            }),
            "{effects:?}"
        );
        sim.send(12_100, probe("s1", Probe::NotFound));
        assert_eq!(sim.state(&k), WsState::Running, "one miss is not enough");
        let early = sim.send(14_000, MsgBody::Tick);
        assert!(
            !early
                .iter()
                .any(|e| matches!(e, Effect::ProbeSession { .. })),
            "probe interval"
        );
        let second = sim.send(17_100, MsgBody::Tick);
        assert!(
            second
                .iter()
                .any(|e| matches!(e, Effect::ProbeSession { .. })),
            "{second:?}"
        );
        let effects = sim.send(17_200, probe("s1", Probe::NotFound));
        assert_eq!(sim.state(&k), WsState::Retiring);
        assert_eq!(stops(&effects), vec![(&k, StopHow::Term)]);
    }

    #[test]
    fn an_unreadable_probe_resets_the_not_found_count() {
        let mut sim = started(&[1]);
        let k = rex_key(1);
        sim.send(10_000, destroyed("s1"));
        sim.send(12_000, MsgBody::Tick);
        sim.send(12_100, probe("s1", Probe::NotFound));
        sim.send(12_200, probe("s1", Probe::Unreadable));
        sim.send(17_300, MsgBody::Tick);
        sim.send(17_400, probe("s1", Probe::NotFound));
        assert_eq!(sim.state(&k), WsState::Running);
    }

    #[test]
    fn a_present_probe_clears_the_destroyed_hint() {
        let mut sim = started(&[1]);
        sim.send(10_000, destroyed("s1"));
        sim.send(12_000, MsgBody::Tick);
        sim.send(12_100, probe("s1", Probe::Present));
        let later = sim.send(30_000, MsgBody::Tick);
        assert!(
            !later
                .iter()
                .any(|e| matches!(e, Effect::ProbeSession { .. })),
            "{later:?}"
        );
    }

    #[test]
    fn a_workspace_that_is_not_the_last_is_never_probed() {
        let mut sim = two_running();
        sim.send(10_000, destroyed("s1"));
        let effects = sim.send(12_000, MsgBody::Tick);
        assert!(
            !effects
                .iter()
                .any(|e| matches!(e, Effect::ProbeSession { .. })),
            "{effects:?}"
        );
    }

    #[test]
    fn probes_wait_for_a_streaming_plane() {
        let mut sim = started(&[1]);
        sim.send(10_000, destroyed("s1"));
        sim.send(
            10_500,
            MsgBody::StreamEnded {
                plane: REX,
                reason: StreamEnd::Closed,
            },
        );
        let effects = sim.send(12_000, MsgBody::Tick);
        assert!(
            !effects
                .iter()
                .any(|e| matches!(e, Effect::ProbeSession { .. })),
            "{effects:?}"
        );
    }

    #[test]
    fn only_session_block_and_program_status_events_are_hints() {
        assert_eq!(
            rex_hint("session_created", "s1"),
            Some(Hint::SessionCreated {
                session: "s1".into()
            })
        );
        assert_eq!(
            rex_hint("session_destroyed", "s1"),
            Some(Hint::SessionDestroyed {
                session: "s1".into()
            })
        );
        for t in ["block_created", "block_closed"] {
            assert_eq!(
                rex_hint(t, "s1"),
                Some(Hint::BlockChanged {
                    session: "s1".into()
                })
            );
        }
        assert_eq!(
            rex_hint("program_status_changed", "s1"),
            Some(Hint::ProgramStatusChanged {
                session: "s1".into()
            })
        );
        for t in [
            "client_joined",
            "client_left",
            "client_connected",
            "client_disconnected",
            "client_anything",
            "session_event",
            "block_focused",
            "",
        ] {
            assert_eq!(rex_hint(t, "s1"), None, "{t}");
        }
    }

    #[test]
    fn hints_inside_the_debounce_window_make_one_listing() {
        let mut sim = started(&[1]);
        let created = |s: &str| MsgBody::PlaneHint {
            plane: REX,
            hint: Hint::SessionCreated { session: s.into() },
        };
        let first = sim.send(10_000, created("s9"));
        assert!(
            lists(&first, REX, ListScope::Sessions).is_empty(),
            "{first:?}"
        );
        assert!(
            first.contains(&Effect::ArmTimer { at_ms: 12_000 }),
            "{first:?}"
        );
        let second = sim.send(10_500, created("s9"));
        assert!(lists(&second, REX, ListScope::Sessions).is_empty());
        let due = sim.send(12_000, MsgBody::Tick);
        assert_eq!(lists(&due, REX, ListScope::Sessions).len(), 1, "{due:?}");
        assert_eq!(
            lists(&due, REX, ListScope::Blocks),
            vec![Some("s9")],
            "{due:?}"
        );
        let after = sim.send(12_000, MsgBody::Tick);
        assert!(lists(&after, REX, ListScope::Sessions).is_empty());
    }

    #[test]
    fn a_block_hint_lists_the_blocks_of_that_session_only() {
        let mut sim = started(&[1, 2]);
        sim.send(
            10_000,
            MsgBody::PlaneHint {
                plane: REX,
                hint: Hint::BlockChanged {
                    session: "s2".into(),
                },
            },
        );
        let due = sim.send(12_000, MsgBody::Tick);
        assert_eq!(
            lists(&due, REX, ListScope::Blocks),
            vec![Some("s2")],
            "{due:?}"
        );
    }

    #[test]
    fn block_listings_stop_once_the_blocks_arrive() {
        let mut sim = started(&[1]);
        sim.send(
            10_000,
            MsgBody::PlaneHint {
                plane: REX,
                hint: Hint::SessionCreated {
                    session: "s5".into(),
                },
            },
        );
        sim.send(12_000, MsgBody::Tick);
        sim.send(
            12_100,
            MsgBody::BlocksListed {
                plane: REX,
                session: "s5".into(),
                result: Blocks::Seats(
                    vec![rex_seat(2)]
                        .into_iter()
                        .map(|mut r| {
                            r.session = "s5".into();
                            r.ws = "session:s5".into();
                            r
                        })
                        .collect(),
                ),
            },
        );
        let round = sim.send(72_000, MsgBody::Tick);
        assert!(
            lists(&round, REX, ListScope::Blocks).is_empty(),
            "{round:?}"
        );
    }

    #[test]
    fn a_resync_is_one_sessions_listing_and_no_block_listing() {
        let mut sim = started(&[1, 2]);
        let one = sim.send(60_000, MsgBody::Tick);
        assert_eq!(lists(&one, REX, ListScope::Sessions).len(), 1, "{one:?}");
        assert!(lists(&one, REX, ListScope::Blocks).is_empty(), "{one:?}");
        let quiet = sim.send(90_000, MsgBody::Tick);
        assert!(
            lists(&quiet, REX, ListScope::Sessions).is_empty(),
            "{quiet:?}"
        );
        let two = sim.send(120_000, MsgBody::Tick);
        assert_eq!(lists(&two, REX, ListScope::Sessions).len(), 1);
        assert!(lists(&two, REX, ListScope::Blocks).is_empty());
    }

    #[test]
    fn a_new_session_in_a_snapshot_gets_one_block_listing_at_once() {
        let mut sim = started(&[1]);
        let snapshot = sim.send(
            30_000,
            MsgBody::PlaneSnapshot {
                plane: REX,
                result: Snapshot::Authoritative {
                    sessions: vec!["s1".into(), "s7".into()],
                    seats: vec![],
                    scanned: vec![],
                },
            },
        );
        assert_eq!(
            lists(&snapshot, REX, ListScope::Blocks),
            vec![Some("s7")],
            "{snapshot:?}"
        );
        let round = sim.send(60_000, MsgBody::Tick);
        assert!(
            lists(&round, REX, ListScope::Blocks).is_empty(),
            "one listing per new session: {round:?}"
        );
    }

    #[test]
    fn a_failed_first_listing_is_retried_on_the_next_round() {
        let mut sim = started(&[1]);
        sim.send(
            30_000,
            MsgBody::PlaneSnapshot {
                plane: REX,
                result: Snapshot::Authoritative {
                    sessions: vec!["s1".into(), "s7".into()],
                    seats: vec![],
                    scanned: vec![],
                },
            },
        );
        sim.send(
            30_100,
            MsgBody::BlocksListed {
                plane: REX,
                session: "s7".into(),
                result: Blocks::Unreadable {
                    reason: "rex down".into(),
                },
            },
        );
        let round = sim.send(60_000, MsgBody::Tick);
        assert_eq!(
            lists(&round, REX, ListScope::Blocks),
            vec![Some("s7")],
            "{round:?}"
        );
    }

    #[test]
    fn the_ten_minute_sweep_lists_every_known_session() {
        let mut sim = started(&[1, 2]);
        let sweep = sim.send(600_000, MsgBody::Tick);
        let mut blocks = lists(&sweep, REX, ListScope::Blocks);
        blocks.sort();
        assert_eq!(blocks, vec![Some("s1"), Some("s2")], "{sweep:?}");
    }

    #[test]
    fn a_stream_open_forces_a_listing_so_no_event_is_missed() {
        let mut sim = Sim::new();
        sim.send(0, boot_body(vec![]));
        sim.send(0, MsgBody::OwnerLease(OwnerLease::Held { epoch: 1 }));
        sim.send(100, MsgBody::StreamOpened { plane: REX });
        assert_eq!(sim.plane_state(REX), PlaneState::Streaming);
        let effects = sim.send(100, MsgBody::Tick);
        let _ = effects;
        let mut fresh = Sim::new();
        fresh.send(0, boot_body(vec![]));
        let held = fresh.send(0, MsgBody::OwnerLease(OwnerLease::Held { epoch: 1 }));
        assert!(held.contains(&Effect::Subscribe { plane: REX }));
        let opened = fresh.send(100, MsgBody::StreamOpened { plane: REX });
        assert_eq!(
            lists(&opened, REX, ListScope::Sessions).len(),
            1,
            "{opened:?}"
        );
    }

    #[test]
    fn a_stream_end_polls_every_fifteen_seconds_and_resubscribes_with_backoff() {
        let mut sim = started(&[1]);
        sim.send(
            2_000,
            MsgBody::StreamEnded {
                plane: REX,
                reason: StreamEnd::Closed,
            },
        );
        assert_eq!(sim.plane_state(REX), PlaneState::Polling);
        assert!(
            !sim.send(3_999, MsgBody::Tick)
                .contains(&Effect::Subscribe { plane: REX })
        );
        let sub = sim.send(4_000, MsgBody::Tick);
        assert!(sub.contains(&Effect::Subscribe { plane: REX }), "{sub:?}");
        sim.send(
            4_100,
            MsgBody::StreamEnded {
                plane: REX,
                reason: StreamEnd::Closed,
            },
        );
        assert!(
            !sim.send(8_099, MsgBody::Tick)
                .contains(&Effect::Subscribe { plane: REX })
        );
        assert!(
            sim.send(8_100, MsgBody::Tick)
                .contains(&Effect::Subscribe { plane: REX }),
            "second wait is four seconds"
        );
        let poll = sim.send(17_000, MsgBody::Tick);
        assert_eq!(lists(&poll, REX, ListScope::Sessions).len(), 1, "{poll:?}");
        sim.send(17_100, MsgBody::StreamOpened { plane: REX });
        assert_eq!(sim.plane_state(REX), PlaneState::Streaming);
    }

    #[test]
    fn a_stream_end_changes_no_child() {
        let mut sim = started(&[1]);
        let effects = sim.send(
            2_000,
            MsgBody::StreamEnded {
                plane: REX,
                reason: StreamEnd::Closed,
            },
        );
        assert!(stops(&effects).is_empty() && spawns(&effects).is_empty());
        assert_eq!(sim.state(&rex_key(1)), WsState::Running);
    }

    #[test]
    fn an_unavailable_plane_is_absent_and_lists_nothing() {
        let mut sim = Sim::new();
        sim.send(0, boot_body(vec![]));
        sim.send(0, MsgBody::OwnerLease(OwnerLease::Held { epoch: 1 }));
        sim.send(
            10,
            MsgBody::StreamEnded {
                plane: HC,
                reason: StreamEnd::Unavailable,
            },
        );
        assert_eq!(sim.plane_state(HC), PlaneState::Absent);
        let effects = sim.send(60_000, MsgBody::Tick);
        assert!(
            lists(&effects, HC, ListScope::Sessions).is_empty(),
            "{effects:?}"
        );
    }

    #[test]
    fn three_unreadable_snapshots_degrade_and_an_authoritative_one_recovers() {
        let mut sim = started(&[1]);
        for i in 0..2 {
            let e = sim.send(2_000 + i, unreadable(REX));
            assert_eq!(audits(&e, AuditKind::PlaneDegraded), 0);
        }
        assert_ne!(sim.plane_state(REX), PlaneState::Degraded);
        let e = sim.send(2_010, unreadable(REX));
        assert_eq!(sim.plane_state(REX), PlaneState::Degraded);
        assert_eq!(audits(&e, AuditKind::PlaneDegraded), 1);
        sim.send(3_000, rex_snapshot(&[1]));
        assert_eq!(sim.plane_state(REX), PlaneState::Streaming);
    }

    fn in_flight(n: u32, generation: u64, attempts: u32, expired: bool) -> JournalRow {
        JournalRow {
            key: rex_key(n),
            generation,
            attempts,
            status: RowStatus::InFlight,
            lease_expired: expired,
        }
    }

    fn booted_with(rows: Vec<JournalRow>) -> (Sim, Vec<Effect>) {
        let mut sim = Sim::new();
        let effects = sim.send(0, boot_body(rows));
        sim.send(0, MsgBody::OwnerLease(OwnerLease::Held { epoch: 2 }));
        sim.send(0, MsgBody::RegistrySnapshot(world_registry()));
        (sim, effects)
    }

    #[test]
    fn an_in_flight_row_with_an_expired_lease_becomes_unknown_and_never_respawns() {
        let mut sim = Sim::new();
        let boot = sim.send(0, boot_body(vec![in_flight(1, 3, 1, true)]));
        let held = sim.send(0, MsgBody::OwnerLease(OwnerLease::Held { epoch: 2 }));
        sim.send(0, MsgBody::RegistrySnapshot(world_registry()));
        let k = rex_key(1);
        assert!(
            journal(&boot).contains(&&JournalOp::ExpireLease {
                key: k.clone(),
                generation: 3
            }),
            "{boot:?}"
        );
        assert_eq!(sim.state(&k), WsState::Unknown);
        let effects = sim.send(500, rex_snapshot(&[1]));
        assert!(
            spawns(&effects).is_empty(),
            "unknown is not settled by default: {effects:?}"
        );
        assert!(
            held.iter()
                .any(|e| matches!(e, Effect::ReadLeases { keys } if keys.contains(&k))),
            "{held:?}"
        );
    }

    #[test]
    fn a_live_child_lease_adopts_the_child_under_the_next_generation() {
        let (mut sim, _) = booted_with(vec![in_flight(1, 3, 1, true)]);
        let k = rex_key(1);
        sim.send(500, rex_snapshot(&[1]));
        let effects = sim.send(
            1_000,
            MsgBody::LeaseObserved {
                ws: k.clone(),
                lease: Some(ChildLease {
                    pid: 77,
                    heartbeat_ms: 900,
                }),
                pid_alive: true,
            },
        );
        assert_eq!(sim.state(&k), WsState::Running);
        assert_eq!(sim.ws(&k).pid, Some(77));
        assert_eq!(sim.ws(&k).generation, 4);
        assert!(
            journal(&effects).contains(&&JournalOp::Adopt {
                key: k.clone(),
                generation: 4
            }),
            "{effects:?}"
        );
        assert!(spawns(&effects).is_empty());
        assert_eq!(audits(&effects, AuditKind::Adopted), 1);
    }

    #[test]
    fn a_dead_child_lease_backs_off_from_the_stored_attempts() {
        let (mut sim, _) = booted_with(vec![in_flight(1, 3, 1, true)]);
        let k = rex_key(1);
        sim.send(500, rex_snapshot(&[1]));
        let effects = sim.send(
            1_000,
            MsgBody::LeaseObserved {
                ws: k.clone(),
                lease: None,
                pid_alive: false,
            },
        );
        assert_eq!(sim.state(&k), WsState::Backoff);
        assert_eq!(sim.ws(&k).attempts, 2);
        assert!(
            journal(&effects).iter().any(|op| matches!(
                op,
                JournalOp::RetryAfter {
                    attempts: 2,
                    until_ms: 5_000,
                    ..
                }
            )),
            "{effects:?}"
        );
        let restart = sim.send(5_000, MsgBody::Tick);
        assert_eq!(spawns(&restart)[0].generation, 4, "{restart:?}");
    }

    #[test]
    fn a_parked_backoff_row_keeps_its_deadline_across_a_restart() {
        let row = JournalRow {
            key: rex_key(1),
            generation: 5,
            attempts: 3,
            status: RowStatus::RetryParked { until_ms: 50_000 },
            lease_expired: false,
        };
        let (mut sim, _) = booted_with(vec![row]);
        let k = rex_key(1);
        sim.send(500, rex_snapshot(&[1]));
        assert_eq!(sim.state(&k), WsState::Backoff);
        assert!(spawns(&sim.send(49_999, MsgBody::Tick)).is_empty());
        let effects = sim.send(50_000, MsgBody::Tick);
        assert_eq!(spawns(&effects)[0].generation, 6, "{effects:?}");
        assert_eq!(sim.ws(&k).attempts, 3);
    }

    #[test]
    fn terminal_boot_rows_keep_their_generation_so_the_next_start_is_newer() {
        let terminal = |n: u32, generation: u64, status: RowStatus| JournalRow {
            key: rex_key(n),
            generation,
            attempts: 0,
            status,
            lease_expired: false,
        };
        let (mut sim, _) = booted_with(vec![
            terminal(1, 4, RowStatus::Succeeded),
            terminal(2, 6, RowStatus::Cancelled),
        ]);
        assert_eq!(sim.ws(&rex_key(1)).generation, 4);
        assert_eq!(sim.ws(&rex_key(2)).generation, 6);
        let effects = sim.send(500, rex_snapshot(&[1, 2]));
        let started: Vec<(WsKey, u64)> = spawns(&effects)
            .iter()
            .map(|s| (s.key.clone(), s.generation))
            .collect();
        assert!(started.contains(&(rex_key(1), 5)), "{effects:?}");
        assert!(started.contains(&(rex_key(2), 7)), "{effects:?}");
    }

    #[test]
    fn a_dead_letter_row_stays_parked_and_a_settled_row_keeps_only_its_generation() {
        let dead = JournalRow {
            key: rex_key(1),
            generation: 9,
            attempts: 8,
            status: RowStatus::DeadLettered,
            lease_expired: false,
        };
        let done = JournalRow {
            key: rex_key(2),
            generation: 2,
            attempts: 0,
            status: RowStatus::Succeeded,
            lease_expired: false,
        };
        let (mut sim, _) = booted_with(vec![dead, done]);
        assert_eq!(sim.state(&rex_key(1)), WsState::Parked);
        assert_eq!(sim.state(&rex_key(2)), WsState::Retired);
        let effects = sim.send(500, rex_snapshot(&[1]));
        assert!(spawns(&effects).is_empty(), "{effects:?}");
    }

    #[test]
    fn deciding_twice_at_the_same_instant_emits_nothing_new() {
        let mut sim = started(&[1, 2]);
        sim.send(12_000, MsgBody::Tick);
        let again = sim.send(12_000, MsgBody::Tick);
        assert!(again.is_empty(), "{again:?}");
    }

    #[test]
    fn the_timer_names_the_earliest_future_deadline_once() {
        let mut sim = started(&[1]);
        let effects = sim.send(1_600, MsgBody::Tick);
        let _ = effects;
        let armed = sim.m.armed_timer_ms.expect("a timer is armed");
        assert!(armed > 1_600);
        let again = sim.send(1_700, MsgBody::Tick);
        assert!(
            !again.iter().any(|e| matches!(e, Effect::ArmTimer { .. })),
            "unchanged deadline: {again:?}"
        );
        sim.send(
            10_000,
            MsgBody::PlaneHint {
                plane: REX,
                hint: Hint::SessionCreated {
                    session: "s9".into(),
                },
            },
        );
        assert_eq!(sim.m.armed_timer_ms, Some(12_000));
    }

    fn script() -> Vec<Msg> {
        let mut log = vec![
            Msg::new(0, boot_body(vec![])),
            Msg::new(0, MsgBody::OwnerLease(OwnerLease::Held { epoch: 1 })),
            Msg::new(0, MsgBody::StreamOpened { plane: REX }),
            Msg::new(0, MsgBody::RegistrySnapshot(world_registry())),
            Msg::new(1_000, rex_snapshot(&[1, 2])),
            Msg::new(
                1_500,
                MsgBody::ChildSpawned {
                    ws: rex_key(1),
                    generation: 1,
                    pid: 11,
                },
            ),
            Msg::new(
                5_000,
                MsgBody::ChildExited {
                    ws: rex_key(1),
                    generation: 1,
                    code: Some(1),
                },
            ),
            Msg::new(7_000, MsgBody::Tick),
            Msg::new(40_000, rex_snapshot(&[1])),
            Msg::new(80_000, rex_snapshot(&[1])),
            Msg::new(130_000, rex_snapshot(&[1])),
            Msg::new(131_000, MsgBody::Tick),
        ];
        log.push(Msg::new(140_000, MsgBody::Nudge));
        log
    }

    #[test]
    fn the_same_message_log_gives_the_same_effects() {
        let run = || {
            let mut model = Model::default();
            let mut all = Vec::new();
            for msg in script() {
                let (next, effects) = tick(&model, &msg);
                model = next;
                all.push(effects);
            }
            (model, all)
        };
        assert_eq!(run(), run());
    }

    #[test]
    fn tick_leaves_its_input_model_untouched() {
        let sim = started(&[1]);
        let before = sim.m.clone();
        let _ = tick(&sim.m, &Msg::new(99_000, MsgBody::Nudge));
        assert_eq!(sim.m, before);
    }

    #[test]
    fn a_hint_alone_never_starts_or_stops_a_child() {
        let mut sim = started(&[1]);
        for (i, hint) in [
            Hint::SessionCreated {
                session: "s3".into(),
            },
            Hint::SessionDestroyed {
                session: "s1".into(),
            },
            Hint::BlockChanged {
                session: "s1".into(),
            },
            Hint::ProgramStatusChanged {
                session: "s1".into(),
            },
        ]
        .into_iter()
        .enumerate()
        {
            let at = 10_000 + i as u64 * 100;
            let effects = sim.send(at, MsgBody::PlaneHint { plane: REX, hint });
            assert!(
                spawns(&effects).is_empty() && stops(&effects).is_empty(),
                "{effects:?}"
            );
            assert!(only_timer(&effects), "a hint only schedules: {effects:?}");
        }
        assert_eq!(sim.state(&rex_key(1)), WsState::Running);
    }
}
