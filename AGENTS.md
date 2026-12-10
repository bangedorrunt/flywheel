# flywheel

Fleet orchestration over a terminal multiplexer: session door, topology
classify, durable loops, workflow compose, and the doorbell. Work tracking is
`br`; mail and reservations are `toron`. One-way dep:
**flywheel -> toron-workflow -> toron-core**.

Captain fleet-ops (`clean-proof.sh`, `stack.sh`, `ship land`, `seat resume`,
`workflow compose`, `burst`, `retire`) live in
`~/.agents/skills/flywheel-captain/SKILL.md`.

## Commands

```bash
# targeted test & lint (always prefix cargo with mbx; never set CARGO_TARGET_DIR)
mbx +nightly-aarch64-apple-darwin test -p flywheel --bin flywheel <filter>
bash scripts/verify-clippy.sh
bash scripts/verify-needles.sh            # mutation find= matches once; TEST_FILTER names a real test
bash scripts/verify-mutations.sh scripts/mutations/<spec>.spec.sh

# commit and pre-mail check
flywheel commit <paths> -m <msg> [--repo <dir>] [--allow-empty] [--keep-lease]
bash scripts/fence.sh --sha <sha>         # needles, -Dwarnings build, no-run, clippy on clean export
bash scripts/fence.sh --paths a.rs,b.rs --test cmd::spawn::
```

`test --exclude-ignored` is invalid. Live tests (`tests/live_*.rs`) need a
multiplexer and mail. The gate is
`FLYWHEEL_LIVE_E2E=1 bash scripts/e2e-live.sh --five --sha <sha>`: it runs from
a clean export of that sha, pins `FLYWHEEL_LIVE_MODEL`, and
`scripts/check-live-model.sh` checks every seat before the first scenario.

## Working in the shared tree

Every crew works and builds in this one repo (no private worktrees, exports, or
scratch target dirs).

- Reserve files before editing (`toron reserve acquire`), release on commit.
- Keep the tree compiling; commit small steps often. If another lane's file
  breaks your build, mail its holder.
- Commit only with `flywheel commit <paths>` (private index + pre-commit fence +
  CAS). Never `git add -A`, `stash`, `checkout --`, `restore`, `reset`,
  `rebase` or `--amend`.
- Before mailing a sha, run `scripts/fence.sh --sha <sha>` plus targeted tests
  and, when the pause lifts, mutation specs for your paths (not the full suite;
  never `--keep`).
- Run in-place source tools (mutation harness, codemod) only in a scratch export.

## Live stack

Only the captain/operator runs `scripts/stack.sh install` or bounces `toron
daemon`, `doorbell`, `daemon` (`start`/`stop`/`restart`/`upgrade`/`recover`/`retire`).
Everyone else puts the need in mail.

## Pane plane

`FLYWHEEL_BACKEND` / `[backend] multiplexer` in `{auto,rex,superlogical,hc}`;
default `rex`, `hc` fallback. One resolution via `toron_core::backend::plane`;
status from the plane's `program_status` records (the harness's OSC 7501
report), never the screen (`docs/agent-instructions/backends.md`).

## Test sandbox (hard)

Tests spawning binaries or supervisor tools must:

1. Use `flywheel_test_sandbox::TestSandbox` (temp `HOME`/XDG/`TORON_DATA_DIR`,
   scrubbed routing env, `launchctl`/`systemctl` deny-shims first on `PATH`).
   `scripts/check-test-sandbox.sh` enforces it.
2. Bind spare ports; never touch `:18080` (toron),
   `~/.local/share/toron/index.sqlite`, or `~/.config/toron/`.
3. Never print key material (`~/.config/toron/operator_nsec`).
4. Never read ambient state without `config::test_state_home()`.
5. Seats a test launches use the pi or opencode harness only, live suites
   included.

Only `tests/live_*.rs` (`#[ignore]`, `FLYWHEEL_LIVE_E2E`) is exempt.

## Rules

- **Mutation runs are paused.** The specs stay in CI; no crew or captain runs
  them locally or in a proof until the operator lifts the pause.
- **Tick law.** Reducers are pure `(Model, Msg) -> (Model, Vec<Cmd>)`: no I/O,
  clock, rand, env, locks (`docs/agent-instructions/effect-kernel.md`).
- **Journal first.** Live effects journal before provider runs
  (`EffectJournalMode::Enforced`); dry arms are `Recording`.
- **Identity.** `--as`, then `AGENT_NAME`.
- **Fleet mutation is captain-only** (`guard_fleet_mutation`; `--operator` escape).
- **One path per change.** Seat edits -> `swarm apply`; retiring a pin -> `retire`.
- **Beads.** `-d`, `--verify` (P<=2 also `--principle`); close via `ship land`;
  agents use `br --json` / `--robot-*`.
- **Agent-facing text** lives in `crates/doorbell-core/src/agent_text.rs`
  (jargon lint enforced).
- **TDD. No script-based code edits. No file deletion without permission.**
  Cite principles (`flywheel principles list`).
- **CLI change** -> `Commands` enum, `--robot-capabilities`, and the owning
  skill (`flywheel-captain` / `flywheel`).

## Effect law (tests)

Reducer tests feed one message log and assert model plus cmds; interpreter
tests fake the clock and services; success, typed failure, defect and interrupt
stay distinct; retry keeps the same effect key; terminal states emit no further
cmds. Prove each test can fail with a mutation that turns it RED.

## Details

- [Backends + config](docs/agent-instructions/backends.md) ·
  [Orchestration](docs/agent-instructions/orchestration.md) ·
  [Workflow composition](docs/agent-instructions/workflow-composition.md) ·
  [Durable loop](docs/agent-instructions/loop.md) ·
  [Effect kernel](docs/agent-instructions/effect-kernel.md) ·
  [Workflow authoring](docs/workflow-authoring.md) ·
  Sibling: `../toron/AGENTS.md`
