# Sourced by scripts/verify-mutations.sh.
# bd-o1z4m review: the per-pane events config must keep the token as a PATH,
# enable the native flag, and share the doorbell rung set for one ring.

CARGO_ARGS=(--bin flywheel)
TEST_FILTER=(
    prepare_seat_events_opencode_live_registry_uses_plugin_with_two_watches
    one_event_id_rings_once_across_both_paths
)

SPAWN=src/cmd/spawn.rs
BRIDGE=src/events_bridge.rs

mutation "O1  the plugin server drops the 0600 token file path" \
    file=$SPAWN \
    expect=prepare_seat_events_opencode_live_registry_uses_plugin_with_two_watches \
    find='        toron_server["tokenFile"] = serde_json::json!(token_path.display().to_string());' \
    replace='        toron_server["tokenFile"] = serde_json::json!("literal-secret");'

mutation "O2  the urgent watch loses its steering split" \
    file=$SPAWN \
    expect=prepare_seat_events_opencode_live_registry_uses_plugin_with_two_watches \
    find='        arguments["importance"] = serde_json::json!(level);' \
    replace='        let _ = level;'

mutation "O3  the fallback bypasses the shared rung dedupe" \
    file=$BRIDGE \
    expect=one_event_id_rings_once_across_both_paths \
    find='    event_id.is_empty() || rung_once(state_dir, event_id)' \
    replace='    true'
