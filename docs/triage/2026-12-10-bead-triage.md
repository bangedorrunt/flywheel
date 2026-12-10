# Bead triage, 2026-12-10

The captain closed these flywheel beads as stale, duplicate or not worth fixing now. Fixed beads close against their own fix commits and are not listed here.

| Bead | Why |
|---|---|
| bd-el5j9 | gemini seats were removed from the harness set, so a gemini readiness gap no longer applies. |
| bd-dotnx | daemon-pump harnesses may not run in tests (pi and opencode only); the gate skips S12 by rule. |
| bd-cilu0 | the e2e-live L4 leg this measured is gone; live deferred delivery is covered by the comms matrix. |
| bd-7be8z | wakes now submit through one atomic rex input call and the opencode API; live_opencode_api_wake covers a wake starting a turn. |
| bd-df0u4 | the :18980 doorbell is retired; nothing probes it for health now. |
| bd-3hjno | same defect as the closed add-reuses-a-live-pin bead; pin matching now refuses duplicate pins. |
| bd-b4lzs | every launch path now builds from one SeatSetup and a SeatLaunch type only it can make. |
| bd-events-plugin-pins-5h110.1 | covered by the parent pin-and-install bead and the unified mcp-events repo. |
| bd-anpo7 | a one-off review of ADR-0021/0022/0039 that later work replaced. |
| bd-n6lbu | duplicate of the toron bead on the serve LaunchAgent PATH; tracked there. |
| bd-5ri7h | mutation runs are CI-only now; the commit fence already guards tests. |
| bd-35zpz | nice-to-have; not worth the cost now. |
| bd-peyrk | nice-to-have; not worth the cost now. |
| bd-o76qn | nice-to-have; not worth the cost now. |
| bd-04xrr | nice-to-have; not worth the cost now. |
| bd-cznmk | nice-to-have; not worth the cost now. |
| bd-u4b28 | nice-to-have; not worth the cost now. |
| bd-0y9cf | nice-to-have; not worth the cost now. |
| bd-4koya | nice-to-have; not worth the cost now. |
