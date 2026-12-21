# flywheel

Fleet orchestration over a terminal multiplexer: session door, topology
classify, durable loops and workflow compose. Wakes and captain notes come
from `toron serve`. Work tracking is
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

# commit and pre-mail check
flywheel commit <paths> -m <msg> [--repo <dir>] [--allow-empty] [--keep-lease]
bash scripts/fence.sh --sha <sha>         # -Dwarnings build, no-run, clippy on clean export
bash scripts/fence.sh --paths a.rs,b.rs --test cmd::spawn::

# specs and model tests
spock spec/                                # every spec model against its expect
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
  (not the full suite; never `--keep`).
- Run in-place source tools (codemod) only in a scratch export.

## Live stack

Only the captain/operator runs `scripts/stack.sh install` or bounces `toron
daemon`, `daemon` (`start`/`stop`/`restart`/`upgrade`/`recover`/`retire`).
Everyone else puts the need in mail.

## Pane plane

`FLYWHEEL_BACKEND` / `stack.toml` `plane` in `{auto,rex,superlogical,hc}`;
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

- **Tick law.** Reducers are pure `(Model, Msg) -> (Model, Vec<Cmd>)`: no I/O,
  clock, rand, env, locks (`docs/agent-instructions/effect-kernel.md`).
- **Journal first.** Live effects journal before provider runs
  (`EffectJournalMode::Enforced`); dry arms are `Recording`.
- **Identity.** `--as`, then `AGENT_NAME`.
- **Fleet mutation is captain-only** (`guard_fleet_mutation`; `--operator` escape).
- **One path per change.** Seat edits -> `swarm apply`; retiring a pin -> `retire`.
- **Beads.** `-d`, `--verify` (P<=2 also `--principle`); close via `ship land`;
  agents use `br --json` / `--robot-*`.
- **Agent-facing text** lives in `src/crew_core/agent_text.rs`
  (jargon lint enforced).
- **Spec first.** Stateful work (a reducer, state machine, protocol, lease,
  wake): write or extend its Spock model, `spock check`, then code with tests
  and property tests. Plain code: tests. **No script-based code edits. No
  file deletion without permission.** Cite principles (`flywheel principles list`).
- **CLI change** -> `Commands` enum, `--robot-capabilities`, and the owning
  skill (`flywheel-captain` / `flywheel`).

## Effect law (tests)

Reducer tests feed one message log and assert model plus cmds; interpreter
tests fake the clock and services; success, typed failure, defect and interrupt
stay distinct; retry keeps the same effect key; terminal states emit no further
cmds. Prove each check can fail: a bug model, planted bug or deliberate break
must turn it red.

## Specs and model tests (spock + tear)

- **spock checks the design.** Specs live in `spec/**/*.spock`. Each has a
  `model fixed` (`expect = ok`) and one bug model per known failure
  (`..fixed` plus `expect = invariant(...)`). Run `spock spec/` whenever a
  protocol, state machine or its code changes; change the spec, its trace
  check and the code in one commit. Never weaken an invariant or drop a bug
  model to make a check pass.
- **tear checks the code.** A model test drives the real code with seeded
  action sequences and shrinks a failure to a replay token:
  `../mcp-events/packages/core/test/tear/` (state store). Build a Rust host
  with mbx, then `tear test --host <bin>`; never `tear test Cargo.toml`
  (it runs plain cargo).
- Every model test plants a bug: `--plant-bug` must fail, `--fixed` must
  pass. A bug the code still has is a `known_bug` naming its bead, never a
  dropped assertion.
- A failure a model finds: file a bead with the replay token, turn the replay
  into a red test, fix the cause, rerun the model on several seeds.
- For a state machine, add a tear action or assertion before adding example
  tests; keep unit tests for parsing and pure helpers.
- **Live tests check seams only**: toron's wire format, plugin delivery, rex
  pane status, process kill and restart, real timing. A choice the reducer
  makes from facts belongs in tear. A live failure first becomes a tear
  action or assertion, shown failing on the bug, then gets fixed.
- **A model is only as true as its inputs.** Copy fixtures from a recorded
  real wire line or journal, never a guessed one (toron's `ts_ms` tag holds
  microseconds, not ms). A live run's effect journal goes through
  `spock trace`.
- Named filters miss integration tests: a change to wake code also runs
  every `tests/*wake*.rs`.
- Crews run the specs and models their change touches; the captain runs all
  of them in clean-proof. Every model lives in `spec/` and runs through
  `scripts/verify-spock.sh`; the TLA+ models and everystate are retired
  (bd-82tyn).

## Details

- [Backends + config](docs/agent-instructions/backends.md) ·
  [Orchestration](docs/agent-instructions/orchestration.md) ·
  [Workflow composition](docs/agent-instructions/workflow-composition.md) ·
  [Durable loop](docs/agent-instructions/loop.md) ·
  [Effect kernel](docs/agent-instructions/effect-kernel.md) ·
  [Workflow authoring](docs/workflow-authoring.md) ·
  Sibling: `../toron/AGENTS.md`
