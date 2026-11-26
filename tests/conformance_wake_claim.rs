//! WakeClaim conformance over one recorded wake (bd-svw08, ADR-0024).
//! The trace is the ordered effect-journal shape of one claim-to-delivery run:
//! claim intent, claim, journal, fsync, enqueue, ring, delivered.

use std::path::Path;

#[test]
fn recorded_wake_run_conforms_to_the_model() {
    let Some(checker) = std::env::var("FLYWHEEL_EVERYSTATE").ok() else {
        return;
    };
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let models = root.join(".agents/skills/verify-protocol-tla/models");
    let trace = root.join(".agents/skills/verify-protocol-tla/traces/WakeClaim.recorded.jsonl");
    let out = std::process::Command::new(checker)
        .arg("conform")
        .arg("-trace")
        .arg(trace)
        .arg("-config")
        .arg(models.join("WakeClaim.cfg"))
        .arg(models.join("WakeClaim.tla"))
        .output()
        .expect("everystate conform");
    assert!(
        out.status.success(),
        "recorded wake run must conform: {}",
        String::from_utf8_lossy(&out.stdout)
    );
}
