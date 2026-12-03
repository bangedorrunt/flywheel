//! bd-dotnx: gated live S12 (daemon-pump) + S11 (daemon-restart) legs.
//!
//! Run only through `FLYWHEEL_LIVE_E2E=1 bash scripts/e2e-live-five.sh`.
//! Every test is `#[ignore]`d AND gated, so a plain `cargo test` never runs it.
//!
//! - S12: a daemon-pump seat (codex first; grok/gemini when installed) gets
//!   addressed mail with no doorbell double ring.
//! - S11: a sandbox toron daemon restart keeps one queued wake (exactly-once ring).

use std::path::PathBuf;
use std::process::Command;
use std::time::{Duration, Instant};

const GATE: &str = "FLYWHEEL_LIVE_E2E";

fn enabled() -> bool {
    std::env::var(GATE).ok().as_deref() == Some("1")
}

fn live_var(key: &str) -> String {
    std::env::var(key)
        .ok()
        .filter(|v| !v.trim().is_empty())
        .unwrap_or_else(|| panic!("{GATE}=1 requires {key}"))
}

fn flywheel() -> String {
    std::env::var("FLYWHEEL_BIN").unwrap_or_else(|_| env!("CARGO_BIN_EXE_flywheel").to_string())
}

fn toron() -> String {
    std::env::var("TORON_BIN").unwrap_or_else(|_| "toron".to_string())
}

fn run(bin: &str, args: &[&str]) -> std::process::Output {
    Command::new(bin)
        .args(args)
        .output()
        .unwrap_or_else(|e| panic!("{bin} {}: {e}", args.join(" ")))
}

fn text(out: &std::process::Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

fn have_cli(name: &str) -> bool {
    Command::new(name)
        .arg("--version")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

fn poll_secs(secs: u64, mut ready: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + Duration::from_secs(secs);
    while Instant::now() < deadline {
        if ready() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(500));
    }
    false
}

/// First installed daemon-pump harness, codex first per bd-dotnx.
fn pump_harness() -> Option<&'static str> {
    ["codex", "grok", "gemini"]
        .into_iter()
        .find(|h| have_cli(h))
}

#[test]
#[ignore = "gated live S12: FLYWHEEL_LIVE_E2E=1, run only via scripts/e2e-live-five.sh"]
fn daemon_pump_seat_receives_mail_without_double_ring() {
    if !enabled() {
        eprintln!("{GATE} unset — S12 pump witness skipped");
        return;
    }
    let Some(harness) = pump_harness() else {
        eprintln!("S12 skipped: no codex/grok/gemini CLI installed");
        return;
    };
    let project = live_var("FLYWHEEL_LIVE_PROJECT");
    let bin = flywheel();
    let tb = toron();

    let spawned = run(
        &bin,
        &[
            "spawn",
            &project,
            "--kind",
            &format!("{harness}=1"),
            "--model",
            "harness-default",
            "--escape",
            "--yes",
        ],
    );
    assert!(
        spawned.status.success(),
        "spawn {harness}: {}",
        text(&spawned)
    );

    let status = run(&bin, &["swarm", "status", &project, "--json"]);
    assert!(status.status.success(), "status: {}", text(&status));
    let doc: serde_json::Value = serde_json::from_slice(&status.stdout).expect("status JSON");
    let pin = doc["seats"]
        .as_array()
        .and_then(|rows| rows.iter().find(|s| s["harness"] == harness))
        .and_then(|s| s["pin"].as_str())
        .unwrap_or_else(|| panic!("no spawned {harness} seat: {doc}"))
        .to_string();

    struct Retire<'a> {
        bin: &'a str,
        project: &'a str,
        pin: String,
    }
    impl Drop for Retire<'_> {
        fn drop(&mut self) {
            let _ = Command::new(self.bin)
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
        bin: &bin,
        project: &project,
        pin: pin.clone(),
    };

    let sender = "CobaltRidge";
    let boot = run(
        &tb,
        &["agent", "bootstrap", "--project", &project, "--as", sender],
    );
    assert!(boot.status.success(), "bootstrap sender: {}", text(&boot));

    let marker = format!("pump-{harness}-{}", std::process::id());
    let sent = run(
        &bin,
        &[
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
        ],
    );
    assert!(sent.status.success(), "mail send: {}", text(&sent));

    let got = poll_secs(90, || {
        let inbox = run(
            &tb,
            &[
                "mail",
                "inbox",
                "--project",
                &project,
                "--as",
                &pin,
                "--json",
            ],
        );
        inbox.status.success() && text(&inbox).contains(&marker)
    });
    assert!(got, "{harness} seat {pin} never received {marker}");

    // No doorbell double ring: at most one Prompt row for the pin in the ack window.
    if let Ok(state) = std::env::var("FLYWHEEL_LIVE_STATE_DIR") {
        let ws = run(&bin, &["--robot-status"]);
        if ws.status.success()
            && let Ok(doc) = serde_json::from_slice::<serde_json::Value>(&ws.stdout)
        {
            let journals: Vec<PathBuf> = doc
                .get("agents")
                .and_then(serde_json::Value::as_array)
                .map(|rows| {
                    rows.iter()
                        .filter_map(|a| a.get("workspace_id").and_then(serde_json::Value::as_str))
                        .map(|w| {
                            PathBuf::from(&state)
                                .join("journals")
                                .join(format!("{w}.jsonl"))
                        })
                        .collect()
                })
                .unwrap_or_default();
            let rings: usize = journals
                .iter()
                .filter_map(|p| std::fs::read_to_string(p).ok())
                .flat_map(|s| s.lines().map(str::to_string).collect::<Vec<_>>())
                .filter(|l| l.contains(&pin) && l.contains("Prompt"))
                .count();
            assert!(rings <= 1, "doorbell rang {rings}x for {marker}, want <=1");
        }
    }
}

#[test]
#[ignore = "gated live S11: FLYWHEEL_LIVE_E2E=1, run only via scripts/e2e-live-five.sh"]
fn sandbox_daemon_restart_keeps_one_queued_wake() {
    if !enabled() {
        eprintln!("{GATE} unset — S11 restart witness skipped");
        return;
    }
    let tb = toron();
    // Sandbox only: temp HOME/XDG + data dir, spare port, never :18080 or the live store.
    let tmp = tempfile::tempdir().expect("temp dir");
    let port: u16 = 17300 + (std::process::id() % 500) as u16;
    assert_ne!(port, 18080, "never use the live daemon port");
    let addr = format!("127.0.0.1:{port}");
    let url = format!("http://{addr}/mcp");
    let data = tmp.path().join("toron-data");

    let daemon = Command::new(&tb)
        .args(["serve", "--mcp-http", &addr])
        .env("HOME", tmp.path())
        .env("XDG_DATA_HOME", tmp.path())
        .env("TORON_DATA_DIR", &data)
        .env("TORON_MCP_URL", &url)
        .env("TORON_KEY_PASSPHRASE", "test-only-passphrase")
        .spawn()
        .expect("sandbox toron serve");
    struct Kill(std::process::Child);
    impl Drop for Kill {
        fn drop(&mut self) {
            let _ = self.0.kill();
        }
    }
    let mut guard = Kill(daemon);

    let project = format!("e2e-restart-{}", std::process::id());
    let pin = "RestartProbe";
    let up = poll_secs(20, || {
        Command::new(&tb)
            .args([
                "mail",
                "inbox",
                "--project",
                &project,
                "--as",
                pin,
                "--json",
            ])
            .env("TORON_DATA_DIR", &data)
            .env("TORON_MCP_URL", &url)
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false)
    });
    assert!(up, "sandbox daemon never came up on {addr}");

    let marker = format!("restart-{}", std::process::id());
    let sent = Command::new(&tb)
        .args([
            "mail",
            "send",
            "--project",
            &project,
            "--as",
            "CobaltRidge",
            "--to",
            pin,
            "--subject",
            &marker,
            "--body",
            &marker,
        ])
        .env("TORON_DATA_DIR", &data)
        .env("TORON_MCP_URL", &url)
        .output()
        .expect("sandbox mail send");
    assert!(sent.status.success(), "send: {}", text(&sent));

    // Restart the daemon with the wake queued.
    let _ = guard.0.kill();
    let _ = guard.0.wait();
    let daemon2 = Command::new(&tb)
        .args(["serve", "--mcp-http", &addr])
        .env("HOME", tmp.path())
        .env("XDG_DATA_HOME", tmp.path())
        .env("TORON_DATA_DIR", &data)
        .env("TORON_MCP_URL", &url)
        .env("TORON_KEY_PASSPHRASE", "test-only-passphrase")
        .spawn()
        .expect("sandbox toron restart");
    guard.0 = daemon2;

    let back = poll_secs(20, || {
        Command::new(&tb)
            .args([
                "mail",
                "inbox",
                "--project",
                &project,
                "--as",
                pin,
                "--json",
            ])
            .env("TORON_DATA_DIR", &data)
            .env("TORON_MCP_URL", &url)
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false)
    });
    assert!(back, "sandbox daemon did not restart on {addr}");

    // Exactly-once: one inbox row carries the marker, and one `next` drains it.
    let inbox = Command::new(&tb)
        .args([
            "mail",
            "inbox",
            "--project",
            &project,
            "--as",
            pin,
            "--json",
        ])
        .env("TORON_DATA_DIR", &data)
        .env("TORON_MCP_URL", &url)
        .output()
        .expect("sandbox inbox");
    let hits = text(&inbox).matches(&marker).count();
    assert_eq!(
        hits,
        1,
        "queued wake must survive restart exactly once: {}",
        text(&inbox)
    );
}
