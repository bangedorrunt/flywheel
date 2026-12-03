//! LIVE contract for the plane-parity gate script (bd-jxjbr).
//!
//! `scripts/e2e-plane-parity.sh` IS the live gate (the captain runs it with
//! `AGENT_NAME=<pin>`); these tests pin its no-spawn contract only:
//! `--help` exits 0 without spawning anything, and an unknown arg fails
//! fast with exit 2. Both are `#[ignore]`d AND gated on
//! `FLYWHEEL_LIVE_E2E`, so a plain `cargo test` never runs them.
//!
//! The full P1..P7 gate is proven by running the script itself, not here.

use std::collections::HashSet;
use std::path::PathBuf;
use std::process::Command;

const GATE: &str = "FLYWHEEL_LIVE_E2E";

fn enabled() -> bool {
    std::env::var(GATE).ok().as_deref() == Some("1")
}

fn script() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("scripts/e2e-plane-parity.sh")
}

fn rex_sessions() -> HashSet<String> {
    let out = Command::new("rex")
        .args(["ls"])
        .output()
        .expect("rex ls runs");
    assert!(
        out.status.success(),
        "rex ls: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .skip(1)
        .filter_map(|l| l.split_whitespace().next().map(str::to_string))
        .collect()
}

#[test]
#[ignore = "gated live: FLYWHEEL_LIVE_E2E=1 (bd-jxjbr parity --help contract)"]
fn parity_help_exits_zero_without_spawning() {
    if !enabled() {
        eprintln!("{GATE} unset — parity --help witness skipped");
        return;
    }
    let before = rex_sessions();
    let out = Command::new("bash")
        .arg(script())
        .arg("--help")
        .env_remove("AGENT_NAME")
        .output()
        .expect("parity --help runs");
    assert!(
        out.status.success(),
        "--help must exit 0: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.contains("Usage:"), "--help prints usage, got: {text}");
    let after = rex_sessions();
    assert_eq!(before, after, "--help must not spawn a session");
}

#[test]
#[ignore = "gated live: FLYWHEEL_LIVE_E2E=1 (bd-jxjbr parity unknown-arg contract)"]
fn parity_unknown_arg_fails_fast() {
    if !enabled() {
        eprintln!("{GATE} unset — parity unknown-arg witness skipped");
        return;
    }
    let out = Command::new("bash")
        .arg(script())
        .arg("--bogus-flag")
        .output()
        .expect("parity --bogus-flag runs");
    assert_eq!(out.status.code(), Some(2), "unknown arg must exit 2");
}
