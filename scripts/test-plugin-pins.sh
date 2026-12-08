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
STACK="${PLUGIN_STACK_SH:-$ROOT/scripts/stack.sh}"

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
# The layout gate shells out to node (the same runtime running this test);
# symlink it into the shim path so the hermetic PATH still resolves it.
ln -sf "$(command -v node)" "$FAKEBIN/node"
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
for rel in mcp-events/claude mcp-events/pi \
           mcp-events/opencode mcp-events/agy; do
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
mkdir -p "$T4_DATA/mcp-events/agy/dist"
printf '// tokenFile MCP_EVENTS_DELIVERY_LOG hooks new\n' \
  >"$T4_DATA/mcp-events/agy/dist/bundle.js"
printf '%s\n' "$PIN" >"$T4_DATA/mcp-events/agy/dist/REVISION"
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

make_good_prebuilt() { # dest — canonical layout with both hooks
  local dest="$1" rel
  for rel in mcp-events/claude mcp-events/pi \
             mcp-events/opencode mcp-events/agy; do
    mkdir -p "$dest/$rel/dist"
    printf '// tokenFile MCP_EVENTS_DELIVERY_LOG hooks\n' >"$dest/$rel/dist/index.js"
  done
  # The installer owns the marketplace manifest next to the pinned build.
  mkdir -p "$dest/mcp-events/claude/.claude-plugin"
  printf '%s' '{"name":"flywheel","owner":{"name":"flywheel"},"plugins":[{"name":"mcp-events","source":"."}]}' \
    >"$dest/mcp-events/claude/.claude-plugin/marketplace.json"
  make_layout_probes "$dest" good
}

# Fixture probe surface the layout check loads from each built adapter.
# good: the resolver passes the configured dir through and the store boots
# with the marker directly inside it. bad: the store nests one level down
# (the pre-unified <configured>/state shape), so the verifier lookup misses.
make_layout_probes() { # dest mode — good|bad
  local dest="$1" mode="$2" sub
  sub="$([ "$mode" = good ] && printf '' || printf '/state')"
  mkdir -p "$dest/mcp-events/pi/dist"
  # Stub of the bundled extension entry: default export wires session_start,
  # which boots the store the way the real extension does.
  cat >"$dest/mcp-events/pi/dist/extension.js" <<STUB
import {mkdirSync, writeFileSync} from 'node:fs';
import {dirname, join, resolve} from 'node:path';
export default function stubPiExtension(pi) {
  pi.on('session_start', async (event, ctx) => {
    const configPath = process.env.PI_MCP_EVENTS_CONFIG ?? join(ctx.cwd, '.pi', 'mcp-events.json');
    const {readFileSync} = await import('node:fs');
    const config = JSON.parse(readFileSync(configPath, 'utf8'));
    const dir = resolve(dirname(configPath), config.stateDir ?? 'state');
    const root = join(dir, '$sub'.replace(/^\//, ''));
    mkdirSync(root, {recursive: true});
    writeFileSync(join(root, 'load-marker.json'), JSON.stringify({v: 1, stateDir: dir, pid: 1, ppid: 1, startedAt: new Date().toISOString()}));
    writeFileSync(join(root, 'layout.json'), JSON.stringify({v: 1}));
  });
  pi.on('session_shutdown', async () => {});
}
STUB
  mkdir -p "$dest/mcp-events/claude/dist"
  cat >"$dest/mcp-events/claude/dist/state-probe.mjs" <<STUB
import {dirname, resolve} from 'node:path';
import {mkdirSync, writeFileSync} from 'node:fs';
import {join} from 'node:path';
export function resolveSessionStateDir(configStateDir, configPath, defaultDir) {
  if (configStateDir !== undefined && configStateDir !== '') return resolve(dirname(configPath), configStateDir);
  return defaultDir;
}
export class SessionState {
  constructor(dir) { this.dir = dir; }
  async initialize() {
    const root = join(this.dir, '$sub'.replace(/^\//, ''));
    mkdirSync(root, {recursive: true});
    writeFileSync(join(root, 'load-marker.json'), JSON.stringify({v: 1, stateDir: this.dir, pid: 1, ppid: 1, startedAt: new Date().toISOString()}));
    writeFileSync(join(root, 'layout.json'), JSON.stringify({v: 1}));
  }
  async setCursor(k, c) {
    const root = join(this.dir, '$sub'.replace(/^\//, ''));
    writeFileSync(join(root, 'cursors.json'), JSON.stringify({cursors: {[k]: {cursor: c, seq: 1}}}));
  }
}
STUB
  mkdir -p "$dest/mcp-events/opencode/dist"
  cat >"$dest/mcp-events/opencode/dist/testing.js" <<STUB
import {dirname, resolve} from 'node:path';
import {mkdirSync, writeFileSync} from 'node:fs';
import {join} from 'node:path';
export function defaultStateDir(directory, configured) {
  if (configured) return resolve(directory, configured);
  return directory;
}
export function writeLoadMarker(dir, marker) {
  mkdirSync(dir, {recursive: true});
  writeFileSync(join(dir, 'load-marker.json'), JSON.stringify({v: 1, stateDir: dir, pid: 1, ppid: 1, startedAt: new Date().toISOString(), ...marker}));
}
export class WatchManager {
  constructor(options, directory) { this.dir = defaultStateDir(directory, options.stateDir); }
  async start() {
    const root = join(this.dir, '$sub'.replace(/^\//, ''));
    mkdirSync(root, {recursive: true});
    writeFileSync(join(root, 'layout.json'), JSON.stringify({v: 1}));
  }
}
STUB
  mkdir -p "$dest/mcp-events/agy/dist"
  printf '// tokenFile MCP_EVENTS_DELIVERY_LOG hooks\n' >"$dest/mcp-events/agy/dist/bundle.js"
  cat >"$dest/mcp-events/agy/dist/bridge.mjs" <<STUB
import {mkdirSync, writeFileSync} from 'node:fs';
import {join} from 'node:path';
let buf = '';
process.stdin.on('data', chunk => {
  buf += chunk.toString();
  let idx;
  while ((idx = buf.indexOf('\n')) !== -1) {
    const line = buf.slice(0, idx).trim();
    buf = buf.slice(idx + 1);
    if (!line) continue;
    const msg = JSON.parse(line);
    if (msg.method === 'initialize') {
      process.stdout.write(JSON.stringify({jsonrpc: '2.0', id: msg.id, result: {protocolVersion: '2024-11-05', capabilities: {}, serverInfo: {name: 'stub', version: '0'}}}) + '\n');
    } else if (msg.method === 'tools/call') {
      const root = process.env.MCP_EVENTS_STATE_DIR;
      const target = join(root, '$sub'.replace(/^\//, ''));
      mkdirSync(target, {recursive: true});
      writeFileSync(join(target, 'load-marker.json'), JSON.stringify({v: 1, stateDir: root, pid: 1, ppid: 1, startedAt: new Date().toISOString()}));
      process.stdout.write(JSON.stringify({jsonrpc: '2.0', id: msg.id, result: {content: [{type: 'text', text: '{}'}]}}) + '\n');
    }
  }
});
STUB
}

# --- T5: stack.sh do_plugins end-to-end in a sandbox -------------------------
T5_HOME="$TMP/t5-home"; T5_DATA="$TMP/t5-data"; T5_STATE="$TMP/t5-state"
mkdir -p "$T5_HOME" "$T5_DATA" "$T5_STATE" "$TMP/t5-prebuilt"
make_good_prebuilt "$TMP/t5-prebuilt"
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
[ "$(cat "$T5_DATA/mcp-events/agy/dist/REVISION")" = "$PIN" ] \
  || fail "T5: data-home agy not stamped"
pass "T5: sandboxed install syncs the live copy and stays in the sandbox"

# --- T6/T7/T8: full stack.sh install in a sandbox ------------------------------
# T6 older live agy, T7 no live agy: rc 0, live copy at the pin, replaced
# copy kept under the backup root, full check green afterwards.
# T8 broken plugins: rc != 0 AND no binary replaced (plugins run first).
make_install_env() { # home data state tag — fake cargo + deny-shims + stub source
  local home="$1" data="$2" state="$3" tag="$4"
  mkdir -p "$home" "$data" "$state" "$TMP/$tag-fakeshim" "$TMP/$tag-src"
  printf '[package]\nname = "stub"\nversion = "0.0.0"\n' >"$TMP/$tag-src/Cargo.toml"
  mkdir -p "$TMP/$tag-src/scripts"
  printf '#!/bin/sh\nexit 0\n' >"$TMP/$tag-src/scripts/flywheel-captain-guard"
  chmod +x "$TMP/$tag-src/scripts/flywheel-captain-guard"
  cat >"$TMP/$tag-fakeshim/cargo" <<STUB
#!/bin/sh
printf 'cargo %s\n' "\$*" >>"$TMP/$tag-cargo.log"
exit 0
STUB
  chmod +x "$TMP/$tag-fakeshim/cargo"
  # The layout gate shells out to node; the hermetic shim PATH needs it too.
  ln -sf "$(command -v node)" "$TMP/$tag-fakeshim/node"
  : >"$TMP/$tag-cargo.log"
  for tool in launchctl systemctl; do
    printf '#!/bin/sh\nprintf "%s %%s\\n" "$*" >>"%s"\nexit 1\n' \
      "$tool" "$TMP/$tag-shim.log" >"$TMP/$tag-fakeshim/$tool"
    chmod +x "$TMP/$tag-fakeshim/$tool"
  done
  : >"$TMP/$tag-shim.log"
}

run_install() { # home data state tag prebuilt — full install, prints rc + output
  local home="$1" data="$2" state="$3" tag="$4" prebuilt="$5" out rc
  set +e
  out="$(env -i HOME="$home" XDG_DATA_HOME="$data" XDG_STATE_HOME="$state" \
    XDG_CONFIG_HOME="$TMP/$tag-config" CARGO_INSTALL_ROOT="$TMP/$tag-cargo-root" \
    CARGO_CMD=cargo FLYWHEEL_SOURCE="$TMP/$tag-src" \
    FLYWHEEL_PLUGIN_PREBUILT="$prebuilt" \
    PATH="$TMP/$tag-fakeshim:/usr/bin:/bin" \
    bash "$STACK" install --operator --no-restart --no-codesign --skip-toron 2>&1)"
  rc=$?
  set -e
  printf 'rc=%s\n%s\n' "$rc" "$out"
  return 0
}

T6_HOME="$TMP/t6-home"; T6_DATA="$TMP/t6-data"; T6_STATE="$TMP/t6-state"
make_install_env "$T6_HOME" "$T6_DATA" "$T6_STATE" t6
make_good_prebuilt "$TMP/t6-prebuilt"
mkdir -p "$T6_HOME/.gemini/config/plugins/mcp-events/dist"
printf '// tokenFile MCP_EVENTS_DELIVERY_LOG hooks old\n' \
  >"$T6_HOME/.gemini/config/plugins/mcp-events/dist/bundle.js"
printf 'ee912149\n' >"$T6_HOME/.gemini/config/plugins/mcp-events/dist/REVISION"
T6_OUT="$(run_install "$T6_HOME" "$T6_DATA" "$T6_STATE" t6 "$TMP/t6-prebuilt")"
T6_RC="$(printf '%s\n' "$T6_OUT" | sed -n 's/^rc=//p')"
[ "$T6_RC" = "0" ] || fail "T6: install with older live agy failed: $T6_OUT"
[ "$(cat "$T6_HOME/.gemini/config/plugins/mcp-events/dist/REVISION")" = "$PIN" ] \
  || fail "T6: live agy not at pin"
grep -q . "$TMP/t6-cargo.log" || fail "T6: binaries never installed"
[ -z "$(cat "$TMP/t6-shim.log")" ] || fail "T6: supervisor called: $(cat "$TMP/t6-shim.log")"
OLD_KEPT="$(grep -rl 'ee912149' "$T6_STATE/flywheel/plugin-backups/agy" 2>/dev/null | head -1)"
[ -n "$OLD_KEPT" ] || fail "T6: older live copy not kept under the backup root"
env HOME="$T6_HOME" XDG_DATA_HOME="$T6_DATA" XDG_STATE_HOME="$T6_STATE" \
  PATH="$SHIM_PATH" bash "$PINS" check "$T6_DATA" >/dev/null 2>&1 \
  || fail "T6: full check red after install"
pass "T6: install heals an older live agy and verifies afterwards"

T7_HOME="$TMP/t7-home"; T7_DATA="$TMP/t7-data"; T7_STATE="$TMP/t7-state"
make_install_env "$T7_HOME" "$T7_DATA" "$T7_STATE" t7
make_good_prebuilt "$TMP/t7-prebuilt"
T7_OUT="$(run_install "$T7_HOME" "$T7_DATA" "$T7_STATE" t7 "$TMP/t7-prebuilt")"
T7_RC="$(printf '%s\n' "$T7_OUT" | sed -n 's/^rc=//p')"
[ "$T7_RC" = "0" ] || fail "T7: install with no live agy failed: $T7_OUT"
[ "$(cat "$T7_HOME/.gemini/config/plugins/mcp-events/dist/REVISION")" = "$PIN" ] \
  || fail "T7: live agy not created at pin"
env HOME="$T7_HOME" XDG_DATA_HOME="$T7_DATA" XDG_STATE_HOME="$T7_STATE" \
  PATH="$SHIM_PATH" bash "$PINS" check "$T7_DATA" >/dev/null 2>&1 \
  || fail "T7: full check red after install"
pass "T7: install creates a missing live agy and verifies afterwards"

T8_HOME="$TMP/t8-home"; T8_DATA="$TMP/t8-data"; T8_STATE="$TMP/t8-state"
make_install_env "$T8_HOME" "$T8_DATA" "$T8_STATE" t8
make_good_prebuilt "$TMP/t8-prebuilt"
printf '// tokenFile only, no delivery hook\n' \
  >"$TMP/t8-prebuilt/mcp-events/opencode/dist/index.js"
T8_OUT="$(run_install "$T8_HOME" "$T8_DATA" "$T8_STATE" t8 "$TMP/t8-prebuilt")"
T8_RC="$(printf '%s\n' "$T8_OUT" | sed -n 's/^rc=//p')"
[ "$T8_RC" != "0" ] || fail "T8: broken plugins installed rc 0"
[ ! -s "$TMP/t8-cargo.log" ] || fail "T8: binaries replaced before plugins failed: $(cat "$TMP/t8-cargo.log")"
[ ! -e "$T8_HOME/.gemini" ] || fail "T8: live HOME touched by a failed install"
pass "T8: broken plugins fail the install with the live stack untouched"

# --- T9/T10: the state-layout gate proves the unified store shape -----------
# T9 good probes: the full check passes. T10 bad probes (pre-unified nested
# store): the check fails naming the mismatch instead of passing silently.
stamp_pin() { # data — REVISION at the pin for every adapter (as install would)
  local data="$1" rel
  for rel in mcp-events/claude mcp-events/pi \
             mcp-events/opencode mcp-events/agy; do
    printf '%s\n' "$PIN" >"$data/$rel/dist/REVISION"
  done
}

T9_DATA="$TMP/t9-data"
make_good_prebuilt "$T9_DATA"
stamp_pin "$T9_DATA"
set +e
T9_OUT="$(env HOME="$TMP/t9-home" XDG_DATA_HOME="$T9_DATA" XDG_STATE_HOME="$TMP/t9-state" \
  PATH="$SHIM_PATH" bash "$PINS" check "$T9_DATA" 2>&1)"
T9_RC=$?
set -e
[ "$T9_RC" = "0" ] || fail "T9: check red on the unified layout: $T9_OUT"
case "$T9_OUT" in
  *"all four adapters store directly"*) pass "T9: layout gate green on the unified shape" ;;
  *) fail "T9: no layout verdict: $T9_OUT" ;;
esac

T10_DATA="$TMP/t10-data"
make_good_prebuilt "$T10_DATA"
make_layout_probes "$T10_DATA" bad
stamp_pin "$T10_DATA"
set +e
T10_OUT="$(env HOME="$TMP/t10-home" XDG_DATA_HOME="$T10_DATA" XDG_STATE_HOME="$TMP/t10-state" \
  PATH="$SHIM_PATH" bash "$PINS" check "$T10_DATA" 2>&1)"
T10_RC=$?
set -e
[ "$T10_RC" != "0" ] || fail "T10: check green on the nested store layout"
case "$T10_OUT" in
  *MISMATCH*) pass "T10: layout gate fails loud on the nested shape" ;;
  *) fail "T10: no mismatch named: $T10_OUT" ;;
esac

# --- T11: the check runs from an export with no ../mcp-events beside it ----
# T10 proves a nested layout fails; T11 proves the harness itself never
# reads the sibling working tree: it runs from a git-archive export placed
# where no ../mcp-events exists (as stack.sh install does) and still
# verifies a good install green.
T11_DIR="$TMP/t11-exp"; T11_PARENT="$T11_DIR/parent"; T11_DATA="$TMP/t11-data"
mkdir -p "$T11_PARENT" "$T11_DATA"
git archive HEAD | tar -x -C "$T11_PARENT"
[ ! -e "$T11_DIR/mcp-events" ] || fail "T11: sibling leaked beside the export"
make_good_prebuilt "$T11_DATA"
stamp_pin "$T11_DATA"
set +e
T11_OUT="$(env HOME="$TMP/t11-home" XDG_DATA_HOME="$T11_DATA" XDG_STATE_HOME="$TMP/t11-state" \
  PATH="$SHIM_PATH" bash "$T11_PARENT/scripts/plugin-pins.sh" check "$T11_DATA" 2>&1)"
T11_RC=$?
set -e
[ "$T11_RC" = "0" ] || fail "T11: export check red on the unified shape: $T11_OUT"
case "$T11_OUT" in
  *"all four adapters store directly"*) pass "T11: export check green with no sibling beside it" ;;
  *) fail "T11: no layout verdict: $T11_OUT" ;;
esac
# Static guard: the harness must not reach outside the install it checks.
if grep -E "MCP_EVENTS_CORE_PKG|\.\./mcp-events|node_modules|preserve-symlinks" "$T11_PARENT/scripts/check-plugin-state-layout.mjs" | grep -v '^ *#' | grep -q .; then
  fail "T11: harness reads outside the install: $(grep -E 'MCP_EVENTS_CORE_PKG|\.\./mcp-events|node_modules|preserve-symlinks' "$T11_PARENT/scripts/check-plugin-state-layout.mjs" | head -3)"
fi
pass "T11: harness has no sibling-tree reads"

echo "ok: test-plugin-pins (live-gate install witness)"
