//! Shell witnesses no other test runs, so CI runs every `scripts/test-*.sh`.
//!
//! A witness that needs a harness of its own (a fake toron, a built binary)
//! is run by the test file that names it; every other `scripts/test-*.sh`
//! runs here in a sandbox. The coverage ledger gate runs here too.

use std::path::Path;

use flywheel_test_sandbox::TestSandbox;

fn root() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR"))
}

fn bash(script: &str, args: &[&str]) -> std::process::Output {
    let sandbox = TestSandbox::new();
    sandbox
        .command("bash")
        .env("PATH", sandbox.path_env())
        .arg(root().join("scripts").join(script))
        .args(args)
        .current_dir(root())
        .output()
        .unwrap_or_else(|e| panic!("run scripts/{script}: {e}"))
}

/// The witnesses that no other test file names.
fn unharnessed_witnesses() -> Vec<String> {
    let tests: Vec<String> = std::fs::read_dir(root().join("tests"))
        .expect("tests dir")
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| {
            p.extension().is_some_and(|x| x == "rs")
                && p.file_name().is_some_and(|n| n != "script_witnesses.rs")
        })
        .map(|p| std::fs::read_to_string(p).unwrap_or_default())
        .collect();
    let mut found: Vec<String> = std::fs::read_dir(root().join("scripts"))
        .expect("scripts dir")
        .filter_map(|e| e.ok()?.file_name().into_string().ok())
        .filter(|n| n.starts_with("test-") && n.ends_with(".sh"))
        .filter(|n| !tests.iter().any(|src| src.contains(n.as_str())))
        .collect();
    found.sort();
    found
}

#[test]
fn every_unharnessed_witness_passes() {
    let witnesses = unharnessed_witnesses();
    assert!(!witnesses.is_empty(), "no shell witnesses found");
    let failed: Vec<String> = witnesses
        .iter()
        .filter_map(|w| {
            let out = bash(w, &[]);
            (!out.status.success()).then(|| {
                format!(
                    "{w}:\n{}{}",
                    String::from_utf8_lossy(&out.stdout),
                    String::from_utf8_lossy(&out.stderr)
                )
            })
        })
        .collect();
    assert!(
        failed.is_empty(),
        "witnesses failed:\n{}",
        failed.join("\n")
    );
}

#[test]
fn the_coverage_ledger_is_consistent() {
    let out = bash("verify-coverage.sh", &[]);
    assert!(
        out.status.success(),
        "verify-coverage: {}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}
