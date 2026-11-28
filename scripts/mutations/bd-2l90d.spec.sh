# Sourced by scripts/verify-mutations.sh. bd-2l90d.
# Ack-expiry ring, claim gate and no-pane escalation are all load-bearing.

CARGO_ARGS=(-p flywheel --bin flywheel)
TEST_FILTER=(
    a_deferral_past_the_ack_bound_rings_once
    a_late_native_claim_stops_the_ack_ring
    a_gone_pane_escalates_once_without_ringing
)

mutation "D1  the ack-expiry ring never fires" \
    file=src/doorbell_host.rs \
    expect=a_deferral_past_the_ack_bound_rings_once \
    find='            if age_us < EVENTS_ACK_BOUND_US as i64 {' \
    replace='            if age_us < i64::MAX {'

mutation "D2  an already-rung event can be doubled" \
    file=src/doorbell_host.rs \
    expect=a_late_native_claim_stops_the_ack_ring \
    find='            if self.deferred_expired.contains(&key)
                || crate::wake_rung::is_rung(&state_dir, &mail.id)
            {' \
    replace='            if self.deferred_expired.contains(&key) {'

mutation "D3  a gone pane is treated as present" \
    file=src/doorbell_host.rs \
    expect=a_gone_pane_escalates_once_without_ringing \
    find='            let has_pane = live.as_ref().is_none_or(|pins| pins.contains(&pin));' \
    replace='            let has_pane = true;'
