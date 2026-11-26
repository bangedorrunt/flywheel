# Sourced by scripts/verify-mutations.sh.
# bd-y5dvc.10: host decisions must read the held clock, not the wall clock.

CARGO_ARGS=(-p flywheel --bin flywheel)
TEST_FILTER=(lease_decision_uses_the_held_clock boot_refold_stamp_keeps_microsecond_precision)

mutation "A1  the host clock seam is bypassed" \
    file=src/doorbell_host.rs \
    expect=lease_decision_uses_the_held_clock \
    find='    fn now_unix(&self) -> u64 {
        self.clock.now_unix()
    }' \
    replace='    fn now_unix(&self) -> u64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0)
    }'

# Test-Change: boot_refold_stamp_keeps_microsecond_precision — the boot refold
# no longer restamps at take time; the send-time mail reference is preserved.
mutation "A2  the boot refold loses the send-time subsecond stamp" \
    file=src/doorbell_host.rs \
    expect=boot_refold_stamp_keeps_microsecond_precision \
    find='                        &cmds,
                        &mail,
                    ) {
                        eprintln!("flywheel: boot refold journal failed: {e}");' \
    replace='                        &cmds,
                        &crate::doorbell::DeferredMailRef {
                            created_us: Some(1_700_000_000_000_000),
                            id: mail.id.clone(),
                        },
                    ) {
                        eprintln!("flywheel: boot refold journal failed: {e}");'
