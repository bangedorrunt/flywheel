# Sourced by scripts/verify-mutations.sh.
# bd-opencode-events-switch-vpef6: flip opencode to Plugin(OpencodeInline); the
# live row must install the plugin entry with two disjoint watches (urgent steer
# + normal queue) and no legacy experimental.mcp_events / flywheel-events proxy.

CARGO_ARGS=(-p flywheel --bin flywheel)
TEST_FILTER=(
    prepare_seat_events_opencode_live_registry_uses_plugin_with_two_watches
)

mutation "O1  opencode HarnessSpec reverts to LegacyBridge" \
    file=src/harness_registry.rs \
    expect=prepare_seat_events_opencode_live_registry_uses_plugin_with_two_watches \
    find='        events_client: EventsClient::Plugin(EventsPlugin::OpencodeInline),' \
    replace='        events_client: EventsClient::LegacyBridge(EventsPlugin::OpencodeInline),'

mutation "O2  OpencodeInline plan drops urgent_steering (one watch)" \
    file=src/cmd/spawn.rs \
    expect=prepare_seat_events_opencode_live_registry_uses_plugin_with_two_watches \
    find='                EventsPlugin::OpencodeInline => {
                    let options = toron_events_config(
                        &spec.project,
                        &spec.toron_mcp_url,
                        &seat_state_dir,
                        Some(&token_path),
                        true,
                        true,
                    );' \
    replace='                EventsPlugin::OpencodeInline => {
                    let options = toron_events_config(
                        &spec.project,
                        &spec.toron_mcp_url,
                        &seat_state_dir,
                        Some(&token_path),
                        true,
                        false,
                    );'

mutation "O3  urgent watch loses steer delivery" \
    file=src/cmd/spawn.rs \
    expect=prepare_seat_events_opencode_live_registry_uses_plugin_with_two_watches \
    find='            toron_events_watch(
                "mail-addressed-urgent",
                project,
                Some("urgent"),
                Some("steer"),
                with_payload_full,
            ),' \
    replace='            toron_events_watch(
                "mail-addressed-urgent",
                project,
                Some("urgent"),
                Some("queue"),
                with_payload_full,
            ),'
