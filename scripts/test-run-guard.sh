#!/usr/bin/env bash
# bd-flp02: the run guard must fail on a leftover that names the run id and
# pass on a clean run. Fixtures only: a sleeper whose argv carries the id, and
# a file left in the private run root.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
TMP="$(mktemp -d "${TMPDIR:-/tmp}/run-guard-test.XXXXXX")"
sleeper=""
cleanup() {
    [ -z "$sleeper" ] || kill "$sleeper" 2>/dev/null || true
    rm -rf "$TMP"
}
trap cleanup EXIT

fail() { echo "FAIL: $*" >&2; exit 1; }
pass() { echo "PASS: $*"; }

# shellcheck source=run-guard-lib.sh
. "$ROOT/scripts/run-guard-lib.sh"

export FLYWHEEL_RUN_ID="run-guard-test-$$-$RANDOM"
export FLYWHEEL_RUN_ROOT="$TMP/run-$FLYWHEEL_RUN_ID"
run_guard_init || fail "run_guard_init failed"
[ "$TMPDIR" = "$FLYWHEEL_RUN_ROOT" ] || fail "TMPDIR must point at the run root, got $TMPDIR"
out="$(run_guard_check)" || fail "a clean run was reported dirty: $out"
[ -z "$out" ] || fail "a clean run printed survivors: $out"
pass "a clean run passes"

perl -e 'sleep 300' "$FLYWHEEL_RUN_ID" &
sleeper=$!
sleep 0.1
if out="$(run_guard_check)"; then fail "a leftover process was not reported"; fi
case "$out" in *"process $sleeper:"*"$FLYWHEEL_RUN_ID"*) ;; *) fail "survivor line lacks the pid or id: $out" ;; esac
pass "a leftover process naming the id fails the check"

kill "$sleeper" 2>/dev/null || true
wait "$sleeper" 2>/dev/null || true
sleeper=""
out="$(run_guard_check)" || fail "reported a process after it died: $out"

printf 'leftover\n' >"$FLYWHEEL_RUN_ROOT/$FLYWHEEL_RUN_ID.tmp"
if out="$(run_guard_check)"; then fail "a leftover file in the run root was not reported"; fi
case "$out" in *"run dir: $FLYWHEEL_RUN_ROOT/$FLYWHEEL_RUN_ID.tmp"*) ;; *) fail "dir line lacks the file: $out" ;; esac
pass "a leftover file in the run root fails the check"

rm -f "$FLYWHEEL_RUN_ROOT/$FLYWHEEL_RUN_ID.tmp"
out="$(run_guard_check)" || fail "reported the run root after cleanup: $out"
pass "the check returns clean after cleanup"

if FLYWHEEL_RUN_ID='bad id' bash -c '. "$1/scripts/run-guard-lib.sh"; run_guard_id' _ "$ROOT" >/dev/null 2>&1; then
    fail "an id with a space must be refused"
fi
pass "a malformed run id is refused"