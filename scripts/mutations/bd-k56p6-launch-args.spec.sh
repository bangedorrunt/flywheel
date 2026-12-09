# Sourced by scripts/verify-mutations.sh.
# bd-k56p6: every spawn path must derive one SeatSetup and launch from its
# argv, or a seat (e.g. claude) loses its plugin args and never subscribes
# its watches. Gate 45 restates the launch as a SeatLaunch only a setup can
# build, so the mutation breaks that constructor (a test-only empty launch
# still compiles under cargo test, but carries no plugin/card/session args).

CARGO_ARGS=(--bin flywheel)
TEST_FILTER=(every_launch_path_assembles_argv_from_one_place)

mutation "M1 rex spawn drops the setup argv" \
    file=src/cmd/spawn.rs \
    expect=every_launch_path_assembles_argv_from_one_place \
    find=$'            let command = crate::pane::rex_env_command(\n                &pane_env,\n                &kind,\n                crate::seat_setup::SeatLaunch::spawn(&setup),\n            );' \
    replace=$'            let command = crate::pane::rex_env_command(\n                &pane_env,\n                &kind,\n                crate::seat_setup::SeatLaunch::for_tests(vec![]),\n            );'
