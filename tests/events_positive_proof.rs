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

/// The pinned ../mcp-events rev: opencode_inline verification compares the
/// seat marker rev against it, so fixtures must carry the pin, never a
/// hard-coded rev that rots at the next pin bump.
fn mcp_events_pin() -> String {
    let toml = std::fs::read_to_string(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("proof.toml"),
    )
    .expect("proof.toml");
    let mut lines = toml.lines();
    while let Some(line) = lines.next() {
        if line.trim() == "path = \"../mcp-events\"" {
            let rev = lines
                .find_map(|line| line.trim().strip_prefix("rev = \""))
                .expect("mcp-events rev")
                .trim_end_matches('"')
                .to_string();
            return rev;
        }
    }
    panic!("no ../mcp-events pin in proof.toml");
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

/// Gate 45: the model every live spawn uses. FLYWHEEL_LIVE_MODEL comes from
/// the gate env (a paid model); default keeps harness-default. Blank counts
/// as unset.
fn live_model() -> String {
    std::env::var("FLYWHEEL_LIVE_MODEL")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .unwrap_or_else(|| "harness-default".to_string())
}

#[test]
fn spawn_dry_run_json_plans_every_target_events_harness() {
    let model = live_model();
    let sandbox = TestSandbox::new();
    let ws = sandbox.root().join("home/workspace/e2e-proof");
    std::fs::create_dir_all(&ws).expect("create e2e-proof workspace");
    let claude_json = sandbox.root().join("home/.claude.json");
    std::fs::write(
        &claude_json,
        serde_json::json!({
            "projects": {
                ws.to_string_lossy(): { "hasTrustDialogAccepted": true }
            }
        })
        .to_string(),
    )
    .unwrap();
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
                &model,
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
    let base = sandbox.root().join("home/seats");

    let pin = mcp_events_pin();
    let write_marker = |seat: &std::path::Path, pid: u32| {
        std::fs::create_dir_all(seat.join("state")).unwrap();
        std::fs::write(
            seat.join("state/load-marker.json"),
            serde_json::json!({"v":1,"package":"mcp-events","version":"0.0.0","rev":pin,"pid":pid,"ppid":std::process::id()}).to_string(),
        ).unwrap();
    };
    let write_cursors = |seat: &std::path::Path, cursor: &str| {
        std::fs::create_dir_all(seat.join("state")).unwrap();
        std::fs::write(
            seat.join("state/cursors.json"),
            serde_json::json!({"v":1,"cursors":{"wk1": cursor}}).to_string(),
        )
        .unwrap();
    };
    let write_watches = |seat: &std::path::Path| {
        std::fs::create_dir_all(seat.join("state")).unwrap();
        std::fs::write(
            seat.join("state/watches.json"),
            serde_json::json!({"v":1,"watches":[{"id":"w1","phase":"active"}]}).to_string(),
        )
        .unwrap();
    };

    for (plugin, name) in [
        ("agy_bridge", "agy"),
        ("claude_plugin", "claude"),
        ("opencode_inline", "opencode"),
        ("pi_extension", "pi"),
    ] {
        let seat = base.join(name);
        write_marker(&seat, std::process::id());
        write_cursors(&seat, "0");
        write_watches(&seat);

        let ok = sandbox
            .command(flywheel_bin())
            .env("PATH", sandbox.path_env())
            .args(["__events-verify-delivery", "--plugin", plugin, "--seat-dir"])
            .arg(&seat)
            .output()
            .expect("verify");
        assert!(
            ok.status.success(),
            "{plugin} connected must pass: {}",
            String::from_utf8_lossy(&ok.stderr)
        );

        let fail = sandbox
            .command(flywheel_bin())
            .env("PATH", sandbox.path_env())
            .args(["__events-verify-delivery", "--plugin", plugin, "--seat-dir"])
            .arg(&seat)
            .args(["--require-cursor"])
            .output()
            .expect("verify");
        assert!(
            !fail.status.success(),
            "{plugin} cursor 0 must fail with --require-cursor"
        );

        write_cursors(&seat, "142");
        let ok2 = sandbox
            .command(flywheel_bin())
            .env("PATH", sandbox.path_env())
            .args(["__events-verify-delivery", "--plugin", plugin, "--seat-dir"])
            .arg(&seat)
            .args(["--require-cursor"])
            .output()
            .expect("verify");
        assert!(
            ok2.status.success(),
            "{plugin} cursor past 0 must pass: {}",
            String::from_utf8_lossy(&ok2.stderr)
        );

        // missing marker fails
        std::fs::remove_file(seat.join("state/load-marker.json")).unwrap();
        let miss = sandbox
            .command(flywheel_bin())
            .env("PATH", sandbox.path_env())
            .args(["__events-verify-delivery", "--plugin", plugin, "--seat-dir"])
            .arg(&seat)
            .output()
            .expect("verify");
        assert!(!miss.status.success(), "{plugin} missing marker must fail");
    }
}

#[test]
fn plugin_delivery_verifier_reads_adapter_store_sublayouts_and_v1_cursor_objects() {
    // Shapes IvoryHeron reported from the live gate (no live data): pi and
    // claude keep the store in state/<hash>/, agy in state/<hash>.seat/,
    // opencode flat in state/; cursors use the v1 object shape
    // {"cursor": "4873", "seq": 13}. On the old code the sublayouts fail with
    // "no active watch" (no state/cursors.json) and the flat v1 shape fails
    // with "no delivery cursor past 0".
    let sandbox = TestSandbox::new();
    let base = sandbox.root().join("home/seats");
    let pin = mcp_events_pin();
    let pid = std::process::id();

    let write_marker = |seat: &std::path::Path| {
        std::fs::create_dir_all(seat.join("state")).unwrap();
        std::fs::write(
            seat.join("state/load-marker.json"),
            serde_json::json!({"v":1,"package":"mcp-events","version":"0.0.1","rev":pin,"pid":pid,"ppid":pid,"stateDir":seat.join("state").to_str().unwrap()}).to_string(),
        )
        .unwrap();
    };
    // A store dir holds the v1 files plus its own load marker naming it
    // through stateDir, exactly like a live stamped store.
    let write_store = |store: &std::path::Path, adapter: &str| {
        std::fs::create_dir_all(store).unwrap();
        std::fs::write(
            store.join("load-marker.json"),
            serde_json::json!({"v":1,"package":"mcp-events","version":"0.0.1","rev":pin,"pid":pid,"ppid":pid,"stateDir":store.to_str().unwrap()}).to_string(),
        )
        .unwrap();
        std::fs::write(
            store.join("layout.json"),
            serde_json::json!({"v":1,"adapter":adapter,"stateDir":store.to_str().unwrap(),"createdAt":"2026-01-01T00:00:00.000Z"}).to_string(),
        )
        .unwrap();
        std::fs::write(
            store.join("cursors.json"),
            serde_json::json!({"v":1,"cursors":{"wk1":{"cursor":"4873","seq":13}}}).to_string(),
        )
        .unwrap();
        std::fs::write(
            store.join("watches.json"),
            serde_json::json!({"v":1,"watches":[{"id":"w1","phase":"active"}]}).to_string(),
        )
        .unwrap();
    };

    for (plugin, name, adapter, store) in [
        ("pi_extension", "pi", "pi", "state/abc123"),
        ("claude_plugin", "claude", "claude", "state/def456"),
        ("agy_bridge", "agy", "agy", "state/abc123.seat"),
        ("opencode_inline", "opencode", "opencode", "state"),
    ] {
        let seat = base.join(name);
        write_marker(&seat);
        write_store(&seat.join(store), adapter);
        // A markerless legacy subdir still counts when it holds store files.
        if plugin == "pi_extension" {
            let legacy = seat.join("state/legacy");
            std::fs::create_dir_all(&legacy).unwrap();
            std::fs::write(
                legacy.join("cursors.json"),
                serde_json::json!({"v":1,"cursors":{"wk9":{"cursor":"42","seq":1}}}).to_string(),
            )
            .unwrap();
            std::fs::write(
                legacy.join("watches.json"),
                serde_json::json!({"v":1,"watches":[{"id":"w9","phase":"active"}]}).to_string(),
            )
            .unwrap();
        }
        let out = sandbox
            .command(flywheel_bin())
            .env("PATH", sandbox.path_env())
            .args(["__events-verify-delivery", "--plugin", plugin, "--seat-dir"])
            .arg(&seat)
            .args(["--require-cursor"])
            .output()
            .expect("verify");
        assert!(
            out.status.success(),
            "{plugin} store sublayout must verify: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let receipt: serde_json::Value = serde_json::from_slice(&out.stdout).expect("receipt JSON");
        assert_eq!(
            receipt.get("cursor").and_then(serde_json::Value::as_str),
            Some("4873"),
            "{plugin} must surface the v1 object cursor"
        );
    }
}

#[test]
fn plugin_delivery_verifier_reads_nested_store_layout() {
    // The new core placement: per-session seat dir holding state/ with the
    // full v1 store, the marker naming it through stateDir.
    let sandbox = TestSandbox::new();
    let pin = mcp_events_pin();
    let pid = std::process::id();
    let seat = sandbox.root().join("home/seats/nested");
    std::fs::create_dir_all(seat.join("state")).unwrap();
    std::fs::write(
        seat.join("state/load-marker.json"),
        serde_json::json!({"v":1,"package":"mcp-events","version":"0.0.1","rev":pin,"pid":pid,"ppid":pid,"stateDir":seat.join("state").to_str().unwrap()}).to_string(),
    )
    .unwrap();
    let store = seat.join("state/xyz789/state");
    std::fs::create_dir_all(&store).unwrap();
    std::fs::write(
        store.join("load-marker.json"),
        serde_json::json!({"v":1,"package":"mcp-events","version":"0.0.1","rev":pin,"pid":pid,"ppid":pid,"stateDir":store.to_str().unwrap()}).to_string(),
    )
    .unwrap();
    std::fs::write(
        store.join("cursors.json"),
        serde_json::json!({"v":1,"cursors":{"wk1":{"cursor":"4873","seq":13}}}).to_string(),
    )
    .unwrap();
    std::fs::write(
        store.join("watches.json"),
        serde_json::json!({"v":1,"watches":[{"id":"w1","phase":"active"}]}).to_string(),
    )
    .unwrap();
    let out = sandbox
        .command(flywheel_bin())
        .env("PATH", sandbox.path_env())
        .args([
            "__events-verify-delivery",
            "--plugin",
            "pi_extension",
            "--seat-dir",
        ])
        .arg(&seat)
        .args(["--require-cursor"])
        .output()
        .expect("verify");
    assert!(
        out.status.success(),
        "nested store layout must verify: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let receipt: serde_json::Value = serde_json::from_slice(&out.stdout).expect("receipt JSON");
    assert_eq!(
        receipt.get("cursor").and_then(serde_json::Value::as_str),
        Some("4873")
    );
}

#[test]
fn plugin_delivery_verifier_rejects_store_marker_pointing_outside_the_seat() {
    // A store marker naming a dir outside the seat is corrupt or hostile:
    // loud error, never silently followed.
    let sandbox = TestSandbox::new();
    let pin = mcp_events_pin();
    let pid = std::process::id();
    let outside = sandbox.root().join("outside");
    std::fs::create_dir_all(&outside).unwrap();
    let seat = sandbox.root().join("home/seats/rogue");
    std::fs::create_dir_all(seat.join("state")).unwrap();
    std::fs::write(
        seat.join("state/load-marker.json"),
        serde_json::json!({"v":1,"package":"mcp-events","version":"0.0.1","rev":pin,"pid":pid,"ppid":pid,"stateDir":seat.join("state").to_str().unwrap()}).to_string(),
    )
    .unwrap();
    let evil = seat.join("state/evil");
    std::fs::create_dir_all(&evil).unwrap();
    std::fs::write(
        evil.join("load-marker.json"),
        serde_json::json!({"v":1,"package":"mcp-events","version":"0.0.1","rev":pin,"pid":pid,"ppid":pid,"stateDir":outside.to_str().unwrap()}).to_string(),
    )
    .unwrap();
    std::fs::write(
        evil.join("cursors.json"),
        serde_json::json!({"v":1,"cursors":{"wk1":{"cursor":"4873","seq":13}}}).to_string(),
    )
    .unwrap();
    std::fs::write(
        evil.join("watches.json"),
        serde_json::json!({"v":1,"watches":[{"id":"w1","phase":"active"}]}).to_string(),
    )
    .unwrap();
    let out = sandbox
        .command(flywheel_bin())
        .env("PATH", sandbox.path_env())
        .args([
            "__events-verify-delivery",
            "--plugin",
            "pi_extension",
            "--seat-dir",
        ])
        .arg(&seat)
        .args(["--require-cursor"])
        .output()
        .expect("verify");
    assert!(
        !out.status.success(),
        "outside-seat store marker must fail loudly"
    );
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("outside the seat"),
        "the failure names the escape: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn delivery_replay_counting_uses_the_kill_point_and_a_delivery_log() {
    let sandbox = TestSandbox::new();
    let seat = sandbox.root().join("mcp-events-seats/replay");
    let state = seat.join("state");
    std::fs::create_dir_all(&state).unwrap();
    std::fs::write(
        state.join("load-marker.json"),
        serde_json::json!({"v":1,"package":"mcp-events","version":"0.0.0","rev":mcp_events_pin(),"pid":std::process::id(),"ppid":std::process::id()}).to_string(),
    ).unwrap();
    std::fs::write(
        state.join("cursors.json"),
        serde_json::json!({"v":1,"cursors":{"wk1":"9"}}).to_string(),
    )
    .unwrap();
    let log = state.join("deliveries.jsonl");

    let verify = |delivered: &[&str]| -> (bool, String) {
        let rows = delivered
            .iter()
            .map(|id| format!("{{\"mid\":\"{id}\"}}"))
            .collect::<Vec<_>>()
            .join("\n");
        std::fs::write(&log, rows).unwrap();
        let out = sandbox
            .command(flywheel_bin())
            .env("PATH", sandbox.path_env())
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
