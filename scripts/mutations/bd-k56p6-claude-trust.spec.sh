# Sourced by scripts/verify-mutations.sh.
# bd-k56p6: spawning a claude seat into an untrusted project dir must refuse
# before the trust dialog can stall the seat and leave an empty state dir.

CARGO_ARGS=(--bin flywheel)
TEST_FILTER=(claude_spawn_refuses_an_untrusted_project_dir)

mutation "M1 claude trust refusal dropped" \
    file=src/cmd/spawn.rs \
    expect=claude_spawn_refuses_an_untrusted_project_dir \
    find='    if trusted {' \
    replace='    if true {'
