# Sourced by scripts/verify-mutations.sh.
# bd-svw08: each mutation removes one decision the crash tests assert.

CARGO_ARGS=(-p doorbell-rt --lib)
TEST_FILTER=(claim_crash_window lost_claim_closes_its_intent_before_a_restart)

mutation "S1  the refold ignores claim intents" \
    file=crates/doorbell-rt/src/brain.rs \
    expect=claim_crash_window \
    find='                Some("claim_intent") => {' \
    replace='                Some("never") => {'

mutation "S2  the owner check is dropped on replay" \
    file=crates/doorbell-rt/src/brain.rs \
    expect=claim_crash_window \
    find='                    .is_some_and(|owner| owner.as_str() == ws.as_str())' \
    replace='                    .is_some_and(|_owner| true)'

mutation "S3  terminal rows do not close owed intents" \
    file=crates/doorbell-rt/src/brain.rs \
    expect=claim_crash_window \
    find='                Some("delivered" | "shed" | "released" | "expired") => {' \
    replace='                Some("never") => {'

mutation "S4  a lost claim leaves its intent owed" \
    file=crates/doorbell-rt/src/brain.rs \
    expect=lost_claim_closes_its_intent_before_a_restart \
    find='                            "stage": "released", "event_id": id, "reason": "foreign"' \
    replace='                            "stage": "unclosed", "event_id": id, "reason": "foreign"'

mutation "S5  stale intents are never expired" \
    file=crates/doorbell-rt/src/brain.rs \
    expect=claim_crash_window \
    find='            .filter(|(_, stamp)| now.saturating_sub(**stamp) > 86_400)' \
    replace='            .filter(|_| false)'
