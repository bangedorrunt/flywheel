# Sourced by scripts/verify-mutations.sh.
# bd-k56p6: every spawn path must derive one SeatSetup and launch from its
# argv, or a seat (e.g. claude) loses its plugin args and never subscribes
# its watches.

CARGO_ARGS=(--bin flywheel)
TEST_FILTER=(every_launch_path_assembles_argv_from_one_place)

mutation "M1 rex spawn drops the setup argv" \
    file=src/cmd/spawn.rs \
    expect=every_launch_path_assembles_argv_from_one_place \
    find=$'            let command = crate::pane::rex_env_command(&pane_env, &kind, &setup.argv_launch);' \
    replace=$'            let command = crate::pane::rex_env_command(&pane_env, &kind, &agent_args);'
