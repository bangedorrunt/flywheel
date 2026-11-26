# Sourced by scripts/verify-mutations.sh.
# bd-door-table-lox4z: one door table on HarnessSpec (api + events_client)
# replaces the seven scattered lists and drops jcode/omp/pa.

CARGO_ARGS=(-p flywheel --bin flywheel)
TEST_FILTER=(
    door_table_pins_api_and_events_client_for_all_rows
    every_api_door_witness_is_a_real_test
    opencode_wake_rides_the_session_api
    antigravity_wake_rides_the_agentapi
    only_the_named_no_door_harnesses_get_an_events_pump
    events_door_pins_follows_harness_registry_door_table
    hc_keeps_non_injectable_pins_but_rex_clears_any_missing_pane
    rex_preparation_mints_0600_token_and_points_seat_config
)

mutation "D1  has_events_door drops DaemonPump" \
    file=src/harness_registry.rs \
    expect=door_table_pins_api_and_events_client_for_all_rows \
    find='        matches!(
            self,
            Self::DaemonPump | Self::LegacyBridge(_) | Self::Plugin(_)
        )' \
    replace='        matches!(self, Self::LegacyBridge(_) | Self::Plugin(_))'

mutation "D2  is_events_only stops reading DaemonPump" \
    file=src/harness_registry.rs \
    expect=only_the_named_no_door_harnesses_get_an_events_pump \
    find='    pub const fn is_events_only(self) -> bool {
        matches!(self, Self::DaemonPump)
    }' \
    replace='    pub const fn is_events_only(self) -> bool {
        false
    }'

mutation "D3  is_events_door_pin includes DaemonPump" \
    file=src/harness_registry.rs \
    expect=events_door_pins_follows_harness_registry_door_table \
    find='    pub const fn is_events_door_pin(self) -> bool {
        matches!(self, Self::LegacyBridge(_) | Self::Plugin(_))
    }' \
    replace='    pub const fn is_events_door_pin(self) -> bool {
        matches!(self, Self::DaemonPump | Self::LegacyBridge(_) | Self::Plugin(_))
    }'

mutation "D4  api_session_valid stops reading HarnessSpec.api" \
    file=src/harness_caps.rs \
    expect=antigravity_wake_rides_the_agentapi \
    find='    let crate::harness_registry::ApiDoor::Supported { session_prefix, .. } =
        crate::harness_registry::api_door(kind)' \
    replace='    let crate::harness_registry::ApiDoor::Supported { session_prefix, .. } =
        crate::harness_registry::ApiDoor::None'

mutation "D5  opencode legacy preparation drops OPENCODE_CONFIG_CONTENT" \
    file=src/cmd/spawn.rs \
    expect=rex_preparation_mints_0600_token_and_points_seat_config \
    find='        crate::harness_registry::EventsClient::LegacyBridge(
            crate::harness_registry::EventsPlugin::OpencodeInline,
        ) => hc::apply_opencode_events_config(pane_env, pin, &token_path),' \
    replace='        crate::harness_registry::EventsClient::LegacyBridge(
            crate::harness_registry::EventsPlugin::OpencodeInline,
        ) => Ok(()),'

mutation "D6  HC_INJECTABLE re-admits omp" \
    file=src/pane_keep.rs \
    expect=hc_keeps_non_injectable_pins_but_rex_clears_any_missing_pane \
    find='pub const HC_INJECTABLE: [&str; 3] = ["opencode", "pi", "grok"];' \
    replace='pub const HC_INJECTABLE: [&str; 4] = ["opencode", "pi", "grok", "omp"];'
