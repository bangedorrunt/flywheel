# Plan: MCP Events Phase B — pure folds + one store interpreter (bd-alfv0)

**Bead:** `bd-alfv0` (Phase B)
**Mode:** plan only, no code. Goes to the user for approval before any code.
**Laws:** `effect-oriented` principle 13 (a long-lived program is a fold over
messages; pure fold, commands as values, interpreter at the edge; no second
store beside the model) and the `elm-effect` carrier shape (model/msg/commands;
sagas/listeners that start work the fold did not return are rejects).

## 0. Goal

Move session state, delivery, and watch lifecycle into core as two pure folds
with one store interpreter, deleting the four per-adapter implementations.
After Phase B, adapters keep exactly two things: Offer rendering (batch text
per host) and host events (transports, hooks, status). Same message log in
gives same commands out — replay-tested, TLA-backed.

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
degrade); opencode `WatchStore`. All four sit on core `StateStore` (fenced
`claimId` claims, scoped dedupe, seq roll-forward, `replacePendingItems`,
`saveWatchOverrides`, `bindClaimSession`).

Watch lifecycle: persisted `WatchPhase`/`WatchStatus` already in
`packages/core/src/state/types.ts`. The *runtime* lifecycle
(`idle, starting, running, catchingUp, failed, stopped, expired`) lives
incoherently in each manager (agy `ConversationWatchManager`,
claude `manager.ts`, pi extension, opencode manager).

## 2. Fold 1 — DeliveryFold (pure, no I/O)

Lives in core (new `packages/core/src/fold/delivery.ts`, zero node imports).
The fold never sees payloads: items enter as descriptors; rendering stays
adapter-side keyed by id.

```ts
type ClaimId = string & {readonly brand: unique symbol};
type ItemId = string & {readonly brand: unique symbol};

type ItemDescriptor = {
  id: ItemId;
  watch: string;
  kind: 'event' | 'gap' | 'status';
  byteLength: number;
};

type BatchView = {
  batchId: string;
  itemIds: ItemId[];
  claims: ReadonlyArray<{claimId: ClaimId; itemIds: ReadonlyArray<ItemId>}>;
};

type DeliveryModel = {
  held: ReadonlyArray<{item: ItemDescriptor; claimId: ClaimId}>;
  offered: BatchView | undefined;
  claimed: ReadonlyMap<string, BatchView>;
  parkedWaiters: number;
  closed: boolean;
  notices: ReadonlyArray<string>;
};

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
  | {type: 'notice.added'; text: string} | {type: 'notices.taken'}
  | {type: 'closed'};

type DeliveryCmd =
  | {type: 'store.claim'; owner: string; max: number; ceilingMs: number}
  | {type: 'store.ack'; claimId: ClaimId; itemIds: ItemId[]}
  | {type: 'store.release'; claimId: ClaimId}
  | {type: 'store.renew'; claimId: ClaimId}
  | {type: 'store.dropStatus'; claimId: ClaimId; itemIds: ItemId[]}
  | {type: 'timer.schedule'; tag: 'renew'; ms: number}
  | {type: 'timer.cancel'; tag: 'renew'}
  | {type: 'respond.batch'; batch: BatchView}
  | {type: 'respond.empty'};

declare function deliveryFold(model: DeliveryModel, msg: DeliveryMsg): {
  model: DeliveryModel; cmds: DeliveryCmd[];
};
```

Rules the fold owns (moved verbatim from today's agy/pi/claude logic):
status items drop immediately via `store.dropStatus`; byte trim keeps
leftovers held; held/offered serve only while every backing claim probes
live (probe failure emits `claim.probeFailed` handling: drop, never serve);
ack fans out per claim-subset; renewal covers the offer-to-ack hold; a
batch whose claim died is dropped, never re-served. Deterministic batch ids
from (scope, item keys) stay in the fold (pure hash, no clock).

## 3. Fold 2 — WatchLifecycleFold (pure, no I/O)

```ts
type WatchRuntimeState =
  | 'idle' | 'starting' | 'running' | 'catchingUp'
  | 'failed' | 'stopped' | 'expired';

type WatchLifecycleMsg =
  | {type: 'start.requested'} | {type: 'client.connected'}
  | {type: 'catchup.needed'} | {type: 'catchup.done'}
  | {type: 'client.failed'; error: string; retryable: boolean}
  | {type: 'expiry.armed'; atMs: number} | {type: 'expiry.fired'}
  | {type: 'stop.requested'} | {type: 'retry.elapsed'}
  | {type: 'config.changed'};

type WatchLifecycleCmd =
  | {type: 'client.start'} | {type: 'client.stop'}
  | {type: 'timer.schedule'; tag: 'retry' | 'expiry'; ms: number}
  | {type: 'persist.phase'; phase: WatchPhase; status: WatchStatus}
  | {type: 'diag.emit'; text: string};

declare function watchLifecycleFold(
  model: WatchRuntimeState, msg: WatchLifecycleMsg,
): {model: WatchRuntimeState; cmds: WatchLifecycleCmd[]};
```

One fold instance per watch; core also ships the supervisor reduce
(`Map<watchId, WatchRuntimeState>` + routing). Backoff policy (cap, base,
ceiling — per effect-oriented law 10) is fold data, not adapter code.
Expiry arming and catch-up transitions move out of the four managers into
this table; illegal transitions are unrepresentable (unknown msg/state
pairs return no cmds and keep state).

## 4. The one store interpreter (edge, in core)

`packages/core/src/fold/interpreter.ts`. Owns the `StateStore` handle, the
lock (via `withLock` inside the store), the injected clock, and the timers.
It executes `DeliveryCmd`/`WatchLifecycleCmd` store/timer arms and feeds
outcomes back as messages:

- `store.claim` → `claimPending` → `items.stored` (with the core claim id).
  Degrade + reseed policy (today's agy G2) lives here once: on
  `StateWriteFailed`, swap to a fresh seat store, reseed queued items,
  retry the command. One policy, not four.
- `store.ack` → `acknowledgeClaim` (fenced; throws stay typed failures,
  never collapse into defects — law 2).
- `store.release` → `releaseClaim(claimId, owner)`; `store.renew` →
  `renewClaim(owner, claimId)`; probe failure → `claim.probeFailed`.
- `timer.schedule/cancel` → real timers; fire → `timer.elapsed` /
  `retry.elapsed`. Renewal cadence stays `min(ceiling/3, 30s)`.
- `client.start/stop`, `persist.phase`, `diag.emit`, `respond.*` are
  adapter-implemented arms: the interpreter interface takes them as
  callbacks (`HostArms`), so core never imports a transport. This is the
  only seam where host code runs, and it runs only what the fold returned.

No second store beside the model (law 13): the `StateStore` files are the
system of record; the fold model is an ephemeral delivery mirror. The
interpreter never invents persistence — every mutation flows through a
command the fold emitted.

## 5. What each adapter keeps

- **Offer rendering**: agy `renderBatch` text, pi custom-message text, claude
  render, opencode sums/status values. Signature: `(items) -> string` over
  full observations fetched by id; pure functions, unit-tested per host.
- **Host events**: MCP tool handlers, IPC hook/relay transport, Antigravity
  hook return shapes, status snapshots, user notices. These translate host
  arrivals into `DeliveryMsg`/`WatchLifecycleMsg` and hand fold-returned
  `respond.*`/client arms to the transport.
- Everything else deletes: per-adapter claim tracking, renewal timers,
  staleness math, reseed-on-degrade, watch phase machines.

## 6. Migration order (tree green at each step)

1. Core fold package + replay tests, no callers. Gate: new tests pass,
   full suite green.
2. Agy `Delivery` delegates to `DeliveryFold` (thin wrapper keeps the
   `Batch` surface; interpreter wired with agy `HostArms`). Gate: agy
   suite + e2e green, then delete agy's claim/renewal internals.
3. pi, 4. claude, 5. opencode onto the delivery fold one at a time, same
   gate each; delete each adapter's delivery implementation in its own step.
6. Watch fold + supervisor in core with replay tests, no callers.
7. Agy watch lifecycle onto the fold; then pi, claude, opencode; delete
   each manager's phase machine in its own step.
8. Collapse pi/claude `session-state.ts` copies onto the core session
   facade (P9) now that both speak only fold messages + interpreter.
9. Remove deprecated core aliases (C10 step 3, C11 required `watchKey`,
   owner-only renew/ack removal) once no caller uses them.

Each step is one commit: typecheck everywhere + all suites green, per the
Phase A gate.

## 7. TLA+ model to extend

Extend `SeenPersistence.tla` (do not start a second model):
- Claim identities: replace per-bridge claim sets with claim records
  `{id, owner, itemIds, ceiling}` and model `releaseClaim`/`acknowledgeClaim`/
  fenced `renewClaim` including pid adoption on resume.
- New bug variant `stale-ack-accepted`: ack without the liveness+ownership
  check. The model must show `NoRepeat` fails with it and holds without —
  proving the fence matters, not just that it exists.
- Heartbeat: model the holder timer as a state that must refresh before the
  horizon, with crash stopping it; prove a stalled-but-live holder is never
  taken over (safety) while contenders get a typed timeout (liveness split).

Fold determinism (same message log → same commands) is a TS replay test,
not a TLA obligation.

## 8. Tests

- **Replay**: fixed message logs (drain/ack/release/expiry interleavings,
  crash-before-ack, successor-takeover, reseed-after-degrade) assert the
  exact command list. Same log, same commands — no clock, no I/O in the
  fold tests; fake clock injected at the interpreter boundary only.
- **Interpreter**: substituted `StateStore` (fake dir) + fake clock + fake
  timers; script success / write-failure / hang / never-renew scenarios
  (effect-oriented law 8).
- **Parity**: existing suites (agy/pi/claude/opencode vitest, conformance,
  e2e bundles) stay green at every migration step; the e2e crash hooks
  (T1) kill at each new interpreter boundary.
- **No flaky-green**: failing tests are fixed, never re-run into passing.

## 9. Open questions for approval

1. Fold package home: new `packages/core/src/fold/` vs new top-level
   `packages/fold/` (recommend the former — one version line, one pin).
2. `BatchView` without payloads forces adapters to refetch items by id for
   rendering; alternative is descriptors carrying a `byteLength` plus an
   opaque payload reference. Recommend descriptors-only (keeps folds
   host-agnostic).
3. Whether P9's session-state collapse (step 8) stays in Phase B or moves
   to C — recommend staying: it is the same delete-duplication motion.
