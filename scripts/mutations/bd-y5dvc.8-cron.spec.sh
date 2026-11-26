# Sourced by scripts/verify-mutations.sh. bd-y5dvc.8 cron held-clock pass.
# Kept in its own spec so the fence tests do not muddy the named witness.

CARGO_ARGS=(-p flywheel --bin flywheel)
TEST_FILTER=(cron_pass_fire_decision_follows_the_held_clock)

mutation "FC3-R8  cron pass falls back to the wall clock" \
    file=src/cron.rs \
    expect=cron_pass_fire_decision_follows_the_held_clock \
    find='fn held_cron_ms(clock: &Arc<dyn Clock>) -> u64 {
    (clock.now_micros() / 1000) as u64
}' \
    replace='fn held_cron_ms(_clock: &Arc<dyn Clock>) -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64
}'
