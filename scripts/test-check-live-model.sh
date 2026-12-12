#!/usr/bin/env bash
# Gate 46: the live-seat model gate. Hermetic: a fake opencode on PATH, a
# temp state dir with a fixture spawn registry, no daemon, no network.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
TMP="$(mktemp -d "${TMPDIR:-/tmp}/check-live-model.XXXXXX")"
trap 'rm -rf "$TMP"' EXIT

fail() { echo "FAIL: $*" >&2; exit 1; }
pass() { echo "PASS: $*"; }

mkdir -p "$TMP/bin" "$TMP/state/flywheel/agents" "$TMP/proj"
cat >"$TMP/bin/opencode" <<'SH'
#!/bin/sh
# Fake `opencode api GET /api/session/<id>`: model per session id.
# bd-6rjoh case 6: ses-turnonly's session record reports the shared
# service's current global model, while its first assistant turn ran
# the pinned model — the check must read the turn, not the record.
if [ "$1" = "api" ]; then
  case "$*" in
    *message*)
      case "$*" in
        *ses-turnonly*) printf '{"data":[{"type":"assistant","model":{"id":"muse-spark-1.3-contributor","providerID":"opencode-go"}}]}' ;;
        *ses-ratelimited*) printf '{"data":[{"type":"assistant","model":{"id":"muse-spark-1.3-contributor","providerID":"opencode-go"},"finish":"error","error":{"type":"provider.free-limit","status":429}}]}' ;;
        *ses-pinned*) printf '{"data":[{"type":"assistant","model":{"id":"muse-spark-1.3-contributor","providerID":"opencode-go"}}]}' ;;
        *ses-free*) printf '{"data":[{"type":"assistant","model":{"id":"ember-1","providerID":"opencode"}}]}' ;;
        *) echo "unknown session: $*" >&2; exit 1 ;;
      esac
      exit 0 ;;
    *ses-turnonly*) printf '{"data":{"model":{"id":"other-global-model","providerID":"opencode-go"}}}' ;;
    *ses-pinned*) printf '{"data":{"model":{"id":"muse-spark-1.3-contributor","providerID":"opencode-go"}}}' ;;
    *ses-free*) printf '{"data":{"model":{"id":"ember-1","providerID":"opencode"}}}' ;;
    *) echo "unknown session: $*" >&2; exit 1 ;;
  esac
  exit 0
fi
echo "unexpected opencode call: $*" >&2
exit 1
SH
chmod +x "$TMP/bin/opencode"
export PATH="$TMP/bin:/usr/bin:/bin"

cat >"$TMP/state/flywheel/agents/e2e.json" <<'JSON'
[
  {"pane_id": "block:1", "name": "flywheel-e2e-oc", "mail_identity": "PinnedCrew", "harness": "opencode", "harness_session": "ses-pinned"},
  {"pane_id": "block:2", "name": "flywheel-e2e-oc2", "mail_identity": "FreeCrew", "harness": "opencode", "harness_session": "ses-free"},
  {"pane_id": "block:3", "name": "flywheel-e2e-oc3", "mail_identity": "NoSessionCrew", "harness": "opencode"},
  {"pane_id": "block:5", "name": "flywheel-e2e-oc5", "mail_identity": "TurnOnlyCrew", "harness": "opencode", "harness_session": "ses-turnonly"},
  {"pane_id": "block:6", "name": "flywheel-e2e-oc6", "mail_identity": "RateLimitedCrew", "harness": "opencode", "harness_session": "ses-ratelimited"}
]
JSON

CHECK="$ROOT/scripts/check-live-model.sh"

# 1. Nothing pinned: the check is a no-op, not a failure.
out="$("$CHECK" "$TMP/state/flywheel" harness-default PinnedCrew 2>&1)" \
  || fail "harness-default must skip: $out"
echo "$out" | grep -q "nothing pinned" || fail "skip must say so: $out"
pass "harness-default skips the check"

# 2. Pinned and matching: green.
out="$(FLYWHEEL_LIVE_MODEL=opencode-go/muse-spark-1.3-contributor "$CHECK" "$TMP/state/flywheel" 'opencode-go/muse-spark-1.3-contributor' PinnedCrew 2>&1)" \
  || fail "a pinned seat must pass: $out"
echo "$out" | grep -q "PinnedCrew runs opencode-go/muse-spark-1.3-contributor" \
  || fail "the pass names the seat and model: $out"
pass "a pinned seat on the pinned model passes"

# 3. Pinned but the seat runs free: loud "model not applied".
if out="$("$CHECK" "$TMP/state/flywheel" 'opencode-go/muse-spark-1.3-contributor' FreeCrew 2>&1)"; then
  fail "a free-model seat must fail"
fi
echo "$out" | grep -q "model not applied" || fail "the failure must name the cause: $out"
echo "$out" | grep -q "rate-limited" || fail "the failure must name the likely cause: $out"
echo "$out" | grep -q "FreeCrew" || fail "the failure must name the seat: $out"
pass "a free-model seat fails loud with the cause"

# 4. No recorded session: loud, with the adopt command.
if out="$(CHECK_LIVE_MODEL_WAIT_SECS=1 "$CHECK" "$TMP/state/flywheel" 'opencode-go/muse-spark-1.3-contributor' NoSessionCrew 2>&1)"; then
  fail "a seat with no session must fail"
fi
echo "$out" | grep -q "flywheel seat adopt NoSessionCrew" \
  || fail "the failure must give the exact adopt command: $out"
pass "a session-less seat fails loud with the adopt command"

# 4b. A fresh seat records its session a moment after spawn: the check waits
# for it instead of failing on the race.
cat >"$TMP/state/flywheel/agents/late.json" <<'JSON'
[{"pane_id": "block:4", "name": "flywheel-e2e-oc4", "mail_identity": "LateCrew", "harness": "opencode"}]
JSON
( sleep 2
  printf '%s\n' '[{"pane_id": "block:4", "name": "flywheel-e2e-oc4", "mail_identity": "LateCrew", "harness": "opencode", "harness_session": "ses-pinned"}]' \
    >"$TMP/state/flywheel/agents/late.json.tmp"
  mv "$TMP/state/flywheel/agents/late.json.tmp" "$TMP/state/flywheel/agents/late.json" ) &
writer=$!
out="$(CHECK_LIVE_MODEL_WAIT_SECS=20 "$CHECK" "$TMP/state/flywheel" 'opencode-go/muse-spark-1.3-contributor' LateCrew 2>&1)" \
  || { wait "$writer" || true; fail "a seat that records its session late must pass once it does: $out"; }
wait "$writer" || true
echo "$out" | grep -q "LateCrew runs opencode-go/muse-spark-1.3-contributor" \
  || fail "the late seat's pass names the seat and model: $out"
pass "the check waits for a session recorded after spawn"

# 6. bd-6rjoh: the session record can report the shared service's global
# model while the seat's own turn ran the pinned one — the check must
# read the turn (first assistant message), not the session record.
out="$(CHECK_LIVE_MODEL_WAIT_SECS=5 "$CHECK" "$TMP/state/flywheel" 'opencode-go/muse-spark-1.3-contributor' TurnOnlyCrew 2>&1)" \
  || fail "a seat whose turn ran the pinned model must pass even when its session record reports another: $out"
echo "$out" | grep -q "TurnOnlyCrew runs opencode-go/muse-spark-1.3-contributor" \
  || fail "the turn-model pass names the seat and model: $out"
pass "the check reads the seat's turn model, not the shared session record"

# 7. bd-6rjoh follow-up: a rate-limited pinned model errors (429) rather
# than falling back, so a seat that cannot answer must refuse by name.
if out="$(CHECK_LIVE_MODEL_WAIT_SECS=5 "$CHECK" "$TMP/state/flywheel" 'opencode-go/muse-spark-1.3-contributor' RateLimitedCrew 2>&1)"; then
  fail "a rate-limited seat must fail even when its turn model matches"
fi
echo "$out" | grep -q "pinned model rate-limited (429)" \
  || fail "the refusal must name the rate limit: $out"
pass "a rate-limited seat refuses naming the 429"

# 5. The driver wires the knob into spawn and runs the gate before scenarios.
grep -q -- '--model "$FLYWHEEL_LIVE_MODEL"' "$ROOT/scripts/e2e-live-five.sh" \
  || fail "the live spawn must pass the gate model, not a hardcoded default"
grep -q -- '--model harness-default' "$ROOT/scripts/e2e-live-five.sh" \
  && fail "a hardcoded harness-default spawn remains in the driver"
grep -q "check-live-model.sh" "$ROOT/scripts/e2e-live-five.sh" \
  || fail "the driver never runs the model gate"
pass "the driver spawns the gate model and checks it before the scenarios"
echo "ok: test-check-live-model"
