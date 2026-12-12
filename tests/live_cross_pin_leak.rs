//! bd-ith5e live witness: mail addressed to one opencode seat never lands
//! in another seat's session, even after a relaunch leaves a stale session
//! binding behind (bd-events-cross-pin-leak-oo2f0 had no live coverage).
//!
//! Two throwaway opencode seats A and B spawn in a TestSandbox; B is
//! relaunched through `crew control relaunch`; N addressed mails go to
//! each. Each seat's delivery log and opencode session must hold only its
//! own markers, each exactly once. Seat status is read from the plane
//! (program_status), never from pane text. Captain runs this live; crews
//! compile-check only.

use flywheel_test_sandbox::TestSandbox;
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

include!("init_project_helper.rs");

fn text(out: &std::process::Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

fn field(v: &serde_json::Value, key: &str) -> Option<String> {
    v.get(key)
        .and_then(serde_json::Value::as_str)
        .map(str::to_string)
}

fn live_model() -> String {
    std::env::var("FLYWHEEL_LIVE_MODEL")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .unwrap_or_else(|| "harness-default".to_string())
}

fn sanitize_seg(raw: &str) -> String {
    raw.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') {
                c
            } else {
                '_'
            }
        })
        .collect()
}

fn run_ok(out: &std::process::Output, label: &str) {
    assert!(out.status.success(), "{label} failed: {}", text(out));
}

fn program_status_busy(session: &str, block: &str) -> bool {
    let Ok(out) = Command::new("rex")
        .args([
            "block",
            "call",
            "-s",
            session,
            "-b",
            block,
            "program_status",
        ])
        .output()
    else {
        return false;
    };
    let body = String::from_utf8_lossy(&out.stdout);
    body.contains("busy") || body.contains("working") || body.contains("running")
}

fn session_messages(harness_session: &str) -> String {
    let Ok(out) = Command::new("opencode")
        .args([
            "api",
            "GET",
            &format!("/api/session/{harness_session}/message?limit=50"),
        ])
        .output()
    else {
        return String::new();
    };
    String::from_utf8_lossy(&out.stdout).to_string()
}

#[test]
#[ignore = "needs a live opencode seat from e2e-live-five and FLYWHEEL_LIVE_E2E=1"]
fn mail_to_one_seat_never_reaches_another_after_relaunch() {
    if std::env::var("FLYWHEEL_LIVE_E2E").ok().as_deref() != Some("1") {
        eprintln!(
            "bd-ith5e live witness skipped: set FLYWHEEL_LIVE_E2E=1 and FLYWHEEL_LIVE_PROJECT"
        );
        return;
    }
    // Own project name (gate #11): the runner's project already has a
    // live workspace session; spawning under it collides. Suffix like
    // live_events_restart's eventsrestart<pid>.
    let project = format!(
        "{}-crosspin{}",
        std::env::var("FLYWHEEL_LIVE_PROJECT").expect("FLYWHEEL_LIVE_PROJECT"),
        std::process::id()
    );
    let model = live_model();
    let sandbox = TestSandbox::new();
    let bin = env!("CARGO_BIN_EXE_flywheel");
    let state_dir = sandbox.root().join("state").join("flywheel");
    let delivery_dir = state_dir.join("delivery-logs");
    std::fs::create_dir_all(&delivery_dir).expect("delivery log dir");

    // Own throwaway project under the sandbox (init_events_project rule):
    // init creates the dir, then fails on its br step in a sandbox PATH.
    init_throwaway_project(&sandbox, bin, &project);

    let spawned = live_spawn_cmd(&sandbox, bin)
        .env("FLYWHEEL_TEST_DELIVERY_LOG_DIR", &delivery_dir)
        .args([
            "spawn", &project, "--oc", "2", "--model", &model, "--escape", "--yes",
        ])
        .output()
        .expect("spawn two throwaway opencode seats");
    run_ok(&spawned, "spawn two seats");

    // Spawn can exit before both registry rows list (gate #12); swarm
    // rows carry no workspace_id — workspace comes from robot-status
    // by pane_id, the live_events_delivery way.
    let seat_rows = wait_for_seats(&sandbox, bin, &project, 2);
    let rows: Vec<(String, String)> = seat_rows
        .iter()
        .filter_map(|seat| {
            Some((
                field(seat, "pin")?,
                field(seat, "pane_id").or_else(|| field(seat, "pane"))?,
            ))
        })
        .collect();
    assert_eq!(rows.len(), 2, "expected two spawned seats: {seat_rows:?}");
    let (pin_a, pane_a) = rows[0].clone();
    let (pin_b, pane_b) = rows[1].clone();
    let robot = live_spawn_cmd(&sandbox, bin)
        .arg("--robot-status")
        .output()
        .expect("robot-status");
    run_ok(&robot, "robot-status");
    let robot_doc: serde_json::Value = serde_json::from_slice(&robot.stdout).expect("robot JSON");
    let workspace_for = |pane_id: &str| {
        robot_doc["agents"]
            .as_array()
            .and_then(|rows| rows.iter().find(|a| a["pane_id"].as_str() == Some(pane_id)))
            .and_then(|a| a["workspace_id"].as_str())
            .unwrap_or_else(|| panic!("no workspace_id for {pane_id}: {robot_doc}"))
            .to_string()
    };
    let ws_a = workspace_for(&pane_a);
    let ws_b = workspace_for(&pane_b);

    struct Retire<'a> {
        bin: &'a str,
        project: &'a str,
        pins: Vec<String>,
        sandbox: &'a TestSandbox,
    }
    impl Drop for Retire<'_> {
        fn drop(&mut self) {
            for pin in &self.pins {
                let _ = live_spawn_cmd(self.sandbox, self.bin)
                    .args(["retire", pin, "--project", self.project, "--force-working"])
                    .output();
            }
        }
    }
    let _retire = Retire {
        bin,
        project: &project,
        pins: vec![pin_a.clone(), pin_b.clone()],
        sandbox: &sandbox,
    };

    // Relaunch B: the relaunched seat must rebind to its own session, not
    // inherit A's (the bd-events-cross-pin-leak-oo2f0 stale-binding shape).
    let relaunched = live_spawn_cmd(&sandbox, bin)
        .args(["crew", "control", &project, &pin_b, "relaunch"])
        .output()
        .expect("crew control relaunch B");
    run_ok(&relaunched, "relaunch B");

    let seat_dir = |pin: &str| {
        state_dir
            .join("mcp-events")
            .join(sanitize_seg(&project))
            .join(sanitize_seg(pin))
    };
    let verify_ok = |pin: &str| {
        live_spawn_cmd(&sandbox, bin)
            .args([
                "__events-verify-delivery",
                "--plugin",
                "opencode_inline",
                "--seat-dir",
            ])
            .arg(seat_dir(pin))
            .arg("--require-cursor")
            .output()
            .is_ok_and(|out| out.status.success())
    };
    let mut connected = || {
        Some(if verify_ok(&pin_a) && verify_ok(&pin_b) {
            "ready".to_string()
        } else {
            "idle".to_string()
        })
    };
    let ready = wait_for_seat_act(
        &mut connected,
        Duration::from_secs(180),
        Duration::from_millis(500),
    );
    assert!(
        ready.is_ok(),
        "plugins never connected after relaunch: {ready:?}"
    );

    // N addressed mails to each seat, distinct markers per seat.
    let pid = std::process::id();
    let markers_a: Vec<String> = (0..3).map(|i| format!("ith5e-a-{pid}-{i}")).collect();
    let markers_b: Vec<String> = (0..3).map(|i| format!("ith5e-b-{pid}-{i}")).collect();
    for marker in markers_a.iter().chain(&markers_b) {
        let to = if markers_a.contains(marker) {
            &pin_a
        } else {
            &pin_b
        };
        let sent = live_spawn_cmd(&sandbox, bin)
            .args(["send", &project, marker, "--to", to])
            .output()
            .expect("send addressed mail");
        run_ok(&sent, "send addressed mail");
    }

    let log_for = |pin: &str| {
        std::fs::read_to_string(delivery_dir.join(format!(
            "{}-{}.jsonl",
            sanitize_seg(&project),
            sanitize_seg(pin)
        )))
        .unwrap_or_default()
    };
    let saw_busy = Arc::new(AtomicBool::new(false));
    let busy_seen = saw_busy.clone();
    let pane_a2 = pane_a.clone();
    let pane_b2 = pane_b.clone();
    let ws_a2 = ws_a.clone();
    let ws_b2 = ws_b.clone();
    let mut delivered = || {
        if program_status_busy(&ws_a2, &pane_a2) || program_status_busy(&ws_b2, &pane_b2) {
            busy_seen.store(true, Ordering::SeqCst);
        }
        let la = log_for(&pin_a);
        let lb = log_for(&pin_b);
        let own =
            markers_a.iter().all(|m| la.contains(m)) && markers_b.iter().all(|m| lb.contains(m));
        Some(if own {
            "busy".to_string()
        } else {
            "idle".to_string()
        })
    };
    let landed = wait_for_seat_act(
        &mut delivered,
        Duration::from_secs(120),
        Duration::from_millis(500),
    );
    assert!(
        landed.is_ok(),
        "delivery logs never held both seats' markers: {landed:?}"
    );

    // Each log holds only its own markers, each exactly once.
    for (pin, own, other) in [
        (&pin_a, &markers_a, &markers_b),
        (&pin_b, &markers_b, &markers_a),
    ] {
        let log = log_for(pin);
        assert!(!log.is_empty(), "{pin}: delivery log empty");
        for marker in own.iter() {
            assert_eq!(
                log.matches(marker.as_str()).count(),
                1,
                "{pin}: own marker {marker} delivered != once: {log}"
            );
        }
        for marker in other.iter() {
            assert!(
                !log.contains(marker.as_str()),
                "{pin}: foreign marker {marker} in delivery log: {log}"
            );
        }
    }

    // Each opencode session holds only its own markers.
    for (pin, own, other) in [
        (&pin_a, &markers_a, &markers_b),
        (&pin_b, &markers_b, &markers_a),
    ] {
        let probe = live_spawn_cmd(&sandbox, bin)
            .args(["__wake-api", &project, pin, "probe", "ith5e-probe"])
            .output()
            .expect("__wake-api probe");
        run_ok(&probe, "__wake-api probe");
        let probe_doc: serde_json::Value =
            serde_json::from_slice(&probe.stdout).expect("probe JSON");
        let session = probe_doc["session"]
            .as_str()
            .unwrap_or_else(|| panic!("probe named no session for {pin}: {probe_doc}"))
            .to_string();
        let messages = session_messages(&session);
        assert!(
            !messages.is_empty(),
            "{pin}: session {session} has no messages"
        );
        for marker in own.iter() {
            assert!(
                messages.contains(marker.as_str()),
                "{pin}: own marker {marker} missing from session"
            );
        }
        for marker in other.iter() {
            assert!(
                !messages.contains(marker.as_str()),
                "{pin}: foreign marker {marker} in session {session}"
            );
        }
    }
    assert!(
        saw_busy.load(Ordering::SeqCst),
        "neither seat ever went busy by plane status"
    );
}
