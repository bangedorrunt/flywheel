#!/usr/bin/env bash
# bd-0jaqn gate46: the gate must run the driver from the proven sha's clean
# export, never the live tree. Poison the tree's driver with an uncommitted
# edit (exactly what a mid-run crew edit looks like: `M
# scripts/e2e-live-five.sh`); the gate archives the COMMIT, so it must still
# print the dry-run plan from the clean copy and never execute the poison.
# Hermetic: a throwaway git repo built from this tree's scripts/, fake
# rex/cargo on PATH, no session, no network, no build. The repo is the
# fixture's own so the witness also runs inside a git-less export (clean
# proof), where this tree has no objects to archive.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
TMP="$(mktemp -d "${TMPDIR:-/tmp}/test-live-five-export.XXXXXX")"
trap 'rm -rf "$TMP"' EXIT
export TMPDIR="$TMP"

fail() { echo "FAIL: $*" >&2; exit 1; }
pass() { echo "PASS: $*"; }

REPO="$TMP/repo"
mkdir -p "$REPO"
cp -R "$ROOT/scripts" "$REPO/scripts"
cp "$ROOT/proof.toml" "$REPO/proof.toml"
(
  cd "$REPO"
  git init -q .
  git config user.email export@localhost
  git config user.name export
  git add -A
  git commit -qm clean
)

mkdir -p "$TMP/bin"
printf '#!/bin/sh\nexit 0\n' >"$TMP/bin/rex"
printf '#!/bin/sh\nexit 0\n' >"$TMP/bin/cargo"
chmod +x "$TMP/bin/rex" "$TMP/bin/cargo"

# Poison the working tree the way a mid-run crew edit does: uncommitted, and a
# syntax error so executing this file dies loudly instead of limping on.
printf 'exit 99 # POISONED-LIVE-DRIVER\nthis is not bash ((((\n' \
  >"$REPO/scripts/e2e-live-five.sh"

set +e
out="$(FLYWHEEL_LIVE_E2E=1 PATH="$TMP/bin:/usr/bin:/bin" \
  bash "$REPO/scripts/e2e-live.sh" --five --dry-run 2>&1)"
rc=$?
set -e
[ "$rc" -eq 0 ] || fail "gate died on the poisoned live copy (rc=$rc): $out"
grep -q "POISONED-LIVE-DRIVER" <<<"$out" \
  && fail "gate executed the live tree instead of the export"
grep -q "e2e-live --five --dry-run" <<<"$out" \
  || fail "gate did not print the dry-run plan from the export: $out"
pass "a poisoned live driver does not touch the gate (export runs)"

grep -q "POISONED-LIVE-DRIVER" "$REPO/scripts/e2e-live-five.sh" \
  || fail "the fixture lost its poison: the gate ran the working file"
pass "the live working tree is untouched"
echo "ok: test-e2e-live-five-export"
