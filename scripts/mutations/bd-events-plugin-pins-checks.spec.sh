# Sourced by scripts/verify-mutations.sh.
# bd-events-plugin-pins-5h110: every installed copy needs BOTH hooks.

CARGO_ARGS=(-p flywheel --test proof_steps)
TEST_FILTER=(proof_plugin_installs_fail_fast_on_a_missing_bundle proof_plugin_archive_without_a_lockfile_is_refused plugin_check_fails_on_a_stale_installed_revision)

mutation "K1  the tokenFile check is removed" \
    file=scripts/plugin-pins.sh \
    expect=proof_plugin_installs_fail_fast_on_a_missing_bundle \
    find='grep -Rqs '"'"'tokenFile'"'"' "$dest/dist"' \
    replace='grep -Rqs '"'"''"'"' "$dest/dist"'

mutation "K2  the delivery-log hook check is removed" \
    file=scripts/plugin-pins.sh \
    expect=proof_plugin_installs_fail_fast_on_a_missing_bundle \
    find='grep -Rqs '"'"'MCP_EVENTS_DELIVERY_LOG'"'"' "$dest/dist"' \
    replace='grep -Rqs '"'"''"'"' "$dest/dist"'

mutation "K4  a stale installed revision is accepted" \
    file=scripts/plugin-pins.sh \
    expect=plugin_check_fails_on_a_stale_installed_revision \
    find='    if [ "$loaded" != "$pin" ]; then' \
    replace='    if [ false ]; then'

mutation "K3  a missing lockfile is accepted" \
    file=scripts/plugin-pins.sh \
    expect=proof_plugin_archive_without_a_lockfile_is_refused \
    find='  [ -f "$1/package-lock.json" ] || {' \
    replace='  [ ! -f "$1/package-lock.json" ] || {'
