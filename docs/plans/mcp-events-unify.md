# Plan: unify MCP Events plugins into `../mcp-events`

**Bead:** `bd-events-plugins-uniform-05zl7` (open, P2, feature)  
**Brief:** `SnowySparrow-1796132584540574`  
**Mode:** plan only, no code.

## 0. Goal

Replace four MCP Events plugin repos with one sibling repo `../mcp-events` containing a shared core and four thin host adapters (claude, pi, opencode, agy). One proof pin, one state layout, one verifier, no repeat on restart.

Non-goals: adopt AgentPolyfill; upstream PR/push; toron changes; delete old repos.

## 1. Inventory (as-is, inspected)

| Repo | HEAD inspected | Package | Key deps / pinning | Build/test shape |
|---|---|---|---|---|
| `../pi-mcp-events` | `8e7396d` `8e7396db...` | `pi-mcp-events@0.2.0`, MIT, node>=24 | exact deps: `@modelcontextprotocol/client 2.4.0`, `zod 4.6.7`, `ajv 8.20.0` etc; dev exact | `tsc build`, `vitest run`, `test:pi` integration, lint/check/validate |
| `../opencode-mcp-events` | `3e4da30` `3e4da30f...` | `opencode-mcp-events@0.1.0`, MIT, node>=22 | exact deps; peer optional `@opencode/plugin 2.4.2`; exports `.`, `./tui`, `./rpc` | `tsc build`, `vitest run`, validate lint+check+test+build |
| `../claude-mcp-events` | `3486d74` `3486d74f...` | `claude-mcp-events@0.1.0`, private, node>=24 | **runtime dep on npm upstream `@sanity-labs/pi-mcp-events@0.2.0`** + `@modelcontextprotocol/sdk 1.32.2`, `zod 4.6.7`; exact dev | `node scripts/build.mjs` (bridge), vitest, `claude plugin validate` |
| `../agy-mcp-events` | `ee91214` `ee912149...` | `agy-mcp-events@0.1.0`, private, node>=22 | **caret ranges** for runtime+dev (`^2.4.0`, `^1.32.2`, `^8.20.0`...); has fast-check | esbuild build, vitest, `agy plugin validate --strict --json` |

Source: `package.json`, `src/**` trees, bead `bd-events-plugins-uniform-05zl7`.

### 1.1 Truly shared core (conceptually same, physically duplicated/forked)

Present in all four (names vary):

- **Protocol/client core:** MCP transport/client, wire/protocol types, argument headers, catalog, validation, retry, request-error, errors, options, http-limits, stream, webhook/webhook-identities/webhook-subscription.
- **Persistence primitives:** atomic JSON state file write/read (temp+fsync+rename), bounded state, load marker write, delivery log.
- **Watch semantics:** watch definition, cursor checkpoint, seen/delivered dedup, inbox/pending, gap handling, store-before-ack intent.

Ownership today:
- pi: flat `src/*` (session-state, state-file, inbox, checkpoints, watch-definitions, webhook-identities, delivery-log, load-marker).
- opencode: vendored/adapted `src/core/*` + host `manager/state/session/tools/transport/tui/rpc`.
- agy: `src/core/*` + `src/state/*` + `src/host/*` + hook/bridge/relay glue.
- claude: depends on npm `@sanity-labs/pi-mcp-events` for core behavior; has own bridge/hook/delivery code in `src/*` and `plugins/mcp-events/hooks/*`.

### 1.2 Host glue

| Harness | Glue | Delivery mode (host) | Install target (flywheel today) |
|---|---|---|---|
| pi | `extension.ts`, `pi-contract.ts`, message renderer/conversation | followUp; steer available in host but not default; MCP poll/push/webhook | `$XDG_DATA_HOME/flywheel/extensions/pi-mcp-events` |
| opencode | manager/session/tools/tui/rpc/transport | `sessionDelivery queue|steer`; poll/push/webhook | `$XDG_DATA_HOME/flywheel/plugins/opencode-mcp-events` |
| claude | hook pump + bridge/server + MCP server | channel/lease; **no steer**; hook drain `injectSteps`/continue semantics | `$XDG_DATA_HOME/flywheel/plugins/claude-mcp-events` (`--plugin-dir`) |
| agy | hook/bridge/host manager/ipc/relay/statusline | hook `injectSteps` via IPC hook_drain; relay/wait_events; poll/push/webhook | `$HOME/.gemini/config/plugins/mcp-events` (+ mirror) |

### 1.3 State/layout differences (why verifier is split)

Current `src/events_proof.rs` (1319 LOC) has 4 verifiers + shared helpers.

| Harness | State shape (as-is) | Cursor/seen | Load marker | Verifier expectation |
|---|---|---|---|---|
| pi | SessionState files: `<base>.json` inbox, `<base>.cursors.json` v1, `<base>.watches.json`, `<base>.webhooks.json`; also legacy `flywheel-events.json` | cursor in cursors file; seen/dedup weaker historically | `state/load-marker.json`, fresh vs seat start | `verify_pi_extension`: legacy or cursors+marker |
| opencode | KV authoritative (`watchStateKey` sha256(dir\0id)); also writes `<key>.watch.json` snapshot in stateDir and load marker; schema v1 has cursor,pending,inflight,seen[],lastGapCursor,status,stopped,lastError | `seen[]` bounded persisted; cursor persisted | `state/load-marker.json` rewritten on persist | `verify_opencode_inline`: scans watch json, active, no lastError, cursor past 0 or seen>0 |
| claude | plugin writes `.watches.json` and/or `.cursors.json` in state dir; npm upstream core layout | cursor subscriptions; seen-id persistence not uniform with opencode/agy | `state/load-marker.json` | `verify_claude_plugin`: active watch or cursor subscriptions + marker |
| agy | SessionState v1: inbox `.json`, `.cursors.json` with `cursors` + `deliveredIds[]` (8192 cap), `.watches.json`, `.webhooks.json`; **seat-shared** hash when `MCP_EVENTS_STATE_DIR` set; O_EXCL lockfile `<cursors>.lock` with stale-pid/age takeover | cursors + deliveredIds persisted; lock+reload+flush around dedup/checkpoint | `state/load-marker.json` | `verify_agy_bridge`: marker + cursor subscriptions |

Key divergences to eliminate:
- four on-disk layouts, four verifier branches.
- seen-id persistence only fully strong in opencode/agy; pi/claude weaker/risk of repeat on restart.
- agy seat-shared lock+delivered-ids is the right fix but adapter-local.
- claude depends on npm upstream pi-mcp-events (not our fork).
- agy uses caret deps; others exact.

## 2. Target design

### 2.1 Repo layout: `../mcp-events`

```
mcp-events/
  package.json                 # workspace root, private, engines, scripts
  package-lock.json            # single lockfile
  tsconfig.base.json
  .npmrc                       # save-exact=true, engine-strict=true
  docs/
    conformance.md             # SEP-3415 rule -> code -> test
    state-layout.md
  scripts/
    build.mjs
    check-exact-pins.mjs
    verify.mjs
  packages/
    core/                      # @mcp-events/core (private workspace pkg)
      package.json
      src/
        protocol/              # wire, catalog, validation, argument-headers
        client/                # mcp client, stream, retry, options, http limits
        state/                 # layout v1, atomic file IO, cursors, seen, watches, inbox, migration
        delivery/              # store-before-ack, delivery log, batch model
        webhook/
        marker/                # load-marker schema/write/validate
        compat/                # read-only legacy readers (migration window)
        index.ts
      test/
    adapters/
      pi/
        package.json
        src/                   # pi extension glue only
        test/
      opencode/
        package.json
        src/                   # opencode plugin glue only
        test/
      claude/
        package.json
        plugin/                # manifest/hooks/bridge assets
        src/
        test/
      agy/
        package.json
        plugin/
        src/
        test/
```

Build output: each adapter emits an installable dir matching current flywheel install contract (see 2.4). Core is not installed separately at runtime unless bundled; adapters bundle core.

Pinning policy:
- All deps/devDeps exact, no `^`/`~`. CI script fails on ranges.
- `@modelcontextprotocol/*` versions chosen once in core and propagated.
- No runtime dependency on `@sanity-labs/pi-mcp-events` npm package.

### 2.2 One state layout (v1)

All adapters write under seat `stateDir` (resolved by adapter, passed to core):

```
<stateDir>/
  layout.json                  # {"v":1,"adapter":"pi|opencode|claude|agy","migrated_from":...}
  load-marker.json             # {"v":1,"package":"...","version":"...","rev":"...","pid":N,"ppid":N,"started_at":"..."}
  watches.json                 # {"v":1,"watches":[WatchRecord...]}
  cursors.json                 # {"v":1,"cursors":{"<watchKey>":"<cursor>|null"}}
  seen.json                    # {"v":1,"ids":["..."],"max":8192}  # bounded FIFO set
  pending.json                 # {"v":1,"items":[InboxItem...],"inflight":...} # optional; adapter may split
  webhooks.json                # {"v":1,...} if used
  locks/
    state.lock                 # O_EXCL lockfile {pid,ts}; stale takeover (dead pid or age>30s)
  delivery.log                 # optional, env MCP_EVENTS_DELIVERY_LOG path unchanged
```

Rules:
- **Store-before-ack:** persist event/seen/pending (fsync+rename) before cursor checkpoint/ack. Existing opencode/agy semantics preserved; pi/claude brought up.
- **Seen ids:** every adapter persists bounded seen ids (`max` default 8192). Restart: reload cursors+seen under lock; drop already-seen; never replay acked event.
- **Cursor:** per watch key. Monotonic advance only after durable store.
- **Locking:** all mutating state ops acquire `state.lock` (short hold, timeout 5s, stale takeover by dead pid or age>30s). Required for agy seat-shared mode; harmless/safe for others.
- **Seat-shared agy mode:** when `MCP_EVENTS_STATE_DIR` is set, agy adapter selects stable seat key (signature of configured watches, not conversationId) and collapses conversation records as today. Shared dir contains one state layout; lock+seen prevent redelivery across conversationId changes.
- **Versioning:** every JSON file has `v:1`. Unknown `v` => hard error (no silent parse). Migration writes `layout.json`.

### 2.3 Migration (no replay)

Migration runs in core at adapter startup, before watch clients begin delivering:

1. **Detect** legacy files in stateDir: pi `flywheel-events.json` / `*.cursors.json` / `*.watches.json`; opencode `<hash>.watch.json` + KV snapshot absence/presence; claude `.watches.json`/`.cursors.json`; agy `.cursors.json` with/without `deliveredIds`.
2. **Lock** `state.lock`.
3. **Read legacy** via compat readers (read-only). Build canonical in-memory state: watches, cursors, seen ids, pending/inflight where available.
4. **Normalize**: if legacy had cursor but no seen ids, keep cursor and set seen empty; mark `migration.json` with `seen_incomplete=true` for observability. Do **not** rewind cursor. Where opencode/agy seen exists, copy exactly (bounded).
5. **Write v1 layout** atomically (temp+fsync+rename). Write `layout.json` and `migration.json`.
6. **Leave legacy files** untouched in first cutover; optional cleanup command later. New writes only go to v1 files.
7. **Idempotent**: if `layout.json.v==1`, skip.

Proof: fixture-based migration tests per adapter; restart-after-migration test asserts no replay of already-acked ids (and documents cursor-only legacy boundary case).

### 2.4 Flywheel integration changes

| Area | Change | Owner |
|---|---|---|
| `proof.toml` | replace 4 sibling pins with one `[[sibling]] path="../mcp-events" rev="..."` | L4 |
| `scripts/plugin-pins.sh` | `PLUGIN_NAMES` becomes adapter-aware for one repo; build once (`npm ci && npm run build`) in archive; copy adapter install artifacts to existing per-harness install paths; keep agy backup/mirror/legacy relocation behavior | L4 |
| `src/events_proof.rs` | collapse 4 verify fns into one `verify_mcp_events_state()` reading v1 layout; keep compat read during migration window behind explicit flag/version check; same `DeliveryReceipt` shape | L4 |
| `src/harness_registry.rs` | plugin kinds can remain host labels, but proof record path becomes `state/layout.json` or `state/load-marker.json`+v1 files; `EventsPlugin` variants map to adapter id | L4 |
| spawn/seat env | no contract change for seat env names; adapters keep reading existing env vars (`MCP_EVENTS_CONFIG`, `MCP_EVENTS_STATE_DIR`, `PI_MCP_EVENTS_CONFIG`, etc.) | L2/L3/L4 |

### 2.5 Delivery semantics / urgent

- Default: no wake limits for fleet seats. Any limit configurable and never "stop until user types".
- Urgent mapping (document in conformance):
  - opencode: `sessionDelivery steer` (strongest).
  - pi: `deliverAs steer` where supported by host; fallback followUp.
  - agy: hook `injectSteps`/force continue semantics.
  - claude: channel/lease; **no native steer** — document gap; doorbell urgent ring remains fallback.
- Store-before-ack and bounded seen ids in core; adapter may not bypass.

## 3. Lane split (parallel, clear ownership)

| Lane | Scope / file ownership | Depends on | Land order | Proof |
|---|---|---|---|---|
| **L0 Plan** (this) | `docs/plans/mcp-events-unify.md` | none | now | doc committed, brief mailed |
| **L1 Core** | `packages/core/**`, `docs/conformance.md`, `docs/state-layout.md`, migration fixtures, TLA+ model/specs | L0 | 1 | `npm test` core; property/unit tests for seen no-repeat/no-loss; store-before-ack crash-point test; migration fixture tests for 4 legacy layouts; verify-formal model passes |
| **L2 Adapters: pi+claude** | `adapters/pi/**`, `adapters/claude/**`, their plugin manifests/build outputs | L1 state/API contract | 2 (parallel with L3) | adapter unit/integration tests; `claude plugin validate`; pi integration tests; legacy->v1 migration tests; no npm upstream dep in claude |
| **L3 Adapters: opencode+agy** | `adapters/opencode/**`, `adapters/agy/**` | L1 | 2 (parallel with L2) | adapter tests; opencode build/check; `agy plugin validate --strict`; seat-shared lock+delivered-ids regression; queue|steer preserved |
| **L4 Flywheel cutover** | `proof.toml`, `scripts/plugin-pins.sh`, `src/events_proof.rs`, `src/harness_registry.rs`, spawn/install docs, mutation specs | L1 schema frozen, L2+L3 artifact paths stable | 3 | `mbx test -p flywheel events_proof*`; `bash scripts/plugin-pins.sh` temp install; mutation spec RED on prod; fresh 4-harness `live_events_delivery`; e2e-live |

Parallelism: L2 and L3 run concurrently after L1 publishes core package/API and fixture schema. L4 starts wiring against contract/mocks, lands after L2/L3 green.

## 4. Test / proof matrix

Bead verify: `bash scripts/verify-mutations.sh scripts/mutations/bd-events-plugins-uniform.spec.sh && bash scripts/verify-formal.sh && FLYWHEEL_LIVE_E2E=1 bash scripts/e2e-live.sh`

Per-scope minimum:
- **Core:** unit tests for v1 read/write/fsync/lock; seen bounded dedup; restart no-repeat; store-before-ack before cursor advance.
- **Migration:** fixtures from pi/opencode/claude/agy old layouts; idempotent rerun; cursor-only legacy case reported, not rewound.
- **Adapters:** host delivery contract tests (opencode queue/steer, claude hook continue, agy injectSteps/seat-shared, pi followUp/steer capability).
- **Flywheel:** `events_proof` verifier tests for v1 layout and compat reader; plugin-pins install/check; mutation spec per scope item RED on prod.
- **Formal:** TLA+ model for seen-id persistence+restart: invariants NoRepeat, NoLoss (for durably acked/stored boundary defined), broken cfgs for missing seen persist / ack-before-store / missing lock.
- **Live:** `live_events_delivery` fresh spawns all four harnesses, no repeat after restart (tighten from "at most one repeat" once all four persist seen ids).

## 5. Risks / decisions to confirm

- **StateDir canonical path:** opencode currently mixes KV + snapshot file; v1 layout should make stateDir canonical and KV optional cache. Confirm before L3.
- **Claude no-steer gap:** cannot fully equalize; document and keep doorbell fallback.
- **Compat window:** how long flywheel verifier reads legacy layouts. Recommend one release/cutover window, then delete compat.
- **Old repos:** keep in place, not deleted; README points to `../mcp-events`; proof.toml/plugin-pins stop reading them.
- **Package names/publish:** keep private workspace packages unless release needed; install is by built artifact copy, not npm publish.

## 6. Next action

If this plan is accepted, start **L1 Core** in `../mcp-events` (new repo) with state schema v1 + migration fixtures + seen-persistence TLA+ skeleton, then fan out L2/L3.
