# Communication coverage matrix (2026-12-03)

Goal: every swarm message reaches its pin through MCP Events first, with the doorbell as the fallback, in every scenario below. Status: covered / partial / gap.

| # | Scenario | MCP Events path | Doorbell fallback | Formal | Status |
|---|---|---|---|---|---|
| S1 | Captain brief reaches a crew | live_events_delivery step 1 | live_compose_join_dispatch, e2e-plane-parity P3 | WorkUnit, AssignBrief | covered (events leg blocked by bd-34y2b) |
| S2 | crew done wakes the captain, captain in another Rex session, captain running background jobs | none | none (hand-tested 2026-12-03 only) | DeferredQueue | gap: bd-dhx1s |
| S3 | Crew to crew mail wakes the recipient pane | none live (store-level SC-2, e2e-behavior) | none live | MailQueue | gap: bd-dhx1s |
| S4 | Board @mention wakes only the mentioned pin | none live | SC-9/SC-13 store-level, live_collab_patterns partial | none | partial: bd-dhx1s |
| S5 | Events delivery leaves the doorbell silent (one wake, not two) | live_events_delivery steps 2-3, live_events_ring_once | n/a | WakeClaim NoForeignRing | covered (blocked by bd-34y2b) |
| S6 | Events client dead: the doorbell rings instead | n/a | live_events_delivery step 4 | WakeClaim NoLostWake | covered (blocked by bd-34y2b) |
| S7 | Restart repeats and loses nothing | live_events_delivery step 5 allows one repeat | n/a | SeenIds, SeenPersistence | revise: bd-mzap5 |
| S8 | Busy pane: wake held, delivered once idle | none | e2e-idle-page-live (not in the gate) | DeferredQueue conform | gap: bd-dhx1s |
| S9 | Every wake has unread mail behind it; receipts never wake | none | none live (unit cbc44a17) | none | gap: bd-dhx1s |
| S10 | Pins stay unique: add never reuses a live pin, crew arrive never takes the captain seat | n/a | unit only (35c40bd1, 56d79ad5) | none | gap: bd-dhx1s |
| S11 | Daemon restart keeps queued wakes | none live | none live | WakeClaim, journals | partial |
| S12 | Daemon-pump harnesses (codex, grok, gemini) get mail | none live | live_codex_hooks covers stop hook only | none | gap |
| S13 | Webhook delivery | conformance untestable (bd-qo7x7, parked) | e2e-doorbell-webhook.sh stale: needs the retired doorbell binary | none | revise: bd-jxjbr |
| S14 | Plane parity: spawn, send, steer, recover, kill | n/a | e2e-plane-parity failed 2026-12-03, step unknown | none | investigate: bd-jxjbr |
| S15 | Self-pull never redelivered after a client restart | live_comms_matrix s15 (delivery log zero repeats) | n/a (plugin-side) | SeenIds | partial: bd-v2csf (leg added; product fix pending the live signal) |
| S16 | Urgent mail preempts a held wake on a busy pane | live_comms_matrix s16 | doorbell held-then-urgent ring | DeferredQueue, inject gate | covered: bd-v2csf (fold already preempts; leg proves it) |
| S17 | Same-project plugin reload re-adopts the bound session | live_comms_matrix s17 + adapter manager-lifecycle tests | n/a (plugin-side) | Reconcile | covered: bd-v2csf (mcp-events 1556ac7; leg proves it live) |
