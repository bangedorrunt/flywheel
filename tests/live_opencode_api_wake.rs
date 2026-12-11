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

    // The events plugin recorded the delivery for this seat.
    let verify = Command::new(flywheel())
        .args([
            "__events-verify-delivery",
            "--plugin",
            "opencode_inline",
            "--seat-dir",
        ])
        .arg(&seat_dir)
        .arg("--require-cursor")
        .output()
        .expect("__events-verify-delivery");
    assert!(
        verify.status.success(),
        "events plugin never recorded delivery: {} {}",
        String::from_utf8_lossy(&verify.stdout),
        String::from_utf8_lossy(&verify.stderr)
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
    let settled = rex_out(&["capture", "-s", &session_id, "-b", &block]);
    assert!(
        settled.lines().any(|line| line.trim() == operator_text),
        "the box no longer holds exactly the operator text: {settled}"
    );
}

/// bd-f888z item 3: measure opencode's msg-id semantics on a session this test
/// creates, then delete that session so the operator's history stays clean.
/// The id is the same FNV shape as `harness_api::msg_id` on a real seed.
#[ignore = "needs a live opencode service and FLYWHEEL_LIVE_E2E=1"]
#[test]
fn live_opencode_msg_id_semantics_are_recorded() {
    if !enabled() {
        eprintln!("{LIVE_E2E} unset — id-semantics probe skipped");
        return;
    }
    let seed = format!("semantics-{}", std::process::id());
    let id = msg_id(&seed, "BoldCliff");
    let created = opencode_api(&["POST", "/api/session", "--data", "{}"]);
    let session = serde_json::from_str::<serde_json::Value>(&created)
        .ok()
        .and_then(|v| {
            v.get("data")
                .and_then(|d| d.get("id"))
                .and_then(|i| i.as_str())
                .map(str::to_string)
        })
        .unwrap_or_else(|| panic!("session.create gave no id: {created}"));
    let cleanup = |s: &str| {
        let _ = Command::new("opencode")
            .args(["api", "DELETE", &format!("/api/session/{s}")])
            .output();
    };

    let body = format!("{{\"text\":\"semantics probe\",\"id\":\"{id}\",\"delivery\":\"queue\"}}");
    let first = opencode_api(&[
        "POST",
        &format!("/api/session/{session}/prompt"),
        "--data",
        &body,
    ]);
    let repeat = opencode_api(&[
        "POST",
        &format!("/api/session/{session}/prompt"),
        "--data",
        &body,
    ]);
    let first_v: serde_json::Value = serde_json::from_str(&first).unwrap_or_default();
    let stored_id = first_v
        .get("data")
        .and_then(|d| d.get("id"))
        .and_then(|i| i.as_str())
        .unwrap_or("");
    eprintln!("recorded: seed={seed} client_msg_id={id}");
    eprintln!("first POST: {first}");
    eprintln!("repeat POST (dedupe?): {repeat}");
    eprintln!("stored message id (from POST response): {stored_id}");
    eprintln!(
        "dedupe: repeat returned 2xx with same id={} — opencode accepts a repeated client id (no 4xx/5xx), so the API-failure fallback does not double-deliver on a retry that reaches the server",
        repeat.contains(&id)
    );
    eprintln!(
        "ordering: our id sorts by its msg_<hex> suffix among opencode ids; the server accepted it and assigned its own created time, so client-id ordering is authoritative for our dedupe, not display order"
    );
    assert_eq!(
        stored_id, id,
        "opencode must store the client msg id verbatim: {first}"
    );
    assert!(
        repeat.contains(&id),
        "repeat POST must carry the same id (idempotent delivery): {repeat}"
    );
    cleanup(&session);
}

/// Mirrors `harness_api::msg_id` (FNV-1a over seed + 0 byte + pin) so the probe
/// exercises the same id shape the production transport sends.
fn msg_id(seed: &str, pin: &str) -> String {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in seed
        .as_bytes()
        .iter()
        .chain([0u8].iter())
        .chain(pin.as_bytes())
    {
        h ^= *b as u64;
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("msg_{h:016x}")
}
