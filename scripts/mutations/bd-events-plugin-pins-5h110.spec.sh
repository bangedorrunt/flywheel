# Sourced by scripts/verify-mutations.sh.
# bd-events-plugin-pins-5h110: seats resolve only the installed pinned builds.

CARGO_ARGS=(-p flywheel --bin flywheel)
TEST_FILTER=(pins_resolve_to_installed_plugin_copies seat_settings_drop_the_inherited_npm_package)

mutation "C1  claude resolves back to the old wake plugin" \
    file=src/harness_registry.rs \
    expect=pins_resolve_to_installed_plugin_copies \
    find='    data_home.join("flywheel/plugins/claude-mcp-events")' \
    replace='    data_home.join("flywheel/plugins/claude-flywheel")'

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

mutation "C4  agy resolves to the data home instead of the scoped HOME" \
    file=src/harness_registry.rs \
    expect=pins_resolve_to_installed_plugin_copies \
    find='    home.join(".gemini/config/plugins/mcp-events")' \
    replace='    home.join("flywheel/plugins/agy-mcp-events")'

mutation "C5  the inherited npm pi package is kept in seat settings" \
    file=src/hc.rs \
    expect=seat_settings_drop_the_inherited_npm_package \
    find='        !p.as_str()
            .is_some_and(|s| s.starts_with("npm:@sanity-labs/pi-mcp-events"))' \
    replace='        p.as_str().is_none()'
