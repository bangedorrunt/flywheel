# Sourced by scripts/verify-mutations.sh.
# bd-r07zr: TERM must be tried before KILL, and a recycled pid must never be
# signalled just because a stale state record names it.

CARGO_ARGS=(--bin flywheel)
TEST_FILTER=(
    a_dispatcher_that_accepts_term_stops_well_under_the_timeout
    a_reused_pid_is_never_signalled
)

mutation "M1 TERM is not sent before the poll" \
    file=src/doorbell.rs \
    expect=a_dispatcher_that_accepts_term_stops_well_under_the_timeout \
    find=$'    kill_pid(pid);\n    let deadline = std::time::Instant::now() + timeout;' \
    replace=$'    let deadline = std::time::Instant::now() + timeout;'

mutation "M2 a recycled pid is signalled anyway" \
    file=src/doorbell.rs \
    expect=a_reused_pid_is_never_signalled \
    find=$'    if requested == argv_ws {\n        return true;\n    }' \
    replace=$'    if true {\n        return true;\n    }'
