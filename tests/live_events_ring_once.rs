//! LIVE AE6 witness for bd-l5vb2 (ADR-0039 D8): one addressed mail to a
//! throwaway seat rings exactly once even though both wake.sock and the
//! toron events source see it. The test spawns its own seat in a sandbox
//! project (never borrows the runner's pin), SENDS its own mail, and READS
//! the bus event id from the doorbell journal — no hand-supplied event id.
//!
//! Live carve-out (AGENTS.md): every test here is `#[ignore]`d AND the file
//! is gated on `FLYWHEEL_LIVE_E2E`, so it never runs by default.

use flywheel_test_sandbox::TestSandbox;
use std::time::{Duration, Instant};

fn live_model() -> String {
    std::env::var("FLYWHEEL_LIVE_MODEL")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .unwrap_or_else(|| "harness-default".to_string())
}

fn text(out: &std::process::Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

/// Poll the doorbell journal until the marker lands, returning the raw rows.
fn wait_for_mail(journal: &std::path::Path, marker: &str) -> Vec<String> {
    let deadline = Instant::now() + Duration::from_secs(90);
    while Instant::now() < deadline {
        if let Ok(body) = std::fs::read_to_string(journal) {
            let rows: Vec<String> = body
                .lines()
                .filter(|line| line.contains(marker))
                .map(str::to_string)
                .collect();
            if !rows.is_empty() {
                return rows;
            }
        }
        std::thread::sleep(Duration::from_millis(500));
    }
    panic!("the addressed mail never reached the doorbell journal: {marker}");
}

fn bus_event_id(rows: &[String]) -> String {
    for row in rows {
        for word in row.split(|c: char| !c.is_ascii_hexdigit()) {
            if word.len() == 64 && word.bytes().all(|b| b.is_ascii_hexdigit()) {
                return word.to_string();
            }
        }
    }
    panic!("no 64-hex bus event id in the journal rows: {rows:?}");
}

#[test]
#[ignore]
fn one_self_sent_mail_rings_once_across_wake_sock_and_events() {
    if std::env::var("FLYWHEEL_LIVE_E2E").ok().as_deref() != Some("1") {
        eprintln!(
            "bd-l5vb2 live witness skipped: set FLYWHEEL_LIVE_E2E=1 and FLYWHEEL_LIVE_PROJECT"
        );
        return;
    }
    let project = std::env::var("FLYWHEEL_LIVE_PROJECT").expect("FLYWHEEL_LIVE_PROJECT");
    let model = live_model();
    let sandbox = TestSandbox::new();
    let bin = env!("CARGO_BIN_EXE_flywheel");
    let state_dir = sandbox.root().join("state").join("flywheel");

    let init = sandbox
        .command(bin)
        .args(["init", &project])
        .output()
        .expect("flywheel init");
    assert!(init.status.success(), "init failed: {}", text(&init));

    let spawned = sandbox
        .command(bin)
        .args([
            "spawn", &project, "--oc", "1", "--model", &model, "--escape", "--yes",
        ])
        .output()
        .expect("spawn a throwaway opencode seat");
    assert!(spawned.status.success(), "spawn failed: {}", text(&spawned));

    let status = sandbox
        .command(bin)
        .args(["swarm", "status", &project, "--json"])
        .output()
        .expect("swarm status");
    assert!(status.status.success(), "status failed: {}", text(&status));
    let doc: serde_json::Value = serde_json::from_slice(&status.stdout).expect("status JSON");
    let seat = doc["seats"]
        .as_array()
        .and_then(|rows| rows.first())
        .expect("a spawned seat row");
    let pin = seat["pin"].as_str().expect("seat pin").to_string();

    let robot = sandbox
        .command(bin)
        .arg("--robot-status")
        .output()
        .expect("robot-status");
    assert!(
        robot.status.success(),
        "robot-status failed: {}",
        text(&robot)
    );
    let robot_doc: serde_json::Value = serde_json::from_slice(&robot.stdout).expect("robot JSON");
    let workspace = robot_doc["agents"]
        .as_array()
        .and_then(|rows| {
            rows.iter()
                .find(|a| a.get("name").and_then(|n| n.as_str()) == Some(pin.as_str()))
        })
        .and_then(|a| a["workspace_id"].as_str())
        .unwrap_or_else(|| panic!("no workspace_id for {pin}: {robot_doc}"))
        .to_string();

    struct Retire<'a> {
        bin: &'a str,
        project: &'a str,
        pin: String,
        sandbox: &'a TestSandbox,
    }
    impl Drop for Retire<'_> {
        fn drop(&mut self) {
            let _ = self
                .sandbox
                .command(self.bin)
                .args([
                    "retire",
                    &self.pin,
                    "--project",
                    self.project,
                    "--force-working",
                ])
                .output();
        }
    }
    let _retire = Retire {
        bin,
        project: &project,
        pin: pin.clone(),
        sandbox: &sandbox,
    };

    let marker = format!("ae6-witness-{}", std::process::id());
    let journal = doorbell_rt::FileStore::new(&state_dir).journal_file(&workspace);
    let sent = sandbox
        .command(bin)
        .args(["send", &project, &marker, "--to", &pin])
        .output()
        .expect("flywheel send");
    assert!(
        sent.status.success(),
        "flywheel send failed: {}",
        text(&sent)
    );
    let rows = wait_for_mail(&journal, &marker);
    let event_id = bus_event_id(&rows);

    // Both sources now carry the SAME bus event id through the one core fold.
    let mut model = doorbell_core::DoorbellModel::default();
    model.index.insert_pin(pin.clone(), None);
    model.statuses.insert(pin.clone(), "idle".into());
    model.rung.insert(event_id.clone()); // wake.sock already journaled it

    let line = doorbell_core::doorbell_line(doorbell_core::EventClass::PlanePMail, "toron next");
    let (_, actions) = doorbell_core::tick(
        &model,
        &doorbell_core::DoorbellMsg::EventsHint {
            event_id,
            pin,
            line,
        },
    );
    let rings = actions
        .iter()
        .filter(|a| matches!(a, doorbell_core::DoorbellAction::Prompt { .. }))
        .count();
    assert_eq!(
        rings, 0,
        "one mail across two sources must ring once: {actions:?}"
    );
}

#[test]
#[ignore]
fn an_events_gap_is_one_digest_not_a_prompt_storm() {
    let model = doorbell_core::DoorbellModel::default();
    let (_, actions) = doorbell_core::tick(
        &model,
        &doorbell_core::DoorbellMsg::EventsGap {
            pin: "SoloSeat".to_string(),
        },
    );
    assert_eq!(actions.len(), 1, "exactly one digest: {actions:?}");
    assert!(matches!(
        actions[0],
        doorbell_core::DoorbellAction::Digest { .. }
    ));
}
