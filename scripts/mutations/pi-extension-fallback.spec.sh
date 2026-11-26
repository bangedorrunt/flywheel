# Sourced by scripts/verify-mutations.sh.
# bd-zc7b4 -> FW-21: the legacy pi extension is gone; the surviving guarantee is
# that a failed seat-events preparation fails open and leaves pane env intact.

CARGO_ARGS=(-p flywheel --bin flywheel)
TEST_FILTER=(prepare_seat_events_fails_open_on_mint_or_write_error)

SPAWN=src/cmd/spawn.rs

mutation "F1  a failed seat-events preparation aborts the spawn instead of failing open" \
    file=$SPAWN \
    expect=prepare_seat_events_fails_open_on_mint_or_write_error \
    find='    let effects = plan_seat_events(spec);
    if let Err(err) = interpret_seat_events(cli, spec, &effects, now_us, pane_env) {' \
    replace='    let effects = plan_seat_events(spec);
    if let Err(err) = interpret_seat_events(cli, spec, &effects, now_us, pane_env) {
        panic!("seat events preparation failed: {err}");'
