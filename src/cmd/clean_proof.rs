// governance: ADR-0019 (close ceremony), bd-jp9z1.3.
//! Fail-fast ordering for `scripts/clean-proof.sh`.
//!
//! These are structure and subprocess tests, not unit tests of Rust code: the
//! rules they protect live in shell scripts. They run in well under a second
//! and need no compiler.
#![cfg(test)]

use std::path::PathBuf;
use std::process::Command;

fn repo_root() -> PathBuf {
    std::env::current_dir().unwrap_or_else(|_| PathBuf::from(env!("CARGO_MANIFEST_DIR")))
}

fn read_script(name: &str) -> String {
    std::fs::read_to_string(repo_root().join(name)).unwrap_or_else(|e| panic!("read {name}: {e}"))
}

/// The cheapest check runs first: the build, then the lint gate, then the
/// changed-file tests, then the suite. Each later failure costs minutes more.
#[test]
fn clean_proof_runs_build_then_clippy_then_suite() {
    let script = read_script("scripts/clean-proof.sh");
    let at = |needle: &str| {
        script
            .find(needle)
            .unwrap_or_else(|| panic!("clean-proof.sh does not run {needle:?}"))
    };
    let build = at("run_step build ");
    let clippy = at("run_step verify-clippy bash scripts/verify-clippy.sh");
    let changed = at("run_changed_file_tests || true");
    let suite = at("run_parallel_step suite ");
    assert!(
        build < clippy && clippy < changed && changed < suite,
        "clippy and changed-file tests must land before the suite starts"
    );
}

/// A proof of one sha must run THAT sha's driver (bd-jp9z1.3 follow-up).
/// Otherwise another lane's uncommitted edit to clean-proof.sh silently changes
/// what a receipt of an older sha checks, and a proof of a tree without a new
/// step dies on the working copy's version of it.
#[test]
fn a_sha_proof_runs_the_revisions_own_driver() {
    let _env = crate::config::lock_env();
    let dir = tempfile::tempdir().expect("tempdir");
    let scripts = dir.path().join("scripts");
    std::fs::create_dir_all(&scripts).unwrap();
    let real_driver = std::fs::read_to_string(repo_root().join("scripts/clean-proof.sh")).unwrap();
    let real_lib = std::fs::read_to_string(repo_root().join("scripts/proof-lib.sh")).unwrap();
    std::fs::write(scripts.join("proof-lib.sh"), &real_lib).unwrap();
    // The committed driver announces itself once it is actually running.
    let marker = "echo 'REV-DRIVER-RAN' >&2\n";
    let at = real_driver
        .find("\n# shellcheck source=proof-lib.sh")
        .expect("the snapshot block is followed by the library source line")
        + 1;
    let committed = format!("{}{}{}", &real_driver[..at], marker, &real_driver[at..]);
    std::fs::write(scripts.join("clean-proof.sh"), &committed).unwrap();
    for args in [
        vec!["init", "-q"],
        vec!["config", "user.email", "t@example.com"],
        vec!["config", "user.name", "T"],
        vec!["add", "scripts"],
        vec!["commit", "-q", "-m", "driver at the proven rev"],
    ] {
        assert!(
            Command::new("git")
                .current_dir(dir.path())
                .args(args)
                .status()
                .unwrap()
                .success()
        );
    }
    let rev = String::from_utf8(
        Command::new("git")
            .current_dir(dir.path())
            .args(["rev-parse", "HEAD"])
            .output()
            .unwrap()
            .stdout,
    )
    .unwrap()
    .trim()
    .to_string();
    // The working tree now carries a driver WITHOUT the marker: the copy a
    // buggy snapshot would run.
    std::fs::write(scripts.join("clean-proof.sh"), &real_driver).unwrap();

    let lock = dir.path().join("clean-proof.lock");
    // A proof of one sha must be judged on its own, never on the variables a
    // proof that is CURRENTLY RUNNING exported into this process (that is how
    // this test first failed inside a real proof: CLEAN_PROOF_SNAPSHOTTED made
    // the child skip the driver resolution it is here to prove). Poison this
    // process with them so the fence is proved on every run, not only when an
    // outer proof happens to be in flight.
    unsafe {
        std::env::set_var("CLEAN_PROOF_SNAPSHOTTED", "1");
        std::env::set_var("CLEAN_PROOF_DRIVER_SHA", "poison");
    }
    let out = Command::new("bash")
        .arg(scripts.join("clean-proof.sh"))
        .args(["--sha", &rev, "--lock-hold-test", "0"])
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("HOME", dir.path().join("home"))
        .env("TMPDIR", dir.path())
        .env("CLEAN_PROOF_LOCK_FILE", &lock)
        .output()
        .expect("run clean-proof");
    unsafe {
        std::env::remove_var("CLEAN_PROOF_SNAPSHOTTED");
        std::env::remove_var("CLEAN_PROOF_DRIVER_SHA");
    }
    let err = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(
        err.contains(&format!("driver from {rev}")),
        "the driver source sha is named: {err}"
    );
    assert!(
        err.contains("REV-DRIVER-RAN"),
        "the revision's driver actually ran, not the working tree's: {err}"
    );
}

/// bd-2gxup: a stale Cargo.lock must fail the proof's build step.
#[test]
fn clean_proof_builds_with_a_locked_lockfile() {
    let script = read_script("scripts/clean-proof.sh");
    assert!(
        script.contains("build --workspace --all-targets --locked"),
        "the proof build must refuse a stale Cargo.lock at the build step"
    );
}

/// The beads-ledger guard reads a close CLAIM from a structured trailer, never
/// from a bead id that merely appears in prose (bd-sy7vn). Its own self-test
/// pins both directions; a subject like "close the duplicates against bd-x"
/// must not read as a claim on bd-x.
#[test]
fn the_beads_ledger_guard_reads_trailers_not_prose() {
    let out = Command::new("bash")
        .arg(repo_root().join("scripts/check-beads-ledger.sh"))
        .arg("--self-test")
        .output()
        .expect("run the ledger guard self-test");
    assert!(
        out.status.success(),
        "ledger guard self-test failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn sibling_tests_source() -> String {
    let script = read_script("scripts/clean-proof.sh");
    let start = script
        .find("\nsibling_tests() {")
        .expect("clean-proof.sh defines sibling_tests")
        + 1;
    let end = script[start..]
        .find("\n}\n")
        .expect("sibling_tests is a closed function")
        + start
        + 2;
    script[start..end].to_string()
}

/// bd-lfii3: a red sibling suite fails the proof at a step that names the
/// sibling and carries the sibling test's own failure line.
#[test]
fn a_failing_sibling_suite_fails_the_step_naming_it() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().expect("tempdir");
    let tmp = dir.path();
    std::fs::create_dir_all(tmp.join("toron")).unwrap();
    std::fs::write(
        tmp.join("toron/Cargo.toml"),
        "[package]\nname = \"toron\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();

    let bin = tmp.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let mbx = bin.join("mbx");
    std::fs::write(
        &mbx,
        "#!/bin/sh\nif [ \"$1\" = test ]; then echo \"$*\" >> \"$ARGS_LOG\"; echo 'test catalog_shapes ... FAILED'; echo 'test tools_list_fresh ... FAILED'; exit 1; fi\nexit 0\n",
    )
    .unwrap();
    let mut perms = std::fs::metadata(&mbx).unwrap().permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&mbx, perms).unwrap();

    let sourced = tmp.join("sibling.sh");
    std::fs::write(&sourced, sibling_tests_source()).unwrap();
    let driver = tmp.join("driver.sh");
    std::fs::write(
        &driver,
        r#"set -u
TMP="$1"; MBX=("$2"); STEPS_LOG="$3"; FAILED_STEP=""
. "$4"
run_step() {
  local name="$1"; shift
  echo "$name" >> "$STEPS_LOG"
  "$@" >> "$STEPS_LOG" 2>&1 || FAILED_STEP="$name"
  return 0
}
sibling_tests <<< "toron"
echo "FAILED=$FAILED_STEP"
"#,
    )
    .unwrap();
    let steps_log = tmp.join("steps.log");
    let args_log = tmp.join("args.log");

    let out = Command::new("bash")
        .arg(&driver)
        .arg(tmp)
        .arg(&mbx)
        .arg(&steps_log)
        .arg(&sourced)
        .env("ARGS_LOG", &args_log)
        .output()
        .expect("run sibling_tests");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let log = std::fs::read_to_string(&steps_log).unwrap_or_default();
    assert!(
        log.contains("sibling-toron-tests"),
        "step names sibling: {log}"
    );
    assert!(
        log.contains("catalog_shapes"),
        "first sibling red carried: {log}"
    );
    assert!(
        log.contains("tools_list_fresh"),
        "every red sibling test is listed, not just the first: {log}"
    );
    assert!(
        std::fs::read_to_string(&args_log)
            .unwrap_or_default()
            .contains("--no-fail-fast"),
        "the sibling suite asks for all failures"
    );
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("FAILED=sibling-toron-tests"),
        "failed step recorded: {}",
        String::from_utf8_lossy(&out.stdout)
    );

    std::fs::write(&mbx, "#!/bin/sh\necho 'test result: ok'\nexit 0\n").unwrap();
    let mut perms = std::fs::metadata(&mbx).unwrap().permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&mbx, perms).unwrap();
    std::fs::write(&steps_log, "").unwrap();
    let out = Command::new("bash")
        .arg(&driver)
        .arg(tmp)
        .arg(&mbx)
        .arg(&steps_log)
        .arg(&sourced)
        .output()
        .expect("run sibling_tests green");
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("FAILED="),
        "a green sibling does not fail the proof: {}",
        String::from_utf8_lossy(&out.stdout)
    );
}

/// bd-7qhz0: a skipped job after a failed build must never read as a green
/// receipt. The merge is tested against the real script with a build failure
/// and skipped test/lint fragments.
#[test]
fn ci_receipt_marks_skipped_jobs_failed_when_build_fails() {
    let parts = tempfile::tempdir().expect("tempdir");
    let script = repo_root().join("scripts/merge-proof-receipt.py");
    let out = Command::new("python3")
        .arg(script)
        .arg(parts.path())
        .arg("success,failure,skipped,skipped,skipped")
        .arg("abc123")
        .arg("false")
        .output()
        .expect("run receipt merge");
    assert!(
        out.status.success(),
        "merge failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let doc: serde_json::Value =
        serde_json::from_slice(&out.stdout).expect("merge prints a receipt");
    assert_eq!(doc["ok"], serde_json::json!(false), "build failure is red");
    assert_eq!(doc["failed_step"], serde_json::json!("build"));
    let steps = doc["steps"].as_array().expect("steps array");
    assert!(
        steps.iter().any(|s| s["name"] == "build"),
        "the receipt must carry the build step"
    );
    for step in steps {
        if step["name"] == "prepare" {
            continue;
        }
        assert_eq!(
            step["ok"],
            serde_json::json!(false),
            "{} must not read green: {step}",
            step["name"]
        );
        assert!(
            step["conclusion"]
                .as_str()
                .is_some_and(|c| c.starts_with("skipped:") || c == "failure"),
            "a real conclusion is recorded: {step}"
        );
    }
}
