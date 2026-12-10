#!/usr/bin/env bash
# One id and one private temp root per guarded run (bd-flp02).
#
# A run mints FLYWHEEL_RUN_ID, points TMPDIR at its own root, and at the end
# lists anything still naming the id. The check never kills: it reports.
#
# Sourced by scripts/fence.sh, scripts/e2e-live.sh and
# scripts/e2e-live-five.sh; scripts/test-run-guard.sh proves it fails.

RUN_GUARD_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"

run_guard_id() {
    if [ -z "${FLYWHEEL_RUN_ID:-}" ]; then
        if command -v uuidgen >/dev/null 2>&1; then
            FLYWHEEL_RUN_ID="$(uuidgen | tr 'A-Z' 'a-z')"
        elif command -v python3 >/dev/null 2>&1; then
            FLYWHEEL_RUN_ID="$(python3 -c 'import uuid; print(uuid.uuid4())')"
        elif [ -r /proc/sys/kernel/random/uuid ]; then
            FLYWHEEL_RUN_ID="$(tr 'A-Z' 'a-z' </proc/sys/kernel/random/uuid)"
        else
            echo "run-guard: cannot mint a run id (no uuidgen, python3 or /proc uuid)" >&2
            return 1
        fi
    fi
    case "$FLYWHEEL_RUN_ID" in
        "" | *[!A-Za-z0-9._-]*)
            echo "run-guard: FLYWHEEL_RUN_ID must be non-empty [A-Za-z0-9._-], got '$FLYWHEEL_RUN_ID'" >&2
            return 1
            ;;
    esac
    FLYWHEEL_RUN_ROOT="${FLYWHEEL_RUN_ROOT:-${TMPDIR:-/tmp}/fw-run-$FLYWHEEL_RUN_ID}"
    export FLYWHEEL_RUN_ID FLYWHEEL_RUN_ROOT
}

run_guard_init() {
    run_guard_id || return 1
    mkdir -p "$FLYWHEEL_RUN_ROOT" || {
        echo "run-guard: cannot create $FLYWHEEL_RUN_ROOT" >&2
        return 1
    }
    export TMPDIR="$FLYWHEEL_RUN_ROOT"
}

# Print anything still naming the run id. Return 1 when the list is non-empty.
run_guard_check() {
    [ -n "${FLYWHEEL_RUN_ID:-}" ] || {
        echo "run-guard: no FLYWHEEL_RUN_ID to check" >&2
        return 2
    }
    local found=0 line
    while IFS= read -r line; do
        [ -n "$line" ] || continue
        printf '%s\n' "$line"
        found=1
    done < <(bash "$RUN_GUARD_ROOT/scripts/live-survivors.sh" "$FLYWHEEL_RUN_ID" 2>&1 || true)
    if [ -d "${FLYWHEEL_RUN_ROOT:-}" ]; then
        while IFS= read -r line; do
            [ -n "$line" ] || continue
            printf 'run dir: %s\n' "$line"
            found=1
        done < <(find "$FLYWHEEL_RUN_ROOT" -mindepth 1 -maxdepth 1 2>/dev/null)
        local parent
        parent="$(dirname "$FLYWHEEL_RUN_ROOT")"
        while IFS= read -r line; do
            [ "$line" = "$FLYWHEEL_RUN_ROOT" ] && continue
            printf 'run dir: %s\n' "$line"
            found=1
        done < <(find "$parent" -mindepth 1 -maxdepth 1 -name "*$FLYWHEEL_RUN_ID*" 2>/dev/null)
    fi
    [ "$found" -eq 0 ]
}
