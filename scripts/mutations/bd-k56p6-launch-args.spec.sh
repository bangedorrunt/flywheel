# Sourced by scripts/verify-mutations.sh.
# bd-k56p6: the rex spawn path must call the one harness-args helper, or
# claude loses --plugin-dir and never subscribes its watches.

CARGO_ARGS=(--bin flywheel)
TEST_FILTER=(every_launch_path_uses_the_common_harness_args_helper)

mutation "M1 rex spawn drops the common harness args helper" \
    file=src/cmd/spawn.rs \
    expect=every_launch_path_uses_the_common_harness_args_helper \
    find=$'            let has_peer_prime = !peer_args.is_empty();\n            agent_args = harness_launch_args(&kind, agent_args, has_peer_prime);\n            let harness_session = mint_harness_session(&kind, &mut agent_args);\n            let command = crate::pane::rex_env_command(&pane_env, &kind, &agent_args);' \
    replace=$'            let has_peer_prime = !peer_args.is_empty();\n            let harness_session = mint_harness_session(&kind, &mut agent_args);\n            let command = crate::pane::rex_env_command(&pane_env, &kind, &agent_args);'
