# Sourced by scripts/verify-mutations.sh.
# bd-y5dvc.3: the simulation's A1-A5 invariants must be backed by brain.rs decisions.

CARGO_ARGS=(-p doorbell-rt --lib)
TEST_FILTER=(seeded_doorbell_schedules_hold_the_ring_invariants)

mutation "A1  the budget gate is bypassed" \
    file=crates/doorbell-rt/src/brain.rs \
    expect=seeded_doorbell_schedules_hold_the_ring_invariants \
    find='            take_allowed_like(raw, &mut self.budgets, now, b.window_minutes, b.max_prompts);' \
    replace='            raw;'

mutation "A2  a message id can ring twice" \
    file=crates/doorbell-rt/src/brain.rs \
    expect=seeded_doorbell_schedules_hold_the_ring_invariants \
    find='        if self.watch_seen_set.insert(id.clone()) {' \
    replace='        if true {'

mutation "A3  a routable watch is dropped" \
    file=crates/doorbell-rt/src/brain.rs \
    expect=seeded_doorbell_schedules_hold_the_ring_invariants \
    find='            if !self.host.inject_allowed(&pin) {' \
    replace='            if true {'

mutation "A5  journal sequence depends on workspace identity" \
    file=crates/doorbell-rt/src/brain.rs \
    expect=seeded_doorbell_schedules_hold_the_ring_invariants \
    find='        let seq = self.next_seq;' \
    replace='        let seq = self.cfg.workspace.len() as u64;'
