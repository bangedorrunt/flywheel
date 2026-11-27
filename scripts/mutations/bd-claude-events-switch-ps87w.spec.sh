# Sourced by scripts/verify-mutations.sh.
# bd-claude-events-switch-ps87w: the live claude row uses the local plugin
# core with a token file and two strict-schema watches.
# Test-Change: bd-events-plugin-pins-5h110 moved the rel dir into
# CLAUDE_EVENTS_PLUGIN_REL; this needle now breaks the production row.

CARGO_ARGS=(-p flywheel --bin flywheel)
TEST_FILTER=(
    prepare_seat_events_claude_and_pi_live_registry_use_two_watches_without_session_delivery
    prepare_seat_events_plans_all_four_plugin_shapes_pure
)

mutation "C1  claude row reverts to ClaudeLegacyHook" \
    file=src/harness_registry.rs \
    expect=prepare_seat_events_claude_and_pi_live_registry_use_two_watches_without_session_delivery \
    find='        events_client: EventsClient::Plugin(EventsPlugin::ClaudePlugin {
            plugin_rel_dir: CLAUDE_EVENTS_PLUGIN_REL,
        }),' \
    replace='        events_client: EventsClient::None,'

mutation "C2  claude plan drops the split into two watches" \
    file=src/cmd/spawn.rs \
    expect=prepare_seat_events_claude_and_pi_live_registry_use_two_watches_without_session_delivery \
    find='                    value: claude_config_dir.display().to_string(),
                    });
                    let mut content = toron_events_config(
                        &spec.project,
                        &spec.toron_mcp_url,
                        &seat_state_dir,
                        Some(&token_path),
                        false,
                        false,
                    );
                    split_mail_watches_without_session_delivery(&mut content);' \
    replace='                    value: claude_config_dir.display().to_string(),
                    });
                    let content = toron_events_config(
                        &spec.project,
                        &spec.toron_mcp_url,
                        &seat_state_dir,
                        Some(&token_path),
                        false,
                        false,
                    );'

mutation "C3  claude plan drops the token file" \
    file=src/cmd/spawn.rs \
    expect=prepare_seat_events_claude_and_pi_live_registry_use_two_watches_without_session_delivery \
    find='                    value: claude_config_dir.display().to_string(),
                    });
                    let mut content = toron_events_config(
                        &spec.project,
                        &spec.toron_mcp_url,
                        &seat_state_dir,
                        Some(&token_path),' \
    replace='                    value: claude_config_dir.display().to_string(),
                    });
                    let mut content = toron_events_config(
                        &spec.project,
                        &spec.toron_mcp_url,
                        &seat_state_dir,
                        None,'
