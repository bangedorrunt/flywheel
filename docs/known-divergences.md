# Known divergences — deliberate deltas between prose and the stack

Every row names the code or ADR that governs it. If a row has no governor, it is
a bug, not a divergence — file a bead.

1. **Tool count: "38 tools" in docs vs 41 live MCP tools.** The frozen 38-tool
   surface is the AM-Rust parity contract (governor:
   `toron/docs/parity/am-rust-tool-catalog.md`); the 3 additive tools ride
   ADR-0033 (governor:
   `toron/docs/decisions/0033-additive-tools-kinds-discipline.md` — ADR +
   catalog regen + tests + versioning). Live surface is 41 = 38 + 3 (governors:
   `toron/AGENTS.md`, both skills' front matter). Rows that say "38 tools"
   (`toron/README.md` diagram, mailbox section, structure, roadmap) describe the
   parity contract, not the live surface. Parity is historical; 41 is live.

2. **Inbox reads: plane-P `fetch_inbox --since last` vs ADR-0041 `toron next`.**
   Both live, different layers. Agent-facing is the plane-P read: `toron mail
   inbox --since last` / MCP `fetch_inbox` (governor: toron skill rule 4 —
   server-side high-water, crash-proof default). `toron next` is the ADR-0041
   envelope reader verb (governor:
   `toron/docs/decisions/0041-comms-envelope-log-and-inbox-verbs.md` — commits
   cursor + Delivered in one transaction; `--peek` commits neither). Use the
   plane-P read for polling; use `next` when you need the envelope semantics.

3. **Wake: `bus/wake` and `wake.sock` are removed (2026-12-17).** toron serve
   is the only wake decider (toron ADR-0049 item 7; ADR-0036 superseded).
   Wakes reach a seat through its mcp-events plugin first and typed
   `wake_orders` into an idle pane as the fallback.

4. **The doorbell is removed; captain notes are toron mail.** toron serve's
   supervision pass mails the captain about blocked seats, reservation
   conflicts, the request-release ladder, forks and human questions. Flywheel's
   own facts go out as toron mail (`mail_captain_fact`). Seat respawn and bead
   reclaim stay in the swarm loop (`flywheel loop-mode supervise`).

5. **Backend default is rex-first, not hc.** Any prose naming hc as the default
   or only pane plane is stale (governor: toron ADR-0045 —
   `toron/docs/decisions/0045-rex-first-pane-plane-with-hc-transport-fallback.md`;
   resolver `toron_plane::backend::plane`). `auto` = rex when the CLI is present,
   hc otherwise, reason recorded; an explicit `rex` pin never falls back.
