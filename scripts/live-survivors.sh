#!/usr/bin/env bash
# Survivor check for live gates: lists every process, launchd/systemd unit and
# rex session that still names a throwaway marker after teardown.
#
# Usage: scripts/live-survivors.sh MARKER...
#   MARKER  a throwaway project name (e2e-live-five) or a temp workspace path.
#           A process survives when its command line or cwd contains MARKER; a
#           unit when its label does; a rex session when its label does.
# Exit: 0 nothing survives, 1 survivors listed on stdout (one per line),
#       2 usage error.
set -euo pipefail

[ $# -ge 1 ] || { echo "live-survivors: need at least one MARKER" >&2; exit 2; }
for marker in "$@"; do
    [ -n "$marker" ] || { echo "live-survivors: empty MARKER" >&2; exit 2; }
done

self_chain=" $$ "
pid=$$
while [ "$pid" -gt 1 ]; do
    pid="$(ps -o ppid= -p "$pid" 2>/dev/null | tr -d ' ')" || break
    [ -n "$pid" ] || break
    self_chain="$self_chain$pid "
done

found=0
note() { printf '%s\n' "$*"; found=1; }
mentions() { # text -> 0 when it contains any marker
    local marker
    for marker in "${MARKER_LIST[@]}"; do
        case "$1" in *"$marker"*) return 0 ;; esac
    done
    return 1
}
MARKER_LIST=("$@")

while read -r pid command; do
    [ -n "${pid:-}" ] || continue
    case "$self_chain" in *" $pid "*) continue ;; esac
    case "$command" in *live-survivors.sh*) continue ;; esac
    if mentions "$command"; then
        note "process $pid: $command"
    fi
done < <(ps -axww -o pid= -o command=)

if command -v lsof >/dev/null 2>&1; then
    cwd_pid=""
    while IFS= read -r line; do
        case "$line" in
            p*) cwd_pid="${line#p}" ;;
            n*)
                case "$self_chain" in *" $cwd_pid "*) continue ;; esac
                if mentions "${line#n}"; then
                    note "process $cwd_pid: cwd ${line#n}"
                fi
                ;;
        esac
    done < <(lsof -a -d cwd -Fpn 2>/dev/null || true)
fi

# A test sandbox marks its deny shims: FLYWHEEL_LAUNCHCTL=off skips the unit
# probe, and a path names the fake a witness wants read. Never the deny shim.
if [ "${FLYWHEEL_LAUNCHCTL:-}" != off ]; then
    if [ -n "${FLYWHEEL_LAUNCHCTL:-}" ]; then
        while IFS= read -r line; do
            if mentions "$line"; then note "launchd: $line"; fi
        done < <("$FLYWHEEL_LAUNCHCTL" list 2>/dev/null || true)
    elif command -v launchctl >/dev/null 2>&1; then
        while IFS= read -r line; do
            if mentions "$line"; then note "launchd: $line"; fi
        done < <(launchctl list 2>/dev/null || true)
    elif command -v systemctl >/dev/null 2>&1; then
        while IFS= read -r line; do
            if mentions "$line"; then note "systemd: $line"; fi
        done < <(systemctl --user list-units --all --no-legend 2>/dev/null || true)
    fi
fi

# `rex ls` would reach the host server from a sandbox.
if [ "${FLYWHEEL_TEST_SANDBOX:-}" != 1 ] && command -v rex >/dev/null 2>&1; then
    while IFS= read -r line; do
        if mentions "$line"; then note "rex session: $line"; fi
    done < <(rex ls 2>/dev/null || true)
fi

[ "$found" -eq 0 ]
