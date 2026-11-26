# Sourced by scripts/verify-mutations.sh.
# bd-y5dvc.9: claims and sweeps move out of RtHost::tick without changing what
# they gate. Each mutation targets the production path, not a test helper.

CARGO_ARGS=(-p doorbell-rt -p flywheel)
TEST_FILTER=(bd_y5dvc9)

mutation "C1  RtHost never loses a claim" \
    file=src/doorbell_host.rs \
    expect=bd_y5dvc9_hooks_use_the_injected_state_dir \
    find='            Some(id) => crate::wake_rung::claim(&self.state_dir, id),' \
    replace='            Some(_) => true,'

mutation "C2  the brain ignores a lost claim" \
    file=crates/doorbell-rt/src/brain.rs \
    expect=bd_y5dvc9_claim_effects_drops_a_lost_claim_on_every_arm \
    find='                } => self.host.claim_wake(Some(id)),' \
    replace='                } => true,'

mutation "C3  the sweep reads the live state dir" \
    file=src/doorbell_host.rs \
    expect=bd_y5dvc9_hooks_use_the_injected_state_dir \
    find='            &self.state_dir,
            crate::wake_rung::WAKE_RUNG_TTL_SECS,' \
    replace='            &config::state_dir(),
            crate::wake_rung::WAKE_RUNG_TTL_SECS,'

mutation "C4  the sweep hook is never called" \
    file=crates/doorbell-rt/src/brain.rs \
    expect=bd_y5dvc9_sweep_hook_runs_from_on_sweep \
    find='        self.host.sweep_wake_rungs(now);' \
    replace='        let _ = now;'
