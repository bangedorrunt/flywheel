# Sourced by scripts/verify-mutations.sh.
# bd-live-events-positive-proof-tppsm: the typed fallback ring must survive a
# client kill with unread mail; the binary-target spec cannot run this test.

CARGO_ARGS=(-p flywheel --test events_positive_proof)
TEST_FILTER=(doorbell_core_models_ack_silence_toron_next_no_ring_and_kill_fallback)

mutation "F1  delete the events-ack fallback ring after a fresh cursor read" \
    file=crates/doorbell-core/src/lib.rs \
    expect=doorbell_core_models_ack_silence_toron_next_no_ring_and_kill_fallback \
    find='                        ring_draining(&mut next, &mut actions, pin, deliverable, None);' \
    replace='                        let _ = deliverable;'
