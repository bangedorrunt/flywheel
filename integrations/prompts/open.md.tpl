{{TOOL_FRONTMATTER}}
# Orchestration: open-mode

Plain chat is already open mode with zero flywheel ceremony. Use `/open-mode` to attach this solo pane to Toron (replaces `/peer-aware-mode`). Read `flywheel-open`.

## Playbook

1. **Attach:** Run `flywheel arrive <project> --as <pin>` so peers and the doorbell can reach this pane.
2. **Read wakes:** Run `toron next --project <project> --as <pin>` on `[wake]` lines.
3. **Contract:** Work directly on the current objective in this pane using the harness's own default model. Do not spawn a crew, split panes, start `loop-mode`, or bypass `flywheel __subagent-guard` unless explicitly asked.

{{ARGUMENTS_NOTE}}

{{VERSION}} {{GENERATED}}
