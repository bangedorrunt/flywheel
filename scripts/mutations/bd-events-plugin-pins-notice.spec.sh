# Sourced by scripts/verify-mutations.sh.
# bd-events-plugin-pins-5h110: a live shared server must get a loud restart notice.

CARGO_ARGS=(-p flywheel --test proof_steps)
TEST_FILTER=(opencode_install_notice_fires_only_for_a_live_shared_server)

mutation "N1  the install notice stays silent when a server runs" \
    file=scripts/opencode-restart-notice.sh \
    expect=opencode_install_notice_fires_only_for_a_live_shared_server \
    find='  echo "NOTICE: shared opencode server (pid $pid) was started before this plugin install; it still has the old module cached." >&2
  echo "NOTICE: restart it yourself when you are ready: opencode service restart (pending marker: $pending)" >&2' \
    replace='  echo "quiet: shared opencode server (pid $pid) was started before this plugin install; it still has the old module cached." >&2
  echo "quiet: restart it yourself when you are ready: opencode service restart (pending marker: $pending)" >&2'
