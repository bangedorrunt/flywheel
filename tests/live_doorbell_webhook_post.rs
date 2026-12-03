//! LIVE leg for the bd-jxjbr webhook port: the retired standalone `doorbell`
//! binary is gone, so this drives the flywheel-hosted `__doorbell`
//! (embedded doorbell-rt Brain + SinkManager) in a full sandbox — temp
//! HOME + XDG state, stub toron on PATH, stub wake.sock server replaying
//! watch lines, spare ports. Never :18080, never the live store.
//!
//! Every test is `#[ignore]`d AND gated on `FLYWHEEL_LIVE_E2E`, so a plain
//! `cargo test` never runs it. The captain runs the live gate; crews only
//! compile-check this file.
//!
//! ```text
//! FLYWHEEL_LIVE_E2E=1 cargo test -p flywheel --test live_doorbell_webhook_post -- --ignored --nocapture
//! ```
//!
//! What it proves (the script asserts each row): subscription row -> host
//! registers the row's endpoint -> pane-less pin's digest batch POSTs to
//! the URL's own port+path naming the pin -> off-allowlist endpoint is
//! refused loudly and silently (fail-closed).

use std::path::PathBuf;
use std::process::Command;
use std::time::Duration;

const GATE: &str = "FLYWHEEL_LIVE_E2E";

fn enabled() -> bool {
    std::env::var(GATE).ok().as_deref() == Some("1")
}

#[test]
#[ignore = "gated live: FLYWHEEL_LIVE_E2E=1 (bd-jxjbr webhook POST proof)"]
fn webhook_post_end_to_end() {
    if !enabled() {
        eprintln!("{GATE} unset — webhook POST witness skipped");
        return;
    }
    let script = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("scripts/e2e-doorbell-webhook.sh");
    assert!(script.is_file(), "missing {}", script.display());
    let mut child = Command::new("bash")
        .arg(&script)
        .env("DOORBELL_HOOK_TEST_PORT", "18996")
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("spawn e2e-doorbell-webhook.sh");
    let timeout = Duration::from_secs(300);
    let start = std::time::Instant::now();
    loop {
        match child.try_wait().expect("poll webhook script") {
            Some(status) => {
                let out = child.wait_with_output().expect("read webhook output");
                let text = format!(
                    "{}{}",
                    String::from_utf8_lossy(&out.stdout),
                    String::from_utf8_lossy(&out.stderr)
                );
                assert!(status.success(), "webhook script failed:\n{text}");
                assert!(text.contains("RESULT: PASS"), "no RESULT: PASS:\n{text}");
                for row in [
                    "host registered the row's endpoint",
                    "endpoint received a POST",
                    "the URL's PATH was honoured",
                    "the URL's PORT was honoured",
                    "the wake's pin is named in the delivered payload",
                    "off-allowlist endpoint refused loudly",
                    "nothing was sent to the refused endpoint",
                ] {
                    assert!(
                        text.contains(&format!("PASS: {row}")),
                        "missing row {row}:\n{text}"
                    );
                }
                return;
            }
            None => {
                if start.elapsed() > timeout {
                    child.kill().expect("kill hung webhook script");
                    panic!("webhook script timed out after {timeout:?}");
                }
                std::thread::sleep(Duration::from_secs(5));
            }
        }
    }
}
