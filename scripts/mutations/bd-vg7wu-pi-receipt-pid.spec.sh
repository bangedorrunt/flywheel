# Sourced by scripts/verify-mutations.sh.
# bd-vg7wu: v1 verifier must report pid stamped by load-marker.json.

CARGO_ARGS=(--bin flywheel)
TEST_FILTER=(v1_verifier_reads_load_marker_and_cursors_for_all_harnesses)

mutation "M1 v1 receipt drops the marker pid" \
    file=src/events_proof.rs \
    expect=v1_verifier_reads_load_marker_and_cursors_for_all_harnesses \
    find=$'        pid: Some(pid),\n        cursor,' \
    replace=$'        pid: None,\n        cursor,'
