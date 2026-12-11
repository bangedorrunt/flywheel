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
if [ "$1" = "api" ] && [ "$2" = "GET" ]; then
  case "$3" in
    *ses-pinned*) printf '{"data":{"model":{"id":"muse-spark-1.3-contributor","providerID":"opencode-go"}}}' ;;
    *ses-free*) printf '{"data":{"model":{"id":"ember-1","providerID":"opencode"}}}' ;;
    *) echo "unknown session: $3" >&2; exit 1 ;;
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
  {"pane_id": "block:3", "name": "flywheel-e2e-oc3", "mail_identity": "NoSessionCrew", "harness": "opencode"}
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

# 5. The driver wires the knob into spawn and runs the gate before scenarios.
grep -q -- '--model "$FLYWHEEL_LIVE_MODEL"' "$ROOT/scripts/e2e-live-five.sh" \
  || fail "the live spawn must pass the gate model, not a hardcoded default"
grep -q -- '--model harness-default' "$ROOT/scripts/e2e-live-five.sh" \
  && fail "a hardcoded harness-default spawn remains in the driver"
grep -q "check-live-model.sh" "$ROOT/scripts/e2e-live-five.sh" \
  || fail "the driver never runs the model gate"
pass "the driver spawns the gate model and checks it before the scenarios"
echo "ok: test-check-live-model"
