# Sourced by scripts/verify-mutations.sh.
# bd-live-events-positive-proof-tppsm: the typed fallback ring and the
# at-least-once replay count live in the flywheel integration-test target.

CARGO_ARGS=(-p flywheel --test events_positive_proof)
TEST_FILTER=(
    doorbell_core_models_ack_silence_toron_next_no_ring_and_kill_fallback
    delivery_replay_counting_allows_one_repeat_but_not_full_replay_or_missing_mail
)

mutation "F1  delete the events-ack fallback ring after a fresh cursor read" \
    file=crates/doorbell-core/src/lib.rs \
    expect=doorbell_core_models_ack_silence_toron_next_no_ring_and_kill_fallback \
    find='                        ring_draining(&mut next, &mut actions, pin, deliverable, None);' \
    replace='                        let _ = deliverable;'

mutation "R1  replay check allows unlimited repeats" \
    file=src/events_proof.rs \
    expect=delivery_replay_counting_allows_one_repeat_but_not_full_replay_or_missing_mail \
    find='        if n > 2 {' \
    replace='        if false {'
