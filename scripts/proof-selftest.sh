#!/usr/bin/env bash
# Self-test for scripts/clean-proof.sh and scripts/proof-lib.sh (bd-v6j35).
#
# Proves the four mechanisms the clean proof depends on, in throwaway fixtures
# under $TMPDIR — no repo writes, no network:
#   1. a project with no proof.toml declares no siblings
#   2. a pinned sibling rev is what gets archived (not its dirty HEAD)
#   3. a broken tests/ target makes `test --workspace --no-run` fail
#   4. the receipt carries each step's wall time
#
# Usage: bash scripts/proof-selftest.sh
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
# shellcheck source=proof-lib.sh
. "$ROOT/scripts/proof-lib.sh"

TMP="$(mktemp -d "${TMPDIR:-/tmp}/proof-selftest.XXXXXX")"
trap 'rm -rf "$TMP"' EXIT
FAILED=0
pass() { echo "  PASS  $*"; }
fail() { echo "  FAIL  $*" >&2; FAILED=1; }

# --- 1. no proof.toml => no siblings ---------------------------------------
repo="$TMP/single"
mkdir -p "$repo"
git -C "$repo" init -q
printf 'hello\n' >"$repo/file.txt"
git -C "$repo" add file.txt
git -C "$repo" -c user.name=t -c user.email=t@t commit -qm one
out="$(proof_siblings "$repo")"
if [ -z "$out" ]; then
  pass "single-repo project declares no siblings"
else
  fail "unexpected siblings for a project without proof.toml: $out"
fi

# --- 2. pinned sibling rev wins over the sibling's working tree -------------
sib="$TMP/sib"
mkdir -p "$sib"
git -C "$sib" init -q
printf 'v1\n' >"$sib/marker.txt"
git -C "$sib" add marker.txt
git -C "$sib" -c user.name=t -c user.email=t@t commit -qm v1
pinned="$(git -C "$sib" rev-parse HEAD)"
printf 'v2\n' >"$sib/marker.txt"
git -C "$sib" -c user.name=t -c user.email=t@t commit -qam v2
printf 'dirty\n' >"$sib/marker.txt" # an uncommitted change must be ignored
dest="$TMP/sib-archive"
if proof_archive "$sib" "$pinned" "$dest" 2>/dev/null && [ "$(cat "$dest/marker.txt")" = "v1" ]; then
  pass "pinned sibling rev is the content archived"
else
  fail "archive did not carry the pinned rev"
fi
if proof_archive "$sib" deadbeefdeadbeef "$dest/missing" 2>/dev/null; then
  fail "an unknown rev must not archive"
else
  pass "unknown sibling rev fails loud"
fi

# --- 3. a broken tests/ target fails the no-run step ------------------------
crate="$TMP/crate"
mkdir -p "$crate/src" "$crate/tests"
cat >"$crate/Cargo.toml" <<'TOML'
[package]
name = "proof-fixture"
version = "0.0.0"
edition = "2021"
[workspace]
TOML
printf 'pub fn ok() -> bool { true }\n' >"$crate/src/lib.rs"
printf '#[test]\nfn sanity() { assert!(proof_fixture::ok()); }\n' >"$crate/tests/good.rs"
if cargo test --manifest-path "$crate/Cargo.toml" --no-run >/dev/null 2>&1; then
  pass "a healthy workspace compiles every target"
else
  fail "healthy workspace failed to compile"
fi
printf '#[test]\nfn broken() { proof_fixture::missing_symbol(); }\n' >"$crate/tests/broken.rs"
if cargo test --manifest-path "$crate/Cargo.toml" --no-run >/dev/null 2>&1; then
  fail "a broken tests/ target must fail test --no-run"
else
  pass "a broken tests/ target fails test --no-run"
fi

# --- 4. the receipt records each step's wall time (bd-p7oim) ----------------
receipt_secs="$TMP/receipt-secs.json"
proof_write_receipt "$receipt_secs" 0 deadbeef dead 20260101T000000Z head "$TMP" "" \
  "build"$'\n'"tests" "0"$'\n'"0" "" $'12\n345\n' >/dev/null
if python3 -c 'import json,sys; d=json.load(open(sys.argv[1])); assert d["ok"] is True; assert d["schema"]=="flywheel-clean-proof.v1"; assert [(s["name"],s["secs"]) for s in d["steps"]]==[("build",12),("tests",345)]' "$receipt_secs"; then
  pass "the receipt is green and each step records its own seconds"
else
  fail "receipt steps do not carry timings"
fi

# --- 5. --keep drops the multi-GB target dirs but keeps the rest (bd-9dxjt) ---
# A kept proof export must keep only logs/receipt/source; the real target dirs
# are multi-GB and would pile up one per --keep on a nearly-full disk.
keepbase="$TMP/keep-hook"
mkdir -p "$keepbase"
# clean-proof checks ROOT is a git repo before the test hook; a proof export is
# a git archive with no .git, so point it at a throwaway repo like the keep test.
keeprepo="$TMP/keep-gitrepo"
git init -q "$keeprepo"
unset CLEAN_PROOF_SLOTTED CLEAN_PROOF_SNAPSHOTTED CLEAN_PROOF_SNAPSHOT_DIR
CLEAN_PROOF_KEEP_TEST=0 TMPDIR="$keepbase/" CLEAN_PROOF_REPO_ROOT="$keeprepo" \
  CLEAN_PROOF_LOCK_FILE="$TMP/keep.lock" \
  bash "$ROOT/scripts/clean-proof.sh" --keep >/dev/null 2>&1 || true
kept="$(find "$keepbase" -maxdepth 1 -type d -name 'fw-proof.*' 2>/dev/null | head -1)"
if [ -n "$kept" ] && [ ! -e "$kept/target" ] && [ ! -e "$kept/toron/target" ]; then
  pass "--keep drops the proof-owned target dirs, keeps the other artifacts"
else
  fail "--keep must drop target dirs and keep logs/receipt/source (bd-9dxjt)"
fi

if [ "$FAILED" -ne 0 ]; then
  echo "proof-selftest: FAILED" >&2
  exit 1
fi
echo "proof-selftest: ok"
