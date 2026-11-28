# Sourced by scripts/verify-mutations.sh.
# bd-k56p6: the claude verifier must accept the cursors layout the pinned
# plugin really writes, not only the .watches.json fixture shape.

CARGO_ARGS=(--bin flywheel)
TEST_FILTER=(claude_verifier_accepts_the_real_cursors_layout)

mutation "M1 claude verifier ignores cursor subscriptions" \
    file=src/events_proof.rs \
    expect=claude_verifier_accepts_the_real_cursors_layout \
    find='    let cursors_path = if has_cursor_subscriptions(&state_dir)? {' \
    replace='    let cursors_path = if false {'

mutation "M2 claude receipt drops the cursors record path" \
    file=src/events_proof.rs \
    expect=claude_verifier_accepts_the_real_cursors_layout \
    find='        path: record_path.display().to_string(),' \
    replace='        path: String::new(),'
