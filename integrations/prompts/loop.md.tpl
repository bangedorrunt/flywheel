{{TOOL_FRONTMATTER}}
# Orchestration: loop-mode

`/loop-mode` runs durable solo execution in this pane. Read the `flywheel-open` skill; do not read `flywheel-captain`.

## Playbook

1. **Arrive & start:** Run `flywheel arrive <project> --as <pin>`, then `flywheel loop-mode run <project> --work` (or `flywheel workflow compose "<objective>" --parts repair-until-verified --run` for solo code+review). ONE pane drives one objective (the opposite of /swarm-mode); the doorbell handles wakes. Re-runs are fresh by default; run `flywheel loop-mode doctor --fix` on a poisoned run.
2. **Execute:** Reserve narrow paths (`toron reserve acquire`), write failing test first (TDD RED -> GREEN), commit only your paths (`flywheel commit <paths>`), and run the verify check.
3. **Stay solo:** Never flip `/loop-mode` to `/swarm-mode` unasked, and do not use harness-native subagent delegation (enforced by `flywheel __subagent-guard`).

Principles: `prove-it-works`, `fix-root-causes`, `never-block-on-the-human`, `sequence-verifiable-units`.

{{ARGUMENTS_NOTE}}

{{VERSION}} {{GENERATED}}
