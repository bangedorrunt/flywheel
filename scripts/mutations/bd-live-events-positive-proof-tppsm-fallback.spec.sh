# Sourced by scripts/verify-mutations.sh.
# bd-live-events-positive-proof-tppsm: the typed fallback ring and the
# at-least-once replay count live in the flywheel integration-test target.

CARGO_ARGS=(-p flywheel --test events_positive_proof)
TEST_FILTER=(
    doorbell_core_models_ack_silence_toron_next_no_ring_and_kill_fallback
    delivery_replay_counting_uses_the_kill_point_and_a_delivery_log
)

mutation "F1  delete the events-ack fallback ring after a fresh cursor read" \
    file=crates/doorbell-core/src/lib.rs \
    expect=doorbell_core_models_ack_silence_toron_next_no_ring_and_kill_fallback \
    find='                        ring_draining(&mut next, &mut actions, pin, deliverable, None);' \
    replace='                        let _ = deliverable;'

mutation "R1  allow any single repeat per mail" \
    file=src/events_proof.rs \
    expect=delivery_replay_counting_uses_the_kill_point_and_a_delivery_log \
    find='        if n > 1 && Some(mail.as_str()) != in_flight {' \
    replace='        if false {'

mutation "R2  drop the kill-point check" \
    file=src/events_proof.rs \
    expect=delivery_replay_counting_uses_the_kill_point_and_a_delivery_log \
    find='    let in_flight = pre_kill.last().map(String::as_str);' \
    replace='    let in_flight = None;'
