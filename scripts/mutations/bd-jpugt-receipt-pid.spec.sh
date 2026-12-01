# Sourced by scripts/verify-mutations.sh.
# bd-jpugt: v1 verifier must report the pid stamped by load-marker.json.

CARGO_ARGS=(--bin flywheel)
TEST_FILTER=(v1_verifier_liveness_report_only_and_marker_required)

mutation "M1 v1 receipt drops the marker pid" \
    file=src/events_proof.rs \
    expect=v1_verifier_liveness_report_only_and_marker_required \
    find=$'        pid: Some(pid),\n        cursor,' \
    replace=$'        pid: None,\n        cursor,'
