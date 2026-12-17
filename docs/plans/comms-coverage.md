# Communication coverage matrix (2026-12-03)

Goal: every swarm message reaches its pin through MCP Events first, with the doorbell as the fallback, in every scenario below. Status: covered / partial / gap.

2026-12-17: the doorbell and `tests/live_comms_matrix.rs` are removed. toron serve is now the sole wake decider (ADR-0049), so the matrix rows below are history until a live matrix is rewritten against toron serve's wake ledger.

| # | Scenario | MCP Events path | Doorbell fallback | Formal | Status |
|---|---|---|---|---|---|
| S1 | Captain brief reaches a crew | live_events_delivery step 1 | live_compose_join_dispatch, e2e-plane-parity P3 | WorkUnit, AssignBrief | covered (events leg blocked by bd-34y2b) |
| S2 | crew done wakes the captain, captain in another Rex session, captain running background jobs | none | live_comms_matrix s2_crew_done_wakes_captain_once + s2_background_job_still_rings_once; unit cmd::crew::tests::{an_unconsumed_wake_defers_to_the_dispatcher_with_its_reason, busy_prompt_hands_the_ring_to_the_dispatcher, a_busy_crew_prompt_rings_once_at_the_next_prompt} | DeferredQueue | partial: live leg gated (bd-dhx1s); route fixed bd-8hyom |
| S3 | Crew to crew mail wakes the recipient pane | none live (store-level SC-2, e2e-behavior) | live_comms_matrix s3_crew_to_crew_mail | MailQueue | partial: live leg gated (bd-dhx1s) |
| S4 | Board @mention wakes only the mentioned pin | none live | live_comms_matrix s4_mention_wakes_only_named; SC-9/SC-13 store-level, live_collab_patterns partial | none | partial: live leg gated (bd-dhx1s) |
| S5 | Events delivery leaves the doorbell silent (one wake, not two) | live_events_delivery steps 2-3, live_events_ring_once | n/a | WakeClaim NoForeignRing | covered (blocked by bd-34y2b) |
| S6 | Events client dead: the doorbell rings instead | n/a | live_events_delivery step 4 | WakeClaim NoLostWake | covered (blocked by bd-34y2b) |
| S7 | Restart repeats and loses nothing | live_events_delivery step 5 allows one repeat | n/a | SeenIds, SeenPersistence | revise: bd-mzap5 |
| S8 | Busy pane: wake held, delivered once idle | none | live_comms_matrix s8_busy_held_idle_rings_once (e2e-idle-page-live not in the gate); unit cmd::crew::tests::{an_unconsumed_wake_defers_to_the_dispatcher_with_its_reason, busy_prompt_hands_the_ring_to_the_dispatcher} | DeferredQueue conform | partial: live leg gated (bd-dhx1s) |
| S9 | Every wake has unread mail behind it; receipts never wake | none | live_comms_matrix s9_rings_have_mail_and_receipts_silent (unit cbc44a17) | none | partial: live leg gated (bd-dhx1s) |
| S10 | Pins stay unique: add never reuses a live pin, crew arrive never takes the captain seat | n/a | live_comms_matrix s10_add_mints_fresh_pin_and_arrive_keeps_alias; unit only (35c40bd1, 56d79ad5) | none | partial: live leg gated (bd-dhx1s) |
| S11 | Daemon restart keeps queued wakes | none live | none live | WakeClaim, journals | partial |
| S12 | Daemon-pump seats get mail; S12 skipped: no daemon-pump harness allowed in tests (pi/opencode only) | none live | none | none | gap |
| S13 | Webhook delivery | conformance untestable (bd-qo7x7, parked) | e2e-doorbell-webhook.sh stale: needs the retired doorbell binary | none | revise: bd-jxjbr |
| S14 | Plane parity: spawn, send, steer, recover, kill | n/a | e2e-plane-parity failed 2026-12-03, step unknown | none | investigate: bd-jxjbr |
| S15 | Self-pull never redelivered after a client restart | live_comms_matrix s15 (delivery log zero repeats) | n/a (plugin-side) | SeenIds | partial: bd-v2csf (leg added; product fix pending the live signal) |
| S16 | Urgent mail preempts a held wake on a busy pane | live_comms_matrix s16 | doorbell held-then-urgent ring | DeferredQueue, inject gate | covered: bd-v2csf (fold already preempts; leg proves it) |
| S17 | Same-project plugin reload re-adopts the bound session | live_comms_matrix s17 + adapter manager-lifecycle tests | n/a (plugin-side) | Reconcile | covered: bd-v2csf (mcp-events 1556ac7; leg proves it live) |
| S18 | Arrive binding survives re-spawn (spawn merges, never wipes) | n/a | unit cmd::spawn::spawn_registry_merge_tests::{merge_keeps_a_live_arrive_row_and_appends_fresh_seats, merge_reaps_dead_rows_and_fresh_rows_win_by_pane, merge_keeps_every_row_when_the_plane_is_unreadable} + state::arrived_binding_tests::{arrive_binding_adds_a_row_for_a_new_pane, arrive_binding_never_clobbers_a_spawned_row, arrive_binding_fails_loud_on_corrupt_registry}; hand-probed live 2026-12-04 only | none | gap: unit-covered, no live gate leg (bd-8hyom) |
| S19 | Send/interrupt/view reach a pin bound in another session | n/a | unit wake_identity_tests::{send_resolves_arrive_bound_captain_outside_the_workspace, foreign_pane_pullback_skips_all_dupes_and_strangers}; hand-probed live 2026-12-04 only | none | gap: unit-covered, no live gate leg (bd-js04e) |
| S20 | Teardown and kill remove installed doorbell units | n/a | unit teardown_boots_out_and_removes_the_installed_unit (fake launchctl) + kill_teardown_closes_the_whole_rex_session; runs live inside every matrix teardown, no asserting leg | none | gap: unit-covered, no live gate leg (bd-sv1ti) |
