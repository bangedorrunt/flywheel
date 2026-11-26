//! Positive MCP Events delivery & fallback proof (bd-live-events-positive-proof-tppsm).
//!
//! Non-live companion to `tests/live_events_delivery.rs`: proves the data-driven
//! `HarnessSpec` manifest, dry-run spawn plans for target harnesses, strict
//! per-plugin positive delivery record verification (`agy` status.json,
//! `opencode`/`claude`/`pi` plugin state), and the three doorbell-core proof
//! phases (silent during ack window, `toron next` prevents fallback ring,
//! client kill falls back within `EVENTS_ACK_BOUND_US` + sweep).

use doorbell_core::{
    DoorbellAction, DoorbellModel, DoorbellMsg, EVENTS_ACK_BOUND_US, SelfIndex, tick,
};
use flywheel_test_sandbox::TestSandbox;

fn flywheel_bin() -> &'static str {
    env!("CARGO_BIN_EXE_flywheel")
}

#[test]
fn harness_spec_manifest_covers_target_harnesses_from_registry() {
    let sandbox = TestSandbox::new();
    let out = sandbox
        .command(flywheel_bin())
        .args(["__events-harness-specs", "--json"])
        .output()
        .expect("run __events-harness-specs");
    assert!(
        out.status.success(),
        "__events-harness-specs failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let doc: serde_json::Value = serde_json::from_slice(&out.stdout).expect("harness specs JSON");
    let rows = doc
        .get("harnesses")
        .and_then(serde_json::Value::as_array)
        .expect("harnesses array");

    let find = |canonical: &str| {
        rows.iter()
            .find(|r| r.get("canonical").and_then(serde_json::Value::as_str) == Some(canonical))
            .unwrap_or_else(|| panic!("missing HarnessSpec row for {canonical}: {rows:?}"))
    };

    for expected in ["opencode", "pi", "claude", "antigravity"] {
        let row = find(expected);
        assert!(
            row.get("events_client_mode")
                .and_then(serde_json::Value::as_str)
                .is_some(),
            "{expected}: missing events_client_mode"
        );
    }

    // LegacyBridge rows stay events-door pins even before Plugin switch beads land.
    assert_eq!(find("opencode")["is_events_door_pin"], true);
    assert_eq!(find("pi")["is_events_door_pin"], true);
    assert_eq!(
        find("opencode")["plugin_kind"].as_str(),
        Some("opencode_inline")
    );
    assert_eq!(find("pi")["plugin_kind"].as_str(), Some("pi_extension"));
}

#[test]
fn spawn_dry_run_json_plans_every_target_events_harness() {
    let sandbox = TestSandbox::new();
    std::fs::create_dir_all(sandbox.root().join("home/workspace/e2e-proof"))
        .expect("create e2e-proof workspace");
    for (flag_kind, canonical) in [
        ("agy", "antigravity"),
        ("opencode", "opencode"),
        ("claude", "claude"),
        ("pi", "pi"),
    ] {
        let out = sandbox
            .command(flywheel_bin())
            .env("FLYWHEEL_BACKEND", "hc")
            .args([
                "spawn",
                "e2e-proof",
                "--kind",
                &format!("{flag_kind}=1"),
                "--model",
                "harness-default",
                "--escape",
                "--dry-run",
                "--json",
            ])
            .output()
            .unwrap_or_else(|e| panic!("spawn --dry-run --json failed for {flag_kind}: {e}"));
        assert!(
            out.status.success(),
            "spawn dry-run failed for {flag_kind}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let plan: serde_json::Value =
            serde_json::from_slice(&out.stdout).expect("dry-run plan JSON");
        let seats = plan["seats"].as_array().expect("seats array in plan");
        assert_eq!(seats.len(), 1, "one planned seat for {flag_kind}: {plan}");
        assert_eq!(
            seats[0]["harness"], canonical,
            "normalized harness for {flag_kind}: {plan}"
        );
        assert_eq!(seats[0]["count"], 1);
    }
}

#[test]
fn plugin_delivery_verifier_accepts_positive_records_and_rejects_missing_or_failing() {
    let sandbox = TestSandbox::new();
    let base = sandbox.root().join("mcp-events-seats");

    // 1. agy: status.json positive vs failing vs missing
    let agy_dir = base.join("agy");
    std::fs::create_dir_all(agy_dir.join("data")).unwrap();
    let fail_missing = sandbox
        .command(flywheel_bin())
        .args([
            "__events-verify-delivery",
            "--plugin",
            "agy_bridge",
            "--seat-dir",
        ])
        .arg(&agy_dir)
        .output()
        .expect("verify missing agy");
    assert!(
        !fail_missing.status.success(),
        "missing status.json must fail"
    );

    std::fs::write(
        agy_dir.join("data/status.json"),
        serde_json::json!({
            "version": 1,
            "updatedAt": 1_700_000_000_000i64,
            "pid": 4242,
            "watching": 1,
            "queued": 0,
            "failing": 1,
            "degraded": false,
            "conversations": {}
        })
        .to_string(),
    )
    .unwrap();
    let fail_failing = sandbox
        .command(flywheel_bin())
        .args([
            "__events-verify-delivery",
            "--plugin",
            "agy_bridge",
            "--seat-dir",
        ])
        .arg(&agy_dir)
        .output()
        .expect("verify failing agy");
    assert!(!fail_failing.status.success(), "failing > 0 must fail");

    std::fs::write(
        agy_dir.join("data/status.json"),
        serde_json::json!({
            "version": 1,
            "updatedAt": 1_700_000_000_000i64,
            "pid": 4242,
            "watching": 1,
            "queued": 1,
            "failing": 0,
            "degraded": false,
            "conversations": {
                "conv-1": { "watching": 1, "queued": 1, "failing": 0, "persistence": "persistent" }
            }
        })
        .to_string(),
    )
    .unwrap();
    let ok_agy = sandbox
        .command(flywheel_bin())
        .args([
            "__events-verify-delivery",
            "--plugin",
            "agy_bridge",
            "--seat-dir",
        ])
        .arg(&agy_dir)
        .output()
        .expect("verify positive agy");
    assert!(
        ok_agy.status.success(),
        "valid agy status.json must pass: {}",
        String::from_utf8_lossy(&ok_agy.stderr)
    );
    let agy_receipt: serde_json::Value =
        serde_json::from_slice(&ok_agy.stdout).expect("agy receipt json");
    assert_eq!(agy_receipt["pid"], 4242);

    // 2. claude: *.watches.json + *.cursors.json positive delivery state
    let claude_dir = base.join("claude");
    std::fs::create_dir_all(claude_dir.join("state")).unwrap();
    std::fs::write(
        claude_dir.join("state/session1.watches.json"),
        serde_json::json!([
            { "id": "w-mail", "server": "toron", "name": "mail.addressed", "mode": "push", "phase": "active" }
        ])
        .to_string(),
    )
    .unwrap();
    std::fs::write(
        claude_dir.join("state/session1.cursors.json"),
        serde_json::json!({ "toron:mail.addressed": "12" }).to_string(),
    )
    .unwrap();
    let ok_claude = sandbox
        .command(flywheel_bin())
        .args([
            "__events-verify-delivery",
            "--plugin",
            "claude_plugin",
            "--seat-dir",
        ])
        .arg(&claude_dir)
        .output()
        .expect("verify claude");
    assert!(
        ok_claude.status.success(),
        "valid claude plugin state must pass: {}",
        String::from_utf8_lossy(&ok_claude.stderr)
    );

    // 3. opencode: watch state JSON (stopped vs active with cursor/seen)
    let oc_dir = base.join("opencode");
    std::fs::create_dir_all(oc_dir.join("state")).unwrap();
    std::fs::write(
        oc_dir.join("state/watch1.json"),
        serde_json::json!({
            "version": 1,
            "directory": "/tmp/ws",
            "definition": {
                "id": "mail-addressed",
                "server": "toron",
                "name": "mail.addressed",
                "arguments": { "project": "e2e-proof" },
                "mode": "push",
                "sessionDelivery": "steer",
                "maxEvents": 50
            },
            "cursor": null,
            "pending": [],
            "seen": [],
            "stopped": true,
            "status": "failed",
            "lastError": "disconnected"
        })
        .to_string(),
    )
    .unwrap();
    let fail_oc = sandbox
        .command(flywheel_bin())
        .args([
            "__events-verify-delivery",
            "--plugin",
            "opencode_inline",
            "--seat-dir",
        ])
        .arg(&oc_dir)
        .output()
        .expect("verify failed opencode");
    assert!(
        !fail_oc.status.success(),
        "failed/stopped opencode state must fail"
    );

    std::fs::write(
        oc_dir.join("state/watch1.json"),
        serde_json::json!({
            "version": 1,
            "directory": "/tmp/ws",
            "definition": {
                "id": "mail-addressed",
                "server": "toron",
                "name": "mail.addressed",
                "arguments": { "project": "e2e-proof" },
                "mode": "push",
                "sessionDelivery": "steer",
                "maxEvents": 50
            },
            "cursor": "7",
            "pending": [],
            "seen": ["evt-1"],
            "stopped": false,
            "status": "active"
        })
        .to_string(),
    )
    .unwrap();
    let ok_oc = sandbox
        .command(flywheel_bin())
        .args([
            "__events-verify-delivery",
            "--plugin",
            "opencode_inline",
            "--seat-dir",
        ])
        .arg(&oc_dir)
        .output()
        .expect("verify positive opencode");
    assert!(
        ok_oc.status.success(),
        "active opencode state with cursor must pass: {}",
        String::from_utf8_lossy(&ok_oc.stderr)
    );

    // 4. pi: SessionState cursors OR flywheel-events.json
    let pi_dir = base.join("pi");
    std::fs::create_dir_all(pi_dir.join("state")).unwrap();
    std::fs::write(
        pi_dir.join("state/flywheel-events.json"),
        serde_json::json!({
            "subscriptionId": "sub-1",
            "cursor": "5",
            "seen": ["evt-pi-1"]
        })
        .to_string(),
    )
    .unwrap();
    let ok_pi = sandbox
        .command(flywheel_bin())
        .args([
            "__events-verify-delivery",
            "--plugin",
            "pi_extension",
            "--seat-dir",
        ])
        .arg(&pi_dir)
        .output()
        .expect("verify pi");
    assert!(
        ok_pi.status.success(),
        "valid pi plugin state must pass: {}",
        String::from_utf8_lossy(&ok_pi.stderr)
    );
}

#[test]
fn delivery_replay_counting_uses_the_kill_point_and_a_delivery_log() {
    let sandbox = TestSandbox::new();
    let seat = sandbox.root().join("mcp-events-seats/replay");
    std::fs::create_dir_all(seat.join("state")).unwrap();
    std::fs::write(
        seat.join("state/watch1.json"),
        serde_json::json!({
            "definition": { "name": "mail.addressed" },
            "status": "active",
            "stopped": false,
            "cursor": "9",
        })
        .to_string(),
    )
    .unwrap();
    let log = seat.join("state/deliveries.jsonl");

    let verify = |delivered: &[&str]| -> (bool, String) {
        let rows = delivered
            .iter()
            .map(|id| format!("{{\"mid\":\"{id}\"}}"))
            .collect::<Vec<_>>()
            .join("\n");
        std::fs::write(&log, rows).unwrap();
        let out = sandbox
            .command(flywheel_bin())
            .args([
                "__events-verify-delivery",
                "--plugin",
                "opencode_inline",
                "--seat-dir",
            ])
            .arg(&seat)
            .args([
                "--expected",
                "m1,m2,m3",
                "--pre-kill",
                "m1,m2",
                "--delivery-log",
            ])
            .arg(&log)
            .output()
            .expect("verify replay");
        (
            out.status.success(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
        )
    };

    let (ok, err) = verify(&["m1", "m2", "m3"]);
    assert!(ok, "no repeats must pass: {err}");
    let (ok, err) = verify(&["m1", "m2", "m2", "m3"]);
    assert!(ok, "one repeat of the last pre-kill mail must pass: {err}");
    let (ok, _) = verify(&["m1", "m2", "m1", "m3"]);
    assert!(!ok, "an earlier pre-kill mail must not repeat");
    let (ok, _) = verify(&["m1", "m2", "m1", "m2", "m3"]);
    assert!(!ok, "a replay of mails 1..k must fail");
    let (ok, _) = verify(&["m1", "m3"]);
    assert!(!ok, "a missing mail must fail");
    let (ok, _) = verify(&["m1", "m2", "m2", "m2", "m3"]);
    assert!(!ok, "more than one repeat must fail");
}

#[test]
fn doorbell_core_models_ack_silence_toron_next_no_ring_and_kill_fallback() {
    let npub = "00112233445566778899aabbccddeeff00112233445566778899aabbccddeeff";
    let mut index = SelfIndex::default();
    index.insert_pin("SeatA".into(), Some(npub.into()));
    let mut model = DoorbellModel {
        index,
        project: "e2e-proof".into(),
        statuses: [("SeatA".into(), "idle".into())].into(),
        ..Default::default()
    };
    model.events_door_pins.insert("SeatA".into());

    let t0 = 1_700_000_000_000_000i64;
    let mail1 = format!(
        r#"{{"kind":9,"id":"ev-pos-1","pubkey":"senderpk","created_at":1700000000,"tags":[["p","{npub}"],["t","e2e-proof"],["h","t1"],["toron-kind","mail-delivered"],["thread","t1"],["importance","normal"],["from","Capt"],["mid","mid-pos-1"]],"content":"mail1"}}"#
    );

    // Phase 1: within EVENTS_ACK_BOUND_US -> zero Prompt emitted
    let (deferred, a1) = tick(&model, &DoorbellMsg::WatchNdjson { line: mail1 });
    assert!(
        a1.iter()
            .all(|a| !matches!(a, DoorbellAction::Prompt { .. }))
    );

    // Phase 2: plugin delivered and agent ran toron next -> Sweep + ToronCursor past mail -> NO ring
    let past_1 = (t0 as u64) + EVENTS_ACK_BOUND_US + 1;
    let (parked, _) = tick(&deferred, &DoorbellMsg::Sweep { now_us: past_1 });
    // Same-second mail stays unread until bd-686h gives toron a message id, so
    // a confirmed read cursor must land in a later second.
    let read_cursor = t0 + 2_000_000;
    let (after_read, a2) = tick(
        &parked,
        &DoorbellMsg::ToronCursor {
            pin: "SeatA".into(),
            cursor_us: Some(read_cursor),
            cursor_ids: Vec::new(),
            read_at_secs: past_1 / 1_000_000,
        },
    );
    assert!(
        a2.iter()
            .all(|a| !matches!(a, DoorbellAction::Prompt { .. }))
    );

    // Phase 3: connected client killed; second mail unread -> Sweep past bound types Prompt
    let t1 = t0 + 40_000_000;
    let mail2 = format!(
        r#"{{"kind":9,"id":"ev-fb-2","pubkey":"senderpk","created_at":1700000040,"tags":[["p","{npub}"],["t","e2e-proof"],["h","t2"],["toron-kind","mail-delivered"],["thread","t2"],["importance","normal"],["from","Capt"],["mid","mid-fb-2"]],"content":"mail2"}}"#
    );
    let (deferred2, _) = tick(&after_read, &DoorbellMsg::WatchNdjson { line: mail2 });
    let past_2 = (t1 as u64) + EVENTS_ACK_BOUND_US + 1;
    let (parked2, _) = tick(&deferred2, &DoorbellMsg::Sweep { now_us: past_2 });
    let (_, a3) = tick(
        &parked2,
        &DoorbellMsg::ToronCursor {
            pin: "SeatA".into(),
            cursor_us: Some(t0),
            cursor_ids: Vec::new(),
            read_at_secs: past_2 / 1_000_000,
        },
    );
    assert!(
        a3.iter()
            .any(|a| matches!(a, DoorbellAction::Prompt { pin, .. } if pin == "SeatA")),
        "killed client with unread mail must trigger fallback Prompt: {a3:?}"
    );
}
