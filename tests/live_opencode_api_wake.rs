//! Live standalone-seat wake proof (bd-wake-lost-idle-seat-n5ijh), opt-in
//! only. Non-vacuous: it needs a REAL opencode seat from the live-five
//! runner, types operator text into its box, sends one real addressed mail,
//! and asserts the events plugin delivered it (seat turns busy by plane
//! status, marker in its session, no doorbell ring typed) while the box
//! still holds exactly the operator text.
//!
//! Live carve-out: every test here is `#[ignore]`d and gated on FLYWHEEL_LIVE_E2E.
//! With the gate on, a missing seat var is a FAIL naming the var — never a skip.

use std::process::Command;
use std::time::Duration;

const LIVE_E2E: &str = "FLYWHEEL_LIVE_E2E";

include!("seat_wait_helper.rs");

fn enabled() -> bool {
    std::env::var(LIVE_E2E).ok().as_deref() == Some("1")
}

fn live_var(key: &str) -> String {
    std::env::var(key)
        .ok()
        .filter(|v| !v.trim().is_empty())
        .unwrap_or_else(|| panic!("{LIVE_E2E}=1 requires {key} to be set"))
}

fn flywheel() -> String {
    std::env::var("FLYWHEEL_BIN").unwrap_or_else(|_| env!("CARGO_BIN_EXE_flywheel").to_string())
}

fn opencode_api(args: &[&str]) -> String {
    let out = Command::new("opencode")
        .args(["api"])
        .args(args)
        .output()
        .unwrap_or_else(|e| panic!("opencode api {}: {e}", args.join(" ")));
    assert!(
        out.status.success(),
        "opencode api {} failed: {} {}",
        args.join(" "),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).to_string()
}

/// bd-live-wake-pane-isolation: clear the operator line even when an assertion
/// fails, so this leg cannot leave a half-typed line for another live leg.
struct TypedLineCleanup<'a> {
    session: &'a str,
    block: &'a str,
}
impl Drop for TypedLineCleanup<'_> {
    fn drop(&mut self) {
        let _ = Command::new("rex")
            .args([
                "send-key",
                "-s",
                self.session,
                "--block",
                self.block,
                "ctrl+u",
            ])
            .output();
    }
}

fn rex_out(args: &[&str]) -> String {
    let out = Command::new("rex")
        .args(args)
        .output()
        .unwrap_or_else(|e| panic!("rex {}: {e}", args.join(" ")));
    assert!(
        out.status.success(),
        "rex {} failed: {}",
        args.join(" "),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).to_string()
}

#[ignore = "needs a live opencode seat from e2e-live-five and FLYWHEEL_LIVE_E2E=1"]
#[test]
fn live_mail_to_standalone_opencode_seat_lands_via_events_without_typing() {
    if !enabled() {
        eprintln!("{LIVE_E2E} unset — live wake skipped");
        return;
    }
    let pin = live_var("FLYWHEEL_LIVE_PIN");
    let project = live_var("FLYWHEEL_LIVE_PROJECT");
    let session_id = live_var("FLYWHEEL_LIVE_SESSION");
    let block = live_var("FLYWHEEL_LIVE_BLOCK");

    // Short on purpose: a TUI input box horizontally scrolls a long paste, so
    // a full-length marker can be present on the pane yet absent from capture.
    let operator_text = "OT-7b0f";
    rex_out(&["send", "-s", &session_id, "-b", &block, "--", operator_text]);
    let _typed = TypedLineCleanup {
        session: &session_id,
        block: &block,
    };
    let before = rex_out(&["capture", "-s", &session_id, "-b", &block]);
    assert!(
        before.contains(operator_text),
        "operator text did not reach the box: {before}"
    );

    // Production wake for a standalone seat: addressed mail -> the seat's
    // events plugin delivers it. No probe types into this pane.
    let toron_bin = std::env::var("TORON_BIN").unwrap_or_else(|_| "toron".to_string());
    let sender = "CobaltRidge";
    let boot = Command::new(&toron_bin)
        .args(["agent", "bootstrap", "--project", &project, "--as", sender])
        .output()
        .expect("toron agent bootstrap");
    assert!(
        boot.status.success(),
        "bootstrap {sender} failed: {} {}",
        String::from_utf8_lossy(&boot.stdout),
        String::from_utf8_lossy(&boot.stderr)
    );

    let state_dir = std::env::var_os("FLYWHEEL_LIVE_STATE_DIR")
        .map(std::path::PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME").map(|h| {
                std::path::PathBuf::from(h)
                    .join(".local")
                    .join("state")
                    .join("flywheel")
            })
        })
        .expect("state dir");
    let sanitize = |raw: &str| {
        raw.chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') {
                    c
                } else {
                    '_'
                }
            })
            .collect::<String>()
    };
    let seat_dir = state_dir
        .join("mcp-events")
        .join(sanitize(&project))
        .join(sanitize(&pin));

    // Doorbell journal baseline: no Prompt ring to this pin may appear.
    let status_out = Command::new(flywheel())
        .arg("--robot-status")
        .output()
        .expect("flywheel --robot-status");
    let status_doc: serde_json::Value =
        serde_json::from_slice(&status_out.stdout).expect("robot-status JSON");
    let workspace = status_doc["agents"]
        .as_array()
        .and_then(|rows| {
            rows.iter()
                .find(|a| a["pane_id"].as_str() == Some(block.as_str()))
        })
        .and_then(|a| a["workspace_id"].as_str())
        .unwrap_or_else(|| panic!("no workspace_id for {block}: {status_doc}"))
        .to_string();
    let journal_path = doorbell_rt::FileStore::new(&state_dir).journal_file(&workspace);
    // The no-ring check is vacuous on a missing journal: require the file
    // to exist and hold this seat's boot rows before taking the baseline.
    let mut ready = || {
        let text = std::fs::read_to_string(&journal_path).unwrap_or_default();
        Some(if text.contains(&pin) {
            "ready".to_string()
        } else {
            "idle".to_string()
        })
    };
    let journal_ready = wait_for_seat_act(
        &mut ready,
        Duration::from_secs(90),
        Duration::from_millis(250),
    );
    assert!(
        journal_ready.is_ok(),
        "no doorbell journal rows for {workspace} at {}: {journal_ready:?}",
        journal_path.display()
    );
    let journal_baseline = std::fs::read_to_string(&journal_path)
        .map(|s| s.lines().count())
        .expect("journal exists after readiness");

    // Wait for the plugin to connect before sending (live_events_delivery
    // shape): a mail sent before the watch subscribes can sit past the
    // first verify and look lost.
    let verify_runs = |require_cursor: bool| {
        let mut cmd = Command::new(flywheel());
        cmd.args([
            "__events-verify-delivery",
            "--plugin",
            "opencode_inline",
            "--seat-dir",
        ])
        .arg(&seat_dir);
        if require_cursor {
            cmd.arg("--require-cursor");
        }
        cmd.output().is_ok_and(|out| out.status.success())
    };
    let mut connected = || {
        Some(if verify_runs(false) {
            "ready".to_string()
        } else {
            "idle".to_string()
        })
    };
    let plugin_ready = wait_for_seat_act(
        &mut connected,
        Duration::from_secs(90),
        Duration::from_millis(500),
    );
    assert!(
        plugin_ready.is_ok(),
        "events plugin never connected at {}: {plugin_ready:?}",
        seat_dir.display()
    );

    let marker = format!("mail-wake-{}-marker", std::process::id());
    let sent = Command::new(flywheel())
        .args([
            "mail",
            "send",
            "--project",
            &project,
            "--as",
            sender,
            "--to",
            &pin,
            "--subject",
            &marker,
            "--body",
            &marker,
        ])
        .output()
        .expect("flywheel mail send");
    assert!(
        sent.status.success(),
        "mail send failed: {} {}",
        String::from_utf8_lossy(&sent.stdout),
        String::from_utf8_lossy(&sent.stderr)
    );

    // The events plugin recorded the delivery for this seat (bounded poll,
    // like wait_for_positive_delivery in live_events_delivery).
    let mut delivered = || {
        Some(if verify_runs(true) {
            "ready".to_string()
        } else {
            "idle".to_string()
        })
    };
    let delivery_ready = wait_for_seat_act(
        &mut delivered,
        Duration::from_secs(90),
        Duration::from_millis(500),
    );
    assert!(
        delivery_ready.is_ok(),
        "events plugin never recorded delivery at {}: {delivery_ready:?}",
        seat_dir.display()
    );
    // The probe reports the seat route (Inject for standalone) and names
    // the harness session; it drives nothing.
    let probe = Command::new(flywheel())
        .args([
            "__wake-api",
            &project,
            &pin,
            "probe",
            &format!("wm-live-{}", std::process::id()),
        ])
        .output()
        .expect("__wake-api");
    let probe_text = String::from_utf8_lossy(&probe.stdout).to_string();
    assert!(
        probe.status.success(),
        "__wake-api failed: {probe_text} {}",
        String::from_utf8_lossy(&probe.stderr)
    );
    let probe_doc: serde_json::Value = serde_json::from_str(&probe_text).expect("probe JSON");
    let route = probe_doc["route"].as_str().unwrap_or("");
    assert!(
        route.starts_with("Inject"),
        "standalone seat route must be the seat route, not Api: {probe_text}"
    );
    let harness_session = probe_doc["session"]
        .as_str()
        .unwrap_or_else(|| panic!("probe named no session: {probe_text}"))
        .to_string();
    assert!(
        harness_session.starts_with("ses-"),
        "seat has no minted opencode session: {harness_session}"
    );

    let after = rex_out(&["capture", "-s", &session_id, "-b", &block]);
    assert!(
        after.contains(operator_text),
        "the wake overwrote the operator's box text: before={before} after={after}"
    );

    // Acting proof is the plane's word, not a pane-text diff: program_status
    // leaves idle, then the wake marker is in the seat's own session.
    let mut source = || {
        let out = Command::new("rex")
            .args([
                "block",
                "call",
                "-s",
                &session_id,
                "-b",
                &block,
                "program_status",
            ])
            .output()
            .ok()?;
        let text = String::from_utf8_lossy(&out.stdout).to_string();
        let busy = text.contains("busy") || text.contains("working") || text.contains("running");
        let messages = opencode_api(&[
            "GET",
            &format!("/api/session/{harness_session}/message?limit=20"),
        ]);
        Some(if busy && messages.contains(&marker) {
            "busy".to_string()
        } else {
            "idle".to_string()
        })
    };
    let outcome = wait_for_seat_act(
        &mut source,
        Duration::from_secs(90),
        Duration::from_millis(250),
    );
    assert!(
        outcome.is_ok(),
        "the seat never went busy with the wake marker landed: {outcome:?}; pane: {}",
        rex_out(&["capture", "-s", &session_id, "-b", &block])
    );

    // No doorbell ring was typed for this mail: no new Prompt action to
    // this pin in the journal since the baseline.
    let journal_now = std::fs::read_to_string(&journal_path).unwrap_or_default();
    let rings: Vec<&str> = journal_now
        .lines()
        .skip(journal_baseline)
        .filter(|line| line.contains("\"Prompt\"") && line.contains(&format!("\"pin\":\"{pin}\"")))
        .collect();
    assert!(
        rings.is_empty(),
        "doorbell typed a ring for {marker}: {rings:?}"
    );

    // The box still holds exactly the operator text — nothing appended.
    // The capture line carries the box border (`  ┃  OT-7b0f`): strip
    // leading whitespace and border chars, then compare exact.
    let settled = rex_out(&["capture", "-s", &session_id, "-b", &block]);
    assert!(
        settled.lines().any(|line| {
            line.trim_start_matches([' ', '\t', '┃', '│']).trim_end() == operator_text
        }),
        "the box no longer holds exactly the operator text: {settled}"
    );
}
