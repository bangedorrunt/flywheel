#!/usr/bin/env bash
# bd-0jaqn gate46: the gate must run the driver from the proven sha's clean
# export, never the live tree. Poison the LIVE working-tree driver with an
# uncommitted edit (exactly what a mid-run crew edit looks like: `M
# scripts/e2e-live-five.sh`); the gate archives the COMMIT, so it must still
# print the dry-run plan from the clean copy and never execute the poison.
# Hermetic: fake rex/cargo on PATH, no session, no network, no build.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
TMP="$(mktemp -d "${TMPDIR:-/tmp}/test-live-five-export.XXXXXX")"
trap 'rm -rf "$TMP"' EXIT

fail() { echo "FAIL: $*" >&2; exit 1; }
pass() { echo "PASS: $*"; }

LIVE="$ROOT/scripts/e2e-live-five.sh"
[ -f "$LIVE" ] || fail "no live driver at $LIVE"
cp "$LIVE" "$TMP/driver.clean"
restore() { cp "$TMP/driver.clean" "$LIVE"; }
trap 'restore; rm -rf "$TMP"' EXIT

mkdir -p "$TMP/bin"
printf '#!/bin/sh\nexit 0\n' >"$TMP/bin/rex"
printf '#!/bin/sh\nexit 0\n' >"$TMP/bin/cargo"
chmod +x "$TMP/bin/rex" "$TMP/bin/cargo"

# Poison the live tree the way a mid-run crew edit does: uncommitted, and a
# syntax error so executing this file dies loudly instead of limping on.
printf 'exit 99 # POISONED-LIVE-DRIVER\nthis is not bash ((((\n' >"$LIVE"

out="$(FLYWHEEL_LIVE_E2E=1 PATH="$TMP/bin:/usr/bin:/bin" \
  bash "$ROOT/scripts/e2e-live.sh" --five --dry-run 2>&1)"
rc=$?
restore
[ "$rc" -eq 0 ] || fail "gate died on the poisoned live copy (rc=$rc): $out"
grep -q "POISONED-LIVE-DRIVER" <<<"$out" \
  && fail "gate executed the live tree instead of the export"
grep -q "e2e-live --five --dry-run" <<<"$out" \
  || fail "gate did not print the dry-run plan from the export: $out"
pass "a poisoned live driver does not touch the gate (export runs)"

# The poison must be gone: the working tree is byte-identical to before.
cmp -s "$TMP/driver.clean" "$LIVE" || fail "the live driver was not restored"
pass "the live working tree is untouched"
echo "ok: test-e2e-live-five-export"
