# Sourced by scripts/verify-mutations.sh.
# bd-y5dvc.11: Brain::new must refold the live watch-dedup state.

CARGO_ARGS=(-p doorbell-rt --lib)
TEST_FILTER=(seeded_doorbell_schedules_hold_the_ring_invariants)

mutation "R1  the refold skips decided watches" \
    file=crates/doorbell-rt/src/brain.rs \
    expect=seeded_doorbell_schedules_hold_the_ring_invariants \
    find='                Some("decided") => {' \
    replace='                Some("never") => {'

mutation "R2  the refold key does not match the live key" \
    file=crates/doorbell-rt/src/brain.rs \
    expect=seeded_doorbell_schedules_hold_the_ring_invariants \
    find='            effect["watch_id"] = serde_json::Value::String(id);' \
    replace='            effect["watch_id"] = serde_json::Value::String(String::new());'
