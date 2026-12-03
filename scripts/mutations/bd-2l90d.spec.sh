# Sourced by scripts/verify-mutations.sh. bd-2l90d.
# Ack-expiry ring, claim gate, no-pane escalation and first-seen clock are all
# load-bearing in the live shape (deferral in the model queue).

CARGO_ARGS=(-p flywheel --bin flywheel)
TEST_FILTER=(
    a_deferral_past_the_ack_bound_rings_once
    a_late_native_claim_stops_the_ack_ring
    an_unknown_pin_without_presence_or_registry_escalates
    a_wake_without_a_stamp_ages_from_first_seen
    an_empty_registry_still_maps_a_pane_through_the_identity_bridge
    an_unstamped_queue_entry_gets_the_injected_clock_at_enqueue
)

mutation "D1  the ack-expiry ring never fires" \
    file=src/doorbell_host.rs \
    expect=a_deferral_past_the_ack_bound_rings_once \
    find='            if age_us < EVENTS_ACK_BOUND_US as i64 {' \
    replace='            if age_us < i64::MAX {'

mutation "D2  an already-rung event can be doubled" \
    file=src/doorbell_host.rs \
    expect=a_late_native_claim_stops_the_ack_ring \
    find='            if !id.is_empty() && crate::wake_rung::is_rung(&state_dir, &id) {' \
    replace='            if false {'

mutation "D3  an unknown pin is treated as having a pane" \
    file=src/doorbell_host.rs \
    expect=an_unknown_pin_without_presence_or_registry_escalates \
    find=$'            let has_pane = live.as_ref().is_none_or(|pins| pins.contains(&pin));\n            self.pending_expiry_reads.insert(' \
    replace=$'            let has_pane = true;\n            self.pending_expiry_reads.insert('

mutation "D4  a wake without a stamp is silently skipped" \
    file=src/doorbell_host.rs \
    expect=a_wake_without_a_stamp_ages_from_first_seen \
    find='                    None => {
                        let first = *self.deferred_seen.entry(key.clone()).or_insert(now_us);
                        (now_us.saturating_sub(first), "first_seen")
                    }' \
    replace='                    None => { continue; }'

mutation "D5  the identity bridge is ignored for unmapped panes" \
    file=src/doorbell_host.rs \
    expect=an_empty_registry_still_maps_a_pane_through_the_identity_bridge \
    find='        for pane in live_panes {
            if !pin_by_pane.contains_key(pane)
                && let Some(pin) = resolve(pane)
                && !pin.is_empty()
            {' \
    replace='        for pane in live_panes {
            if !pin_by_pane.contains_key(pane)
                && let Some(pin) = None::<String>
                && !pin.is_empty()
            {'

mutation "D6  enqueue entries are never stamped" \
    file=src/doorbell_host.rs \
    expect=an_unstamped_queue_entry_gets_the_injected_clock_at_enqueue \
    find='                    wake.created_us = Some(now_us);' \
    replace='                    let _ = now_us;'
