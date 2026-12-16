{{TOOL_FRONTMATTER}}
# Orchestration: open-mode

Plain chat needs no flywheel setup. Use `/open-mode` to join this one pane to toron mail without a crew. Read `flywheel-open`.

## Playbook

1. **Attach:** Run `flywheel arrive <project> --as <pin>` from this pane. It binds the pane to your pin, so peers can wake you, even from another Rex session.
2. **Read wakes:** On a `[wake]` line or a mail event, call the toron `next` tool (project, who = your pin). Reply with the command the mail names: a brief wants `flywheel crew done <brief> --receipt ... --project <project>`, since a plain mail does not wake the captain. Accept it with the `ack` tool (msg = the msg_key, accept = true). Without the toron MCP tools, run `toron next` / `toron ack <msg_key> accept` with `--project <project> --as <pin>`.
3. **Stay in this pane:** Work on the objective here with the harness's default model. Do not spawn a crew, split panes, start `loop-mode` or use harness subagents (`flywheel __subagent-guard`) unless asked.

{{ARGUMENTS_NOTE}}
