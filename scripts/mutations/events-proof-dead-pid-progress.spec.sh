# Sourced by scripts/verify-mutations.sh.
# bd-lsv83: a dead load-marker pid is not a failure when the plugin kept
# writing cursor/watch state after the marker (process takeover / reload).

CARGO_ARGS=(--bin flywheel)
TEST_FILTER=(dead_pid_but_cursor_progress_passes_with_detail dead_pid_no_cursor_progress_fails)

mutation "D1  dead marker pid with cursor progress is rejected as not alive" \
    file=src/events_proof.rs \
    expect=dead_pid_but_cursor_progress_passes_with_detail \
    find=$'            if let Ok(mtime) = fs::metadata(&path).and_then(|m| m.modified())\n                && mtime > marker_mtime' \
    replace=$'            if let Ok(mtime) = fs::metadata(&path).and_then(|m| m.modified())\n                && false'
