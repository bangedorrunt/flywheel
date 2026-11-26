# Sourced by scripts/verify-mutations.sh.
# Claims and sweeps move out of RtHost::tick without changing what they gate.
# Each mutation targets the production path, not a test helper.

CARGO_ARGS=(-p doorbell-rt -p flywheel)
TEST_FILTER=(bd_y5dvc9)

mutation "C1  RtHost never loses a claim" \
    file=src/doorbell_host.rs \
    expect=bd_y5dvc9_hooks_use_the_injected_state_dir \
    find='            Some(id) => crate::wake_rung::claim(&self.state_dir, id),' \
    replace='            Some(_) => true,'

mutation "C2  the brain ignores a lost claim" \
    file=crates/doorbell-rt/src/brain.rs \
    expect=bd_y5dvc9_watch_arm_claims_before_gate \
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

mutation "A1  the Watch arm skips the claim" \
    file=crates/doorbell-rt/src/brain.rs \
    expect=bd_y5dvc9_watch_arm_claims_before_gate \
    find='        let effects = self.host.tick(&BrainMsg::Watch(line.clone()));
        let effects = self.claim_effects(effects);' \
    replace='        let effects = self.host.tick(&BrainMsg::Watch(line.clone()));'

mutation "A2  the Events arm skips the claim" \
    file=crates/doorbell-rt/src/brain.rs \
    expect=bd_y5dvc9_events_arm_claims_before_gate \
    find='        let effects = self.host.tick(msg);
        let effects = self.claim_effects(effects);
        self.absorb_digests(&effects);' \
    replace='        let effects = self.host.tick(msg);
        self.absorb_digests(&effects);'

mutation "A3  the Status arm skips the claim" \
    file=crates/doorbell-rt/src/brain.rs \
    expect=bd_y5dvc9_status_arm_claims_before_gate \
    find='            now_us,
        });
        let effects = self.claim_effects(effects);' \
    replace='            now_us,
        });'

mutation "A4  the deliver arm skips the claim" \
    file=crates/doorbell-rt/src/brain.rs \
    expect=bd_y5dvc9_deliver_arm_claims_before_gate \
    find='    async fn deliver(&mut self, effects: Vec<Effect>, _stage: &str) -> Vec<String> {
        let effects = self.claim_effects(effects);' \
    replace='    async fn deliver(&mut self, effects: Vec<Effect>, _stage: &str) -> Vec<String> {'
