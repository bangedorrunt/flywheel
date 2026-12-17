#!/usr/bin/env bash
# Proves scripts/live-survivors.sh can fail: clean marker passes, a live
# process naming the marker fails, a fake launchd/rex listing fails.
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
SURV="$ROOT/scripts/live-survivors.sh"
TMP="$(mktemp -d "${TMPDIR:-/tmp}/live-survivors-test.XXXXXX")"
sleeper=""
cleanup() {
    if [ -n "$sleeper" ]; then kill "$sleeper" 2>/dev/null || true; fi
    rm -rf "$TMP"
}
trap cleanup EXIT

fail() { echo "FAIL: $*" >&2; exit 1; }
marker="e2e-survivor-test-$$-$RANDOM"

out="$(bash "$SURV" "$marker" 2>&1)" || fail "clean marker reported survivors: $out"

perl -e 'sleep 300' "$marker" &
sleeper=$!
if out="$(bash "$SURV" "$marker" 2>&1)"; then fail "live process not reported"; fi
case "$out" in *"process $sleeper"*) ;; *) fail "survivor line lacks pid $sleeper: $out" ;; esac
kill "$sleeper"; wait "$sleeper" 2>/dev/null || true; sleeper=""
out="$(bash "$SURV" "$marker" 2>&1)" || fail "reported a process after it died: $out"

mkdir -p "$TMP/bin" "$TMP/$marker"
printf '#!/usr/bin/env bash\nprintf "123\t0\tdev.flywheel.doorbell.%s\\n" "%s"\n' "$marker" "$marker" >"$TMP/bin/launchctl"
printf '#!/usr/bin/env bash\nprintf "LABEL ID\\nflywheel-%s-1 abc\\n" "%s"\n' "$marker" "$marker" >"$TMP/bin/rex"
chmod +x "$TMP/bin/launchctl" "$TMP/bin/rex"
# Both fakes are named outright, so a sandboxed caller (deny shims, no rex)
# still reaches them and nothing else.
if out="$(PATH="$TMP/bin:$PATH" FLYWHEEL_LAUNCHCTL="$TMP/bin/launchctl" FLYWHEEL_TEST_SANDBOX= \
    bash "$SURV" "$marker" 2>&1)"; then fail "fake unit and session not reported"; fi
case "$out" in *"launchd:"*) ;; *) fail "no launchd line: $out" ;; esac
case "$out" in *"rex session:"*) ;; *) fail "no rex session line: $out" ;; esac

real_dir="$(cd "$TMP/$marker" && pwd -P)"
(cd "$real_dir" && exec sleep 300) &
sleeper=$!
sleep 1
if command -v lsof >/dev/null 2>&1; then
    if out="$(bash "$SURV" "$real_dir" 2>&1)"; then fail "process with marker cwd not reported"; fi
    case "$out" in *"cwd"*) ;; *) fail "no cwd line: $out" ;; esac
fi
echo "ok"
