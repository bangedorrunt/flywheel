# Sourced by scripts/verify-mutations.sh.
# bd-events-plugins-installed-all: pinned plugin copies load alone.

CARGO_ARGS=(-p flywheel)
TEST_FILTER=(
    claude_seat_isolates_the_global_config_dir
    plugin_installs_report_and_relocate_same_name_copies
)

mutation "I1  claude seat no longer isolates the global config dir" \
    file=src/cmd/spawn.rs \
    expect=claude_seat_isolates_the_global_config_dir \
    find='                    effects.push(SeatEventsEffect::SetEnv {
                        key: "CLAUDE_CONFIG_DIR",
                        value: claude_config_dir.display().to_string(),
                    });' \
    replace='                    let _ = &claude_config_dir;'

mutation "I2  the installer stops checking agy backups" \
    file=scripts/plugin-pins.sh \
    expect=plugin_installs_report_and_relocate_same_name_copies \
    find='    echo "plugin-pins: agy backup still in plugins dir: $backup" >&2
    return 1' \
    replace='    : # mutant: a same-name backup may stay loadable'
