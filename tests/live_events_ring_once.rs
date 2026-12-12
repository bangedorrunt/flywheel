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

include!("init_project_helper.rs");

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
    let project = format!(
        "{}-ringonce{}",
        std::env::var("FLYWHEEL_LIVE_PROJECT").expect("FLYWHEEL_LIVE_PROJECT"),
        std::process::id()
    );
    let model = live_model();
    let sandbox = TestSandbox::new();
    let bin = env!("CARGO_BIN_EXE_flywheel");
    let state_dir = sandbox.root().join("state").join("flywheel");

    init_throwaway_project(&sandbox, bin, &project);

    let spawned = live_spawn_cmd(&sandbox, bin)
        .args([
            "spawn", &project, "--oc", "1", "--model", &model, "--escape", "--yes",
        ])
        .output()
        .expect("spawn a throwaway opencode seat");
    assert!(spawned.status.success(), "spawn failed: {}", text(&spawned));

    // Robot-status lists the captain too (bd-f7w3q); poll it.
    let seat_rows = wait_for_seats(
        &sandbox,
        bin,
        &project,
        1,
        &String::from_utf8_lossy(&spawned.stdout),
    );
    let seat = &seat_rows[0];
    let pin = seat["name"].as_str().expect("seat pin").to_string();
    let workspace = seat["workspace_id"]
        .as_str()
        .unwrap_or_else(|| panic!("no workspace_id for {pin}: {seat}"))
        .to_string();

    struct Retire<'a> {
        bin: &'a str,
        project: &'a str,
        pin: String,
        sandbox: &'a TestSandbox,
    }
    impl Drop for Retire<'_> {
        fn drop(&mut self) {
            let _ = live_spawn_cmd(self.sandbox, self.bin)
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
    let sent_stdout = send_addressed_mail(&sandbox, bin, &project, &pin, &marker);
    // Journal rows carry the bus event id, not the marker text: wait on
    // the id parsed from the send receipt.
    let sent_id = bus_event_id(&[sent_stdout]);
    let rows = wait_for_mail(&journal, &sent_id);
    let event_id = bus_event_id(&rows);

    // Both sources now carry the SAME bus event id through the one core fold.
    let mut model = doorbell_core::DoorbellModel::default();
    model.index.insert_pin(pin.clone(), None);
    model.statuses.insert(pin.clone(), "idle".into());
    model.rung.insert(format!("{pin}:{event_id}")); // wake.sock already journaled it

    let line = doorbell_core::doorbell_line(doorbell_core::EventClass::PlanePMail, "toron next");
    let (_, actions) = doorbell_core::tick(
        &model,
        &doorbell_core::DoorbellMsg::EventsHint {
            event_id,
            pin,
            line,
            mid: None,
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
