#!/usr/bin/env node
// check-plugin-state-layout.mjs: install-gate layout proof for the four MCP
// Events adapters. Boots each BUILT adapter from a data-home install against
// a temp mcp-events.json and runs the same marker lookup the live verifier
// uses (flywheel src/events_proof.rs: <stateDir>/load-marker.json, v == 1),
// plus the unified-layout contract the gate missed: the stateDir in
// mcp-events.json IS the store, so the marker's stateDir field must equal
// the configured stateDir exactly and store files must sit directly in it.
//
// Usage: node check-plugin-state-layout.mjs <data-home> [--work <tmpdir>]
// Temp HOME/XDG dirs and spare ports only; never touches live state.
// Exit 0 when every adapter matches, 1 on any mismatch (loud, per adapter).
//
// Canonical install paths mirror plugin-pins.sh plugin_install_path.

import {spawn} from 'node:child_process';
import {existsSync, mkdirSync, mkdtempSync, readFileSync, realpathSync, writeFileSync} from 'node:fs';
import {tmpdir} from 'node:os';
import {join, resolve} from 'node:path';
import {pathToFileURL} from 'node:url';

const root = process.argv[2];
if (!root) {
  console.error('usage: check-plugin-state-layout.mjs <data-home> [--work <tmpdir>]');
  process.exit(2);
}
const workArg = process.argv.indexOf('--work');
const work = workArg === -1
  ? mkdtempSync(join(tmpdir(), 'plugin-state-layout.'))
  : (mkdirSync(process.argv[workArg + 1], {recursive: true}), resolve(process.argv[workArg + 1]));

const failures = [];
const pass = (name, detail) => console.log(`layout-check: ${name} OK (${detail})`);
const fail = (name, detail) => {
  console.error(`layout-check: ${name} MISMATCH: ${detail}`);
  failures.push(name);
};

/** The verifier's lookup: <stateDir>/load-marker.json, v == 1, stateDir names the store. */
function assertMarkerContract(name, configuredDir) {
  const markerPath = join(configuredDir, 'load-marker.json');
  if (!existsSync(markerPath)) {
    fail(name, `no load marker at ${markerPath} (verifier lookup misses)`);
    return false;
  }
  let marker;
  try {
    marker = JSON.parse(readFileSync(markerPath, 'utf8'));
  } catch (error) {
    fail(name, `unreadable load marker at ${markerPath}: ${String(error).slice(0, 120)}`);
    return false;
  }
  if (marker?.v !== 1) {
    fail(name, `marker at ${markerPath} is not v1`);
    return false;
  }
  const named = typeof marker.stateDir === 'string' ? marker.stateDir : null;
  let namedReal = null;
  let configuredReal = null;
  try {
    configuredReal = realpathSync(configuredDir);
  } catch {
    configuredReal = resolve(configuredDir);
  }
  try {
    namedReal = named === null ? null : realpathSync(named);
  } catch {
    namedReal = named === null ? null : resolve(named);
  }
  if (namedReal !== configuredReal) {
    fail(name, `marker stateDir ${JSON.stringify(marker.stateDir)} != configured ${configuredDir}`);
    return false;
  }
  return true;
}

async function checkPi(dest) {
  const name = 'pi-mcp-events';
  const dir = join(work, 'pi');
  const projDir = join(dir, 'proj');
  const configDir = join(projDir, '.pi');
  mkdirSync(configDir, {recursive: true});
  const configured = join(configDir, 'state');
  const configPath = join(configDir, 'mcp-events.json');
  writeFileSync(configPath, JSON.stringify({stateDir: 'state', servers: {}}));
  // Boot the install the way pi loads it at runtime: the bundled extension
  // entry carries its own core, so nothing outside the install is read.
  // (The loose dist/*.js files are build inputs for tooling, not the load
  // path; resolving their bare @mcp-events/core specifier from a sibling
  // checkout is exactly what broke the live retry.)
  //
  // The bundle's only runtime-external imports are pi-host UI/agent-dir
  // helpers (@earendil-works/*); the harness stands those in with local
  // stubs via a resolve hook, the way a test harness stands in any host.
  // The extension's own code (resolver, SessionState, store) is untouched.
  let ext;
  try {
    const hostDir = join(work, 'pi-host');
    mkdirSync(hostDir, {recursive: true});
    // getAgentDir is only consulted when mcp-events.json sets no stateDir;
    // the check always sets it, so the stub just needs to not throw.
    // (The fallback itself is pinned by the adapter's own unit tests.)
    writeFileSync(join(hostDir, 'agent.mjs'), `export function getAgentDir() { return '/tmp/pi-agent-stub-dir'; }\nexport function keyText(s) { return String(s ?? ''); }\n`);
    writeFileSync(join(hostDir, 'tui.mjs'), `export function Box() { return ''; }\nexport function Text() { return ''; }\nexport function stripTerminalSequences(s) { return String(s ?? ''); }\nexport function truncateToWidth(s) { return String(s ?? ''); }\n`);
    writeFileSync(join(hostDir, 'resolve-hook.mjs'), `export async function resolve(specifier, context, next) {\n  if (specifier === '@earendil-works/pi-coding-agent') return {url: new URL('./agent.mjs', import.meta.url).href, shortCircuit: true};\n  if (specifier === '@earendil-works/pi-tui') return {url: new URL('./tui.mjs', import.meta.url).href, shortCircuit: true};\n  return next(specifier, context);\n}\n`);
    const {register} = await import('node:module');
    register(pathToFileURL(join(hostDir, 'resolve-hook.mjs')).href);
    ext = await import(pathToFileURL(join(dest, 'dist', 'extension.js')).href);
  } catch {
    fail(name, 'built adapter has no bundled extension (rebuild from a rev that bundles it)');
    return;
  }
  if (typeof ext.default !== 'function') {
    fail(name, 'built adapter extension has no default export');
    return;
  }
  const handlers = {};
  const fakePi = {
    registerMessageRenderer() {},
    registerTool() {},
    registerCommand() {},
    sendMessage() {},
    events: {emit() {}},
    on(event, fn) { handlers[event] = fn; },
  };
  const fakeCtx = {
    cwd: projDir,
    sessionManager: {getSessionFile: () => 'layout-check-session', getSessionId: () => 'ses-1'},
    ui: {notify() {}},
  };
  const prevConfig = process.env.PI_MCP_EVENTS_CONFIG;
  process.env.PI_MCP_EVENTS_CONFIG = configPath;
  try {
    ext.default(fakePi);
    if (typeof handlers.session_start !== 'function') {
      fail(name, 'extension did not subscribe session_start');
      return;
    }
    await handlers.session_start({}, fakeCtx);
  } catch (error) {
    fail(name, `boot failed: ${String(error?.stack ?? error).slice(0, 400)}`);
    return;
  } finally {
    if (prevConfig === undefined) delete process.env.PI_MCP_EVENTS_CONFIG;
    else process.env.PI_MCP_EVENTS_CONFIG = prevConfig;
    try {
      await handlers.session_shutdown?.();
    } catch {}
  }
  if (!existsSync(join(configured, 'layout.json'))) {
    fail(name, `no layout.json directly in ${configured} (store files not co-located)`);
    return;
  }
  if (assertMarkerContract(name, configured)) pass(name, `store at ${configured}`);
}

async function checkClaude(dest) {
  const name = 'claude-mcp-events';
  const dir = join(work, 'claude');
  const projDir = join(dir, 'proj');
  const configDir = join(projDir, '.claude');
  mkdirSync(configDir, {recursive: true});
  const configured = join(configDir, 'state');
  writeFileSync(join(configDir, 'mcp-events.json'), JSON.stringify({stateDir: 'state'}));
  let mod;
  try {
    mod = await import(pathToFileURL(join(dest, 'dist', 'state-probe.mjs')).href);
  } catch {
    fail(name, 'built adapter has no state-probe bundle (rebuild from a rev that exports it)');
    return;
  }
  if (typeof mod.resolveSessionStateDir !== 'function' || typeof mod.SessionState !== 'function') {
    fail(name, 'built adapter state-probe bundle lacks resolver or SessionState');
    return;
  }
  const resolved = mod.resolveSessionStateDir('state', join(configDir, 'mcp-events.json'), join(dir, 'default'));
  if (resolve(resolved) !== resolve(configured)) {
    fail(name, `resolved ${resolved} != configured ${configured}`);
    return;
  }
  try {
    const session = new mod.SessionState(resolved);
    await session.initialize();
    await session.setCursor('wk-check', '1');
  } catch (error) {
    fail(name, `boot failed: ${String(error?.stack ?? error).slice(0, 300)}`);
    return;
  }
  if (!existsSync(join(configured, 'cursors.json'))) {
    fail(name, `no cursors.json directly in ${configured} (store files not co-located)`);
    return;
  }
  if (assertMarkerContract(name, configured)) pass(name, `store at ${configured}`);
}

async function checkOpencode(dest) {
  const name = 'opencode-mcp-events';
  const dir = join(work, 'opencode');
  const projDir = join(dir, 'proj');
  mkdirSync(projDir, {recursive: true});
  const configured = join(projDir, 'state');
  let testing;
  try {
    testing = await import(pathToFileURL(join(dest, 'dist', 'testing.js')).href);
  } catch (error) {
    fail(name, `cannot load built adapter: ${String(error).slice(0, 200)}`);
    return;
  }
  if (typeof testing.defaultStateDir !== 'function'
    || typeof testing.writeLoadMarker !== 'function'
    || typeof testing.WatchManager !== 'function') {
    fail(name, 'built adapter lacks defaultStateDir, writeLoadMarker or WatchManager');
    return;
  }
  // The plugin setup path: resolve the dir, stamp the marker, boot the
  // manager. No watches, no network; the store init alone must land files
  // directly in the configured dir.
  const resolved = testing.defaultStateDir(projDir, 'state');
  if (resolve(resolved) !== resolve(configured)) {
    fail(name, `resolved ${resolved} != configured ${configured}`);
    return;
  }
  try {
    testing.writeLoadMarker(resolved, {package: 'opencode-mcp-events', version: '0.0.0', rev: 'layout-check'});
    const values = new Map();
    const storage = {
      get: async key => values.get(key),
      set: async (key, value) => { values.set(key, value); },
      remove: async key => { values.delete(key); },
      scan: async ({prefix} = {}) => ({entries: [...values.entries()].filter(([k]) => !prefix || k.startsWith(prefix)).map(([key, value]) => ({key, value}))}),
    };
    const session = {
      list: async () => ({data: []}),
      get: async ({sessionID}) => ({id: sessionID, time: {updated: 0}, location: {directory: projDir}}),
      synthetic: async () => ({id: 'msg_1'}),
    };
    const manager = new testing.WatchManager({servers: {}, watches: [], stateDir: 'state'}, projDir, {storage, session});
    await manager.start();
  } catch (error) {
    fail(name, `boot failed: ${String(error?.stack ?? error).slice(0, 300)}`);
    return;
  }
  if (!existsSync(join(configured, 'layout.json'))) {
    fail(name, `no layout.json directly in ${configured} (store files not co-located)`);
    return;
  }
  if (assertMarkerContract(name, configured)) pass(name, `store at ${configured}`);
}

function rpc(messages, child, timeoutMs = 30000) {
  return new Promise((resolvePromise, reject) => {
    let buf = '';
    const timer = setTimeout(() => {
      child.kill('SIGKILL');
      reject(new Error(` RPC timeout waiting for id ${messages.at(-1)?.id}`));
    }, timeoutMs);
    const onData = chunk => {
      buf += chunk.toString();
      let idx;
      while ((idx = buf.indexOf('\n')) !== -1) {
        const line = buf.slice(0, idx).trim();
        buf = buf.slice(idx + 1);
        if (!line) continue;
        let msg;
        try {
          msg = JSON.parse(line);
        } catch {
          continue;
        }
        if (msg?.id === messages.at(-1)?.id) {
          clearTimeout(timer);
          child.stdout.off('data', onData);
          resolvePromise(msg);
        }
      }
    };
    child.stdout.on('data', onData);
    child.on('error', error => {
      clearTimeout(timer);
      reject(error);
    });
    for (const m of messages) child.stdin.write(`${JSON.stringify(m)}\n`);
  });
}

async function checkAgy(dest) {
  const name = 'agy-mcp-events';
  const dir = join(work, 'agy');
  const home = join(dir, 'home');
  const dataDir = join(dir, 'data');
  const projDir = join(dir, 'proj');
  const configDir = join(projDir, '.agents');
  mkdirSync(configDir, {recursive: true});
  mkdirSync(home, {recursive: true});
  const configured = join(configDir, 'state');
  // Seat mode: the configured stateDir is the store root, no dataDir append.
  writeFileSync(join(configDir, 'mcp-events.json'), JSON.stringify({
    stateDir: 'state',
    servers: {example: {transport: 'http', url: 'http://127.0.0.1:9/'}},
  }));
  const bridge = join(dest, 'dist', 'bridge.mjs');
  if (!existsSync(bridge)) {
    fail(name, `no built bridge at ${bridge}`);
    return;
  }
  const child = spawn(process.execPath, [bridge, '--data-dir', dataDir], {
    cwd: projDir,
    env: {
      ...process.env,
      HOME: home,
      XDG_CONFIG_HOME: join(home, '.config'),
      XDG_DATA_HOME: join(home, '.local', 'share'),
      XDG_STATE_HOME: join(home, '.local', 'state'),
      MCP_EVENTS_STATE_DIR: configured,
    },
    stdio: ['pipe', 'pipe', 'pipe'],
  });
  let stderr = '';
  child.stderr.on('data', d => {
    stderr += d.toString();
  });
  try {
    const init = await rpc([{
      jsonrpc: '2.0',
      id: 1,
      method: 'initialize',
      params: {protocolVersion: '2024-11-05', capabilities: {}, clientInfo: {name: 'layout-check', version: '0.0.0'}},
    }], child);
    if (init?.error) throw new Error(`initialize: ${JSON.stringify(init.error).slice(0, 200)}`);
    child.stdin.write(`${JSON.stringify({jsonrpc: '2.0', method: 'notifications/initialized'})}\n`);
    const conv = 'layout-check-conv';
    const started = await rpc([{
      jsonrpc: '2.0',
      id: 2,
      method: 'tools/call',
      params: {
        name: 'start_watch',
        arguments: {server: 'example', name: 'http.changed', arguments: {channel: 'alpha'}},
        _meta: {'antigravity.google/root_conversation_id': conv},
      },
    }], child);
    if (started?.error) throw new Error(`start_watch: ${JSON.stringify(started.error).slice(0, 300)}`);
  } catch (error) {
    fail(name, `bridge boot failed: ${String(error).slice(0, 300)}${stderr ? ` stderr: ${stderr.slice(-300)}` : ''}`);
    child.kill('SIGKILL');
    return;
  }
  child.kill('SIGKILL');
  await new Promise(r => setTimeout(r, 500));
  if (assertMarkerContract(name, configured)) pass(name, `store at ${configured}`);
}

const installs = {
  'pi-mcp-events': join(root, 'flywheel', 'extensions', 'pi-mcp-events'),
  'claude-mcp-events': join(root, 'flywheel', 'plugins', 'claude-mcp-events'),
  'opencode-mcp-events': join(root, 'flywheel', 'plugins', 'opencode-mcp-events'),
  'agy-mcp-events': join(root, 'flywheel', 'plugins', 'agy-mcp-events'),
};

for (const [name, dest] of Object.entries(installs)) {
  if (!existsSync(join(dest, 'dist'))) {
    fail(name, `no built install at ${dest}`);
  }
}
if (failures.length === 0) {
  await checkPi(installs['pi-mcp-events']);
  await checkClaude(installs['claude-mcp-events']);
  await checkOpencode(installs['opencode-mcp-events']);
  await checkAgy(installs['agy-mcp-events']);
}

if (failures.length > 0) {
  console.error(`layout-check: ${failures.length} mismatch(es): ${failures.join(', ')}`);
  process.exit(1);
}
console.log('layout-check: all four adapters store directly in the configured stateDir');
process.exit(0);
