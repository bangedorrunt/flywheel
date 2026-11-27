# Sourced by scripts/verify-mutations.sh.
# bd-events-plugin-pins-5h110: seats resolve only the installed pinned builds.

CARGO_ARGS=(-p flywheel --bin flywheel)
TEST_FILTER=(
    pins_resolve_to_installed_plugin_copies
    seat_settings_drop_the_inherited_npm_package
    prepare_seat_events_plans_all_four_plugin_shapes_pure
    pi_settings_read_errors_fail_open_without_events_env
    plugin_pins_stamp_the_pinned_revision_in_both_install_paths
)

mutation "C1  claude resolves back to the old wake plugin" \
    file=src/harness_registry.rs \
    expect=pins_resolve_to_installed_plugin_copies \
    find='pub const CLAUDE_EVENTS_PLUGIN_REL: &str = "flywheel/plugins/claude-mcp-events";' \
    replace='pub const CLAUDE_EVENTS_PLUGIN_REL: &str = "flywheel/plugins/claude-flywheel";'

mutation "C2  pi resolves back to the first-party extension path" \
    file=src/harness_registry.rs \
    expect=pins_resolve_to_installed_plugin_copies \
    find='    data_home.join("flywheel/extensions/pi-mcp-events")' \
    replace='    data_home.join("flywheel/extensions/pi-flywheel-events")'

mutation "C3  opencode resolves to an unpinned package" \
    file=src/harness_registry.rs \
    expect=pins_resolve_to_installed_plugin_copies \
    find='    data_home.join("flywheel/plugins/opencode-mcp-events")' \
    replace='    data_home.join("flywheel/plugins/opencode-mcp-events-old")'

mutation "C5  the inherited npm pi package is kept in seat settings" \
    file=src/hc.rs \
    expect=seat_settings_drop_the_inherited_npm_package \
    find='        !p.as_str()
            .is_some_and(|s| s.starts_with("npm:@sanity-labs/pi-mcp-events"))' \
    replace='        p.as_str().is_none()'

mutation "C7  non-array packages returns Ok instead of an error" \
    file=src/hc.rs \
    expect=seat_settings_drop_the_inherited_npm_package \
    find='    let arr = packages
        .as_array_mut()
        .ok_or_else(|| anyhow::anyhow!("pi settings packages is not an array"))?;' \
    replace='    let Some(arr) = packages.as_array_mut() else {
        return Ok(settings);
    };'

mutation "C8  a corrupt settings file maps back to {}" \
    file=src/cmd/spawn.rs \
    expect=pi_settings_read_errors_fail_open_without_events_env \
    find='                serde_json::from_str(&text).map_err(|e| format!("parse {}: {e}", path.display()))' \
    replace='                Ok(serde_json::from_str(&text).unwrap_or_else(|_| serde_json::json!({})))'

mutation "C9  pi settings gate applies to every harness" \
    file=src/cmd/spawn.rs \
    expect=pi_settings_read_errors_fail_open_without_events_env \
    find='fn uses_pi_settings(kind: &str) -> bool {
    crate::harness_registry::events_client(kind)
        == crate::harness_registry::EventsClient::Plugin(
            crate::harness_registry::EventsPlugin::PiExtension,
        )
}' \
    replace='fn uses_pi_settings(_kind: &str) -> bool {
    true
}'

mutation "C10 pi package source reverts to the unloaded path: prefix" \
    file=src/hc.rs \
    expect=seat_settings_drop_the_inherited_npm_package \
    find='    let want = plugin.display().to_string();' \
    replace='    let want = format!("path:{}", plugin.display());'

mutation "C6  the pi seat agent dir effect is dropped" \
    file=src/cmd/spawn.rs \
    expect=prepare_seat_events_plans_all_four_plugin_shapes_pure \
    find='                        key: "PI_CODING_AGENT_DIR",
                        value: agent_dir.display().to_string(),' \
    replace='                        key: "PI_CODING_AGENT_DIR",
                        value: String::new(),'
