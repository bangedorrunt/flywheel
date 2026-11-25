# Sourced by scripts/verify-mutations.sh. bd-y5dvc.5 (FB2 part 1).
# One mutation per decision the spawn-marker tests claim to cover.

CARGO_ARGS=(-p flywheel --bin flywheel)
TEST_FILTER=(
    graph_marker_is_written_after_a_successful_spawn
    throttle_holds_across_successive_polls
    journal_failure_counter_lives_outside_the_poll_loop
)

# A failed spawn must not leave a marker that blocks restarts.
mutation "FB2-R1  marker written before the spawn" \
    file=src/durable.rs \
    expect=graph_marker_is_written_after_a_successful_spawn \
    find='    let child = std::process::Command::new(exe)' \
    replace='    let _ = crate::project_state::write_atomic(&marker, workflow.as_bytes());
    let child = std::process::Command::new(exe)'

# A dropped marker write must be counted, not ignored.
mutation "FB2-R2  marker write error discarded" \
    file=src/durable.rs \
    expect=graph_marker_is_written_after_a_successful_spawn \
    find='        note_journal_failure(marker_failures, "graph marker", e);' \
    replace='        let _ = e;'
