# Sourced by scripts/verify-mutations.sh.
# bd-6setu.1 (ADR-0022 D3): three tables are merged; two name a DIFFERENT
# domain and are pinned by relationship instead. H1 breaks the hc pin (a row
# naming an integration hc does not have); H2 breaks the no-duplicate-truth pin.

CARGO_ARGS=(-p flywheel --bin flywheel)
TEST_FILTER=(every_hc_pane_row_names_a_real_integration compiled_in_recipe_harnesses_are_not_registry_rows every_api_door_witness_is_a_real_test)

mutation "H1  a row names an hc integration the multiplexer lacks" \
    file=src/harness_registry.rs \
    expect=every_hc_pane_row_names_a_real_integration \
    find='        hc_target: Some("grok"),' \
    replace='        hc_target: Some("grok-tui"),'

mutation "H2  opencode api door loses its verified witness" \
    file=src/harness_registry.rs \
    expect=every_api_door_witness_is_a_real_test \
    find='        api: ApiDoor::Supported {
            verified_by: "opencode_wake_rides_the_session_api",' \
    replace='        api: ApiDoor::Supported {
            verified_by: "missing_opencode_api_witness",'
