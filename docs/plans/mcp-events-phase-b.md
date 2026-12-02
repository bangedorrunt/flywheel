# Plan: MCP Events Phase B — pure folds + one store interpreter (bd-alfv0)

**Bead:** `bd-alfv0` (Phase B)
**Mode:** plan only, no code. User-approved with the five changes below.
**Laws:** `effect-oriented` principle 13 (a long-lived program is a fold over
messages; pure fold, commands as values, interpreter at the edge; no second
store beside the model) and the `elm-effect` carrier shape (model/msg/commands;
sagas/listeners that start work the fold did not return are rejects).
**Decided:** folds live in `packages/core/src/fold/`; batches are
descriptors-only (no payloads cross the fold boundary); the pi/claude
session-state collapse stays in Phase B.

## 0. Goal

Move session state, delivery, watch lifecycle, and the client protocol loop
into core as three pure folds with one store interpreter, deleting the four
per-adapter implementations. After Phase B, adapters keep exactly two things:
Offer rendering and host events. Same message log in gives same commands out —
replay-tested, TLA-backed.

Non-goals: protocol/wire changes; toron changes; unifying the four host
transports (MCP tools, IPC, hooks, relay stay per-adapter); upstream pushes.

## 1. Inventory (as-is, inspected this tree)

Delivery/inbox today (four implementations of the same lifecycle):

| Adapter | File(s) | Shape |
|---|---|---|
| agy | `adapters/agy/src/host/delivery.ts` (493 lines) | `offered -> claimed -> done`, fenced claims per batch, renewal timer, parked-waiter priority, byte trim |
| pi | `adapters/pi/src/conversation.ts` (71) | pending + flush, host-confirm before ack |
| claude | `adapters/claude/src/delivery.ts` (273) + `manager.ts` | relay/hook/batch variants |
| opencode | `adapters/opencode/src/state.ts` (343) | claim/session binding, now on fenced core ops |

Session state: pi + claude share identical 446-line `session-state.ts` copies
(P9: move one into core); agy `SessionState` (498, fenced claims, reseed on
degrade); opencode `WatchStore`. All four sit on core `StateStore`.

Watch lifecycle: persisted `WatchPhase`/`WatchStatus` already in core
`types.ts`. The *runtime* lifecycle lives incoherently in each manager.

Client protocol loop: `packages/core/src/client.ts` poll/push/webhook —
cursor, status, seen, gaps, healthy, pages, rediscovered live in closures;
deliver-then-advance written three times (poll ~line 408, catch-up/push
~line 458, gap path ~line 462); `performance.now`-style clocks and
`Math.random` read inside the loop.

## 2. Fold 1 — DeliveryFold (pure, no I/O)

`packages/core/src/fold/delivery.ts`, zero node imports. Items cross as
descriptors; rendering stays adapter-side keyed by id.

```ts
type ClaimId = string & {readonly brand: unique symbol};
type ItemId = string & {readonly brand: unique symbol};

type ItemDescriptor = {
  id: ItemId;
  watch: string;
  kind: 'event' | 'gap' | 'status';
  byteLength: number;
};

type HeldItem = {item: ItemDescriptor; claimId: ClaimId};
type BatchView = {
  batchId: string;
  itemIds: ItemId[];
  claims: ReadonlyArray<{claimId: ClaimId; itemIds: ReadonlyArray<ItemId>}>;
};

/** One record whose parts are each exact: at most one offered batch (the
 * relay protocol offers one at a time), any number handed off, both parts
 * coexisting as they do today. No boolean soup, no impossible states. */
type DeliveryModel =
  | {
      kind: 'open';
      held: HeldItem[];
      parkedWaiters: number;
      offer: {kind: 'none'} | {kind: 'offered'; batch: BatchView};
      handedOff: BatchView[];
    }
  | {kind: 'closed'};

type DeliveryMsg =
  | {type: 'items.stored'; items: ItemDescriptor[]; claimId: ClaimId}
  | {type: 'drain.requested'; maxEvents: number; maxBytes: number}
  | {type: 'offer.requested'}
  | {type: 'batch.acked'; batchId: string}
  | {type: 'batch.released'; batchId: string}
  | {type: 'claim.probeFailed'; claimId: ClaimId}
  | {type: 'claim.renewed'; claimId: ClaimId}
  | {type: 'timer.elapsed'; tag: 'renew'}
  | {type: 'waiter.parked'} | {type: 'waiter.unparked'}
  | {type: 'closed'};

type DeliveryCmd =
  | {type: 'store.claim'; owner: string; max: number; ceilingMs: number}
  | {type: 'store.ack'; claimId: ClaimId; itemIds: ItemId[]}
  | {type: 'store.release'; claimId: ClaimId}
  | {type: 'store.renew'; claimId: ClaimId}
  | {type: 'store.dropStatus'; claimId: ClaimId; itemIds: ItemId[]}
  | {type: 'timer.schedule'; tag: 'renew'; ms: number}
  | {type: 'timer.cancel'; tag: 'renew'}
  | {type: 'notify.text'; text: string}
  | {type: 'respond.batch'; batch: BatchView}
  | {type: 'respond.empty'; reason: string};

declare function deliveryFold(model: DeliveryModel, msg: DeliveryMsg): {
  model: DeliveryModel; cmds: DeliveryCmd[];
};
```

Rules the fold owns: status items drop immediately; byte trim keeps leftovers
held; held/offered serve only while every backing claim probes live
(`claim.probeFailed` drops, never re-serves); ack fans out per claim-subset;
renewal covers the offer-to-ack hold; a batch whose claim died is dropped.
Deterministic batch ids from (scope, item keys) stay in the fold.

Notices live outside this model: a tiny `NoticeFold` (bounded queue,
drop-oldest, take clears) composes alongside it; the delivery fold emits
`notify.text` commands. No `notices` field, no flag soup.

Persistence is a fold decision (§4), not interpreter policy:

```ts
type Persistence =
  | {kind: 'durable'}
  | {kind: 'degraded'; warning: {code: string; operation: string; message: string}};
```

`store.failed {error, readableQueue}` moves `durable -> degraded` and emits
`notify.text` + `store.reseed {items}` + `timer.schedule {tag: 'store-retry'}`;
on the retry tick the fold re-emits the pending store command. The
interpreter executes (fresh seat store, reseed, retry) but never decides —
no swaps, no silent retries on its own. Success reports `store.ready` and
the fold returns to `durable`.

## 3. Fold 2 — WatchLifecycleFold (pure, no I/O)

States carry their data; backoff policy (cap, base, ceiling) lives in the
fold and reads the failure count from the state. Every message that needs
time carries `nowMs`; jitter arrives as `jitter01` (interpreter RNG, recorded
in the log, so replay stays deterministic).

```ts
type WatchRuntimeState =
  | {state: 'idle'}
  | {state: 'starting'; attempt: number}
  | {state: 'running'; sinceMs: number}
  | {state: 'catchingUp'; untilMs: number}
  | {state: 'failed'; reason: string; retryable: boolean; failures: number; retryAtMs: number}
  | {state: 'stopped'}
  | {state: 'expired'; atMs: number};

type WatchLifecycleMsg =
  | {type: 'start.requested'; nowMs: number}
  | {type: 'client.connected'; nowMs: number}
  | {type: 'catchup.needed'; untilMs: number}
  | {type: 'catchup.done'; nowMs: number}
  | {type: 'client.failed'; reason: string; retryable: boolean; nowMs: number; jitter01: number}
  | {type: 'expiry.armed'; atMs: number} | {type: 'expiry.fired'; nowMs: number}
  | {type: 'stop.requested'}
  | {type: 'retry.elapsed'; nowMs: number}
  | {type: 'config.changed'};

type WatchLifecycleCmd =
  | {type: 'client.start'} | {type: 'client.stop'}
  | {type: 'timer.schedule'; tag: 'retry' | 'expiry'; ms: number}
  | {type: 'persist.phase'; phase: WatchPhase; status: WatchStatus}
  | {type: 'notify.text'; text: string};

declare function watchLifecycleFold(
  model: WatchRuntimeState, msg: WatchLifecycleMsg,
): {model: WatchRuntimeState; cmds: WatchLifecycleCmd[]};
```

Retry time is computed in the fold:
`retryAtMs = nowMs + min(cap, base * 2^failures) * jitter01`, all inputs
from the message or the state — no clock reads, no hidden randomness.
One instance per watch; core ships the supervisor reduce
(`Map<watchId, WatchRuntimeState>` + routing). Illegal transitions are
unrepresentable. Expiry arming and catch-up move out of the four managers.

## 4. Fold 3 — ClientProtocolFold (pure, no I/O)

Takes over the `client.ts` poll/push/webhook loop: cursor, status (a sum),
seen (bounded), gaps, pages, and rediscovered become model data;
deliver-then-advance is written once.

```ts
type ClientStatus =
  | {state: 'starting'}
  | {state: 'active'; sinceMs: number; healthy: boolean}
  | {state: 'retrying'; retries: number; retryAtMs: number}
  | {state: 'stopped'}
  | {state: 'failed'; reason: string};

type ClientModel = {
  cursor: string | null;
  status: ClientStatus;
  seenIds: BoundedSet<string>;
  pendingGaps: string[];
  pages: number;
  rediscovered: boolean;
  /** Webhook-only: grant refresh timing. Absent for poll/push transports. */
  webhook: {grantRefreshAtMs: number} | undefined;
};

type ClientMsg =
  | {type: 'poll.page-requested'; nowMs: number}
  | {type: 'stream.active'; next: string | null; truncated: boolean; nowMs: number}
  | {type: 'stream.event'; event: EventDescriptor}
  | {type: 'heartbeat'; next: string; nowMs: number}
  | {type: 'grant.received'; refreshInMs: number | null; nowMs: number}
  | {type: 'failed'; error: string; retryable: boolean; nowMs: number; jitter01: number}
  | {type: 'tick'; nowMs: number};

type ClientCmd =
  | {type: 'transport.fetchPage'; cursor: string | null}
  | {type: 'transport.openStream'; cursor: string | null}
  | {type: 'deliver.observation'; observation: ObservationDescriptor}
  | {type: 'checkpoint.write'; cursor: string | null}
  | {type: 'timer.schedule'; tag: 'retry' | 'refresh'; ms: number}
  | {type: 'notify.status'; status: ClientModel['status']};
```

Reconnect delay (floor + backoff + injected randomness, per C12) is fold
math over the `retrying` variant's count and the message's `jitter01` — the
interpreter supplies randomness, never the fold. Deliver-then-advance
ordering is a fold rule, stated once, tested by replay.

## 5. The one store interpreter (edge, in core)

`packages/core/src/fold/interpreter.ts`. Owns the `StateStore` handle, the
lock, the injected clock, and the timers. It executes store/timer arms of
all three folds' commands and feeds outcomes back as messages:

- `store.*` → `StateStore` ops (claim/ack/release/renew/dropStatus/reseed).
  Degrade/reseed/retry execute here but only on fold orders (§2).
- `timer.schedule/cancel` → real timers; fire → `timer.elapsed` /
  `retry.elapsed` / `tick`. Renewal cadence stays `min(ceiling/3, 30s)`.
- `client.start/stop`, `persist.*`, `notify.*`, `respond.*`, `transport.*`,
  `deliver.*`, `checkpoint.*` are **HostArms** — the interpreter takes them
  as callbacks, so core never imports a transport. This seam is the only
  place host code runs, and it runs only what a fold returned.
- No second store beside the model (law 13): `StateStore` files are the
  system of record; fold models are ephemeral mirrors. The interpreter
  never invents persistence.

## 6. What each adapter keeps

- **Offer rendering**: agy `renderBatch` text, pi custom-message text, claude
  render, opencode sums/status values. Signature `(items) -> string` over
  full observations fetched by id; pure functions, unit-tested per host.
- **Host events**: MCP tool handlers, IPC hook/relay transport, Antigravity
  hook return shapes, status snapshots, user notices. These translate host
  arrivals into fold messages and hand fold-returned `respond.*`/client
  arms to the transport.
- Everything else deletes: per-adapter claim tracking, renewal timers,
  staleness math, reseed-on-degrade, watch phase machines, client loop
  closures.

## 7. Migration order (tree green at each step)

Start with **agy-first**: agy is fully on fenced core ops with no remaining
file hacks, so the fold starts where the core contract is already exact;
pi/claude still carry P1 file writers RedGlacier is actively deleting, and
landing a fold underneath that churn would collide.

1. Core fold package (delivery + notice + watch + client folds, replay
   tests), no callers. Gate: new tests pass, full suite green.
2. Agy `Delivery` delegates to `DeliveryFold` (thin wrapper keeps the
   `Batch` surface; interpreter wired with agy `HostArms`). Gate: agy
   suite + e2e green, then delete agy's delivery internals.
3. pi, 4. claude, 5. opencode onto the delivery fold one at a time, same
   gate each; delete each adapter's delivery implementation in its own step.
4. Agy watch lifecycle onto the fold; then pi, claude, opencode; delete
   each manager's phase machine in its own step.
5. Client loop: prove the client fold against core's own test doubles
   first, then switch adapters' `EventsClient` usage one at a time
   (delivery fold proven first — client fold reuses its claim discipline).
6. Collapse pi/claude `session-state.ts` copies onto the core session
   facade (P9) now that both speak only fold messages + interpreter.
7. Remove deprecated core aliases (C10 step 3, C11 required `watchKey`,
   owner-only renew/ack removal) once no caller uses them.

Each step is one commit: typecheck everywhere + all suites green.

## 8. TLA+ model to extend

Extend `SeenPersistence.tla` (do not start a second model):

- Claim identities: replace per-bridge claim sets with claim records
  `{id, owner, itemIds, ceiling}` and model `releaseClaim` /
  fenced `acknowledgeClaim` / fenced `renewClaim` including pid adoption
  on resume.
- New bug variant `stale-ack-accepted`: ack without the liveness+ownership
  check. The model must show `NoRepeat` fails with it and holds without —
  proving the fence matters, not just that it exists.
- Heartbeat: model the holder timer as state that must refresh before the
  horizon, with crash stopping it; prove a stalled-but-live holder is never
  taken over (safety) while contenders get a typed timeout (liveness split).

Fold determinism (same message log → same commands) is a TS replay test,
not a TLA obligation.

## 9. Tests

- **Replay**: fixed message logs (drain/ack/release/expiry interleavings,
  offer-while-two-handed-off-then-ack-one, crash-before-ack,
  successor-takeover, reseed-after-degrade, client reconnect with injected
  jitter) assert the exact command list. Same log,
  same commands — no clock, no RNG, no I/O in the fold tests; time and
  randomness arrive only in messages.
- **Interpreter**: substituted `StateStore` (fake dir) + fake clock + fake
  timers + scripted RNG; success / write-failure / hang / never-renew /
  failure-storm / construction-failure scenarios (effect-oriented law 8).
  Assert attempt counts, loser cancellation, and cleanup on every outcome.
- **Parity**: existing suites (agy/pi/claude/opencode vitest, conformance,
  e2e bundles) stay green at every migration step; the e2e crash hooks
  (T1) kill at each new interpreter boundary.
- **No flaky-green**: failing tests are fixed, never re-run into passing.
