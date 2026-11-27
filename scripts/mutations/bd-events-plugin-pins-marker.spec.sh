# Sourced by scripts/verify-mutations.sh.
# bd-events-plugin-pins-5h110: a stale or missing load marker must be loud.

CARGO_ARGS=(-p flywheel --bin flywheel)
TEST_FILTER=(opencode_load_marker_fails_on_mismatch_and_passes_on_pin)

mutation "M1  the load-marker revision mismatch is ignored" \
    file=src/events_load_marker.rs \
    expect=events_load_marker::tests::opencode_load_marker_fails_on_mismatch_and_passes_on_pin \
    find='    if rev != expected_rev {' \
    replace='    if false {'
