# Sourced by scripts/verify-mutations.sh.
# bd-0jaqn S17 gate 42: the relaunched seat keeps its delivery-log wiring.
# The live-proof flag reaches spawn but never the relaunch process, so the
# setup persists the spawn-time log path (fresh seats) or recovers it from
# the gate-42-era sidecar (legacy seats). Dropping the recovery blinds S17:
# the reloaded watcher delivers, but nothing lands in the delivery log it
# observes.

CARGO_ARGS=(-p flywheel --bin flywheel)
TEST_FILTER=(relaunch_without_the_flag_recovers_the_seats_delivery_log)

mutation "D1  relaunch drops the recovered delivery log" \
    file=src/seat_setup.rs \
    expect=relaunch_without_the_flag_recovers_the_seats_delivery_log \
    find='    std::fs::read_to_string(&sidecar)' \
    replace='    std::fs::read_to_string(sidecar.join("missing"))'
