{{TOOL_FRONTMATTER}}
# Orchestration: swarm-mode

`/swarm-mode` is captain-led multi-crew execution. Read the `flywheel-captain` skill before acting.

## Playbook

1. **Arrive & propose:** Run `flywheel arrive <project> --as <pin>` (auto-joins if a live fleet exists) then `flywheel briefing "<objective>" --project <p> --json`. One captain leads the crew; propose the crew shape (`planner`, `coder`, `reviewer`; all `harness-default` unless overridden) before spawning.
2. **Dispatch & wake:** `flywheel workflow compose "<objective>" --parts wave-swarm --run` (or `flywheel spawn` / `flywheel crew prompt --project <p> <pin> "<task>"`). Give lanes disjoint files. Keep wake separate from supervision: MCP Events plugins deliver mail into spawned seats first (per-pin token, ADR-0039); the doorbell in the toron daemon (127.0.0.1:18080) is the fallback that wakes idle panes (`peer-aware=off` slash arg, or `flywheel spawn --no-peer-aware`, opts out). A brief ends with `Reply when done: flywheel crew done <brief> --receipt ... --project <p>`. Only `crew done` wakes the captain; a plain reply mail does not.
3. **Coordinate:** Cite board posts by `#seq` (`@verifier check #14`), never copy-paste summaries. `@mention` only the next actor; tag captain only on `[done]`, `[fork]`, or blockers.
4. **Watch & land (0 tokens):** Monitor via `toron dashboard --project <p>` and `flywheel swarm status <p>`; pull mail with `toron next`. Prove integration HEAD on a clean export and land via `flywheel ship land <bead> --sha <40-hex> --project <p>`.
5. **Steer & recover:** `flywheel crew control <p> <pin> interrupt|exit|relaunch`; interrupt and relaunch are hc-only. On rex, run `flywheel recover <p>` or reset the harness (OpenCode `/new`), then re-brief. Run sandbox toron under `env -u TORON_MCP_URL`, and never fan out hundreds of concurrent toron calls.
6. **No harness-native subagent delegation** bypassing the flywheel registry (enforced by `flywheel __subagent-guard`).

Principles: `prove-it-works`, `sequence-verifiable-units`, `guard-the-context-window`, `never-block-on-the-human`.

{{ARGUMENTS_NOTE}}

{{VERSION}} {{GENERATED}}
