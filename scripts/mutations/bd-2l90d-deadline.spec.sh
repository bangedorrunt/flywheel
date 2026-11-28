# Sourced by scripts/verify-mutations.sh.
# bd-2l90d: the host must expire deferrals at the armed events-ack deadline,
# and a busy-pane deferral must carry the wake event id for wake_rung dedupe.

CARGO_ARGS=(-p flywheel --bin flywheel -p doorbell-rt --lib)
TEST_FILTER=(
    events_ack_deadline_expires_a_deferral_without_a_sweep
    busy_pane_defers_with_the_wake_event_id
    prompt_refused_keeps_the_agy_wake_id_through_the_host
    armed_events_ack_deadline_fires_without_a_sweep
    events_door_pins_cover_a_bridge_only_seat_not_a_codex_seat
    a_tick_with_nothing_to_stamp_never_reads_the_plane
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

mutation "M6 stamp path resolves pins on every tick" \
    file=src/doorbell_host.rs \
    expect=a_tick_with_nothing_to_stamp_never_reads_the_plane \
    find='        if unstamped.is_empty() {' \
    replace='        if false {'

mutation "M5 events-door filter admits a codex seat" \
    file=src/doorbell_host.rs \
    expect=events_door_pins_cover_a_bridge_only_seat_not_a_codex_seat \
    find='            if harness.is_some_and(crate::harness_registry::is_events_door_pin) {' \
    replace='            if true {'

mutation "M4 enqueued wakes are never stamped" \
    file=src/doorbell_host.rs \
    expect=armed_events_ack_deadline_fires_without_a_sweep \
    find='                    wake.created_us = Some(now_us);' \
    replace='                    wake.created_us = None;'

mutation "M3 host PromptRefused drops the wake id" \
    file=src/doorbell_host.rs \
    expect=prompt_refused_keeps_the_agy_wake_id_through_the_host \
    find=$'            BrainMsg::PromptRefused {\n                pin,\n                line,\n                event_id,\n            } => (\n                workspace::Msg::PromptRefused {\n                    pin: pin.clone(),\n                    line: line.clone(),\n                    event_id: event_id.clone(),\n                },' \
    replace=$'            BrainMsg::PromptRefused {\n                pin,\n                line,\n                event_id,\n            } => (\n                workspace::Msg::PromptRefused {\n                    pin: pin.clone(),\n                    line: line.clone(),\n                    event_id: None,\n                },'
