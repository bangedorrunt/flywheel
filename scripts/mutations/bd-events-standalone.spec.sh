# Sourced by scripts/verify-mutations.sh.
# bd-events-plugin-pins-5h110: opencode seats must never attach to a shared server.

CARGO_ARGS=(-p flywheel --bin flywheel)
TEST_FILTER=(cmd::spawn::spawn_profile_plan_tests::opencode_seat_plan_carries_the_standalone_switch cmd::spawn::spawn_profile_plan_tests::opencode_session_mint_keeps_one_standalone_switch)

mutation "S1  the standalone switch is dropped from the opencode plan" \
    file=src/main.rs \
    expect=cmd::spawn::spawn_profile_plan_tests::opencode_seat_plan_carries_the_standalone_switch \
    find='        args.insert(0, "--standalone".to_string());' \
    replace='        let _ = &args;'

mutation "S2  the common session-mint path drops standalone" \
    file=src/seat_setup.rs \
    expect=cmd::spawn::spawn_profile_plan_tests::opencode_session_mint_keeps_one_standalone_switch \
    find='                    argv.insert(0, standalone.to_string());' \
    replace='                    let _ = standalone;'
