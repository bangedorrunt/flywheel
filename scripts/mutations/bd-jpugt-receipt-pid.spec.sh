# Sourced by scripts/verify-mutations.sh.
# bd-jpugt: the opencode verifier must report the pid stamped by the plugin's
# load marker. Dropping it leaves the live kill step with no pid to kill.

CARGO_ARGS=(--bin flywheel)
TEST_FILTER=(opencode_receipt_carries_the_live_load_marker_pid)

mutation "M1 opencode receipt drops the marker pid" \
    file=src/events_proof.rs \
    expect=opencode_receipt_carries_the_live_load_marker_pid \
    find=$'        path: path.display().to_string(),\n        pid: Some(pid),\n        cursor: cursor.clone(),' \
    replace=$'        path: path.display().to_string(),\n        pid: None,\n        cursor: cursor.clone(),'
