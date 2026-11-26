# Sourced by scripts/verify-mutations.sh.
# bd-pi-events-switch-dj9hv: the live pi row uses the plugin core with a
# token file and two strict-schema watches; PI_CODING_AGENT_DIR is untouched.

CARGO_ARGS=(-p flywheel --bin flywheel)
TEST_FILTER=(
    prepare_seat_events_claude_and_pi_live_registry_use_two_watches_without_session_delivery
    prepare_seat_events_plans_all_four_plugin_shapes_pure
)

mutation "P1  pi row reverts to LegacyBridge" \
    file=src/harness_registry.rs \
    expect=prepare_seat_events_claude_and_pi_live_registry_use_two_watches_without_session_delivery \
    find='        events_client: EventsClient::Plugin(EventsPlugin::PiExtension),' \
    replace='        events_client: EventsClient::LegacyBridge(EventsPlugin::PiExtension),'

mutation "P2  pi plan drops the split into two watches" \
    file=src/cmd/spawn.rs \
    expect=prepare_seat_events_claude_and_pi_live_registry_use_two_watches_without_session_delivery \
    find='                EventsPlugin::PiExtension => {
                    let mut content = toron_events_config(
                        &spec.project,
                        &spec.toron_mcp_url,
                        &seat_state_dir,
                        Some(&token_path),
                        false,
                        false,
                    );
                    split_mail_watches_without_session_delivery(&mut content);' \
    replace='                EventsPlugin::PiExtension => {
                    let content = toron_events_config(
                        &spec.project,
                        &spec.toron_mcp_url,
                        &seat_state_dir,
                        Some(&token_path),
                        false,
                        false,
                    );'

mutation "P3  pi plan drops the token file" \
    file=src/cmd/spawn.rs \
    expect=prepare_seat_events_claude_and_pi_live_registry_use_two_watches_without_session_delivery \
    find='                EventsPlugin::PiExtension => {
                    let mut content = toron_events_config(
                        &spec.project,
                        &spec.toron_mcp_url,
                        &seat_state_dir,
                        Some(&token_path),' \
    replace='                EventsPlugin::PiExtension => {
                    let mut content = toron_events_config(
                        &spec.project,
                        &spec.toron_mcp_url,
                        &seat_state_dir,
                        None,'
