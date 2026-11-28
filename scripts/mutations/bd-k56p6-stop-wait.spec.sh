# Sourced by scripts/verify-mutations.sh.
# bd-k56p6: a project stop must end the dispatcher process, not just drop its
# state file, and must escalate when the process ignores TERM.

CARGO_ARGS=(--bin flywheel)
TEST_FILTER=(stop_waits_for_a_dispatcher_that_ignores_term)

mutation "S1 stop tolerates a dispatcher that survives KILL" \
    file=src/doorbell.rs \
    expect=stop_waits_for_a_dispatcher_that_ignores_term \
    find='            .arg("-9")' \
    replace='            .arg("-0")'
