# Sourced by scripts/verify-mutations.sh.
# bd-parx8: restore first-match cursor selection. Both new tests must go RED:
# the opencode verifier must not accept the first active watch at cursor 0, and
# the pi/claude/agy verifiers must not accept the first cursor file at 0.

CARGO_ARGS=(--bin flywheel)
TEST_FILTER=(verifier)

mutation "M1 opencode verifier falls back to the first active watch" \
    file=src/events_proof.rs \
    expect=opencode_verifier_checks_every_active_watch_in_both_file_orders \
    find=$'        .find(|(_, _, _, cursor, seen_count)| {\n            cursor_past_zero(cursor.as_deref()) || *seen_count > 0\n        })' \
    replace='        .find(|_| true)' 

mutation "M2 cursor verifiers fall back to the first cursor row" \
    file=src/events_proof.rs \
    expect=cursor_verifiers_check_every_cursor_file_in_both_orders \
    find='        .find(|(_, _, cursor)| cursor_past_zero(Some(cursor)))' \
    replace='        .find(|_| true)'
