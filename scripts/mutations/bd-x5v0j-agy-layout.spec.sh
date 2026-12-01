# Sourced by scripts/verify-mutations.sh.
# bd-x5v0j: v1 verifier must read cursors from state/cursors.json.

CARGO_ARGS=(--bin flywheel)
TEST_FILTER=(v1_verifier_reads_load_marker_and_cursors_for_all_harnesses)

mutation "M1 v1 verifier ignores cursor files" \
    file=src/events_proof.rs \
    expect=v1_verifier_reads_load_marker_and_cursors_for_all_harnesses \
    find='    let cursor_rows = all_v1_cursors(&state_dir)?;' \
    replace='    let cursor_rows: Vec<(PathBuf, String, String)> = Vec::new();'
