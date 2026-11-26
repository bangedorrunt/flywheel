# Sourced by scripts/verify-mutations.sh.
# bd-doorbell-read-fallback-cnwtr: events-door pins defer silently during
# EVENTS_ACK_BOUND_US (waking == 0 means never connected, not crashed), ask a
# fresh toron cursor read when idle past the bound, drop mail passed by
# inbox_cursor, fail toward delivery when cursor is unread or unreachable, and
# never gate the fallback on foreign wake-rung claims.

CARGO_ARGS=(-p doorbell-core -p doorbell-rt --lib)
TEST_FILTER=(
    events_door_defers_silently_during_ack_window_even_when_idle
    events_door_cursor_read_still_rings_the_idle_pane
    events_door_working_to_idle_inside_ack_window_stays_silent
    events_door_after_ack_window_when_idle_checks_fresh_cursor_and_drops_after_toron_next
    events_door_after_ack_window_rings_when_idle_and_unread_or_cursor_unreachable
    events_door_inbox_rows_during_ack_window_defer_silently
    foreign_claim_never_gates_events_ack_timeout_fallback
    sweep_answers_read_toron_cursor_for_events_fallback
    fallback_mark_rides_the_event_id_not_the_pin
    fallback_lost_claim_stays_owed_until_a_real_receipt
    events_door_same_second_mail_fails_toward_delivery
    events_door_asks_for_a_cursor_once_over_many_sweeps
    ordinary_owed_with_foreign_owner_still_does_not_replay
    events_door_busy_pane_past_ack_window_does_not_ask_for_a_cursor
    cursor_failure_audits_are_power_of_two_sampled
    cursor_failure_count_resets_after_a_successful_read
)

CORE=crates/doorbell-core/src/lib.rs
BRAIN=crates/doorbell-rt/src/brain.rs

mutation "F1  WatchNdjson stops deferring events-door pins silently inside EVENTS_ACK_BOUND_US" \
    file=$CORE \
    expect=events_door_defers_silently_during_ack_window_even_when_idle \
    find='                if mail
                    && next.events_door_pins.contains(&pin)
                    && let Some(us) = created_us' \
    replace='                if false && let Some(us) = created_us'

mutation "F2  mail_consumed gate is skipped on events-door watch arrival" \
    file=$CORE \
    expect=events_door_cursor_read_still_rings_the_idle_pane \
    find='                    if mail_consumed(&next, &pin, Some(us)) {' \
    replace='                    if false {'

mutation "F3  PlaneStatus working->idle drains events-door mail early inside EVENTS_ACK_BOUND_US" \
    file=$CORE \
    expect=events_door_working_to_idle_inside_ack_window_stays_silent \
    find='                        let within_ack = is_mail_wake(&w.line)
                            && w.created_us.is_some_and(|t| {
                                now_us.saturating_sub(t.max(0) as u64) <= EVENTS_ACK_BOUND_US
                            });' \
    replace='                        let within_ack = false;'

mutation "F4  InboxRows bypasses silent events deferral during EVENTS_ACK_BOUND_US" \
    file=$CORE \
    expect=events_door_inbox_rows_during_ack_window_defer_silently \
    find='    if class == EventClass::PlanePMail
        && next.events_door_pins.contains(pin)
        && let Some(us) = created_us' \
    replace='    if false
        && let Some(us) = created_us'

mutation "F5  Sweep fallback ignores whether the pane is idle" \
    file=$CORE \
    expect=events_door_after_ack_window_rings_when_idle_and_unread_or_cursor_unreachable \
    find='                    next.events_door_pins.contains(*pin)
                        && next.statuses.get(*pin).map(String::as_str) == Some("idle")' \
    replace='                    next.events_door_pins.contains(*pin)
                        && true'

mutation "F6  Sweep skips asking ReadToronCursor before fallback" \
    file=$CORE \
    expect=events_door_after_ack_window_when_idle_checks_fresh_cursor_and_drops_after_toron_next \
    find='                    if next.cursor_inflight.insert(pin.clone()) {
                        actions.push(DoorbellAction::ReadToronCursor { pin });
                    }' \
    replace='                    if false {
                        actions.push(DoorbellAction::ReadToronCursor { pin });
                    }'

mutation "F7  ToronCursor drops already-pulled check on drain" \
    file=$CORE \
    expect=events_door_after_ack_window_when_idle_checks_fresh_cursor_and_drops_after_toron_next \
    find='                    if wake.created_us.is_some_and(|us| {
                        cursor_us.is_some_and(|cursor| cursor_passed_mail(&next, pin, us, cursor))
                    }) {' \
    replace='                    if false {'

mutation "F8  ToronCursor stays silent when cursor_us is None (unreachable)" \
    file=$CORE \
    expect=events_door_after_ack_window_rings_when_idle_and_unread_or_cursor_unreachable \
    find='                        cursor_us.is_some_and(|cursor| cursor_passed_mail(&next, pin, us, cursor))' \
    replace='                        cursor_us.is_none_or(|cursor| cursor_passed_mail(&next, pin, us, cursor))'

mutation "F9  Brain::on_sweep stops answering ReadToronCursor effects" \
    file=$BRAIN \
    expect=sweep_answers_read_toron_cursor_for_events_fallback \
    find='        self.deliver(effects.clone(), "sweep").await;
        // bd-doorbell-read-fallback-cnwtr: journal Sweep before asking toron for
        // a fresh cursor read, then feed answers back into on_toron_cursor.
        for answer in self.answer_cursor_reads(&effects) {' \
    replace='        self.deliver(effects.clone(), "sweep").await;
        for answer in Vec::<BrainMsg>::new() {'

mutation "F10  Brain::claim_effects lets foreign claim gate events-ack-timeout fallback" \
    file=$BRAIN \
    expect=foreign_claim_never_gates_events_ack_timeout_fallback \
    find='            if !claimed && !is_fallback {' \
    replace='            if !claimed {'

mutation "F11  fallback mark is batch-wide again, not keyed by event id" \
    file=$BRAIN \
    expect=fallback_mark_rides_the_event_id_not_the_pin \
    find='            let is_fallback = key
                .as_ref()
                .is_some_and(|(id, _, _)| fallback_events.contains(id));' \
    replace='            let is_fallback = !fallback_events.is_empty();'

mutation "F12  fallback arm journals terminal row before the ring" \
    file=$BRAIN \
    expect=fallback_lost_claim_stays_owed_until_a_real_receipt \
    find='            // A lost claim on a fallback keeps its intent owed. No terminal row
            // before the ring: a crash here must replay it, and only a real
            // Delivered / Shed / Expired receipt closes it.
            out.push(effect);' \
    replace='            if !claimed && is_fallback && let Some((id, pin, _)) = &key {
                self.journal(
                    &serde_json::json!({"rt_kind": "WakeClaim"}),
                    &[],
                    serde_json::json!({
                        "stage": "released", "event_id": id, "reason": "foreign-fallback"
                    }),
                    std::slice::from_ref(pin),
                );
                self.owed.remove(id);
                self.owed_at.remove(id);
            }
            out.push(effect);'

mutation "F13  events-door cursor compare loses the same-second stopgap" \
    file=$CORE \
    expect=events_door_same_second_mail_fails_toward_delivery \
    find='        created_us.div_euclid(1_000_000) < cursor_us.div_euclid(1_000_000)' \
    replace='        created_us <= cursor_us'

mutation "F14  sweep asks toron on every sweep instead of once per decision" \
    file=$CORE \
    expect=events_door_asks_for_a_cursor_once_over_many_sweeps \
    find='                    if next.cursor_inflight.insert(pin.clone()) {
                        actions.push(DoorbellAction::ReadToronCursor { pin });
                    }' \
    replace='                    if true {
                        actions.push(DoorbellAction::ReadToronCursor { pin });
                    }'

mutation "F15  claim_intent drops the fallback flag" \
    file=$BRAIN \
    expect=fallback_lost_claim_stays_owed_until_a_real_receipt \
    find='                        "fallback": is_fallback' \
    replace='                        "fallback": false'

mutation "F16  replay ignores the journaled fallback flag" \
    file=$BRAIN \
    expect=fallback_lost_claim_stays_owed_until_a_real_receipt \
    find='                if ours || self.owed_fallback.contains(id) {' \
    replace='                if ours || false {'

mutation "F17  sweep ignores the idle gate before a cursor read" \
    file=$CORE \
    expect=events_door_busy_pane_past_ack_window_does_not_ask_for_a_cursor \
    find='                        && next.statuses.get(*pin).map(String::as_str) == Some("idle")' \
    replace='                        && true'

mutation "F18  cursor failure audits are not power-of-two sampled" \
    file=$CORE \
    expect=cursor_failure_audits_are_power_of_two_sampled \
    find='    let audit = *count == 0 || count.is_power_of_two();' \
    replace='    let audit = true;'

mutation "F19  a successful cursor read does not reset the failure count" \
    file=$CORE \
    expect=cursor_failure_count_resets_after_a_successful_read \
    find='            if cursor_us.is_some() {
                next.cursor_fail_count.remove(pin);
            }' \
    replace='            if false {
                next.cursor_fail_count.remove(pin);
            }'
