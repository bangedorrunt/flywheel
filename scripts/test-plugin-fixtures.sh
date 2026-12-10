#!/usr/bin/env bash
# Shared hermetic plugin fixtures for the stack/plugin install witnesses.
# Sourced, never executed: test-plugin-pins.sh, test-stack-guard.sh and
# test-stack-logrotate.sh all build their prebuilt plugin roots from these so
# the fixture shape cannot drift from what the installer verifies (unified
# mcp-events/<adapter>/dist layout, tokenFile + delivery-log hooks, and the
# boot-compatible probe surface the layout gate loads).
# No cargo, no network, no live daemon; node only runs the gate's own check.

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
