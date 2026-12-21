{{TOOL_FRONTMATTER}}
# Orchestration: loop-mode

`/loop-mode` drives one objective to done in this pane, alone. Read the `flywheel-open` skill; do not read `flywheel-captain`.

## Playbook

1. **Arrive & start:** Run `flywheel arrive <project> --as <pin>` from this pane, so wakes reach it, then `flywheel loop-mode run <project> --work` (or `flywheel workflow run ce-debug --execute --inputs '{"symptom":"<symptom>","verify":"<command>"}'` to repair until a verify command passes). Each run starts fresh; `flywheel loop-mode doctor --fix` repairs a stuck run.
2. **Execute:** Reserve narrow paths with the toron `file_reservation_paths` tool (`toron reserve acquire --project <p> --as <pin> --paths <globs>` without MCP), work spec first (stateful work: extend the Spock model and run `spock check`, then code with tests and property tests; plain code: tests), and commit only your paths (`AGENT_NAME=<pin> flywheel commit -m '<msg>' <paths>`). Then run the bead's verify command, plus any proof the repo's `AGENTS.md` names.
3. **Stay solo:** Never switch to `/swarm-mode` unasked, and never hand work to the harness's own subagents (`flywheel __subagent-guard` blocks them).

Principles: `prove-it-works`, `fix-root-causes`, `never-block-on-the-human`, `sequence-verifiable-units`.

{{ARGUMENTS_NOTE}}
