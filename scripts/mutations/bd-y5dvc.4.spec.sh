# Sourced by scripts/verify-mutations.sh. bd-y5dvc.4 (FB1).
# One mutation per decision the failure-counting and tick tests claim to cover.

CARGO_ARGS=(-p flywheel --bin flywheel)
TEST_FILTER=(
    journal_failure_counter_lives_outside_the_poll_loop
    throttle_holds_across_successive_polls
    plane_status_tick_has_no_wall_clock_read
)

# The throttle must survive across polls, not just within one.
mutation "FB1-R1  journal failure audit never throttles" \
    file=src/durable.rs \
    expect=throttle_holds_across_successive_polls \
    find='    prior == 0 || prior.is_power_of_two()' \
    replace='    false'

# The counter must be declared outside the poll loop.
mutation "FB1-R2  failure counter restarts every poll" \
    file=src/durable.rs \
    expect=journal_failure_counter_lives_outside_the_poll_loop \
    find=$'    let journal_failures = std::sync::Arc::new(AtomicUsize::new(0));\n    let effect_dispatcher = crate::effect_journal::journal_store().map(EffectDispatcher::new);\n    loop {' \
    replace=$'    let effect_dispatcher = crate::effect_journal::journal_store().map(EffectDispatcher::new);\n    loop {\n        let journal_failures = std::sync::Arc::new(AtomicUsize::new(0));'

# PlaneStatus must take its instant from the message.
mutation "FB1-R3  plane status tick reads the wall clock again" \
    file=src/workspace.rs \
    expect=plane_status_tick_has_no_wall_clock_read \
    find='                    now_us: *now_us,' \
    replace='                    now_us: crate::doorbell::now_micros(),'
