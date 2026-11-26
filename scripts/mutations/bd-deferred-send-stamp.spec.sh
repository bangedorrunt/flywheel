# Sourced by scripts/verify-mutations.sh.
# bd-deferred-send-stamp: the deferred mail stamp comes from the send answer,
# not from a clock read after the send.

CARGO_ARGS=(-p flywheel --bin flywheel)
TEST_FILTER=(a_send_answer_rumor_stamp_drives_the_cursor_match)

mutation "S1  the deferred stamp is read from the clock after the send" \
    file=src/cmd/crew.rs \
    expect=a_send_answer_rumor_stamp_drives_the_cursor_match \
    find='        created_us: sent.created_us,' \
    replace='        created_us: i64::try_from(crate::doorbell::now_micros()).ok(),'
