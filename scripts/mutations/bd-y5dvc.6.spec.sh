# Sourced by scripts/verify-mutations.sh. bd-y5dvc.6 (FC1).
# One mutation per decision the new clock tests claim to cover, both on the
# production path (never on a helper or a test fixture).

CARGO_ARGS=(-p flywheel --bin flywheel)
TEST_FILTER=(
    journal_claim_expiry_uses_the_injected_clock
    ack_overdue_cutoff_uses_the_injected_clock
)

# The supervisor journal claim must stamp its lease from the held clock.
mutation "FC1-R1  journal claim ignores the injected instant" \
    file=src/supervisor_host.rs \
    expect=journal_claim_expiry_uses_the_injected_clock \
    find='        let now = self.clock.now_micros() / 1000;' \
    replace='        let now = 0;'

# The ack-overdue predicate must compare against the clock-derived cutoff.
mutation "FC1-R2  ack overdue compares against the wrong cutoff" \
    file=src/mail.rs \
    expect=ack_overdue_cutoff_uses_the_injected_clock \
    find='    now_us.saturating_sub((sla_secs as i64).saturating_mul(1_000_000))' \
    replace='    now_us'
