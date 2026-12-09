#!/usr/bin/env bash
# bd-0jaqn: the changed-file step must emit cargo-valid invocations: libtest
# flags after `--`, full module paths under --bin, --test <x> for top-level
# tests/<x>.rs, silent skips for helpers and unknown shapes, and a loud
# failure when a step runs zero tests. Hermetic: no cargo, no daemon.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
TMP="$(mktemp -d "${TMPDIR:-/tmp}/clean-proof-changed.XXXXXX")"
trap 'rm -rf "$TMP"' EXIT

fail() { echo "FAIL: $*" >&2; exit 1; }
pass() { echo "PASS: $*"; }

# shellcheck source=/dev/null
. "$ROOT/scripts/proof-lib.sh"

# --- changed_test_target: bin vs test vs skip ---
[ "$(changed_test_target src/x.rs)" = "__BIN__" ] \
  || fail "src/x.rs must select __BIN__"
[ "$(changed_test_target src/deep/mod.rs)" = "__BIN__" \
  ] || fail "nested src files must select __BIN__"
[ "$(changed_test_target tests/proof_steps.rs)" = "__TEST__:proof_steps" ] \
  || fail "tests/<x>.rs must select __TEST__:<x>"
changed_test_target tests/helpers/x.rs >/dev/null 2>&1 \
  && fail "tests/helpers files must skip" || true
changed_test_target tests/x/helper.rs >/dev/null 2>&1 \
  && fail "nested tests files must skip" || true
changed_test_target benches/x.rs >/dev/null 2>&1 \
  && fail "benches must skip" || true
changed_test_target docs/x.rs >/dev/null 2>&1 \
  && fail "non-rust-tree paths must skip" || true
pass "changed_test_target selects bin/test targets and skips the rest"

# --- changed_test_fns: #[test] and #[tokio::test] only ---
mkdir -p "$TMP/fns"
cat >"$TMP/fns/a.rs" <<'RS'
#[test]
fn alpha_test() {}
#[tokio::test]
async fn beta_test() {}
fn helper() {}
RS
FNS="$(changed_test_fns "$TMP/fns/a.rs")"
printf '%s\n' "$FNS" | grep -qx 'alpha_test' || fail "#[test] fn must be selected"
printf '%s\n' "$FNS" | grep -qx 'beta_test' || fail "#[tokio::test] fn must be selected"
printf '%s\n' "$FNS" | grep -qx 'helper' \
  && fail "plain fns must not be selected" || true
pass "changed_test_fns extracts test fns only"

# --- changed_test_full_paths: exact or ::-suffixed, never partial ---
LIST=$'crate::m::alpha_test: test\ncrate::other::beta_test: test\nbare_one: test'
[ "$(changed_test_full_paths "$LIST" alpha_test)" = "crate::m::alpha_test" ] \
  || fail "a module path ending in ::<bare> must resolve"
[ "$(changed_test_full_paths "$LIST" bare_one)" = "bare_one" ] \
  || fail "a bare list entry must match exactly"
[ -z "$(changed_test_full_paths "$LIST" no_such)" ] \
  || fail "no match must print nothing"
[ -z "$(changed_test_full_paths "$LIST" beta)" ] \
  || fail "a partial name must not match beta_test"
[ -z "$(changed_test_full_paths "$LIST" "")" ] \
  || fail "an empty name must match nothing"
pass "changed_test_full_paths resolves full paths without partial matches"

# --- changed_test_log_ran: zero tests fail loudly ---
printf 'running 0 tests\ntest result: ok. 0 passed; 0 failed\n' >"$TMP/zero.log"
printf 'running 3 tests\ntest result: ok. 3 passed; 0 failed\n' >"$TMP/some.log"
changed_test_log_ran "$TMP/some.log" || fail "a log with tests must pass"
changed_test_log_ran "$TMP/zero.log" >/dev/null 2>&1 \
  && fail "a zero-test log must fail loudly" || true
pass "changed_test_log_ran fails loudly on zero tests"

# --- run_changed_file_tests end to end (stubbed cargo) ---
python3 - "$ROOT/scripts/clean-proof.sh" "$TMP/fn.sh" <<'PY'
import sys
src = open(sys.argv[1], encoding="utf-8").read()
start = src.index("\nrun_changed_file_tests() {") + 1
end = src.index("\n}\n", start) + 3
open(sys.argv[2], "w", encoding="utf-8").write(src[start:end])
PY
# shellcheck source=/dev/null
. "$TMP/fn.sh"

mkdir -p "$TMP/flywheel/src" "$TMP/flywheel/tests/helpers"
cat >"$TMP/flywheel/src/m.rs" <<'RS'
#[test]
fn alpha_test() {}
RS
cat >"$TMP/flywheel/tests/foo.rs" <<'RS'
#[test]
fn foo_integration() {}
RS
cat >"$TMP/flywheel/tests/helpers/help.rs" <<'RS'
#[test]
fn help_test() {}
RS
cat >"$TMP/flywheel/src/plain.rs" <<'RS'
fn no_tests_here() {}
RS

RAN="$TMP/ran.log"
ARGS="$TMP/args.log"
MBX=(echo)
BIN_LIST=$'crate::m::alpha_test: test'
ONE_LIST=$'foo_integration: test'
changed_test_bin_list() { printf '%s\n' "$BIN_LIST"; }
changed_test_one_list() { printf '%s\n' "$ONE_LIST"; }
run_step() {
  local name="$1"
  shift
  printf '%s\n' "$name" >>"$RAN"
  printf '%s\n' "$*" >>"$ARGS"
  printf 'running 1 test\ntest result: ok. 1 passed; 0 failed\n' >"$TMP/$name.log"
}
: >"$RAN"
: >"$ARGS"
CHANGED_RS=$'src/m.rs\ntests/foo.rs\ntests/helpers/help.rs\nsrc/plain.rs\nbenches/b.rs\n'
run_changed_file_tests || fail "mixed shapes must run without failing"
grep -qx 'changed-alpha_test' "$RAN" || fail "the src test must run"
grep -qx 'changed-foo_integration' "$RAN" || fail "the tests/ test must run"
[ "$(grep -c . "$RAN")" = "2" ] || fail "helpers and test-less files must skip silently"
grep -q -- '--bin flywheel -- crate::m::alpha_test --exact' "$ARGS" \
  || fail "the bin filter must be a full path with --exact after --"
grep -q -- '--test foo -- foo_integration --exact' "$ARGS" \
  || fail "tests/<x>.rs must run under --test <x> with --exact after --"
grep -q -- '--bin flywheel -- alpha_test --exact' "$ARGS" \
  && fail "a bare bin name must never be passed unproven" || true
pass "run_changed_file_tests uses full paths, --test targets, and skips silently"

# --- a step that runs zero tests fails loudly ---
run_step() {
  local name="$1"
  shift
  printf 'running 0 tests\ntest result: ok. 0 passed; 0 failed\n' >"$TMP/$name.log"
}
CHANGED_RS=$'src/m.rs\n'
run_changed_file_tests >/dev/null 2>&1 \
  && fail "a zero-test step must fail loudly" || true
pass "a zero-test step fails loudly"

# --- an unresolvable name fails before cargo runs ---
: >"$RAN"
run_step() {
  local name="$1"
  shift
  printf '%s\n' "$name" >>"$RAN"
}
BIN_LIST=$'crate::m::other_test: test'
CHANGED_RS=$'src/m.rs\n'
run_changed_file_tests >/dev/null 2>&1 \
  && fail "an unmatched name must fail loudly" || true
grep -q 'changed-alpha_test' "$RAN" \
  && fail "an unmatched step must not run" || true
pass "an unmatched name fails loudly without running"
