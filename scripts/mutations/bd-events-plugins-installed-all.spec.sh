# Sourced by scripts/verify-mutations.sh.
# bd-events-plugins-installed-all: pinned plugin copies load alone.

CARGO_ARGS=(-p flywheel)
TEST_FILTER=(
    claude_seat_refuses_a_global_mcp_events_plugin
    plugin_installs_report_and_relocate_same_name_copies
    plugin_backup_goes_to_backup_root_not_plugins_dir
)

mutation "I1  claude spawn skips the same-name global plugin check" \
    file=src/cmd/spawn.rs \
    expect=claude_seat_refuses_a_global_mcp_events_plugin \
    find='        if name == "mcp-events" || name.starts_with("mcp-events@") {' \
    replace='        if false {'

mutation "I3  agy backup goes back next to the live copy" \
    file=scripts/plugin-pins.sh \
    expect=plugin_backup_goes_to_backup_root_not_plugins_dir \
    find='  backup="$(backup_root)/agy/$(date +%Y%m%d%H%M%S)-$$/mcp-events"' \
    replace='  backup="$dest.backup.$(date +%Y%m%d%H%M%S)"'

mutation "I2  the installer stops checking agy backups" \
    file=scripts/plugin-pins.sh \
    expect=plugin_installs_report_and_relocate_same_name_copies \
    find='    echo "plugin-pins: agy backup still in plugins dir: $backup" >&2
    return 1' \
    replace='    : # mutant: a same-name backup may stay loadable'
