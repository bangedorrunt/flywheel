# Sourced by scripts/verify-mutations.sh.
# bd-doorbell-deferred-highwater-1yzgl: an id in cursor_ids proves the mail was
# pulled even when the wake's whole-second stamp is one second past the mail's
# exact created_ts_us. Dropping the set rule rings the pulled mail again.

CARGO_ARGS=(-p flywheel --test doorbell_deferred_highwater)
TEST_FILTER=(a_pulled_mail_does_not_ring_at_the_idle_edge)

mutation "H1  drop the cursor_ids membership rule" \
    file=crates/doorbell-core/src/lib.rs \
    expect=a_pulled_mail_does_not_ring_at_the_idle_edge \
    find='    ids.iter().any(|x| x == id) || created_us < cursor_us' \
    replace='    created_us < cursor_us'

mutation "H2  watch arm ignores ts_ms and stamps from created_at seconds" \
    file=crates/doorbell-core/src/lib.rs \
    expect=a_pulled_mail_does_not_ring_at_the_idle_edge \
    find='            let created_us = watch_created_us(line);' \
    replace='            let created_us = watch_created_at(line).map(|s| (s as i64).saturating_mul(1_000_000));'
