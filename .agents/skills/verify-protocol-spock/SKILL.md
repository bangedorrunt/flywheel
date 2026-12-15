---
name: verify-protocol-spock
description: Run flywheel's protocol models with Spock — toron job claim/lease/settle (fencing), the reconciler respawn's one-live-pane-per-pin plus reservation retention (ADR-0022 V11), the tracker CAS retry, and every other spec under spec/. Use whenever changing Journal::claim/settle/attempt fencing, job lifecycle handling, envpin respawn ordering, taken-name clearing, pin reservations on respawn, or the commit CAS loop.
---

# Verify Protocol Fences (`flywheel` + sibling `toron`)

`bash scripts/verify-spock.sh` checks every model under `spec/` with Spock and
asserts both directions: each `fixed` model holds, and every `bug_*` model (one
fence removed) fails on the invariant its `expect =` line names. It then checks
each recorded trace in `spec/traces/` against its spec's `fixed` model.
Read a counterexample from the `spock check` output: it prints the shortest
path to the violation, one action per step.

bd-82tyn retired the hand-written TLA+ models and the everystate runner
(`scripts/verify-formal.sh`). Every TLA+ model and every `broken-*.cfg` fixture
has a Spock port: the fixture `X.broken-y.cfg` is the model `bug_y` in the
spec `x.spock`, expecting the same invariant (snake_case).

## What is verified (a selection; `spock check spec/` runs all of them)

| Property | Spec | Bug models (each must fail on it) |
|---|---|---|
| `no_steal`: a live foreign lease is never stolen | `spec/journal/job_lease.spock` | `bug_steal` |
| `no_stale_settle`: a stale generation never settles | `spec/journal/job_lease.spock` | `bug_stale_settle` |
| `terminal_stable`: settled or failed work is never revived | `spec/journal/job_lease.spock` | `bug_revive_terminal` |
| `one_live_holder`: at most one live pane holds a pin (ADR-0022 V11) | `spec/fleet/respawn.spock` | `bug_claim_before_free` |
| `reservations_kept`: a respawn keeps the pin's reservations | `spec/fleet/respawn.spock` | `bug_drop_reservations` |
| `no_closed_row_lost`: a CAS retry never reverts a landed tracker row | `spec/journal/tracker_cas.spock` | `bug_stale_splice` |
| `bounded_retries` + temporal `termination`: retry loops end | `spec/journal/tracker_cas.spock` | none (a bound) |
| grant needs a complete, empty board | `spec/journal/reservation_board.spock` | `bug_truncated_grants`, `bug_no_refresh` |
| one ring per mail across routes | `spec/doorbell/events_dedupe.spock` | `bug_bus_id_only`, `bug_drain_skips_check`, `bug_ring_skips_check` |
| claim-watch: a pause never reopens or drops locks; verifier only on a legal close | `spec/fleet/flywheel_claim_watch.spock` | `bug_pause_reopens_and_drops_locks`, `bug_verifier_on_nonlegal_close` |

## How to run

```bash
bash scripts/verify-spock.sh                      # every model + every trace
spock check spec/                                 # models only
spock check spec/journal/tracker_cas.spock        # one spec, all its models
spock trace spec/journal/tracker_cas.spock spec/traces/TrackerCas.recorded.jsonl --model fixed
```

`spock trace` exits 0 when the trace conforms and 14 when no behaviour of the
model matches it. Unlike the old everystate `conform`, it checks every state
field an observation carries, not only action names; a field left out of an
observation is unknown and matches any value.

`FLYWHEEL_SPOCK` overrides the binary. `FLYWHEEL_SPOCK_SKIP_TEAR=1` skips the
Tear step when Tear or the sibling mcp-events checkout is absent.
`scripts/clean-proof.sh` runs `verify-spock` as part of the clean-export proof.

### Trace conformance (bd-uawqo, bd-svw08, bd-vk0do)

A model check verifies the model, not the Rust. Recorded runs of the real code
are checked against the models:

- Pure converters in `crates/doorbell-rt/src/effect_trace.rs` turn effect
  journal rows (DeferredQueue, WakeClaim) and CAS events (TrackerCas) into
  `spock trace` observations: `{"action", "args", "state"}`.
- Recorders: `tests/conformance_deferred_queue.rs`,
  `tests/conformance_wake_claim.rs`, the CAS race in `src/cmd/commit.rs`
  (`a_real_cas_retry_records_a_tracker_cas_trace`) and the brief book in
  `src/crew_briefs.rs` (`a_recorded_open_supersede_done_conforms`). Each run
  compares the real trace with its checked-in fixture and runs `spock trace`
  itself when the binary is on PATH (skipping with a note when it is not).
- Fixtures: `spec/traces/<Model>.recorded.jsonl` must conform;
  `spec/traces/<Model>.<bug>.jsonl` (a doctored step) must be rejected.
  `verify-spock.sh` discovers both kinds from the file names.
- AssignBrief: the book owns the live and retired briefs, so its
  observations carry `live` and `retired` and leave the grant and notice
  sets to the model. A newer brief retires the older brief and withdraws no
  one; the pin that lost the bead was told by `--reassign`
  (`retired_owner_told`), and the holder is never told to stand down
  (`holder_never_withdrawn`; `bug_withdraw_holder` is the old model's shape).

## Bounds, assumptions, limitations

- **Bounds**: two owners, small generation and time bounds (JobLease); one pin
  over panes `{old, new}` (Respawn); two landers, `MAX_RETRIES = 2`
  (TrackerCas). Small bounds keep each run under a second.
- **Abstractions**: time is a bounded tick; pane transport (hc/rex), mail and
  CLI serialization are out of scope; reservations are one abstract set.
- **What a passing check does NOT prove**: that the Rust matches the model
  beyond the recorded traces, or correctness beyond the bounds.

## Coverage record

| Code symbol | File | Spock action |
|---|---|---|
| `Journal::claim` / `check_claim` | `../toron/crates/toron-core/src/journal.rs`, `../elm-effect-rs/crates/elm-effect-journal/src/plan.rs` | `claim` |
| `Journal::settle` / `attempt` / `check_settle` | same | `settle` |
| `start_agent_with_taken_name_clear` | `src/main.rs` | `claim_new` guard, `free_old` |
| `envpin_hop_respawn` / `SiteHop` reroutes | `src/main.rs` | `spawn_new`, `claim_new`, `close_old` |
| `commit_tree` CAS loop | `src/cmd/commit.rs` | `cas_ok`, `cas_fail`, `exhaust` |
| `commit_blobs` splice closure, `tracker_blobs_for_bead` | `src/cmd/commit.rs`, `src/cmd/ship.rs` | `refresh` |
| `claim_watch_step_with_known`, `partition_ready`, `ReleaseReservations` | `src/durable.rs` | see `spec/fleet/flywheel_claim_watch.spock` |

## When to update

Update the spec and this table whenever: job fencing changes; terminal states
are added; respawn ordering changes; reservation hand-off on respawn changes;
the CAS loop changes. Add a `bug_*` model for every new fence, and regenerate a
trace fixture (its recorder's `*_TRACE_OUT` variable) when the converter's
output changes on purpose.

## Related skills

- `.agents/skills/verify-claim-watch-convergence/SKILL.md` (claim-watch detail)
- `/maintain-formal-verification-skill` (bring a stale verification back in line)
