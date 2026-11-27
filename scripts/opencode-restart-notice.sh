#!/usr/bin/env bash
# bd-events-plugin-pins-5h110: opencode seats share one long-running service.
# A reinstall cannot reach a server that loaded the old module; the operator
# decides when to restart, so detect it and record a pending restart only.
notice_shared_opencode_server() {
  local state="${XDG_STATE_HOME:-$HOME/.local/state}" service pid
  service="$state/opencode/service.json"
  [ -f "$service" ] || return 0
  pid="$(python3 -c 'import json,sys
try: print(json.load(open(sys.argv[1])).get("pid",""))
except Exception: print("")' "$service" 2>/dev/null || true)"
  [ -n "$pid" ] || return 0
  case "$pid" in *[!0-9]*) return 0 ;; esac
  kill -0 "$pid" 2>/dev/null || return 0
  local pending="$state/flywheel/opencode-restart-pending.json"
  mkdir -p "${pending%/*}"
  printf '{"pid":%s,"service":"%s","reason":"opencode plugin reinstalled while the shared server was running"}\n' "$pid" "$service" > "$pending"
  echo "NOTICE: shared opencode server (pid $pid) was started before this plugin install; it still has the old module cached." >&2
  echo "NOTICE: restart it yourself when you are ready: opencode service restart (pending marker: $pending)" >&2
}

if [[ "${BASH_SOURCE[0]}" == "${0}" ]]; then
  notice_shared_opencode_server
fi
