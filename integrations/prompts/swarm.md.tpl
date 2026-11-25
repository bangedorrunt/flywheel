{{TOOL_FRONTMATTER}}
# Orchestration: swarm-mode

`/swarm-mode` is captain-led multi-crew execution. Read the `flywheel-captain` skill before acting.

## Playbook

1. **Arrive & propose:** Run `flywheel arrive <project> --as <pin>` (auto-joins if a live fleet exists) then `flywheel briefing "<objective>" --project <p> --json`. One captain leads the crew; propose the crew shape (`planner`, `coder`, `reviewer`; all `harness-default` unless overridden) before spawning.
2. **Dispatch & wake:** `flywheel workflow compose "<objective>" --parts wave-swarm --run` (or `flywheel spawn` / `flywheel crew prompt`). Give lanes disjoint files. Keep wake separate from supervision: the doorbell wakes idle panes (pass `peer-aware=off` -> `--no-peer-aware` to opt out).
3. **Coordinate:** Cite board posts by `#seq` (`@verifier check #14`), never copy-paste summaries. `@mention` only the next actor; tag captain only on `[done]`, `[fork]`, or blockers.
4. **Watch & land (0 tokens):** Monitor via `toron dashboard` and `flywheel captain watch <p> --stall --stream`. Prove integration HEAD on a clean export and land via `flywheel ship land`.
5. **No harness-native subagent delegation** bypassing the flywheel registry (enforced by `flywheel __subagent-guard`).

Principles: `prove-it-works`, `sequence-verifiable-units`, `guard-the-context-window`, `never-block-on-the-human`.

{{ARGUMENTS_NOTE}}

{{VERSION}} {{GENERATED}}
