#!/usr/bin/env bash
# Spock protocol models, recorded traces and tear model tests (bd-82tyn.5).
#
#   bash scripts/verify-spock.sh
#
# Checks, one PASS/FAIL line each, non-zero exit on any mismatch:
#   1. spock check spec/ --quiet (every model, fixed and bug fixtures)
#   2. every spec/traces/*.jsonl against its spec's fixed model:
#      Model.x.jsonl -> spec/*/<snake_case model>.spock; recorded traces
#      must exit 0, every other trace must exit 14
#   3. tear: doorbell-tear host build, seeds 7 and 11 at --runs 2000 must
#      pass, --plant-bug must fail
#   4. tear: ../mcp-events store.tear.ts at --runs 300 must pass,
#      --plant-bug must fail (npm ci first when node_modules is absent,
#      as in a clean-proof export)
#   5. spock check spec/ in ../mcp-events
#
# Overrides: FLYWHEEL_SPOCK (binary), FLYWHEEL_TEAR (binary),
# FLYWHEEL_SPOCK_SPEC_DIR, FLYWHEEL_SPOCK_TRACES_DIR,
# FLYWHEEL_SPOCK_SKIP_TEAR=1 (steps 1-2 only, for discovery fixtures).
set -uo pipefail
cd "$(dirname "$0")/.."
ROOT="$PWD"

SPEC_DIR="${FLYWHEEL_SPOCK_SPEC_DIR:-$ROOT/spec}"
TRACES="${FLYWHEEL_SPOCK_TRACES_DIR:-$SPEC_DIR/traces}"
SPOCK="${FLYWHEEL_SPOCK:-$(command -v spock || true)}"
TEAR="${FLYWHEEL_TEAR:-$(command -v tear || true)}"
MCP_EVENTS="${FLYWHEEL_MCP_EVENTS_DIR:-$ROOT/../mcp-events}"

failures=0
pass() { echo "PASS $*"; }
bad() {
  echo "FAIL $*"
  failures=$((failures + 1))
}
last_line() { tail -1 "$1" 2>/dev/null | tr '\n' ' '; }

[ -n "$SPOCK" ] && [ -x "$SPOCK" ] ||
  { echo "FAIL spock binary not found (install spock or set FLYWHEEL_SPOCK)"; exit 1; }

WORK="$(mktemp -d "${TMPDIR:-/tmp}/verify-spock.XXXXXX")"
trap 'rm -rf "$WORK"' EXIT

# 1. Every spock model in spec/ (fixed models hold, bug fixtures fail on
# their pinned invariant).
if "$SPOCK" check "$SPEC_DIR" --quiet >"$WORK/check.log" 2>&1; then
  pass "spock check $(basename "$SPEC_DIR")/ --quiet: $(tail -1 "$WORK/check.log")"
else
  bad "spock check: $(last_line "$WORK/check.log")"
fi

# 2. Recorded traces confirm at exit 0; every other trace must not
# conform (exit 14).
snake() {
  printf '%s' "$1" |
    sed -E 's/([a-z0-9])([A-Z])/\1_\2/g; s/([A-Z]+)([A-Z][a-z])/\1_\2/g' |
    tr '[:upper:]' '[:lower:]'
}
trace_count=0
for trace in "$TRACES"/*.jsonl; do
  [ -e "$trace" ] || continue
  trace_count=$((trace_count + 1))
  base="$(basename "$trace")"
  model="${base%%.*}"
  snake_name="$(snake "$model")"
  spec="$(ls "$SPEC_DIR"/*/"$snake_name.spock" 2>/dev/null | head -1)"
  if [ -z "$spec" ]; then
    bad "trace $base: no spec for model $model ($snake_name.spock)"
    continue
  fi
  "$SPOCK" trace "$spec" "$trace" --model fixed >"$WORK/trace.log" 2>&1
  rc=$?
  case "$base" in
    *.recorded.jsonl) want=0 ;;
    *) want=14 ;;
  esac
  if [ "$rc" = "$want" ]; then
    pass "trace $base (exit $rc)"
  else
    bad "trace $base: exit $rc, want $want: $(last_line "$WORK/trace.log")"
  fi
done
[ "$trace_count" -gt 0 ] || bad "no traces found in $TRACES"

# 3+4. Tear model tests against the real code.
if [ -z "${FLYWHEEL_SPOCK_SKIP_TEAR:-}" ]; then
  if [ -z "$TEAR" ]; then
    bad "tear binary not found (set FLYWHEEL_TEAR)"
  else
    HOST="${CARGO_TARGET_DIR:-$ROOT/target}/debug/doorbell-tear"
    if mbx +nightly-aarch64-apple-darwin build -p doorbell-tear >"$WORK/build.log" 2>&1 && [ -x "$HOST" ]; then
      pass "tear build doorbell-tear"
      for seed in 7 11; do
        if "$TEAR" test --host "$HOST" --runs 2000 --seed "$seed" >"$WORK/tear.log" 2>&1; then
          pass "tear doorbell-tear seed $seed --runs 2000"
        else
          bad "tear doorbell-tear seed $seed must pass: $(last_line "$WORK/tear.log")"
        fi
      done
      if "$TEAR" test --host "$HOST" --runs 2000 --seed 7 --plant-bug >"$WORK/tear-bug.log" 2>&1; then
        bad "tear doorbell-tear --plant-bug must fail"
      else
        pass "tear doorbell-tear --plant-bug rejected"
      fi
    else
      bad "tear build doorbell-tear: $(last_line "$WORK/build.log")"
    fi

    # Three distinct failures (proof #33): dir missing / tear test
    # missing at this rev / tear run failed — never one line for all.
    if [ ! -d "$MCP_EVENTS" ]; then
      bad "tear mcp-events: sibling dir missing at $MCP_EVENTS"
    elif [ ! -f "$MCP_EVENTS/packages/core/test/tear/store.tear.ts" ]; then
      bad "tear mcp-events: tear test missing at this rev ($MCP_EVENTS/packages/core/test/tear/store.tear.ts)"
    else
      if "$SPOCK" check "$MCP_EVENTS/spec" --quiet >"$WORK/mcp-spock.log" 2>&1; then
        pass "spock check mcp-events spec/: $(tail -1 "$WORK/mcp-spock.log")"
      else
        bad "spock check mcp-events spec/: $(last_line "$WORK/mcp-spock.log")"
      fi
      if [ ! -d "$MCP_EVENTS/node_modules" ]; then
        if (cd "$MCP_EVENTS" && npm ci --no-audit --no-fund) >"$WORK/mcp-npm.log" 2>&1; then
          pass "tear mcp-events: npm ci (node_modules was absent)"
        else
          bad "tear mcp-events: npm ci failed: $(last_line "$WORK/mcp-npm.log")"
        fi
      fi
      if (cd "$MCP_EVENTS" && npx tear test packages/core/test/tear/store.tear.ts --runs 300) >"$WORK/mcp-tear.log" 2>&1; then
        pass "tear mcp-events store.tear.ts --runs 300"
      else
        bad "tear mcp-events store.tear.ts run failed: $(last_line "$WORK/mcp-tear.log")"
      fi
      if (cd "$MCP_EVENTS" && npx tear test packages/core/test/tear/store.tear.ts --runs 300 --plant-bug) >"$WORK/mcp-tear-bug.log" 2>&1; then
        bad "tear mcp-events store.tear.ts --plant-bug must fail"
      else
        pass "tear mcp-events store.tear.ts --plant-bug rejected"
      fi
    fi
  fi
fi

if [ "$failures" -gt 0 ]; then
  echo "verify-spock: $failures check(s) failed"
  exit 1
fi
echo "verify-spock: all checks passed"
