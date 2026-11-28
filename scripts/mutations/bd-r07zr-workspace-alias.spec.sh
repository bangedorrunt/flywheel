# Sourced by scripts/verify-mutations.sh.
# bd-r07zr: a label-keyed stop must still recognise a dispatcher started with
# the session id; the label folds to the live id just like dispatcher keys.

CARGO_ARGS=(--bin flywheel)
TEST_FILTER=(stop_by_label_stops_a_session_keyed_dispatcher)

mutation "M1 workspace alias check compares raw strings" \
    file=src/doorbell.rs \
    expect=stop_by_label_stops_a_session_keyed_dispatcher \
    find='        && argv_workspace(&cmd).is_some_and(|ws| dispatcher_workspace_matches(workspace, ws))' \
    replace='        && argv_workspace(&cmd).is_some_and(|ws| ws == workspace)'
