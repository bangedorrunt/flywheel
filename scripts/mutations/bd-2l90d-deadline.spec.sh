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
    events_door_pins_come_from_the_toron_agent_profile
    an_unclassifiable_queued_wake_is_audited_loudly
    a_pulled_mail_never_rings_at_expiry
    a_busy_p2p_handoff_carries_a_non_empty_wake_id
    a_non_due_wake_never_reads_the_pull_cursor
    the_sunny_dune_trace_never_rings_after_the_fresh_pull
    mail2_after_the_kill_rings_even_after_mail1_was_read
    events_deferred_audit_reaches_the_rt_journal
    a_plugin_claimed_bus_id_stops_the_deferral_ring
    an_unanswered_expiry_cursor_rings_with_a_timeout_reason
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

mutation "M11 ack expiry reads the cursor for a wake inside the window" \
    file=src/doorbell_host.rs \
    expect=a_non_due_wake_never_reads_the_pull_cursor \
    find='            if age_us < EVENTS_ACK_BOUND_US as i64 {' \
    replace='            if false {'

mutation "M9 ack expiry ignores the pull cursor" \
    file=src/doorbell_host.rs \
    expect=a_pulled_mail_never_rings_at_expiry \
    find='            if was_read {' \
    replace='            if false {'

mutation "M10 busy p2p handoff loses its wake id" \
    file=src/cmd/peer.rs \
    expect=a_busy_p2p_handoff_carries_a_non_empty_wake_id \
    find='    directive.subject()' \
    replace='    String::new()'

mutation "M7 toron agent profile harness ignored" \
    file=src/doorbell_host.rs \
    expect=events_door_pins_come_from_the_toron_agent_profile \
    find='                .or_else(|| program_for_pin(pin));' \
    replace='                .or_else(|| None);'

mutation "M8 unclassified wake stays silent" \
    file=src/doorbell_host.rs \
    expect=an_unclassifiable_queued_wake_is_audited_loudly \
    find='            if !events_pins.contains(pin) && self.unclassified_events_pins.insert(pin.clone()) {' \
    replace='            if !events_pins.contains(pin) && false {'

mutation "M6 stamp path resolves pins on every tick" \
    file=src/doorbell_host.rs \
    expect=a_tick_with_nothing_to_stamp_never_reads_the_plane \
    find='        if unstamped.is_empty() {' \
    replace='        if false {'

mutation "M5 events-door filter admits a codex seat" \
    file=src/doorbell_host.rs \
    expect=events_door_pins_cover_a_bridge_only_seat_not_a_codex_seat \
    find=$'            if harness\n                .as_deref()\n                .is_some_and(crate::harness_registry::is_events_door_pin)\n            {' \
    replace=$'            if true\n            {'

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


mutation "M12 expiry rings from the cache instead of asking" \
    file=src/doorbell_host.rs \
    expect=the_sunny_dune_trace_never_rings_after_the_fresh_pull \
    find='        out.push(Effect::ReadToronCursor { pin });' \
    replace='        out.push(Effect::Audit { kind: "stale-cache-ring".into(), pin: pin.clone(), detail: serde_json::json!({}) });'

mutation "M13 the fresh cursor answer cannot mark the wake read" \
    file=src/doorbell_host.rs \
    expect=the_sunny_dune_trace_never_rings_after_the_fresh_pull \
    find='            if was_read {' \
    replace='            if false {'

mutation "M14 the deferral drops the mid" \
    file=crates/doorbell-core/src/lib.rs \
    expect=the_sunny_dune_trace_never_rings_after_the_fresh_pull \
    find='    tag_mid(queue, &key, Some(&key));' \
    replace='    tag_mid(queue, &key, None);'

mutation "M16 the mid is swapped into event_id, losing the bus claim" \
    file=crates/doorbell-core/src/lib.rs \
    expect=a_plugin_claimed_bus_id_stops_the_deferral_ring \
    find='                            watch_id(line),
                            Some(us),' \
    replace='                            Some(key.clone()),
                            Some(us),'

mutation "M15 an unanswered expiry wait never times out to a ring" \
    file=src/doorbell_host.rs \
    expect=an_unanswered_expiry_cursor_rings_with_a_timeout_reason \
    find='                now_us.saturating_sub(pending.asked_us) >= EXPIRY_CURSOR_TIMEOUT_US' \
    replace='                false'


mutation "M17 empty-id wakes collapse onto the line core again" \
    file=src/doorbell_host.rs \
    expect=mail2_after_the_kill_rings_even_after_mail1_was_read \
    find='    if let Some(mid) = wake.mid.as_deref().filter(|mid| !mid.is_empty()) {
        return mid.to_string();
    }
    if !wake.key.is_empty() {
        return wake.key.clone();
    }
    format!("{pin}|{}|{}", wake.core, wake.created_us.unwrap_or(0))' \
    replace='    format!("{pin}|{}", wake.core)'

mutation "M18 the deferral audit is dropped from the journal again" \
    file=src/doorbell_host.rs \
    expect=events_deferred_audit_reaches_the_rt_journal \
    find='            self.model = next;
            rest.push(cmd);
        }
        rest' \
    replace='            self.model = next;
            if let crate::workspace::Cmd::Audit { kind, .. } = &cmd
                && !matches!(kind.as_str(), "deferred" | "drained" | "queued")
            {
                continue;
            }
            rest.push(cmd);
        }
        rest'
