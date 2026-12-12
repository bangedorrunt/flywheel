#!/usr/bin/env bash
# bd-9idgs: verify-formal discovers work from model/cfg/trace files, so a new
# model needs no edit to the shared script. A mislabelled broken cfg must fail.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
TMP="$(mktemp -d "${TMPDIR:-/tmp}/formal-discovery.XXXXXX")"
trap 'rm -rf "$TMP"' EXIT
fail() { echo "FAIL: $*" >&2; exit 1; }
pass() { echo "PASS: $*"; }

MODELS="$TMP/models"
TRACES="$TMP/traces"
mkdir -p "$MODELS" "$TRACES"

cat >"$MODELS/Fixture.tla" <<'TLA'
---- MODULE Fixture ----
EXTENDS Naturals, TLC
CONSTANTS Bug
VARIABLE x
vars == <<x>>
Init == x = 0
Next == x' = 0
Bad == Bug = "off" /\ x' = 1
Spec == Init /\ [][Next \/ Bad]_vars
TypeOK == x = 0
====
TLA
printf 'SPECIFICATION Spec\nCONSTANT Bug = "none"\nINVARIANT TypeOK\n' >"$MODELS/Fixture.cfg"
printf '\\* expect: TypeOK\nSPECIFICATION Spec\nCONSTANT Bug = "off"\nINVARIANT TypeOK\n' >"$MODELS/Fixture.broken-off.cfg"
printf '{"x":0}\n{"action":"Next","x":0}\n' >"$TRACES/Fixture.recorded.jsonl"
printf '{"x":0}\n{"action":"Next","x":0}\n{"action":"Bad","x":1}\n' >"$TRACES/Fixture.doctored-extra.jsonl"

run() { FLYWHEEL_FORMAL_MODELS_DIR="$MODELS" FLYWHEEL_FORMAL_TRACES_DIR="$TRACES" \
  bash "$ROOT/scripts/verify-formal.sh" 2>&1; }

printf '\\* expect: NotAnInvariant\nSPECIFICATION Spec\nCONSTANT Bug = "off"\nINVARIANT TypeOK\n' \
  >"$MODELS/Fixture.broken-wrong.cfg"
set +e
bad="$(run)"; bad_rc=$?
set -e
[ "$bad_rc" -ne 0 ] || fail "a mislabelled broken cfg must make the script fail"
case "$bad" in
  *"Fixture.broken-wrong"*) ;;
  *) fail "a mislabelled broken cfg must be named: $bad" ;;
esac
pass "a broken cfg naming the wrong invariant fails and names the fixture"

rm "$MODELS/Fixture.broken-wrong.cfg"
set +e
good="$(run)"; good_rc=$?
set -e
[ "$good_rc" -eq 0 ] || fail "the discovery run must pass: $good"
printf '%s\n' "$good" | grep -q 'PASS  Fixture (Fixture)' || fail "positive model not discovered: $good"
printf '%s\n' "$good" | grep -q 'PASS  Fixture (Fixture.broken-off)' || fail "broken cfg not discovered: $good"
printf '%s\n' "$good" | grep -q 'PASS  conform Fixture.recorded.jsonl' || fail "recorded trace not discovered: $good"
printf '%s\n' "$good" | grep -q 'PASS  conform Fixture.doctored-extra.jsonl' || fail "doctored trace not discovered: $good"
pass "a new model, cfg and traces need no script edit"

# bd-82tyn.5: verify-spock discovers specs and traces from file names too.
SPOCK_SPEC="$TMP/spock-spec"
mkdir -p "$SPOCK_SPEC/fleet" "$SPOCK_SPEC/traces"
cat >"$SPOCK_SPEC/fleet/fixture.spock" <<'SPOCK'
type Bug =
    | NoBug
    | Bad

const BUG: Bug;

struct State {
    x: 0..=1,
}

impl State {
    action init() -> State {
        State { x: 0 }
    }

    action step_x(self) -> State {
        require self.x == 0;
        Self { ..self, x: 1 }
    }

    action jump(self) -> State {
        require BUG == Bad;
        require self.x == 0;
        Self { ..self, x: 1 }
    }

    action next(self) -> State {
        any { self.step_x(), self.jump() }
    }

    fn type_ok(self) -> Bool { self.x >= 0 }
}

model fixed {
    const BUG = NoBug;
    init = State::init;
    next = State::next;
    invariants = [State::type_ok];
    deadlock = false;
}
SPOCK
printf '{"state":{"x":0}}\n{"action":"step_x","state":{"x":1}}\n' \
  >"$SPOCK_SPEC/traces/Fixture.recorded.jsonl"
printf '{"state":{"x":0}}\n{"action":"jump","state":{"x":1}}\n' \
  >"$SPOCK_SPEC/traces/Fixture.jump.jsonl"

run_spock() { FLYWHEEL_SPOCK_SPEC_DIR="$SPOCK_SPEC" FLYWHEEL_SPOCK_TRACES_DIR="$SPOCK_SPEC/traces" \
  FLYWHEEL_SPOCK_SKIP_TEAR=1 bash "$ROOT/scripts/verify-spock.sh" 2>&1; }

set +e
sgood="$(run_spock)"; sgood_rc=$?
set -e
[ "$sgood_rc" -eq 0 ] || fail "the spock discovery run must pass: $sgood"
printf '%s\n' "$sgood" | grep -q 'PASS spock check' || fail "spock check not run: $sgood"
printf '%s\n' "$sgood" | grep -q 'PASS trace Fixture.recorded.jsonl (exit 0)' || fail "recorded spock trace not discovered: $sgood"
printf '%s\n' "$sgood" | grep -q 'PASS trace Fixture.jump.jsonl (exit 14)' || fail "negative spock trace not discovered: $sgood"
pass "a new spec and traces need no verify-spock edit"

printf '{"state":{"x":0}}\n{"action":"step_x","state":{"x":0}}\n' \
  >"$SPOCK_SPEC/traces/Fixture.recorded.jsonl"
set +e
sbad="$(run_spock)"; sbad_rc=$?
set -e
[ "$sbad_rc" -ne 0 ] || fail "a doctored recorded trace must make verify-spock fail"
case "$sbad" in
  *"Fixture.recorded.jsonl"*) ;;
  *) fail "the doctored trace must be named: $sbad" ;;
esac
pass "a doctored recorded trace fails and names the fixture"
echo "ok"
