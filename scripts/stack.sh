#!/usr/bin/env bash
# One operator door for the flywheel/toron stack.
#
# Why: `why`, `/health.hosts`, and `briefing.required_skills` are only useful
# when the installed binaries are the ones the source says they are. A fresh
# `cargo install` of one crate used to leave the other two at an old
# generation, and no command compared the live host rows with the binary on
# disk.
#
# Usage:
#   scripts/stack.sh status [--check]
#   scripts/stack.sh install [--dry-run] [--no-codesign] [--no-restart]
#                            [--skip-toron] [--operator]
#   scripts/stack.sh plugins [--dry-run]
#
# status is read-only. `--check` exits 1 when a binary is missing, a live
# host generation differs from the installed flywheel, or toron daemon
# status fails. The doorbell section reports the owner unit
# (dev.flywheel.doorbell-owner) and its lease, then probes DOORBELL_URL when it
# is set: nothing probes a default port. Loaded dev.flywheel.doorbell.* units
# are legacy per-project supervisors.
#
# install runs `flywheel doorbell own --install`: it installs the owner unit
# and retires the per-project supervisors to the Trash. It also stops live
# hosts whose generation is stale; the owner respawns them from the new bytes.
#
# install builds from FLYWHEEL_SOURCE (default: this repo) and TORON_SOURCE
# (default: its sibling ../toron), ad-hoc codesigns on macOS, restarts any
# installed launchd units, then runs `status --check`.
set -euo pipefail

RESTART_FAILURES=""

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
# shellcheck source=plugin-pins.sh
. "$ROOT/scripts/plugin-pins.sh"
FLYWHEEL_SOURCE="${FLYWHEEL_SOURCE:-$ROOT}"
if [ -n "${TORON_SOURCE:-}" ]; then
  TORON_SOURCE_RESOLVED="$TORON_SOURCE"
elif [ -d "$ROOT/../toron" ]; then
  TORON_SOURCE_RESOLVED="$(cd "$ROOT/../toron" && pwd)"
else
  TORON_SOURCE_RESOLVED=""
fi
# Explicit probe target only: nothing listens by default. When unset,
# status reports the loaded supervise units instead of probing a port.
DOORBELL_URL="${DOORBELL_URL:-}"
CHECK=0
DRY_RUN=0
NO_CODESIGN=0
NO_RESTART=0
SKIP_TORON=0
OPERATOR=0

die() {
  echo "stack: $*" >&2
  exit 2
}

# bd-9zw9u: the toron logrotate LaunchAgent is written by toron's own install,
# which stack install does not call. A host installed by an older binary keeps
# the invalid raw-&& plist forever, so rewrite it here when it fails plutil.
LOGROTATE_PLIST="${HOME:-}/Library/LaunchAgents/com.toron.logrotate.plist"

logrotate_plist_valid() {
  [ -n "${HOME:-}" ] || return 0
  [ -f "$LOGROTATE_PLIST" ] || return 0
  command -v plutil >/dev/null 2>&1 || return 0
  plutil -lint "$LOGROTATE_PLIST" >/dev/null 2>&1
}

rewrite_logrotate_plist() {
  if logrotate_plist_valid; then
    return 0
  fi
  [ -n "${HOME:-}" ] || return 0
  if [ "$DRY_RUN" -eq 1 ]; then
    printf 'dry-run: rewrite %s\n' "$LOGROTATE_PLIST"
    return 0
  fi
  mkdir -p "$(dirname "$LOGROTATE_PLIST")"
  cat >"$LOGROTATE_PLIST" <<'PLIST'
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
	<key>Label</key>
	<string>com.toron.logrotate</string>
	<key>ProgramArguments</key>
	<array>
		<string>/bin/sh</string>
		<string>-c</string>
		<string>for f in "$HOME/.local/state/toron/serve.out.log" "$HOME/.local/state/toron/serve.err.log"; do [ -f "$f" ] || continue; sz=$(stat -f%z "$f" 2>/dev/null || stat -c%s "$f"); if [ "$sz" -gt 1048576 ]; then cp "$f" "$f.1" &amp;&amp; : > "$f"; fi; done</string>
	</array>
	<key>StartInterval</key>
	<integer>3600</integer>
</dict>
</plist>
PLIST
  echo "rewrote invalid toron logrotate plist: $LOGROTATE_PLIST"
}

usage() {
  sed -n '2,25p' "$0"
  exit "${1:-0}"
}

run() {
  if [ "$DRY_RUN" -eq 1 ]; then
    printf 'dry-run:'
    printf ' %q' "$@"
    printf '\n'
    return 0
  fi
  "$@"
}

cargo_command() {
  if [ -n "${CARGO_CMD:-}" ]; then
    # Deliberate word splitting: CARGO_CMD carries the mbx toolchain prefix.
    read -r -a CARGO_CMD_ARR <<< "$CARGO_CMD"
  elif command -v mbx >/dev/null 2>&1; then
    CARGO_CMD_ARR=(mbx +nightly-aarch64-apple-darwin)
  else
    CARGO_CMD_ARR=(cargo)
  fi
}

bin_dir() {
  printf '%s\n' "${CARGO_INSTALL_ROOT:-${CARGO_HOME:-$HOME/.cargo}}/bin"
}

installed_bins() {
  local dir
  dir="$(bin_dir)"
  printf '%s\n' "$dir/flywheel" "$dir/toron"
}

# bd-i4edn: launchd refuses to spawn a replaced binary ("needs LWCR update",
# exit 78) until the job is re-registered; kickstart -k does not do that.
restart_label() {
  local label="$1"
  local uid domain plist out rc
  uid="$(id -u)"
  domain="gui/$uid/$label"
  plist="$HOME/Library/LaunchAgents/$label.plist"
  if [ -f "$plist" ]; then
    run launchctl bootout "$domain" 2>/dev/null || true
    if [ "${DRY_RUN:-0}" -eq 1 ]; then
      run launchctl bootstrap "gui/$uid" "$plist"
      return 0
    fi
    # bd-rgs02: launchd needs a beat to finish the bootout. Bootstrapping in
    # the same instant returns "Bootstrap failed: 5: Input/output error" even
    # though a later bootstrap of the same plist succeeds. Wait for the job
    # to leave the plane before bringing it back (bounded: never hang install).
    for _ in 1 2 3 4 5 6 7 8 9 10; do
      launchctl print "$domain" >/dev/null 2>&1 || break
      sleep 0.2
    done
    # bd-rgs02: a bootstrap failure (e.g. launchd I/O error 5) must name the
    # job and show why, then let the OTHER jobs restart. The final doctor
    # fails the install, so one bad job cannot hide the rest of the report.
    rc=0
    out="$(launchctl bootstrap "gui/$uid" "$plist" 2>&1)" || rc=$?
    if [ "$rc" -ne 0 ]; then
      echo "restart $label: launchctl bootstrap failed (exit $rc): $(printf '%s' "$out" | tail -3)" >&2
      RESTART_FAILURES+="$label "
      return 0
    fi
  elif launchctl print "$domain" >/dev/null 2>&1; then
    rc=0
    out="$(launchctl kickstart -k "$domain" 2>&1)" || rc=$?
    if [ "$rc" -ne 0 ]; then
      echo "restart $label: launchctl kickstart failed (exit $rc): $(printf '%s' "$out" | tail -3)" >&2
      RESTART_FAILURES+="$label "
      return 0
    fi
  fi
}

# The installed binary's build stamp: (mtime, len) in GNU then BSD stat form.
# GNU first: GNU `stat -f` is --file-system, so the BSD form prints a
# filesystem report on stdout before it fails, and the fallback's output is
# appended to it. BSD stat rejects -c without printing anything.
binary_stamp() {
  stat -c '%Y %s' "$1" 2>/dev/null || stat -f '%m %z' "$1" 2>/dev/null
}

# Unix seconds for a pid's lstart (BSD date, then GNU).
start_epoch() {
  local s
  s="$(ps -p "$1" -o lstart= 2>/dev/null | sed 's/^ *//;s/ *$//')"
  [ -n "$s" ] || return 1
  date -j -f '%a %b %e %T %Y' "$s" +%s 2>/dev/null \
    || date -d "$s" +%s 2>/dev/null
}

# A dispatcher or owner started before the installed binary was written runs
# old bytes, even when /health has no host row for it.
recover_pre_binary_dispatchers() {
  local bin mtime pid cmd start
  bin="$(bin_dir)/flywheel"
  [ -x "$bin" ] || return 0
  mtime="$(binary_stamp "$bin" | awk '{print $1}')"
  [ -n "$mtime" ] || return 0
  ps -axo pid=,command= 2>/dev/null | while read -r pid cmd; do
    case "$pid" in '' | *[!0-9]*) continue ;; esac
    [ "$pid" -gt 1 ] || continue
    case "$cmd" in
      *"flywheel __doorbell"*) ;;
      *"doorbell own"*) ;;
      *) continue ;;
    esac
    start="$(start_epoch "$pid")" || continue
    [ "$start" -lt "$mtime" ] || continue
    echo "  stopping pre-binary dispatcher $pid ($cmd)"
    kill "$pid" 2>/dev/null || true
  done
}

stale_host_rows() {
  local health="$1"
  local hash="$2"
  local stamp="$3"
  local mtime len
  read -r mtime len <<<"${stamp:-0 0}"
  jq -r --arg h "$hash" --arg mtime "$mtime" --arg len "$len" '
    .hosts[]?
    | select(.state == "live")
    | select((.pid // 0) > 1)
    | select(
        ( .generation.binary_hash != null and .generation.binary_hash != ""
          and .generation.binary_hash != $h )
        or
        ( (.generation.binary_hash == null or .generation.binary_hash == "")
          and (.generation.binary_mtime_unix != null)
          and (.generation.binary_len != null)
          and ( (.generation.binary_mtime_unix | tonumber) != ($mtime | tonumber)
                or (.generation.binary_len | tonumber) != ($len | tonumber) ) )
      )
    | "\(.pid)\t\(.project // "")\t\(.workspace // "")"
  ' <<<"$health" | while IFS=$'\t' read -r pid project workspace; do
    [ -n "$pid" ] || continue
    if kill -0 "$pid" 2>/dev/null; then
      printf '%s\t%s\t%s\n' "$pid" "$project" "$workspace"
    fi
  done
}

# A state file can outlive its process; do not kill a recycled pid.
host_pid_is_doorbell() {
  local pid="$1"
  ps -p "$pid" -o command= 2>/dev/null \
    | grep -Eq '(^|[ /])flywheel __doorbell([[:space:]]|$)'
}

# A binary replacement cannot make an already-running host execute the new
# bytes. Stop each live host whose watcher generation differs, then let the
# doorbell owner respawn it from the new binary. A vanished stale pid
# is not enough: the same workspace must come back live on the new hash.
host_replacement_ready() {
  local health="$1"
  local hash="$2"
  local rows="$3"
  local project workspace
  while IFS=$'\t' read -r _ project workspace; do
    [ -n "$workspace" ] || continue
    jq -e --arg ws "$workspace" --arg h "$hash" \
      'any(.hosts[]?; .workspace == $ws and .state == "live" and .generation.binary_hash == $h)' \
      >/dev/null 2>&1 <<<"$health" || return 1
  done <<<"$rows"
  return 0
}

recover_stale_hosts() {
  local health hash rows original_rows stamp pid project workspace label
  local waited=0 killed=0
  if [ -z "${DOORBELL_URL:-}" ]; then
    echo "DOORBELL_URL unset; no health endpoint to check, nothing to replace"
    return 0
  fi
  # No health endpoint, no hosts to replace: the doorbell runs inside
  # flywheel, so only an explicit DOORBELL_URL names a probe target.
  # An unreachable endpoint is success, not failure.
  health="$(curl -fsS --max-time 2 "$DOORBELL_URL/health" 2>/dev/null)" || {
    echo "no doorbell health at $DOORBELL_URL; nothing to replace"
    return 0
  }
  command -v jq >/dev/null 2>&1 || return 1
  [ -x "$(bin_dir)/flywheel" ] || return 1
  hash="$(dd if="$(bin_dir)/flywheel" bs=8192 count=1 2>/dev/null | shasum -a 1 | awk '{print $1}')"
  [ -n "$hash" ] || return 1
  stamp="$(binary_stamp "$(bin_dir)/flywheel")"
  rows="$(stale_host_rows "$health" "$hash" "$stamp")"
  [ -n "$rows" ] || return 0
  original_rows="$rows"

  echo "stale live hosts: $(printf '%s\n' "$rows" | wc -l | tr -d ' '); stopping for replacement"
  while IFS=$'\t' read -r pid project workspace; do
    [ -n "$pid" ] || continue
    if ! host_pid_is_doorbell "$pid"; then
      echo "  refusing pid $pid for $workspace: command is not a flywheel doorbell host" >&2
      continue
    fi
    echo "  stopping stale host $pid ($project/$workspace)"
    kill "$pid" 2>/dev/null || true
    killed=$((killed + 1))
  done <<<"$rows"
  [ "$killed" -gt 0 ] || return 1

  local timeout="${RECOVER_STALE_TIMEOUT:-90}"
  while [ "$waited" -lt "$timeout" ]; do
    sleep 2
    waited=$((waited + 2))
    health="$(curl -fsS --max-time 2 "$DOORBELL_URL/health" 2>/dev/null)" || continue
    if host_replacement_ready "$health" "$hash" "$original_rows"; then
      echo "stale hosts replaced after ${waited}s"
      return 0
    fi
  done
  echo "stale hosts not replaced after ${waited}s: $(printf '%s\n' "$original_rows" | tr '\n' ' ')" >&2
  return 1
}

# The owner unit and the age of its lease heartbeat. A switched-off owner
# (FLYWHEEL_DOORBELL_OWNER=0) is reported, not failed.
show_owner_status() {
  local state lease now beat age loaded=no
  if [ "${FLYWHEEL_DOORBELL_OWNER:-1}" = "0" ]; then
    echo "owner: switched off (FLYWHEEL_DOORBELL_OWNER=0)"
    return 0
  fi
  state="${XDG_STATE_HOME:-$HOME/.local/state}/flywheel"
  if command -v launchctl >/dev/null 2>&1 \
    && launchctl list 2>/dev/null | awk '{print $3}' | grep -qx 'dev.flywheel.doorbell-owner'; then
    loaded=yes
  fi
  lease="$state/doorbell/owner-__owner__.json"
  if [ -f "$lease" ] && beat="$(jq -r '.heartbeat_unix // empty' "$lease" 2>/dev/null)" && [ -n "$beat" ]; then
    now="$(date +%s)"
    age=$((now - beat))
    if [ "$age" -le 90 ]; then
      echo "owner: unit loaded=$loaded, lease live (heartbeat ${age}s ago)"
    else
      echo "owner: unit loaded=$loaded, lease STALE (heartbeat ${age}s ago)"
      bad=1
    fi
  elif [ "$loaded" = yes ]; then
    echo "owner: unit loaded=$loaded, no lease"
    bad=1
  else
    # Never installed (unit absent, no lease file): nothing to manage, so a
    # fresh machine is not red. Installed-but-never-heartbeated stays red.
    echo "owner: unit loaded=$loaded, no lease (owner not installed)"
  fi
}

show_status() {
  local bad=0
  local health=""
  local current_hash=""
  local current_stamp=""
  local stale=0
  local bin path version dir health_version installed_version toron_json
  dir="$(bin_dir)"

  if ! command -v jq >/dev/null 2>&1; then
    echo "stack: jq is required for status (brew install jq)" >&2
    return 1
  fi

  echo "== binaries =="
  for bin in toron flywheel; do
    if [ -x "$dir/$bin" ]; then
      path="$dir/$bin"
    elif path="$(command -v "$bin" 2>/dev/null)"; then
      :
    else
      printf '%-9s missing from PATH and %s\n' "$bin" "$dir"
      bad=1
      continue
    fi
    if version="$("$path" --version 2>&1)"; then
      printf '%-9s %s\n          %s\n' "$bin" "$version" "$path"
    else
      printf '%-9s version probe failed: %s\n          %s\n' "$bin" "$version" "$path"
      bad=1
    fi
  done
  if [ -x "$dir/doorbell" ] || command -v doorbell >/dev/null 2>&1; then
    path="${dir}/doorbell"
    [ -x "$path" ] || path="$(command -v doorbell 2>/dev/null)"
    version="$("$path" --version 2>&1 || echo unknown)"
    printf '%-9s %s (unused standalone; remove with: rm %s)\n          %s\n' "doorbell" "$version" "$path" "$path"
  fi

  echo
  echo "== doorbell =="
  show_owner_status
  if [ -z "${DOORBELL_URL:-}" ]; then
    # No probe target: report the legacy supervise units that are still loaded.
    if command -v launchctl >/dev/null 2>&1; then
      units="$(launchctl list 2>/dev/null | awk '$3 ~ /^dev\.flywheel\.doorbell\./ {print $3}')"
      if [ -n "$units" ]; then
        echo "legacy supervise units (retire with: flywheel doorbell own --install):"
        while IFS= read -r unit; do
          [ -n "$unit" ] && echo "  $unit"
        done <<<"$units"
      else
        echo "legacy supervise units: none loaded"
      fi
    else
      echo "supervise units: unknown (no launchctl on this host)"
    fi
  elif health="$(curl -fsS --max-time 2 "$DOORBELL_URL/health" 2>/dev/null)"; then
    if command -v jq >/dev/null 2>&1; then
      jq -r '"version \(.build.version // "?"), status \(.status // "?"), mode \(.mode // "?")"' <<<"$health"
      health_version="$(jq -r '.build.version // empty' <<<"$health")"
      installed_version="$("$dir/doorbell" --version 2>/dev/null | awk '{print $2}')"
      if [ -n "$health_version" ] && [ -n "$installed_version" ] && [ "$health_version" != "$installed_version" ]; then
        echo "version skew: /health $health_version, $dir/doorbell $installed_version"
      fi
      if jq -e '.hosts | type == "array" and length > 0' >/dev/null 2>&1 <<<"$health"; then
        echo "hosts:"
        jq -r '.hosts[] | "  \(.workspace)\t\(.state)\tpid=\(.pid // "-")\tgen=\(.generation.binary_hash[0:12] // "?")\tage=\(.last_seen_age_s // "?" )s"' <<<"$health"
        if command -v shasum >/dev/null 2>&1 && [ -x "$dir/flywheel" ]; then
          # Host generations hash the first 8 KiB with SHA-1 (WatcherGen::capture).
          current_hash="$(dd if="$dir/flywheel" bs=8192 count=1 2>/dev/null | shasum -a 1 | awk '{print $1}')"
          current_stamp="$(binary_stamp "$dir/flywheel")"
          stale="$(stale_host_rows "$health" "$current_hash" "$current_stamp" | grep -c . || true)"
          if [ "$stale" -gt 0 ]; then
            echo "stale live hosts: $stale generation(s) differ from $dir/flywheel"
          fi
        fi
      else
        echo "hosts: none"
      fi
    else
      printf '%s\n' "$health"
    fi
  else
    echo "doorbell health unreachable at $DOORBELL_URL; the doorbell runs inside flywheel"
  fi

  echo
  echo "== toron =="
  if command -v toron >/dev/null 2>&1; then
    if ! toron_json="$(toron daemon status --json)"; then
      echo "toron daemon status failed" >&2
      bad=1
    else
      printf '%s\n' "$toron_json"
      if jq -e '.build.restart_required == true' >/dev/null 2>&1 <<<"$toron_json"; then
        echo "toron restart required: a replaced build is still running"
        bad=1
      fi
    fi
  else
    bad=1
  fi

  if [ -n "${HOME:-}" ] && [ -f "$LOGROTATE_PLIST" ]; then
    if command -v plutil >/dev/null 2>&1 && ! plutil -lint "$LOGROTATE_PLIST" >/dev/null 2>&1; then
      echo "invalid plist: $LOGROTATE_PLIST" >&2
      bad=1
    else
      echo "com.toron.logrotate.plist: ok"
    fi
  fi

  if [ "$CHECK" -eq 1 ] && [ "$bad" -ne 0 ]; then
    return 1
  fi
  return 0
}

do_status() {
  while [ $# -gt 0 ]; do
    case "$1" in
      --check) CHECK=1; shift ;;
      -h|--help) usage 0 ;;
      *) die "unknown status arg: $1" ;;
    esac
  done
  show_status
}

# bd-0uzrq.24: replacing the installed binaries is a fleet mutation, so the
# rule lives in the tool and this door asks it. A crew pin, or a crew pane that
# unset AGENT_NAME, is refused; `--operator` is the deliberate escape. Fail
# CLOSED: no binary to answer, or a binary too old to know the verb, refuses.
require_fleet_authority() {
  [ "$OPERATOR" -eq 1 ] && return 0
  local fw
  fw="$(command -v flywheel 2>/dev/null || true)"
  if [ -z "$fw" ]; then
    die "install is captain-only and no flywheel binary is on PATH to prove the caller's identity; an operator runs it with --operator"
  fi
  "$fw" __guard-fleet --what "stack install" \
    || die "refused: replacing the installed binaries is captain-only (an operator passes --operator)"
}

# bd-events-plugin-pins-5h110: seats load the pinned plugin builds from the
# data home. This writes no binaries and needs no fleet authority, so it can be
# exercised against a temp XDG_DATA_HOME.
# bd-events-plugin-pins-5h110: a plugin install cannot reach a running server
# that already cached the old module. The notice never restarts it.
# shellcheck source=opencode-restart-notice.sh
. "$ROOT/scripts/opencode-restart-notice.sh"

do_plugins() {
  while [ $# -gt 0 ]; do
    case "$1" in
      --dry-run) DRY_RUN=1; shift ;;
      -h|--help) usage 0 ;;
      *) die "unknown plugins arg: $1" ;;
    esac
  done
  local root="${XDG_DATA_HOME:-$HOME/.local/share}"
  if [ "$DRY_RUN" -eq 1 ]; then
    printf 'dry-run: build pinned events plugins into %s\n' "$root"
    return 0
  fi
  if [ -n "${FLYWHEEL_PLUGIN_PREBUILT:-}" ]; then
    install_prebuilt_plugins "$FLYWHEEL_PLUGIN_PREBUILT" "$root"
  else
    build_plugin_pins "$root"
  fi
  # The data-home build never touches HOME (isolation); the live ~/.gemini
  # copy is synced here, on the install path only, then the full check —
  # including the live copy — verifies everything before install proceeds.
  sync_agy_to_home "$root"
  check_plugin_pins "$root"
  notice_shared_opencode_server
}

# bd-3u2og: the swarm-mode skills frontmatter calls this hook, so the stack
# ships it alongside the binaries. Byte-identical to the repo source; a
# hand-edited install is overwritten on the next install.
install_captain_guard() {
  local src="$FLYWHEEL_SOURCE/scripts/flywheel-captain-guard"
  local dst="${HOME}/.local/bin/flywheel-captain-guard"
  [ -f "$src" ] || die "no captain guard at $src (set FLYWHEEL_SOURCE)"
  if [ -f "$dst" ] && cmp -s "$src" "$dst"; then
    echo "captain guard up to date: $dst"
    return 0
  fi
  run mkdir -p "$(dirname "$dst")"
  run cp "$src" "$dst"
  run chmod 0755 "$dst"
  echo "installed captain guard: $dst"
}

do_install() {
  while [ $# -gt 0 ]; do
    case "$1" in
      --dry-run) DRY_RUN=1; shift ;;
      --no-codesign) NO_CODESIGN=1; shift ;;
      --no-restart) NO_RESTART=1; shift ;;
      --skip-toron) SKIP_TORON=1; shift ;;
      --operator) OPERATOR=1; shift ;;
      -h|--help) usage 0 ;;
      *) die "unknown install arg: $1" ;;
    esac
  done

  require_fleet_authority

  [ -f "$FLYWHEEL_SOURCE/Cargo.toml" ] || die "no Cargo.toml at $FLYWHEEL_SOURCE (set FLYWHEEL_SOURCE)"
  if [ "$SKIP_TORON" -eq 0 ]; then
    [ -n "$TORON_SOURCE_RESOLVED" ] || die "no toron source (set TORON_SOURCE)"
    [ -f "$TORON_SOURCE_RESOLVED/crates/toron-cli/Cargo.toml" ] || die "no toron crate at $TORON_SOURCE_RESOLVED/crates/toron-cli"
  fi

  cargo_command
  # Plugins first: build and verify them BEFORE any binary is replaced, so a
  # plugin failure leaves the live stack untouched (no half-installed state
  # with new binaries but no codesign and no daemon restart).
  # bd-events-plugin-pins-5h110: build and install the four reviewed events
  # plugin revs beside the other data-home plugins.
  do_plugins

  echo "installing flywheel from $FLYWHEEL_SOURCE"
  run "${CARGO_CMD_ARR[@]}" install --path "$FLYWHEEL_SOURCE" --force
  if [ "${INSTALL_LEGACY_DOORBELL:-0}" -eq 1 ] && [ -f "$FLYWHEEL_SOURCE/crates/doorbell-cli/Cargo.toml" ]; then
    echo "installing standalone doorbell from $FLYWHEEL_SOURCE/crates/doorbell-cli"
    run "${CARGO_CMD_ARR[@]}" install --path "$FLYWHEEL_SOURCE/crates/doorbell-cli" --force
  fi
  if [ "$SKIP_TORON" -eq 0 ]; then
    echo "installing toron from $TORON_SOURCE_RESOLVED/crates/toron-cli"
    run "${CARGO_CMD_ARR[@]}" install --path "$TORON_SOURCE_RESOLVED/crates/toron-cli" --force
  fi

  install_captain_guard

  rewrite_logrotate_plist

  if [ "$(uname -s)" = "Darwin" ] && [ "$NO_CODESIGN" -eq 0 ]; then
    while IFS= read -r bin; do
      if [ "$SKIP_TORON" -eq 1 ] && [ "${bin##*/}" = "toron" ]; then
        continue
      fi
      if [ -f "$bin" ]; then
        echo "codesigning $bin"
        run codesign --force --sign - "$bin"
      fi
    done < <(installed_bins)
  fi

  integration_args=(integration install --all)
  if [ "$OPERATOR" -eq 1 ]; then
    integration_args+=(--operator)
  fi
  run "$(bin_dir)/flywheel" "${integration_args[@]}" || echo "stack: integration install left stale parts (see above)" >&2

  if [ "$NO_RESTART" -eq 0 ]; then
    if [ "$(uname -s)" = "Darwin" ] && command -v launchctl >/dev/null 2>&1; then
      domain="gui/$(id -u)/com.doorbell.serve"
      if launchctl print "$domain" >/dev/null 2>&1; then
        echo "retiring standalone doorbell daemon ($domain)"
        launchctl bootout "$domain" 2>/dev/null || true
      fi
      for label in dev.flywheel.daemon dev.flywheel.cron; do
        restart_label "$label"
      done
      if [ "${FLYWHEEL_DOORBELL_OWNER:-1}" = "0" ]; then
        # Rollback: per-project supervisors are named dev.flywheel.doorbell.<project>.
        while IFS= read -r label; do
          restart_label "$label"
        done < <(launchctl list 2>/dev/null | awk '$3 ~ /^dev\.flywheel\.doorbell\./ {print $3}')
      else
        run "$(bin_dir)/flywheel" doorbell own --install || RESTART_FAILURES="$RESTART_FAILURES doorbell-owner"
      fi
      if [ "$SKIP_TORON" -eq 0 ]; then
        restart_label com.toron.serve
      fi
    else
      echo "no launchd restart on this host; restart the services when ready"
    fi
  fi

  if [ "$DRY_RUN" -eq 0 ] && [ "$NO_RESTART" -eq 0 ]; then
    # Keepalive needs a beat to bind and publish /health.
    sleep 2
    recover_stale_hosts
    recover_pre_binary_dispatchers
    sleep 1
    if [ -n "$RESTART_FAILURES" ]; then
      echo "restart failures (doctor will decide): $RESTART_FAILURES" >&2
    fi
    CHECK=1
    show_status
  fi
}

main() {
  if [ $# -eq 0 ]; then
    usage 2
  fi
  local cmd="$1"
  shift
  case "$cmd" in
    status) do_status "$@" ;;
    install) do_install "$@" ;;
    plugins) do_plugins "$@" ;;
    -h|--help|help) usage 0 ;;
    *) die "unknown command: $cmd" ;;
  esac
}

if [[ "${BASH_SOURCE[0]}" == "${0}" ]]; then
  main "$@"
fi