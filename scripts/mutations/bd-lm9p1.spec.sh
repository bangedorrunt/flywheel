# Sourced by scripts/verify-mutations.sh. bd-lm9p1.
# The source guard must go red when the shared ENV_LOCK accessor stops being
# poison-tolerant; that is the single decision it claims to cover.

CARGO_ARGS=(-p flywheel --bin flywheel)
TEST_FILTER=(every_env_lock_user_is_poison_tolerant)

mutation "LM9P1-R1  shared ENV_LOCK accessor becomes poison-intolerant" \
    file=src/config.rs \
    expect=every_env_lock_user_is_poison_tolerant \
    find='    let _env = ENV_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);' \
    replace='    let _env = ENV_LOCK
        .lock()
        .expect("ENV_LOCK poisoned");'
