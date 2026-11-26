# ADR-0024: Wake Claim Intent and Owner-Tagged Replay

- **Status:** Accepted (`bd-svw08`; captain ruling 2026-11-26)
- **Date:** 2026-11-26
- **Context:** `wake_rung::claim` (`src/wake_rung.rs:48`) creates an O_EXCL marker before the doorbell journals or sends a wake prompt (bd-tdpix). If the process dies after that claim and before the sink send, the marker remains. The unpulled mail is fetched again, loses the claim, and produces no prompt until the 24 h sweep clears the marker. That breaks at-least-once (bd-jcys) for that wake. The rule that fixed the earlier six-vs-three finding stands: this ADR does not loosen A1 or the restart-equivalence invariant; it adds the missing durable state.

## Decision

Adopt option (a): journal a claim-intent row BEFORE the marker is created, record the owner in the marker, and on `Brain::new` refold owed intents and re-emit them through the normal budget gate unless a terminal row shows the wake finished.

1. **Claim intent is a journaled live effect.** One new append per decided wake, written before `Host::claim_wake` runs. The row carries `event_id`, `pin` and `line`. The `Prompt` action shape at `crates/doorbell-rt/src/brain.rs:1534` gains `event_id`; rows written before this change have no `event_id` and are ignored by the resume fold. The `Resume {redelivered: N}` row shape is unchanged; its count still includes executed prompts.

2. **Marker carries an owner.** Our markers contain the workspace name. `claim` remains O_EXCL; existing content is never parsed by us or by the pi extension. `extensions/pi-flywheel-events/src/claim.ts:20` uses `fs.openSync(path, "wx")` and treats `EEXIST` as taken (`:24`); it never reads marker bytes, so an owner payload is compatible. A test proves a marker with arbitrary content is taken on both sides. The resume re-emission fires only when the marker owner equals our workspace. A marker owned by the pi extension, a native path or an unknown format reads as foreign and we stay silent, so the other claimer rings and there is no double ring.

3. **Replay goes through A1.** Owed wakes re-enter `gated` (`brain.rs:1391`) like any other prompt. If the window is full the wake stays owed and is retried on later Sweeps from the in-memory owed map refolded once at `Brain::new`; it is never dropped and never forced past the gate. One crash loop therefore cannot become a ring storm. This reuses the windowed A1 proof from bd-y5dvc.11's combined-trace simulation rather than adding a bypass.

4. **Every intent reaches exactly one terminal row.** `Delivered`, `Shed`, `Released` or `Expired`. A wipe of the marker after a shed or undelivered outcome is option (b) and stays out of this ADR's scope except as a future follow-up; it cannot fix a crash window because a dead process runs no outcome handler. Sweep closes stale intents with the same 24 h TTL and no new filesystem reads per sweep.

5. **At-least-once, with an honest duplicate window.** Crash after the sink accepted the intent but before its `Delivered` row is journaled causes one re-emission and therefore two rings. Between loss and duplicate we choose duplicate. A `Sent` row written immediately after a `Queued` outcome narrows the window; a transaction across marker, journal and pane does not exist, so exactly-once is not claimed.

## Consequences

- One extra journal append per decided wake; no extra reads per sweep. A test counts appends per wake before and after.
- The journal gains an `event_id` key on `Prompt` actions; older rows stay readable and are ignored by the resume fold.
- A crash loop stays bounded by the A1 window and by the 24 h expiry.
- `wake_rung` markers stop being content-free for our own claims; consumers that parse them must treat any non-empty content as opaque.

## Non-goals

- No exactly-once delivery and no transaction across marker, journal and pane.
- No change to the `Resume {redelivered: N}` row shape or the `count_journaled_prompts` count semantics.
- No new dependency, no change to the 24 h TTL, no new per-sweep filesystem read.
- Option (b) marker release on shed/undelivered is a separate bead if wanted.

## Implementation Plan

- **Affected paths:** `crates/doorbell-rt/src/{brain.rs,host.rs,sinks.rs}`, `src/{wake_rung.rs,doorbell_host.rs}`, `src/elm/wake_claim_statechart.rs` plus the workflow catalog entry, `tests/conformance_wake_claim.rs`, `crates/doorbell-rt/src/effect_trace.rs`, `.agents/skills/verify-protocol-tla/models/{WakeClaim.tla,WakeClaim.cfg,WakeClaim.broken-*.cfg}`.
- **Pattern:** follow `tests/conformance_deferred_queue.rs` for the `everystate conform` trace test and `src/elm/result_mail_statechart.rs` for the `StatechartDefinition` registration.
- **Order:** commit the ADR and the TLA+ model first, then the code in small buildable slices. Never loosen an existing assertion or mutation needle to make a new test pass.

### Statechart states

`Free`, `ClaimIntent`, `Claimed`, `Decided`, `Durable`, `Queued`, `Owed`, `Delivered`, `Shed`, `Released`, `Expired`. Events: `Watch`, `Claim`, `Journal`, `Fsync`, `Enqueue`, `Receipt`, `Shed`, `Absent`, `Crash`, `Resume`, `ForeignClaim`, `Sweep`. Final states: `Delivered`, `Released`, `Expired`.

### TLA+ invariants and broken configs

Hand-written `WakeClaim.tla`, run with everystate 0.4.1 through `bash scripts/verify-formal.sh` (native, no Java). Every positive config passes; every broken config must fail with its named invariant.

- `NoLostWake` — a wake with a claim intent is delivered or re-emitted after `Resume`. `WakeClaim.broken-no-claim-intent.cfg` (`Bug = "no-claim-intent"`) writes the intent after the marker.
- `NoForeignRing` — re-emission is refused when the marker owner differs from ours. `WakeClaim.broken-ignore-owner.cfg` (`Bug = "ignore-owner"`).
- `NoReplayAfterDelivery` — a wake with a `Delivered` row is never re-emitted. `WakeClaim.broken-no-sent-row.cfg` (`Bug = "no-sent-row"`).
- `BoundedOwed` — every intent has exactly one terminal row and stale intents expire at the 24 h TTL. `WakeClaim.broken-no-expiry.cfg` (`Bug = "no-expiry"`).

### Tests and mutations

- Conformance over one real journal trace converted by `effect_trace.rs`.
- Crash-injection test `claim_crash_window`: crash at claim, journal, fsync and send; abandon without `Shutdown`; rebuild over the same journal and state dir; refetch once; assert one ring, one `Delivered` row and no extra budget spend. A second case with a foreign-owned marker asserts zero rings.
- One resume test over a pre-change journal (no `event_id`) asserts no replay.
- One append-count test asserts one intent append per decided wake and no growth per Sweep.
- Mutation spec: drop the intent row, drop the owner check, drop the `Delivered` gate, drop expiry (BoundedOwed); each RED.

## Verification

- [ ] `bash scripts/verify-formal.sh` passes positives and all four broken configs fail with their named invariant.
- [ ] `flywheel workflow verify` registers the new statechart and reports it reachable and able to finish.
- [ ] The TLA+ model header states that enqueue and the Sent row are one atomic step there; the real duplicate window is accepted at-least-once, not a model result. The crash-injection test asserts 1..=2 rings at the send step, never exactly one.
- [ ] `everystate conform` passes on one real converted journal trace.
- [ ] `mbx test -p doorbell-rt claim_crash_window` passes at all four crash points and the foreign-marker case.
- [ ] `mbx test -p doorbell-rt` shows no dropped assertion; A1 and restart equivalence stay green.
- [ ] Mutation spec is fully RED with control green; no test needle was loosened.
- [ ] Append count per wake is unchanged except the one intent row; no new per-sweep read.

## Related decisions

- ADR-0012 (doorbell as an independent plane), ADR-0016 (functional effect kernel — journal live effects before running them), bd-tdpix (one atomic claimer), bd-jcys (at-least-once), bd-y5dvc.11 (windowed A1 and restart equivalence).
