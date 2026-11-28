# Sourced by scripts/verify-mutations.sh.
# bd-r07zr: a liveness exit must end the embedded loop now, not after the
# brain drains a FIFO of queued mail behind BrainMsg::Shutdown.

CARGO_ARGS=(--bin flywheel)
TEST_FILTER=(
    a_liveness_exit_ends_the_embedded_loop_promptly
    liveness_exit_wins_over_the_brain_fifo
)

mutation "M1 liveness exit waits before ending the loop" \
    file=src/doorbell_host.rs \
    expect=a_liveness_exit_ends_the_embedded_loop_promptly \
    find=$'        exited = &mut liveness => {\n            let _ = exited;\n            None\n        }' \
    replace=$'        exited = &mut liveness => {\n            let _ = exited;\n            tokio::time::sleep(std::time::Duration::from_secs(60)).await;\n            None\n        }'

mutation "M2 liveness no longer wins the drive race" \
    file=src/doorbell_host.rs \
    expect=liveness_exit_wins_over_the_brain_fifo \
    find='        exited = &mut liveness => {' \
    replace='        exited = liveness => {'
