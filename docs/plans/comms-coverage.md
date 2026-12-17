# Communication coverage matrix (rewritten 2026-12-17)

Goal: every swarm message reaches its pin. toron serve decides every wake (ADR-0049 in toron): a seat with an adapter on the events stream gets the occurrence there; a seat without one gets one typed note (`[wake from toron] ...`), carried out by the flywheel daemon into an idle pane, at most one per seat per window. Both paths write one line per delivered wake into toron's wake log (`<toron state>/wake-measure/<day>.jsonl`, read by `toron wake-report`): `events-stream` / `events-poll` for the adapter, `fallback` for a typed note.

`tests/live_comms_matrix.rs` reads that log. It is gated live (`FLYWHEEL_LIVE_E2E=1`) and runs only from `scripts/e2e-live-five.sh`. Status: covered / partial / gap.

| # | Scenario | Adapter path | Typed note | Status |
|---|---|---|---|---|
| S1 | Captain brief reaches a crew | live_compose_join_dispatch | n/a | covered |
| S2 | `crew done` to a busy shell captain in another Rex session: nothing while busy, one note on idle | n/a (shell seat) | live_comms_matrix S2 | partial: live leg gated |
| S2b | A second wake inside the window types no second note; the mail waits in the inbox | n/a | live_comms_matrix S2b | partial: live leg gated |
| S3 | Crew to crew mail reaches the recipient through its plugin, with no typed note | live_comms_matrix S3 | n/a | partial: live leg gated |
| S3-stale | Plugin client paused: mail unread past the stale bound types one note | n/a | live_comms_matrix S3-stale | partial: live leg gated |
| S4 | Board @mention wakes the mentioned pin | none: board posts are not inbox mail | none: same | gap: a mention does not wake a seat with no adapter |
| S9 | Mail read before a busy pane frees types no note | n/a | live_comms_matrix S9 | partial: live leg gated |
| S10 | Pins stay unique: add never reuses a live pin, crew arrive never takes the captain seat | n/a | live_comms_matrix S10 | partial: live leg gated |
| S11 | toron serve restart keeps pending wakes | n/a | by design: orders live in memory and the next tick re-derives them from the store | partial: no live leg |
| S15 | Self-pull never redelivered after a client restart | live_comms_matrix S15 (delivery log zero repeats) | n/a | partial: live leg gated |
| S17 | Same-project plugin reload re-adopts the bound session | live_comms_matrix S17 + adapter manager-lifecycle tests | n/a | covered |
| S18 | Arrive binding survives re-spawn; `crew done` still lands | n/a | live_comms_matrix S18 + spawn registry merge unit tests | partial: live leg gated |
| S19 | A send reaches a pin bound in another Rex session | n/a | live_comms_matrix S19 + wake identity unit tests | partial: live leg gated |

Dropped: S5-S8, S12, S13 and S20 were written for the doorbell or for suites removed earlier; S16 (urgent mail preempting a held wake) has no counterpart, because toron's decider has no urgency. S14 (plane parity) lives in `scripts/e2e-plane-parity.sh`.
