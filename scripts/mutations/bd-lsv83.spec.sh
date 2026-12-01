# Sourced by scripts/verify-mutations.sh. bd-lsv83.
CARGO_ARGS=(-p flywheel --bin flywheel)
TEST_FILTER=(
    claude_verifier_accepts_the_real_cursors_layout
    claude_receipt_carries_the_live_bridge_pid_and_fails_dead
)

mutation "L1  the claude load marker is ignored again" \
    file=src/events_proof.rs \
    expect=claude_verifier_accepts_the_real_cursors_layout \
    find='    let (pid, progress) = load_marker_pid(&state_dir, "claude_plugin")?;' \
    replace='    let (pid, progress): (u64, Option<String>) = (0, None);'

mutation "L2  a dead marker pid is accepted" \
    file=src/events_proof.rs \
    expect=claude_receipt_carries_the_live_bridge_pid_and_fails_dead \
    find=$'    if crate::daemon::process_alive(pid as u32) {\n        return Ok((pid, None));\n    }' \
    replace=$'    if true {\n        return Ok((pid, None));\n    }'
