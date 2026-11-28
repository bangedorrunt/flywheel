# Sourced by scripts/verify-mutations.sh.
# bd-2l90d: the host must expire deferrals at the armed events-ack deadline,
# and a busy-pane deferral must carry the wake event id for wake_rung dedupe.

CARGO_ARGS=(-p flywheel --bin flywheel -p doorbell-rt --lib)
TEST_FILTER=(
    events_ack_deadline_expires_a_deferral_without_a_sweep
    busy_pane_defers_with_the_wake_event_id
)

mutation "M1 host ignores the armed events-ack deadline" \
    file=src/doorbell_host.rs \
    expect=events_ack_deadline_expires_a_deferral_without_a_sweep \
    find='        if let BrainMsg::EventsAckDeadline { .. } = msg {' \
    replace='        if false {'

mutation "M2 busy-pane deferral drops the wake event id" \
    file=crates/doorbell-rt/src/sinks.rs \
    expect=busy_pane_defers_with_the_wake_event_id \
    find='        inner.queue.push_back((pin.into(), line.into(), event_id));' \
    replace='        inner.queue.push_back((pin.into(), line.into(), None));'
