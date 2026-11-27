# Sourced by scripts/verify-mutations.sh.
# bd-doorbell-deferred-highwater-1yzgl: an id in cursor_ids proves the mail was
# pulled even when the wake's whole-second stamp is one second past the mail's
# exact created_ts_us. Dropping the set rule rings the pulled mail again.

CARGO_ARGS=(-p flywheel --test doorbell_deferred_highwater)
TEST_FILTER=(a_pulled_mail_does_not_ring_at_the_idle_edge)

mutation "H1  drop the cursor_ids set rule and compare stamps only" \
    file=crates/doorbell-core/src/lib.rs \
    expect=a_pulled_mail_does_not_ring_at_the_idle_edge \
    find='                        && cursor_ids.iter().any(|id| id == &wake.key)' \
    replace='                        && false'
