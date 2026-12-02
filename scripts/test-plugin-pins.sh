#!/usr/bin/env bash
# bd-events-plugins-uniform-05zl7: witness for the two live-gate install bugs
# plus the write-revision cosmetic fix. Hermetic: fake git/npm on PATH, temp
# HOME/XDG dirs, no network, no live daemon, no real builds.
#
#   T1  RETURN trap: build called from an outer function under `set -u` must
#       not kill the caller when the outer function returns (live gate died in
#       do_plugins after the binaries were replaced).
#   T2  isolation: build with a temp data home and a sentinel HOME must leave
#       the sentinel HOME untouched; agy installs under the data home.
#   T3  FLYWHEEL_PLUGIN_REV: the archive build (no .git) must hand the pinned
#       rev in, not ask git (no "fatal: not a git repository ... unknown").
#   T4  sync-home: the live ~/.gemini copy is written only by the explicit
#       sync step, with the replaced copy kept under the backup root.
#   T5  do_plugins end-to-end: stack.sh install via the prebuilt path in a
#       sandbox passes, syncs the live copy, and returns to its caller.
#
# Usage: scripts/test-plugin-pins.sh
# Override: PLUGIN_PINS_SH=/path/to/plugin-pins.sh (fail-first: point at the
# pre-fix script and watch T1/T2 fail).
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"
PINS="${PLUGIN_PINS_SH:-$ROOT/scripts/plugin-pins.sh}"
STACK="$ROOT/scripts/stack.sh"

TMP="$(mktemp -d "${TMPDIR:-/tmp}/test-plugin-pins.XXXXXX")"
trap 'rm -rf "$TMP"' EXIT

fail() { echo "FAIL: $*" >&2; exit 1; }
pass() { echo "PASS: $*"; }

PIN="$(bash -c '. "$1"; mcp_events_pin' witness "$PINS")"
[ -n "$PIN" ] || fail "no mcp-events pin in proof.toml"

# --- fake mcp-events archive + fake git/npm --------------------------------
FAKETREE="$TMP/faketree"
while IFS= read -r sub; do
  mkdir -p "$FAKETREE/$sub/dist"
  printf '// tokenFile MCP_EVENTS_DELIVERY_LOG hooks\n' >"$FAKETREE/$sub/dist/bundle.js"
done <<'SUBS'
adapters/claude/plugins/mcp-events
adapters/agy/plugins/mcp-events
adapters/pi
adapters/opencode
SUBS
printf '{"name":"fake","lockfileVersion":3,"packages":{}}\n' >"$FAKETREE/package-lock.json"
tar -cf "$TMP/tree.tar" -C "$FAKETREE" .

FAKEBIN="$TMP/fakebin"
mkdir -p "$FAKEBIN"
cat >"$FAKEBIN/git" <<STUB
#!/bin/sh
if [ "\$1" = "-C" ]; then shift 2; fi
case "\$1" in
  cat-file) exit 0 ;;
  archive) cat "$TMP/tree.tar"; exit 0 ;;
  *) echo "fake git: unexpected \$*" >&2; exit 1 ;;
esac
STUB
cat >"$FAKEBIN/npm" <<'STUB'
#!/bin/sh
printf 'npm %s REV=%s\n' "$*" "${FLYWHEEL_PLUGIN_REV-unset}" >> "${FAKE_NPM_LOG:?}"
exit 0
STUB
chmod +x "$FAKEBIN/git" "$FAKEBIN/npm"
export FAKE_NPM_LOG="$TMP/npm.log"
SHIM_PATH="$FAKEBIN:/usr/bin:/bin"

# --- T1: the RETURN trap must not escape build -------------------------------
T1_HOME="$TMP/t1-home"; T1_DATA="$TMP/t1-data"; T1_STATE="$TMP/t1-state"
mkdir -p "$T1_HOME" "$T1_DATA" "$T1_STATE"
: >"$FAKE_NPM_LOG"
set +e
T1_OUT="$(env HOME="$T1_HOME" XDG_DATA_HOME="$T1_DATA" XDG_STATE_HOME="$T1_STATE" \
  PATH="$SHIM_PATH" \
  bash -c 'set -euo pipefail; . "$1"; DATA="$2"; caller() { build_plugin_pins "$DATA"; }; caller; echo TRAP-SURVIVED' \
  witness "$PINS" "$T1_DATA" 2>&1)"
T1_RC=$?
set -e
case "$T1_OUT" in
  *TRAP-SURVIVED*) pass "T1: build returns through an outer function under set -u" ;;
  *) fail "T1: caller died (rc=$T1_RC): $T1_OUT" ;;
esac
[ "$T1_RC" -eq 0 ] || fail "T1: nonzero exit despite TRAP-SURVIVED: $T1_OUT"
case "$T1_OUT" in
  *"unbound variable"*) fail "T1: stale trap fired: $T1_OUT" ;;
esac

# --- T2: a sandboxed build leaves the sentinel HOME alone --------------------
T2_HOME="$TMP/t2-home"; T2_DATA="$TMP/t2-data"; T2_STATE="$TMP/t2-state"
mkdir -p "$T2_HOME" "$T2_DATA" "$T2_STATE"
printf 'live canary\n' >"$T2_HOME/canary.txt"
: >"$FAKE_NPM_LOG"
set +e
T2_OUT="$(env HOME="$T2_HOME" XDG_DATA_HOME="$T2_DATA" XDG_STATE_HOME="$T2_STATE" \
  PATH="$SHIM_PATH" bash "$PINS" build "$T2_DATA" 2>&1)"
T2_RC=$?
set -e
[ "$T2_RC" -eq 0 ] || fail "T2: sandboxed build failed: $T2_OUT"
[ ! -e "$T2_HOME/.gemini" ] \
  || fail "T2: build reached the sentinel HOME: $(find "$T2_HOME" -mindepth 1)"
[ "$(cat "$T2_HOME/canary.txt")" = "live canary" ] || fail "T2: canary disturbed"
for rel in flywheel/plugins/claude-mcp-events flywheel/extensions/pi-mcp-events \
           flywheel/plugins/opencode-mcp-events .gemini/config/plugins/mcp-events; do
  [ "$(cat "$T2_DATA/$rel/dist/REVISION")" = "$PIN" ] \
    || fail "T2: $rel not stamped @ $PIN"
done
pass "T2: sandboxed build installs agy under the data home, HOME untouched"

# --- T3: the pinned rev reaches npm, not git --------------------------------
grep -q "npm run build REV=$PIN" "$FAKE_NPM_LOG" \
  || fail "T3: npm never saw FLYWHEEL_PLUGIN_REV=$PIN: $(cat "$FAKE_NPM_LOG")"
case "$T2_OUT" in
  *"not a git repository"*|*"build rev unknown"*) fail "T3: git fallback leaked: $T2_OUT" ;;
esac
pass "T3: archive build hands FLYWHEEL_PLUGIN_REV=$PIN to npm"

# --- T4: sync-home writes the live copy and keeps the replaced one ----------
T4_HOME="$TMP/t4-home"; T4_DATA="$TMP/t4-data"; T4_STATE="$TMP/t4-state"
mkdir -p "$T4_HOME" "$T4_DATA" "$T4_STATE"
mkdir -p "$T4_HOME/.gemini/config/plugins/mcp-events/dist"
printf '// tokenFile MCP_EVENTS_DELIVERY_LOG hooks old\n' \
  >"$T4_HOME/.gemini/config/plugins/mcp-events/dist/bundle.js"
printf 'stale-rev\n' >"$T4_HOME/.gemini/config/plugins/mcp-events/dist/REVISION"
mkdir -p "$T4_HOME/.gemini/config/plugins/mcp-events.backup.20200101000000/dist"
printf 'junk\n' >"$T4_HOME/.gemini/config/plugins/mcp-events.backup.20200101000000/dist/junk.js"
mkdir -p "$T4_DATA/.gemini/config/plugins/mcp-events/dist"
printf '// tokenFile MCP_EVENTS_DELIVERY_LOG hooks new\n' \
  >"$T4_DATA/.gemini/config/plugins/mcp-events/dist/bundle.js"
printf '%s\n' "$PIN" >"$T4_DATA/.gemini/config/plugins/mcp-events/dist/REVISION"
SYNC_OUT="$(env HOME="$T4_HOME" XDG_STATE_HOME="$T4_STATE" PATH="$SHIM_PATH" \
  bash "$PINS" sync-home "$T4_DATA" 2>&1)" \
  || fail "T4: sync-home failed: $SYNC_OUT"
grep -q "hooks new" "$T4_HOME/.gemini/config/plugins/mcp-events/dist/bundle.js" \
  || fail "T4: live copy not replaced"
[ "$(cat "$T4_HOME/.gemini/config/plugins/mcp-events/dist/REVISION")" = "$PIN" ] \
  || fail "T4: live copy not at pin"
[ ! -e "$T4_HOME/.gemini/config/plugins/mcp-events.backup.20200101000000" ] \
  || fail "T4: stale HOME backup left in the plugins dir"
kept="$(find "$T4_STATE/flywheel/plugin-backups/agy" -name bundle.js 2>/dev/null | wc -l)"
[ "$kept" -ge 1 ] || fail "T4: replaced live copy not kept under the backup root"
pass "T4: sync-home replaces the live copy and keeps the old one"

# --- T5: stack.sh do_plugins end-to-end in a sandbox -------------------------
T5_HOME="$TMP/t5-home"; T5_DATA="$TMP/t5-data"; T5_STATE="$TMP/t5-state"
mkdir -p "$T5_HOME" "$T5_DATA" "$T5_STATE" "$TMP/t5-prebuilt"
for rel in flywheel/plugins/claude-mcp-events flywheel/extensions/pi-mcp-events \
           flywheel/plugins/opencode-mcp-events .gemini/config/plugins/mcp-events; do
  mkdir -p "$TMP/t5-prebuilt/$rel/dist"
  printf '// tokenFile MCP_EVENTS_DELIVERY_LOG hooks\n' >"$TMP/t5-prebuilt/$rel/dist/index.js"
done
set +e
T5_OUT="$(env HOME="$T5_HOME" XDG_DATA_HOME="$T5_DATA" XDG_STATE_HOME="$T5_STATE" \
  FLYWHEEL_PLUGIN_PREBUILT="$TMP/t5-prebuilt" PATH="$SHIM_PATH" \
  bash -c 'set -euo pipefail; . "$1"; wrapper() { do_plugins; }; wrapper; echo PLUGINS-SURVIVED' \
  witness "$STACK" 2>&1)"
T5_RC=$?
set -e
[ "$T5_RC" -eq 0 ] || fail "T5: sandboxed do_plugins failed: $T5_OUT"
case "$T5_OUT" in
  *PLUGINS-SURVIVED*) pass "T5: do_plugins returns to its caller under set -u" ;;
  *) fail "T5: no survival marker: $T5_OUT" ;;
esac
[ -f "$T5_HOME/.gemini/config/plugins/mcp-events/dist/index.js" ] \
  || fail "T5: live agy copy not synced"
[ "$(cat "$T5_DATA/.gemini/config/plugins/mcp-events/dist/REVISION")" = "$PIN" ] \
  || fail "T5: data-home agy not stamped"
pass "T5: sandboxed install syncs the live copy and stays in the sandbox"

echo "ok: test-plugin-pins (live-gate install witness)"
