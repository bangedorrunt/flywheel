# Sourced by scripts/verify-mutations.sh.
# bd-doorbell-read-fallback-cnwtr (inverts bd-slt2n): an events-door pin
# defers silently during EVENTS_ACK_BOUND_US, drops mail already passed by
# inbox_cursor, and asks for a fresh cursor read when idle after the bound.

CARGO_ARGS=(-p doorbell-core --lib)
TEST_FILTER=(
    events_door_defers_silently_during_ack_window_even_when_idle
    events_door_cursor_read_still_rings_the_idle_pane
    events_pump_unarmed_falls_back_to_a_typed_wake
    events_door_busy_pane_past_ack_window_still_asks_for_a_cursor
)

LIB=crates/doorbell-core/src/lib.rs

mutation "C1  events-door pin skips silent deferral during EVENTS_ACK_BOUND_US" \
    file=$LIB \
    expect=events_door_defers_silently_during_ack_window_even_when_idle \
    find='                if mail
                    && next.events_door_pins.contains(&pin)
                    && let Some(us) = created_us' \
    replace='                if false && let Some(us) = created_us'

mutation "R1  events-door pin ignores fresh already-pulled toron cursor on arrival" \
    file=$LIB \
    expect=events_door_cursor_read_still_rings_the_idle_pane \
    find='                    if mail_consumed(&next, &pin, Some(us), &mail_id) {' \
    replace='                    if false {'

mutation "A1  events-door pin stops asking for a cursor read after EVENTS_ACK_BOUND_US" \
    file=$LIB \
    expect=events_door_busy_pane_past_ack_window_still_asks_for_a_cursor \
    find='                .filter(|(pin, wakes)| {
                    next.events_door_pins.contains(*pin)
                        && wakes.iter().any(|w| {' \
    replace='                .filter(|(pin, wakes)| {
                    false
                        && wakes.iter().any(|w| {'
