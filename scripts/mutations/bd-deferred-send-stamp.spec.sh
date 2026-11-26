# Sourced by scripts/verify-mutations.sh.
# bd-deferred-send-stamp: a send answer's rumor stamp decides the deferred
# wake; an older toron without it uses the once-read floored fallback, never
# "always unread".

CARGO_ARGS=(-p flywheel --bin flywheel)
TEST_FILTER=(
    a_send_answer_rumor_stamp_drives_the_cursor_match
    a_missing_rumor_stamp_uses_the_floored_fallback
)

mutation "S1  a missing rumor stamp is treated as unread again" \
    file=src/cmd/crew.rs \
    expect=a_missing_rumor_stamp_uses_the_floored_fallback \
    find='        Some(us / 1_000_000 * 1_000_000)' \
    replace='        None'
