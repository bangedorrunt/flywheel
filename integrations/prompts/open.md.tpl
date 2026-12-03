{{TOOL_FRONTMATTER}}
# Orchestration: open-mode

Plain chat is already open mode with zero flywheel ceremony. Use `/open-mode` to attach this solo pane to Toron (replaces `/peer-aware-mode`). Read `flywheel-open`.

## Playbook

1. **Attach:** Run `flywheel arrive <project> --as <pin>` from this pane; it binds the pane to the pin so peers and the doorbell can reach it, even from another Rex session.
2. **Read wakes:** Run `toron next --project <project> --as <pin>` on `[wake]` lines. Reply with the command the mail names: a brief wants `flywheel crew done <brief> --receipt ... --project <project>`, since a plain reply mail does not wake the captain. Ack with `toron ack <msg_key> accept --project <project> --as <pin>`.
3. **Contract:** Work directly on the current objective in this pane using the harness's own default model. Do not spawn a crew, split panes, start `loop-mode`, or bypass `flywheel __subagent-guard` unless explicitly asked.

{{ARGUMENTS_NOTE}}

{{VERSION}} {{GENERATED}}
