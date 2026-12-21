{{TOOL_FRONTMATTER}}
# Orchestration: swarm-mode

`/swarm-mode` runs one captain leading several crews. Read the `flywheel-captain` skill before acting.

## Playbook

1. **Arrive & propose:** Run `flywheel arrive <project> --as <pin>` from this pane. It binds the pane to your pin, so wakes reach you even from another Rex session. Then run `flywheel briefing "<objective>" --project <p> --json` and propose the crew shape (`planner`, `coder`, `reviewer`; each runs its harness's default model unless you name one) before you spawn.
2. **Watch your mail:** Keep `toron-mail-watch <p> <pin>` running (in Claude Code, under the Monitor tool) and pull each mail it reports with the toron `next` tool (`toron next` without MCP). Re-arm it when it expires and after compaction.
3. **Dispatch:** `flywheel workflow compose "<objective>" --parts ce-wave --run`, or `flywheel spawn` / `flywheel crew prompt --project <p> <pin> "<task>"`. Give each crew its own files. A brief ends with `flywheel crew done <brief> --receipt ... --project <p>`; only `crew done` wakes the captain, a plain mail does not.
4. **Wakes:** Mail reaches a spawned seat first as an MCP Events event inside its session. The fallback is a wake note that toron serve has typed into the seat's idle pane. Every 30 s toron serve also checks the crews and mails you about blocked seats, reservation conflicts, forks and human questions. Either way the seat reads with the toron `next` tool, or `toron next` without MCP. `peer-aware=off` (or `flywheel spawn --no-peer-aware`) turns wakes off.
5. **Coordinate:** Cite board posts by `#seq` (`@verifier check #14`) instead of pasting summaries. `@mention` only the next actor; tag the captain only on `[done]`, `[fork]` or a blocker.
6. **Watch & land:** Follow the crew with `toron dashboard --project <p>` and `flywheel swarm status <p>`. Prove the integration HEAD on a clean export, then land with `flywheel ship land <bead> --sha <40-hex> --project <p>`.
7. **Steer & recover:** `flywheel crew control <p> <pin> exit` closes a seat; `relaunch` resumes its recorded session in place (rex too). To stop a running tool call on rex, run `rex send-key <pane> escape`. After a rex restart drops panes to shells, run `flywheel crew resume-all --project <p>` (`--dry-run` first). To respawn a seat whose pane is gone, run `flywheel recover <p>`, or reset the harness (OpenCode `/new`), then re-brief. Never fan out hundreds of toron calls at once.
8. **No harness subagents:** spread work through flywheel crews, not the harness's own subagents (`flywheel __subagent-guard` blocks them).

Principles: `prove-it-works`, `sequence-verifiable-units`, `guard-the-context-window`, `never-block-on-the-human`.

{{ARGUMENTS_NOTE}}
