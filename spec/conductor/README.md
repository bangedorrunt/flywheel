# Conductor model (redesign phase 2)

`conductor.spock` models the conductor's pure core: the reducer in the
redesign prototype (`proto/src/lib.rs`, copied unchanged from
`conductor-core/src/lib.rs`) plus the world around it. Every world action is
one prototype `Event`; the conductor's reaction, including `finish` (advance
the merge queue, launch into free slots, start a batch proof, return the
messages of finished tasks), happens in the same step, as `step()` does.

`spock check spec/` checks every model here; `scripts/verify-spock.sh` runs
that and the recorded traces in `spec/traces/Conductor.*.jsonl`.

## Models

| Model | Widens | Bounds |
| --- | --- | --- |
| `fixed` | everything on, prototype limits (3 attempts, 2 conflicts, 2 review rounds) | first merge, 1 head per task |
| `small` | base for the rest: 2 attempts, 1 conflict, 1 review round | first turn |
| `queue` | merge queue, fencing, batch proof, rollback, restart | 3 fw/next generations |
| `slots` | caps, crashes, pauses, restarts that lose exit events | 1 head |
| `messages` | consults, answers, `--now` steers, review agendas | 2 heads, no merge |
| `review` | approvals of exact heads, rejected heads, late verdicts | 2 heads, 2 generations |
| `claims` | overlapping paths, 2 slots | 2 generations |
| `settle` | liveness: queue, batch proof, rollback, restart, cap, pause | unconstrained, 1 head |
| `settle_messages` | liveness: inbox, consult | unconstrained, 1 head |

All models have 2 tasks, task 0 reviewed, messages 0 (the answer to a
`fw need`) and 1, and at most one restart, cap, crash, pause and ask per
behavior. `spock trace` ignores the `explore` constraint, so traces may run
past these bounds.

The `bug_*` models are fixtures: one mutation of the reducer each, checked
against the one property it must break (`expect = ...`). Most mirror a line
of the prototype's `mutants.sh`.

## Trace format

JSON lines, one event per line. The first line is the initial state:

```json
{"state": {"tasks": [[0, {...}], [1, {...}]], "queue": [], "holder": "None", ...}}
```

Every later line is one event and the conductor's state after it:

```json
{"action": "gate_result", "args": [{"task": 0, "head": 1, "gen": 0}, true], "state": {...}}
```

| Prototype event | `action` | `args` |
| --- | --- | --- |
| `BeadReady { task, .. }` | `bead_ready` | `[task]` (paths and review come from the model's constants) |
| `ProcessExited(t)` | `process_exited` | `[t]` |
| `TurnDone { task, head }` | `turn_done` | `[task]` (the head is the task's previous head + 1) |
| `TurnEmpty(t)` | `turn_empty` | `[t]` |
| `Capped(t)` | `capped` | `[t]` |
| `Asked(t)` | `asked` | `[t]` |
| `Pause(t)`, `Resume(t)` | `pause`, `resume` | `[t]` |
| `GateResult { task, head, main, pass }` | `gate_result` | `[{"task", "head", "gen": main}, pass]` |
| `RebaseConflict { task, main }` | `rebase_conflict` | `[{"task", "head", "gen": main}]` (head of the gate run) |
| `Restart { running }` | `restart` | `[lose]`: true if processes the conductor had ended exited while it was down |
| `BatchResult { upto, gen, pass, culprit }` | `batch_result` | `[{"upto", "gen"}, pass, culprit]`, culprit 0 or 1 |
| `Send { to, msg, now }` | `send` | `[msg, to, now]` |
| `ReviewResult { task, head, approve, agenda }` | `review_result` | `[{"task", "head"}, approve, agenda]` (agenda 0 on approve) |

`state` holds the conductor's fields; leave out any field the recorder cannot
see, and spock fills it in with every value the model allows. The prototype
recorder writes `tasks`, `queue`, `holder`, `merged`, `gen`, `green` and
`batch`, and leaves the world fields (`sess`, `gates`, `out`, ...) to the
model. Encoding: a map is a list of `[key, value]` pairs, a struct an object,
a set or sequence a list, an enum variant its name (`"Gating"`), `None` is
`"None"` and `Some(x)` is `{"Some": x}`. A task the prototype has not seen
yet is `Absent` with zero fields.

## Checking and recording traces

```console
$ spock trace spec/conductor/conductor.spock spec/traces/Conductor.recorded.jsonl --model fixed
```

Exit 0: a behavior of the model matches every line. 14: no behavior matches
(the line is reported). 12 or 13: the run matches but breaks an invariant or
a step property on the way.

`proto/tests/trace.rs` drives three deterministic runs of the prototype
(happy path with review and a late duplicate; steer, consult, a restart that
loses an exit, a red batch and rollback; cap, pause, red gate, rebase
conflict, review changes and a block), records them, corrupts two copies, and
checks all five with `spock trace` (spock on `PATH`, or `SPOCK=...`):

```console
$ cargo test --manifest-path spec/conductor/proto/Cargo.toml
$ RECORD_TRACES=1 cargo test --manifest-path spec/conductor/proto/Cargo.toml   # rewrite spec/traces/Conductor.*
```

| Trace | Expect |
| --- | --- |
| `Conductor.recorded.jsonl` | 0 |
| `Conductor.rollback.recorded.jsonl` | 0 |
| `Conductor.blocked.recorded.jsonl` | 0 |
| `Conductor.trust-done.jsonl` (a turn end goes straight to the queue, no gate) | 14 |
| `Conductor.red-ignored.jsonl` (a red batch answer turned green, rollback still shown) | 14 |

## Known gaps

- Small instances: 2 tasks, at most 2 slots, 2 messages, one of each
  adversary event. Each feature model is deep in one area only.
- Gate answers for a task's old head are forgotten by the world when the
  head moves: every reducer here ignores them (head check).
- Pause follows the prototype: a paused task is never launched. The proposal's
  stronger rule (never end a paused task's process) is not in either.
- Gate fencing by `gate_for` alone is an equivalent mutant: the merge stamp
  `(head, gen)` fences again, as the prototype's own mutants found.
- Not modelled: multi-repo beads, Weave contracts, councils, the model ladder
  and reprofiling, the 10-minute `fw need` escalation, typed returns.
