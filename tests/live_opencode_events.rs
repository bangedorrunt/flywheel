//! bd-o1z4m live witness: a fresh opencode seat wakes on one addressed mail
//! through its native events stream, exactly once (no doorbell double-ring).
//!
//! Live carve-out (AGENTS.md): every test is `#[ignore]`d AND this file is
//! gated on FLYWHEEL_LIVE_E2E, so it can never run by default. It uses a temp
//! HOME via TestSandbox and NEVER edits the operator's opencode config.
//!
//!   FLYWHEEL_LIVE_E2E=1 FLYWHEEL_LIVE_PROJECT=e2e-live-five \
//!     cargo test -p flywheel --test live_opencode_events -- --ignored --nocapture

use std::time::Duration;

include!("init_project_helper.rs");

fn gate() -> Option<String> {
    if std::env::var("FLYWHEEL_LIVE_E2E").ok().as_deref() != Some("1") {
        return None;
    }
    let project = std::env::var("FLYWHEEL_LIVE_PROJECT").ok()?;
    (!project.trim().is_empty()).then(|| format!("{project}-freshseat{}", std::process::id()))
}

fn text(out: &std::process::Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

fn json_field(v: &serde_json::Value, keys: &[&str]) -> Option<String> {
    let mut cur = v;
    for key in keys {
        cur = cur.get(key)?;
    }
    cur.as_str().map(str::to_string)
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
#[ignore = "gated live probe: FLYWHEEL_LIVE_E2E=1 needs a live toron and a throwaway rex session"]
fn a_fresh_opencode_seat_receives_one_addressed_mail_natively() {
    let model = live_model();
    let Some(project) = gate() else {
        eprintln!(
            "bd-o1z4m live witness skipped: set FLYWHEEL_LIVE_E2E=1 and FLYWHEEL_LIVE_PROJECT"
        );
        return;
    };
    // Live env, not a sandbox command (gate #14): a sandbox HOME has no
    // operator key, so no events token is minted and the plugin never
    // connects. Match live_events_delivery: inherited gate env.
    let bin = std::env::var("FLYWHEEL_BIN")
        .unwrap_or_else(|_| env!("CARGO_BIN_EXE_flywheel").to_string());
    let bin = &bin;
    let marker = format!("o1z4m-live-{}", std::process::id());

    let project_dir = init_live_project(bin, &project);

    // Spawn a throwaway seat. The pane env gets the per-pane events config
    // (experimental.mcp_events + the 0600 token path) from the spawn path.
    // Delivery-log dir on spawn, exactly as cross_pin does (gate #17):
    // without it no log file exists under the state delivery-logs dir.
    let delivery_dir = live_state_dir().join("delivery-logs");
    std::fs::create_dir_all(&delivery_dir).expect("delivery log dir");
    let spawned = live_env_cmd(bin)
        .env("FLYWHEEL_TEST_DELIVERY_LOG_DIR", &delivery_dir)
        .args([
            "spawn", &project, "--oc", "1", "--model", &model, "--escape", "--yes",
        ])
        .output()
        .expect("spawn a throwaway opencode seat");
    assert!(spawned.status.success(), "spawn failed: {}", text(&spawned));

    // Robot-status lists the captain too (bd-f7w3q); poll it.
    let seat_rows =
        wait_for_seats_live(bin, &project, 1, &String::from_utf8_lossy(&spawned.stdout));
    let seat = &seat_rows[0];
    let pin = json_field(seat, &["name"]).expect("seat pin");
    let pane_id = json_field(seat, &["pane_id"])
        .or_else(|| json_field(seat, &["pane"]))
        .expect("seat pane id");

    // Fail-safe cleanup: retire the seat even if an assertion panics.
    struct Retire<'a> {
        bin: &'a str,
        project: &'a str,
        pin: String,
        dir: std::path::PathBuf,
    }
    impl Drop for Retire<'_> {
        fn drop(&mut self) {
            let _ = live_env_cmd(self.bin)
                .args([
                    "retire",
                    &self.pin,
                    "--project",
                    self.project,
                    "--force-working",
                ])
                .output();
            retire_live_project(self.bin, self.project, &self.dir);
        }
    }
    let _retire = Retire {
        bin,
        project: &project,
        pin: pin.clone(),
        dir: project_dir.clone(),
    };

    // Send one addressed mail to the seat's pin (never typed into the pane).
    let _stdout = send_addressed_mail_live(bin, &project, &pin, &marker);
    let mail_id = resolve_mail_id(&project, &pin, &marker);

    // The plugin hint does not carry the subject, so the pane never shows
    // the marker (gate #15). Proof is the seat's delivery log: exactly
    // one row whose mail_id is the sent mail.
    let log_path = live_state_dir().join("delivery-logs").join(format!(
        "{}-{}.jsonl",
        project.replace(
            |c: char| !c.is_ascii_alphanumeric() && c != '-' && c != '_' && c != '.',
            "_"
        ),
        pin.replace(
            |c: char| !c.is_ascii_alphanumeric() && c != '-' && c != '_' && c != '.',
            "_"
        )
    ));
    let count_rows = |path: &std::path::Path| {
        delivery_log_mail_ids(path)
            .iter()
            .filter(|id| *id == &mail_id)
            .count()
    };
    let mut landed = || {
        Some(if count_rows(&log_path) >= 1 {
            "ready".to_string()
        } else {
            "idle".to_string()
        })
    };
    let ready = wait_for_seat_act(
        &mut landed,
        Duration::from_secs(120),
        Duration::from_millis(500),
    );
    assert!(
        ready.is_ok(),
        "native stream never delivered {mail_id} to {pin}: {ready:?}"
    );
    assert_eq!(
        count_rows(&log_path),
        1,
        "the native stream must deliver {mail_id} exactly once"
    );
    let _ = pane_id;
}
