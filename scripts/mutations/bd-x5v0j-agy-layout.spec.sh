# Sourced by scripts/verify-mutations.sh.
# bd-x5v0j: the agy verifier must report the live pid stamped by the bridge,
# not read data/status.json which the pinned build no longer writes.

CARGO_ARGS=(--bin flywheel)
TEST_FILTER=(agy_verifier)

mutation "M1 agy receipt drops the load-marker pid" \
    file=src/events_proof.rs \
    expect=agy_verifier_reads_the_real_cursor_and_pid_layout \
    find=$'        path: marker_path.display().to_string(),\n        pid: Some(pid),\n        cursor,' \
    replace=$'        path: marker_path.display().to_string(),\n        pid: None,\n        cursor,'
