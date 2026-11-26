# Sourced by scripts/verify-mutations.sh.
# bd-agy-events-switch-9l3su: flip antigravity from DaemonPump to Plugin(AgyBridge),
# drop agy from daemon events pump, confirm is_events_door_pin + single unfiltered watch.

CARGO_ARGS=(-p flywheel --bin flywheel)
TEST_FILTER=(
    door_table_pins_api_and_events_client_for_all_rows
    only_the_named_no_door_harnesses_get_an_events_pump
    antigravity_is_dropped_from_daemon_pump
    events_door_pins_follows_harness_registry_door_table
    prepare_seat_events_agy_gets_single_unfiltered_mail_watch
    prepare_seat_events_live_registry_stays_unswitched
)

mutation "A1  antigravity HarnessSpec reverts to DaemonPump" \
    file=src/harness_registry.rs \
    expect=prepare_seat_events_live_registry_stays_unswitched \
    find='        api: ApiDoor::Supported {
            verified_by: "antigravity_wake_rides_the_agentapi",
            session_prefix: "agy:",
        },
        events_client: EventsClient::Plugin(EventsPlugin::AgyBridge),' \
    replace='        api: ApiDoor::Supported {
            verified_by: "antigravity_wake_rides_the_agentapi",
            session_prefix: "agy:",
        },
        events_client: EventsClient::DaemonPump,'

mutation "A2  AgyBridge plan leaks urgent_steering (2 watches + sessionDelivery)" \
    file=src/cmd/spawn.rs \
    expect=prepare_seat_events_agy_gets_single_unfiltered_mail_watch \
    find='                EventsPlugin::AgyBridge => {
                    let content = toron_events_config(
                        &spec.project,
                        &spec.toron_mcp_url,
                        &seat_state_dir,
                        Some(&token_path),
                        true,
                        false,
                    );' \
    replace='                EventsPlugin::AgyBridge => {
                    let content = toron_events_config(
                        &spec.project,
                        &spec.toron_mcp_url,
                        &seat_state_dir,
                        Some(&token_path),
                        true,
                        true,
                    );'

mutation "A3  seats_to_pump ignores is_events_only and pumps antigravity" \
    file=src/events_source.rs \
    expect=antigravity_is_dropped_from_daemon_pump \
    find='            (crate::harness_registry::is_events_only(harness) && *has_token)' \
    replace='            (*has_token)'

mutation "A4  is_events_door_pin excludes Plugin(_) so doorbell drops AgPin" \
    file=src/harness_registry.rs \
    expect=events_door_pins_follows_harness_registry_door_table \
    find='    pub const fn is_events_door_pin(self) -> bool {
        matches!(self, Self::LegacyBridge(_) | Self::Plugin(_))
    }' \
    replace='    pub const fn is_events_door_pin(self) -> bool {
        matches!(self, Self::LegacyBridge(_))
    }'
