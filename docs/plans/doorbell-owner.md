# Doorbell owner: one durable machine-wide host

Status: approved plan. Paths are relative to the flywheel repo root unless noted.

## 0. Findings that shape the design

- Today three actors start or revive loops: the spawn path (`ensure_running`, src/cmd/spawn.rs:4573), one launchd unit per project running `doorbell supervise` (src/cmd/doorbell.rs:727, installed at src/daemon.rs:769), and the cron heal (src/doorbell.rs:2291). src/doorbell_supervise.rs:1-25 already says one owner should exist and the heal is it. But the heal only revives loops whose `*.state.json` has a dead pid (src/doorbell.rs:~2262). It never discovers a project. So the per-project units still do discovery, and kill is the only thing that removes them (src/daemon.rs:705).
- `spawn_child` (src/doorbell.rs:1785) sets no cwd. A loop started by the cron heal inherits cron's cwd, and the host reads `current_dir` (src/doorbell_host.rs:3576). The per-project unit hid this by setting `working_dir` (src/daemon.rs:~790). The owner must set cwd per child.
- The child decides workspace death itself, by asking one plane (rex first, hc fallback) via `multiplexer_backend` (src/doorbell.rs:898, doorbell_host.rs:3590-3676). The code names the hazard: a fallback answer makes every rex id look absent (src/cmd/doorbell.rs:~800, `LivePlane`). One owner with per-plane truth should own that decision.
- Rules that stay: `Unreadable` never retires, 3 `Gone` probes retire (src/doorbell.rs:824-892); scratch slugs and temp HOME refuse (src/daemon.rs:730-766); the per-workspace lease refuses a second host (crates/doorbell-rt/src/lease.rs:329, doorbell_host.rs:2865).
- Rex events (docs, server 1.0.1): `rex events --json --all` streams server events (`session_created{session{session_id,label}}`, `session_destroyed{session_id}`) and session events wrapped as `session_event`. `block_created` and `block_closed` carry only `block_id`. No event carries a block label. The docs describe no replay and no resume after the command exits. So events can only be hints.
- hc: `events.subscribe` returns a snapshot, then a stream; a `missed` notice carries a fresh snapshot (toron crates/toron-plane/src/backend/hc.rs:1151-1316). Terminals carry labels `toron_pin`, `toron_project`, `flywheel_workspace` (hc.rs:1574).

## 1. Host process

New unit `dev.flywheel.doorbell-owner`, running `flywheel doorbell own`. One unit per machine. The name avoids the prefix `dev.flywheel.doorbell.` that stack.sh:320 and stack_doctor.rs:46 scan.

Why not the others:
- **cron** (`dev.flywheel.cron`): src/daemon.rs (CRON_LABEL comment) says units stay separate so one failure does not stop the other. Cron runs user jobs; a wedged job must not stop wake delivery. The owner also holds a long-lived stream child and the journal writer.
- **flywheel serve**: same comment: serve dies on a bind conflict or handler panic.
- **toron serve**: toron holds no workspace and types nothing (docs/guides/doorbell.mdx:30), and dependencies run flywheel to toron only.

Cron keeps one job: a watchdog that reinstalls or kickstarts the owner unit when the owner lease is stale (`heal_tick_body` shrinks to this). It starts no loop. The owner is the only code that starts or stops a dispatcher.

## 2. Pure core

Place: `crates/doorbell-core/src/owner_core.rs`, beside `wake_core` (same crate rule: no IO, no tokio, no toron, crates/doorbell-core/Cargo.toml:5). Signature `tick(&Model, &Msg) -> (Model, Vec<Effect>)`. A flywheel adapter wraps it in `toron_core::kernel::Program` as src/supervisor_program.rs:1714 does. Time enters only as `at_ms` on each Msg. Maps are `BTreeMap`.

Two steps inside `tick`: (1) `observe` folds the Msg into the Model; (2) `decide(&Model)` compares wanted against actual and emits effects. Events never start or stop anything by themselves. Decide is level-triggered and idempotent, so a lost or doubled event changes nothing.

### Model
- `owner`: id, epoch (from owner lease), `exe` stamp, mode (Booting, Active, Draining).
- `planes: BTreeMap<Plane, PlaneModel>` with Plane = Rex | Hc. PlaneModel: state, stream state, `last_auth_snapshot_ms`, `unreadable_streak`, `next_resync_ms`.
- `registry`: pin to set of projects, from a scan of all spawn registries (src/state.rs:343, 1217), plus project dir per project.
- `seats: BTreeMap<(Plane, session, block), Seat{pin, project?}>`.
- `workspaces: BTreeMap<(Plane, WsId), Ws>`. Ws: project, cwd, state, generation, attempts, `absent_snapshots`, `first_absent_ms`, pid, `lease_seen_ms`, `until_ms`.
- `policy`: gone streak 3 and span 90 s (matches doorbell.rs:836), resync 60 s, hint debounce 2 s, backoff `Exponential{base 2 s, factor 2, cap 5 min}`, `max_attempts` 8, lease stale 90 s (lease.rs:13).

### Msg
Boot{journal rows, lease, exe}; Tick; PlaneHint{plane, SessionCreated | SessionDestroyed | BlockChanged(session) | StatusChanged(session)}; StreamOpened / StreamEnded{plane, reason}; PlaneSnapshot{plane, Authoritative(seats, sessions) | Unreadable(reason)}; SessionProbe{plane, id, Present | NotFound | Unreadable}; RegistrySnapshot; LeaseObserved{ws, lease?, pid_alive}; ChildSpawned / SpawnFailed / ChildExited{ws, generation, code}; ChildStopped; ExeChanged; Nudge; Shutdown.

An empty plane list is `Unreadable`, as today (doorbell.rs:886). The last workspace of a plane retires only on `SessionProbe::NotFound` twice, after a `SessionDestroyed` hint on a Streaming plane. Rex must answer a missing session with a typed error; I could not verify that (section 9).

### Effect
SubscribeRex / SubscribeHc / Unsubscribe; ListPlane{plane, scope: Sessions | Blocks(session)}; ProbeSession; ScanRegistries; ReadLeases; SpawnChild{key, state_key, project, cwd, generation, exe}; StopChild{pid, how}; Journal{op}; ArmTimer{at_ms} (one timer, the earliest deadline in the Model); AcquireOwnerLease / HeartbeatOwnerLease; ExitOwner{code}; Audit{row}; MoveUnitToTrash / BootoutUnit (migration only).

### Statechart per workspace
Discovered (a seat joined a project, not yet decided) -> Refused{reason} (empty or numeric slug, `FLYWHEEL_NO_DOORBELL_ENSURE`, ambiguous project, key on both planes; terminal until the seat changes) or Starting{gen} -> Running{gen, pid} -> Backoff{until} (crash) -> Starting{gen+1}. Running or Backoff -> Retiring (absent per section 2 rule, or no joined seat for 3 authoritative snapshots) -> Retired (state files dropped via `retire_workspace`, doorbell.rs:768). Backoff past `max_attempts` -> Parked (dead-letter, one captain fact, no more starts until a Nudge or seat change).

### Statechart per plane (parallel regions)
Absent (no CLI or socket) -> Connecting -> Streaming (subscribed, then a snapshot taken after the subscribe, so no gap) -> Polling (stream ended; snapshot every 15 s; resubscribe with backoff) -> Streaming. Any state -> Degraded after 3 Unreadable snapshots: no starts, no retires, children untouched. Degraded -> Polling on the next authoritative snapshot. Hc has the same states; its `missed` notice is an in-stream fresh snapshot.

Rules that follow:
- A snapshot from plane P changes only workspaces tagged P. Plane is a field on every row and is never read from an id shape.
- Snapshots are truth, hints only schedule a snapshot (debounced). Retire needs 3 authoritative snapshots from the workspace's own plane, no Present in between, spanning at least 90 s. Present, Unreadable or Degraded resets the count.
- Load: the 60 s resync is one `rex ls` call. `list_blocks` runs only for new, unjoined or hinted sessions, plus a 10 minute sweep. The earlier 25 units each spawned work every minute; this must not recreate that load.

## 3. Durability

Use `OurEngine::with_journal(ToronEngineStore, ToronJournal)` as src/cron.rs:1354-1356 does, in its own journal db name `doorbell` so cron's writer is not shared. API: elm-effect-rs/crates/elm-effect-durable/src (`start_with`, `heartbeat`, `retry_after`, `park_until`, `expire_lease`, `reconcile`, `step_key`).

Keys: run key `door/<plane>/<ws>`; one step key per incarnation, `step_key(run, "g<gen>")`. The run key is also the idempotency key everywhere (durable-log.md rule 4).

Journaled, intent first:
- Before `SpawnChild`: `start_with(step_key, now, {max_attempts 8, lease_ms 90000, owner})`. The Effect carries the returned generation; a spawn without a journaled generation is a defect.
- Child exit: code 0 or retired -> settle Succeeded. Crash -> `retry_after(..., Exponential, ceiling)`, which counts the attempt and parks until `until_ms` (a durable timer). Attempts survive an owner restart.
- Fresh child lease observed -> `heartbeat` (about every 30 s per workspace).
- Retire -> cancel, then settle. Exhausted attempts -> dead-letter row.
- Not journaled: plane snapshots, hints, seats. They are rebuilt from the planes.

Restart refold: Boot reads all `door/*` rows into `Msg::Boot`. Model = rows + first snapshots + lease scan. A row `InFlight` whose lease expired goes `expire_lease` -> Unknown. The owner then reconciles from the child's own lease (`owner-<ws>.json`, lease.rs:54): live heartbeat -> adopt (reconcile as running, next generation claim); dead -> Backoff using the stored attempts. Unknown is never settled by default.

One child per project, not per session: a host child watches every pin of its project whatever session the pane lives in, so the core lets one workspace per project start (a running or backing-off one keeps the role, else the lowest key), and the next takes over when it retires. Exactly one child per workspace, three fences: (1) one owner lease, `acquire_lease("__owner__")` (lease.rs:329); a second owner exits 0 after logging, with launchd throttle so it cannot spin; (2) journal generation: a `ChildExited` or settle for an older generation is ignored as Stale; (3) the child's own lease and pid lock (doorbell_host.rs:2865, doorbell.rs:1859). Rule for strays: while the owner lease is live, `ensure_running` callers (spawn, `doorbell start`, `supervise`, the old heal) write a nudge file and spawn nothing. That also covers old units during migration.

## 4. Discovery join

1. Rex: `rex events --json --all` child (the pattern at rex_cli.rs:214-260; `subscribe` at superlogical.rs:810 today uses `-s` because unscoped follows the caller's session). Parse server events at `/payload/session`, session events at `/payload/event`. Each hint triggers a debounced `ListPlane`. Block labels come only from `session.list_blocks` (rex_cli.rs:96, `RexBlock.label`).
2. Rex join: block label = pin (CamelCase name). Registries are scanned in full (`agents/*.json`, state.rs:343) into pin -> project. The `pane_id` column is an hc id, so join on `name`, never pane id. A pin in two projects, or none, gives an `Unjoined` seat: logged, no start.
3. Hc: `terminal.list` labels give pin, project and `flywheel_workspace` directly. Group by root as `workspace_list` does (hc.rs:1574).
4. A new project needs no config: the first spawn writes its registry; the next hint or nudge triggers the scan; the seat joins; a loop starts. Worst case 60 s with no event.
5. Workspace key: the same string spawn uses, `dispatcher_workspace` (spawn.rs:332): `session:<id>` for rex, the hc workspace id or label for hc. Reuse that function so state files match. If one key appears on both planes, refuse both and audit.
6. Refusal is a pure predicate in the core (empty or numeric slug, `FLYWHEEL_NO_DOORBELL_ENSURE`). Scratch slug prefixes and temp-dir projects get a child, as the spawn path always gave one: the prefix rule (`daemon::supervisor_slug_refused`) guards launchd units that outlive a run, and a child retires with its session. The owner also refuses to run under a temp HOME (daemon.rs:754).

## 5. Process model

Keep one child per workspace (`flywheel __doorbell`). The host is not safe to run twice in one process:
- statics: `EVENTS_STOP` (doorbell_host.rs:260), `durable_services` OnceLock (6673, never dropped by design), lease `BOOT`/`START` identity (lease.rs:278-283, one pid per lease), wake-brain registry (wake_brain.rs:158), `AUDIT_WRITE_FAILURES` (store.rs:212);
- `current_dir` (3576) and `std::process::id()` in retire (3675);
- exit codes and `stale_binary_exit` act on the whole process (3697).
A panic in one brain must not stop the others.

Changes to the child: per-child cwd = project dir (new `spawn_child_in`); exit codes made explicit (0 retired, 75 lease held by another host, 76 stale binary, other = crash), since stale exit is a plain error today; the plane probe loop (3615-3660) is removed, because the owner decides. Keep the child's checks for a missing state file and a stale binary. Children stay in their own process group (doorbell.rs:~1846) and survive an owner restart. The owner plist adds `AbandonProcessGroup`; render code at daemon.rs:155-200 has none today.

## 6. Migration and rollback

Order in `flywheel stack install` and `daemon start`:
1. Install and load the owner unit. Wait for its first authoritative snapshot and for it to adopt live children by lease.
2. For each `dev.flywheel.doorbell.*` unit: `launchctl bootout`, then move the plist to ~/.Trash (rename, never rm). Replace `remove_file` in `retire_stale_unit` (daemon.rs:~627). Children keep running; the owner holds them.
3. A failed bootout keeps the plist (existing proven-gone rule, daemon.rs:560).

Code changes: spawn (cmd/spawn.rs:4573, 4622) writes a nudge instead of calling `ensure_running` and `ensure_doorbell_supervisor`; `kill` (main.rs:14801) drops `retire_project_supervisor` and nudges; `cmd_doorbell_supervise` and `install_doorbell_supervisor` become one-release shims that print "owner hosts this" and exit 0; stack.sh:19, 199-256, 316-360 and stack_doctor.rs:46, 219 report the owner unit, its lease age, and per-workspace state; docs/guides/doorbell.mdx:6, 30, 67-77, 188, 327 are rewritten.

Rollback: `flywheel doorbell own --uninstall` boots out the owner and moves its plist to Trash. Flag `FLYWHEEL_DOORBELL_OWNER=0` re-enables the legacy install and heal paths for one release. Children and state files are unchanged, so rollback causes no outage.

## 7. Tests

- **Pure tick, red first** (`crates/doorbell-core/tests/owner_core.rs`): each statechart edge; empty snapshot never retires; Unreadable resets the streak; rex snapshot cannot retire an hc workspace; refuse list; stale generation ignored; backoff caps; `max_attempts` parks. Break the rule, see red, then fix.
- **Property** (proptest, `PROPTEST_CASES` as tests/sim_reservations.rs in toron): random orders of hints with drops, duplicates, plane flaps. Invariants: at most one live generation per key; no Retire without 3 own-plane authoritative absences; same final snapshots give same wanted set for any event order; attempts only grow until a success; Degraded plane emits no Start or Stop.
- **Simulation**: fake plane and fake clock; rex stream ends mid-run, restarts, resync repairs a missed `block_created` and a missed `session_destroyed`; owner crash after `start_with` and before spawn; crash after spawn and before heartbeat (adopt by lease).
- **Fence** (`tests/owner_core_fence.rs`, style of toron kernel_fence.rs and tests/host_clock_fence.rs): the core file imports no tokio, elm_effect, toron, `std::time`, `std::env`, `std::fs`, `std::process`; a fixture proves it finds an offender.
- **Mutation targets (CI only)**: streak comparison, own-plane equality, Unreadable reset, generation compare, backoff cap, refusal predicate, exit-code mapping, nudge-only guard in `ensure_running`.
- **Live proof** (pi or opencode seats only, flywheel AGENTS): temp HOME and XDG, deny shims for launchctl/systemctl, a private rex server (REX_RUNTIME_DIR), spare ports, owner in foreground. Check: two swarms start two loops; `kill` of the rex events child gives Polling then Streaming with no loop change; destroying a session retires its loop within about 2 minutes; `kill -9` of the owner and a restart adopt the same child pids; a crash-looping child backs off 2, 4, 8 s and parks; repeat on hc; exactly one owner unit loaded.

## 8. Beads, in landing order

1. **owner core**: `crates/doorbell-core/src/owner_core.rs`, tests/owner_core.rs, fence. Verify: `mbx test -p doorbell-core owner_core`. Accept: all tick, property and fence tests pass; each mutation target fails a test.
2. **child contract**: `src/doorbell.rs` (`spawn_child_in` with cwd), `src/doorbell_host.rs` (exit codes, drop plane probe), `src/cmd/doorbell.rs`. Verify: `mbx test -p flywheel --bin flywheel doorbell`. Accept: child exit codes tested; cwd is the project dir; no probe loop.
3. **observers**: new `src/doorbell_owner_obs.rs` (rex `--all` parser, hc subscribe adapter, registry scan, lease scan), fixtures from live-shaped lines. Verify: `mbx test -p flywheel --bin flywheel owner_obs`. Accept: parse tests, disconnect simulation, plane tagging.
4. **durable store**: new `src/doorbell_owner_store.rs` on `OurEngine::with_journal`; refold and reconcile. Verify: `mbx test -p flywheel --bin flywheel owner_store` plus the elm-effect law suites it names. Accept: crash-restart simulation adopts, backoff survives restart.
5. **host and unit**: new `src/doorbell_owner_host.rs`, `doorbell own` in src/cmd/doorbell.rs and main.rs, unit install and `AbandonProcessGroup` in src/daemon.rs, cron watchdog in src/cron.rs, nudge-only guard in `ensure_running`. Verify: `mbx test -p flywheel --bin flywheel doorbell_owner`; golden plist test. Accept: second owner exits; guard test red without the guard.
6. **migration**: daemon.rs (Trash move), cmd/spawn.rs, main.rs kill path, scripts/stack.sh, src/cmd/stack_doctor.rs, docs/guides/{doorbell,stack,stack-doctor}.mdx. Verify: `bash scripts/fence.sh --index`, `node docs/guides/check.mjs`. Accept: no plist removed with `rm`; doctor shows one unit.
7. **live proof and cleanup**: the plan in section 7, then delete `heal_tick_body`, `dead_dispatchers`, `install_doorbell_supervisor`, `cmd_doorbell_supervise`, `doorbell_supervise.rs` unit code after one release. Verify: `bash scripts/fence.sh --sha <rev>`. Accept: live proof log attached to the bead; load stays flat with 25 abandoned projects.

## 9. Open risks and unverified claims

- Unverified (no live run allowed): whether `rex events --all` includes every session's block events or only server events. The design survives either, since events are hints and the snapshot is truth, but the 60 s resync then carries more weight.
- Unverified: whether rex returns a typed not-found for a missing session. Without it, the last workspace on a plane retires only by the 24 h orphan sweep, which I did not specify further.
- Unverified: whether launchd `bootout` or restart kills detached children despite their own process group. Needs the live proof; `AbandonProcessGroup` is the planned guard.
- Unverified: block labels and ids after a rex server restart (the changelog says sessions return with ids, as new shells; nothing about labels).
- The elm-effect call for "re-claim a live child after `expire_lease`" needs a check against `OurEngine` law tests; if absent, the owner starts a new generation and the child keeps its own lease.
- Registry join by pin fails for pins reused across projects; the design logs and skips them.
- Sharing the cron journal db would risk writer contention; the design uses a separate db name, not yet proven.
- Owner crash loops are bounded only by launchd `ThrottleInterval` (daemon.rs:198); I did not read its value.
- I did not read flywheel/AGENTS.md past a grep, nor the full elm-effect guides.


## 10. Captain review amendments (checked live, read-only)

1. Confirmed: `rex events --json --all` carries every session's events, wrapped as `session_event{session_id, event}`. It also carries `client_joined`, `client_left`, `client_connected` and `client_disconnected` for every rex CLI call. The owner's own `rex ls` and `list_blocks` calls create those events, so the parser must drop all `client_*` events. Only `session_created`, `session_destroyed`, `block_created`, `block_closed` and `program_status_changed` may become hints; otherwise the owner triggers itself.
2. Confirmed: a missing session answers `Error: session target "session:..." not found`. Map that text and its exit code to `SessionProbe::NotFound` in bead 3, with a fixture; anything else stays `Unreadable`.
3. Keep the child's plane probe until bead 7 and use it only while the owner lease is stale. During migration a child must still retire itself if no owner runs.
4. Bead 2 also fixes the basename collision in `canonical_project` / `project_key` (src/doorbell.rs:289-310): two projects with the same folder name must not share state.
5. The installed rex CLI reports `0.1.0-snapshot.2699`; the docs are for server 1.0.1. Build fixtures from the installed version's real output and recheck them after a rex upgrade.
