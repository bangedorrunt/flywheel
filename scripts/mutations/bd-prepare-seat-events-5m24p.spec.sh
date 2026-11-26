# Sourced by scripts/verify-mutations.sh.
# bd-prepare-seat-events-5m24p: pure plan_seat_events -> Vec<SeatEventsEffect>
# plus fail-open interpreter across all four plugin shapes.

CARGO_ARGS=(-p flywheel --bin flywheel)
TEST_FILTER=(prepare_seat_events_tests events_door_pins_follows_harness_registry_door_table)

mutation "S1  strict pi/claude config leaks payload full" \
    file=src/cmd/spawn.rs \
    expect=prepare_seat_events_plans_all_four_plugin_shapes_pure \
    find='    if with_payload_full {
        doc["payload"] = serde_json::json!("full");
    }' \
    replace='    let _ = with_payload_full;
    doc["payload"] = serde_json::json!("full");'

mutation "S2  agy plan drops MCP_EVENTS_DATA_DIR" \
    file=src/cmd/spawn.rs \
    expect=prepare_seat_events_plans_all_four_plugin_shapes_pure \
    find='                    effects.push(SeatEventsEffect::SetEnv {
                        key: "MCP_EVENTS_DATA_DIR",
                        value: seat_data_dir.display().to_string(),
                    });' \
    replace='                    let _ = &seat_data_dir;'

mutation "S3  interpreter skips WriteJsonConfig" \
    file=src/cmd/spawn.rs \
    expect=prepare_seat_events_interpreter_writes_configs_dirs_and_env_for_all_plugins \
    find='                std::fs::write(path, format!("{json}\n"))
                    .map_err(|e| format!("write config {}: {e}", path.display()))?;' \
    replace='                let _ = (path, json);'

mutation "S4  interpreter ignores mint failure and still configures seat" \
    file=src/cmd/spawn.rs \
    expect=prepare_seat_events_fails_open_on_mint_or_write_error \
    find='            SeatEventsEffect::EnsureToken { token_path } => {
                ensure_seat_events_token(cli, &spec.state_dir, &spec.project, &spec.pin, now_us)?;
                if !token_path.is_file() {
                    return Err(format!(
                        "token file missing after mint: {}",
                        token_path.display()
                    ));
                }
            }' \
    replace='            SeatEventsEffect::EnsureToken { token_path: _ } => {
                let _ = ensure_seat_events_token(cli, &spec.state_dir, &spec.project, &spec.pin, now_us);
            }'

mutation "S5  events_door_pins_from_registry drops pin filter" \
    file=src/doorbell_host.rs \
    expect=events_door_pins_follows_harness_registry_door_table \
    find='            crate::harness_registry::is_events_door_pin(harness).then_some(pin)' \
    replace='            let _ = harness; Some(pin)'

mutation "S6  opencode urgent steering collapses to unfiltered watch" \
    file=src/cmd/spawn.rs \
    expect=prepare_seat_events_plans_all_four_plugin_shapes_pure \
    find='    let watches = if urgent_steering {' \
    replace='    let watches = if false && urgent_steering {'
