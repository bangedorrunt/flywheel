#!/usr/bin/env bash
# Gate 46: every live opencode seat must run the pinned model. A seat on the
# harness default burns free quota and fails later as a wake failure instead
# of the real cause, so the gate fails loud here with "model not applied".
#
# Usage: check-live-model.sh <flywheel-state-dir> <expected-model> <pin>...
#   <expected-model> is provider/model (FLYWHEEL_LIVE_MODEL); "harness-default"
#   (or empty) skips the check — nothing is pinned, nothing to verify.
# Reads each pin's recorded opencode session from the spawn registry and
# asks a private server on the same DB for the seat's first assistant
# turn model (`opencode api --standalone GET .../message`). The shared
# service's session record can report its current global model instead
# of the seat's (bd-6rjoh); the turn the seat actually ran cannot lie.
# With no assistant turn yet, the stored session record is the fallback.
# A fresh seat records its session a moment after spawn, so the check waits up
# to CHECK_LIVE_MODEL_WAIT_SECS (default 90) for it. A seat that still has no
# recorded session cannot report: that fails loud, since an unverifiable seat
# is indistinguishable from an unpinned one.
# Exit 0 when every named seat reports the pinned model, 1 otherwise.
set -euo pipefail

STATE_DIR="${1:?usage: check-live-model.sh <flywheel-state-dir> <expected-model> <pin>...}"
EXPECTED="${2:?usage: check-live-model.sh <flywheel-state-dir> <expected-model> <pin>...}"
shift 2
[ "$#" -gt 0 ] || { echo "check-live-model: no seats to check" >&2; exit 2; }

case "$EXPECTED" in
  "" | harness-default) echo "check-live-model: nothing pinned (got '$EXPECTED'); skipping" ; exit 0 ;;
  */*) ;;
  *) echo "check-live-model: expected model '$EXPECTED' is not provider/model" >&2; exit 2 ;;
esac
WANT_PROVIDER="${EXPECTED%%/*}"
WANT_MODEL="${EXPECTED#*/}"

WAIT_SECS="${CHECK_LIVE_MODEL_WAIT_SECS:-90}"

fail() { echo "model not applied: $*" >&2; exit 1; }

recorded_session() {
  STATE_DIR="$STATE_DIR" PIN="$1" python3 - <<'PY'
import glob, json, os
for path in sorted(glob.glob(os.path.join(os.environ["STATE_DIR"], "agents", "*.json"))):
    try:
        rows = json.load(open(path))
    except (OSError, ValueError):
        continue
    if not isinstance(rows, list):
        continue
    for row in rows:
        if row.get("mail_identity") == os.environ["PIN"] or row.get("name") == os.environ["PIN"]:
            print(row.get("harness_session") or "")
            raise SystemExit
PY
}

for pin in "$@"; do
  deadline=$(( $(date +%s) + WAIT_SECS ))
  session="$(recorded_session "$pin")"
  while [ -z "$session" ] && [ "$(date +%s)" -lt "$deadline" ]; do
    sleep 2
    session="$(recorded_session "$pin")"
  done
  [ -n "${session:-}" ] || fail "seat $pin has no recorded opencode session id; cannot verify model (bind one with: flywheel seat adopt $pin --pane <block> --session <id>)"
  msgs="$(opencode api --standalone GET "/api/session/$session/message?limit=20" 2>/dev/null)" \
    || fail "seat $pin: cannot read opencode session $session (is its server up?)"
  got="$(printf '%s' "$msgs" | python3 -c '
import json, sys
try:
    for m in json.load(sys.stdin).get("data", []):
        if m.get("type") == "assistant" and m.get("model"):
            print(m["model"].get("providerID", "") + "/" + m["model"].get("id", ""))
            raise SystemExit
except Exception:
    pass
print("/")
')"
  if [ "$got" = "/" ]; then
    doc="$(opencode api --standalone GET "/api/session/$session" 2>/dev/null)" \
      || fail "seat $pin: cannot read opencode session $session (is its server up?)"
    got="$(printf '%s' "$doc" | python3 -c '
import json, sys
try:
    m = json.load(sys.stdin).get("data", {}).get("model") or {}
    print(m.get("providerID", "") + "/" + m.get("id", ""))
except Exception:
    print("/")
')"
  fi
  if [ "$got" != "$WANT_PROVIDER/$WANT_MODEL" ]; then
    fail "seat $pin runs '${got:-unknown}', want '$EXPECTED' (pinned model unavailable or rate-limited, or not applied at spawn)"
  fi
  # bd-6rjoh follow-up: a rate-limited pinned model errors (429) instead
  # of falling back, so a matching model whose first turn errored is a
  # seat that cannot answer — refuse it by name.
  turn_error="$(printf '%s' "$msgs" | python3 -c '
import json, sys
try:
    for m in json.load(sys.stdin).get("data", []):
        if m.get("type") == "assistant":
            err = m.get("error") or {}
            print(str(err.get("status") or "") + " " + str(err.get("type") or "") + " " + str(m.get("finish") or ""))
            raise SystemExit
except Exception:
    pass
print("")
')"
  case "$turn_error" in
    *429*|*"free-limit"*|*"finish error"*) ;;
    *) turn_error="" ;;
  esac
  case "$turn_error" in
    *"error"*) fail "seat $pin: pinned model rate-limited (429) — first turn errored (${turn_error})" ;;
  esac
  echo "check-live-model: $pin runs $EXPECTED"
done
echo "check-live-model: all $# seat(s) run $EXPECTED"
