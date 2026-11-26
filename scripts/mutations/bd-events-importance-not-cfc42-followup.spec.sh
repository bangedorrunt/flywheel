# Sourced by scripts/verify-mutations.sh.
# bd-events-importance-not-cfc42 flywheel half: the queue watch must use
# importance_not so a high-importance mail still wakes the seat.

CARGO_ARGS=(-p flywheel --bin flywheel)
TEST_FILTER=(
    queue_watch_matches_a_high_importance_mail
    prepare_seat_events_opencode_live_registry_uses_plugin_with_two_watches
    prepare_seat_events_plans_all_four_plugin_shapes_pure
)

mutation "F1  queue watch reverts to importance=normal" \
    file=src/cmd/spawn.rs \
    expect=queue_watch_matches_a_high_importance_mail \
    find='                args.insert("importance_not".into(), serde_json::json!("urgent"));' \
    replace='                args.insert("importance".into(), serde_json::json!("normal"));'
