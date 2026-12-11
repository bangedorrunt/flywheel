//! bd-znczi: static contract for the gated live events-delivery witness (P1).
//! bd-dotnx: also pins the pump-and-restart witness wiring.
//!
//! The live files cannot run in a proof (no rex session, bd-rrlo2 not landed
//! yet). These checks run ALWAYS: they pin the gate, the ignore discipline and
//! the e2e runner wiring so the live tests cannot silently rot into
//! ungated tests that boot live state during a normal `cargo test`.
//!
//! The positive per-seat proof in `tests/live_events_delivery.rs` supersedes
//! these static assertions; this file only pins the gate and runner wiring.

fn root() -> &'static str {
    env!("CARGO_MANIFEST_DIR")
}

fn assert_gated_and_ignored(rel: &str) {
    let src = std::fs::read_to_string(format!("{}/{rel}", root())).expect(rel);
    assert!(
        src.contains("FLYWHEEL_LIVE_E2E"),
        "the live file must gate on FLYWHEEL_LIVE_E2E: {rel}"
    );
    let mut tests = 0usize;
    let lines: Vec<&str> = src.lines().collect();
    for (i, line) in lines.iter().enumerate() {
        // Top-level live legs start at column 0; indented #[test]s inside
        // `mod ..._tests` are always-on unit tests and are exempt.
        if *line != "#[test]" {
            continue;
        }
        tests += 1;
        let next = lines.get(i + 1).unwrap_or(&"").trim().to_string();
        assert!(
            next.starts_with("#[ignore"),
            "every #[test] in a live file must be #[ignore]d; {rel} line {} is followed by {next:?}",
            i + 1
        );
    }
    assert!(
        tests >= 1,
        "the live witness must declare at least one test: {rel}"
    );
}

fn assert_runner_lists(test: &str) {
    let runner = std::fs::read_to_string(format!("{}/scripts/e2e-live-five.sh", root()))
        .expect("scripts/e2e-live-five.sh");
    // The runner also names files in per-leg env branches, so a bare
    // contains() passes even when the TESTS array dropped the leg. Check the
    // array it actually iterates.
    let start = runner
        .find("TESTS=(")
        .expect("the runner must declare a TESTS array");
    let end = runner[start..]
        .find(')')
        .map(|i| start + i)
        .unwrap_or(runner.len());
    let list = &runner[start..end];
    assert!(
        list.lines().any(|line| line.trim() == test),
        "the runner's TESTS array must include {test}: {list}"
    );
}

#[test]
fn live_events_delivery_is_gated_and_every_test_is_ignored() {
    assert_gated_and_ignored("tests/live_events_delivery.rs");
}

#[test]
fn e2e_live_five_runs_the_events_delivery_witness() {
    assert_runner_lists("tests/live_events_delivery.rs");
}

#[test]
fn live_pump_and_restart_is_gated_and_every_test_is_ignored() {
    assert_gated_and_ignored("tests/live_pump_and_restart.rs");
}

#[test]
fn e2e_live_five_runs_the_pump_and_restart_witness() {
    assert_runner_lists("tests/live_pump_and_restart.rs");
}

/// bd-llwf3: the gate runner must require every live check, so a skipped
/// leg fails instead of passing silently.
#[test]
fn e2e_live_five_requires_all_live_checks() {
    let runner = std::fs::read_to_string(format!("{}/scripts/e2e-live.sh", root()))
        .expect("scripts/e2e-live.sh");
    let five = runner
        .find("--five)")
        .expect("the runner must declare the --five branch");
    let branch = &runner[five..];
    assert!(
        branch.contains("export FLYWHEEL_LIVE_REQUIRE_ALL=1"),
        "the --five branch must export FLYWHEEL_LIVE_REQUIRE_ALL=1"
    );
}

/// bd-i5o09: the ring-once and fresh-seat witnesses must run in the gate.
#[test]
fn e2e_live_five_runs_the_ring_once_witness() {
    assert_runner_lists("tests/live_events_ring_once.rs");
}

#[test]
fn e2e_live_five_runs_the_fresh_opencode_seat_witness() {
    assert_runner_lists("tests/live_opencode_events.rs");
}

/// bd-ith5e: the cross-pin leak witness must run in the gate.
#[test]
fn e2e_live_five_runs_the_cross_pin_leak_witness() {
    assert_runner_lists("tests/live_cross_pin_leak.rs");
    assert_gated_and_ignored("tests/live_cross_pin_leak.rs");
}

#[test]
fn live_comms_matrix_is_gated_and_every_test_is_ignored() {
    assert_gated_and_ignored("tests/live_comms_matrix.rs");
}

#[test]
fn e2e_live_five_runs_the_comms_matrix_witness() {
    assert_runner_lists("tests/live_comms_matrix.rs");
}

/// bd-dhx1s: the seat plugin state and the doorbell journals both live under
/// the flywheel state dir. A default pointing at the toron dir makes every
/// seat_dir/journal lookup miss (delivery opencode_inline leg).
#[test]
fn live_state_dir_defaults_to_the_flywheel_state_dir() {
    let runner = std::fs::read_to_string(format!("{}/scripts/e2e-live-five.sh", root()))
        .expect("scripts/e2e-live-five.sh");
    let line = runner
        .lines()
        .find(|line| {
            line.trim_start()
                .starts_with("export FLYWHEEL_LIVE_STATE_DIR=")
        })
        .expect("the runner must default FLYWHEEL_LIVE_STATE_DIR");
    assert!(
        !line.contains("/toron\"") && !line.contains("/toron}"),
        "FLYWHEEL_LIVE_STATE_DIR must not default to the toron state dir: {line}"
    );
    assert!(
        line.contains("flywheel"),
        "FLYWHEEL_LIVE_STATE_DIR must default to the flywheel state dir: {line}"
    );
}

#[test]
fn live_runner_roots_project_dirs_in_a_temp_workspace_and_checks_survivors() {
    let runner = std::fs::read_to_string(format!("{}/scripts/e2e-live-five.sh", root()))
        .expect("scripts/e2e-live-five.sh");
    assert!(
        runner.contains("export FLYWHEEL_ROOT=\"$LIVE_WORKSPACE\""),
        "the runner must put project dirs under its temp workspace"
    );
    assert!(
        runner.contains("mktemp -d \"${TMPDIR:-/tmp}/e2e-live-five-ws."),
        "the temp workspace must come from mktemp under TMPDIR"
    );
    assert!(
        runner.contains("scripts/live-survivors.sh"),
        "teardown must run the survivor check"
    );
}
