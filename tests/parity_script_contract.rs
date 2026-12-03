//! Static contract for `scripts/e2e-plane-parity.sh` (bd-mz1c6).
//!
//! Spawn installs a supervisor unit named after the project slug, so a
//! scratch project derived from `%H%M%S` leaks
//! `dev.flywheel.doorbell.<HHMMSS>` units into the real launchd. This test
//! runs always (no gate, no sandbox needed): it reads the script, never
//! runs it, and spawns nothing — hence no TestSandbox routing.

fn script() -> std::path::PathBuf {
    std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("scripts/e2e-plane-parity.sh")
}

/// The scratch project must never be a bare timestamp.
#[test]
fn parity_scratch_project_is_never_a_bare_timestamp() {
    let src = std::fs::read_to_string(script()).expect("parity script");
    assert!(
        !src.contains("date +%H%M%S"),
        "scratch PROJ must not derive from %H%M%S"
    );
    let line = src
        .lines()
        .map(str::trim_start)
        .find(|l| l.starts_with("PROJ="))
        .expect("PROJ assignment");
    assert!(
        line.ends_with("/parity\"") || line.ends_with("/parity"),
        "PROJ leaf must be a fixed word, got: {line}"
    );
}
