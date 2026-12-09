# bd-0jaqn Step 0: seat-field set/read site inventory

Root mechanism: `find_seat_by_pin` returns the registry file **stem**
(state.rs:366), not the project slug. `spawn_registry_key_with`
(state.rs:299) maps slug->`{base}-{hash08x}` when the workspace dir exists,
so stem and slug converge for registry-*keyed* ops but DIVERGE everywhere
the string is used as an identity token, path, or toron namespace.

77 sites: 9 launch-build, 5 stem-producer, 9 stem-consumer, 20 convergent,
12 env/session, 9 events-edge, 10 doorbell, 3 patch-groups to delete.

## A. Launch construction sites (build env+argv+events, then launch)

- A1 spawn hc arm (cmd_spawn, spawn.rs): pane_env base `plane_launch_env`
  (3332), events prep with slug (3338), model pin AFTER events prep
  (3351-3353), `mint_harness_session` (3382), entry fields (3503-3505),
  launch `start_agent_with_retry_profile` (3390).
- A2 spawn rex arm (cmd_spawn_rex, spawn.rs): `pane_env_for_launch` incl
  model pin BEFORE events prep (4281-4285), events prep with slug (4291),
  mint (4307), entry fields (4422-4423), `pane_run` command (4308).
- A3 add hc arm (cmd_add, spawn.rs): pane_env (864) + FLYWHEEL_MCP_PIN
  (865-869) + model pin (870-872); NO events prep call; NO mint; entry via
  `record_added_seat` (937-948).
- A4 add rex arm (cmd_add_rex, spawn.rs): pane_env (536) + MCP_PIN
  (537-541) + model pin (542-544); `prepare_rex_launch_command` (559);
  NO events prep call; NO mint; entry via `record_added_seat` (593-604).
- A5 relaunch build (relaunch_seat_on_rex, crew.rs:306-319): recorded args
  (306), env model None (307), events prep with CLI slug (311-318),
  shared command (319).
- A6 relaunch retype (crew.rs:331-345): `seat_adopt` STEM (335), pane_run
  command (336-338), log SLUG (340-344).
- A7 respawn fresh shell (crew.rs:351-361, 436-520): adopt STEM (471),
  split dir SLUG (451), bind SLUG (488-494), mail clear SLUG (496-500).
- A8 seat resume (cmd_resume, seat_resume.rs:161-206): stem lookup (170),
  recorded args (183), env model None (184), events prep with STEM
  (188-195) = live divergence, adopt stem (204), restore stem (202).
- A9 resume-all (cmd_resume_all, seat_resume.rs:238-287): reap (240),
  load_resumable (241), plan filter (209-234), delegates via
  `flywheel seat resume <pin>` (270); no direct build.

## B. Stem producers

- B1 `find_seat_by_pin` (state.rs:349-371): returns `path.file_stem()` (366).
- B2 `find_resumable_by_pin` (state.rs:517-537): same stem shape (533).
- B3 `spawn_registry_key_with` (state.rs:299-316): dir exists ->
  `state_key(abs)` = `{base}-{hash08x}`; else `state_key(input)`.
- B4 `registry_key` (doorbell-core lib.rs:253-261): slash path ->
  `{base}-{8hex}`; bare slug passthrough.
- B5 `state_key` (state.rs:270-272): delegates to B4.

## C. Stem consumers

- C1 resume events-prep project (seat_resume.rs:192): STEM as identity.
  DIVERGENCE (gate-41 class, unfixed on this path).
- C2 relaunch seat_adopt (crew.rs:335, 471): stem, SAFE (keyed, converges).
- C3 resume seat_adopt (seat_resume.rs:204): stem, SAFE.
- C4 resume restore_resumable (seat_resume.rs:202): stem, SAFE.
- C5 hook trampoline `pre_edit::acquire(&stem)` (main.rs:4129) ->
  `toron reserve acquire --project <stem>`: DIVERGENCE, toron namespace
  has no stem/slug convergence.
- C6 `lease_reason` -> `current_bead_for_pin(stem)` (crew.rs:1397 via
  pre_edit.rs:134-138): brief lookup under stem; verify in implementation.
- C7 `arrive_rebind_project` -> seat_adopt (main.rs:12564-12565): SAFE.
- C8 `project_for_pin` (pre_edit.rs:83-85): passes stem through to C5/C6.
- C9 gate-41 test asserts stem != slug (crew.rs:3050-3056): the needle.

## D. Registry-keyed convergent sites (safe either spelling)

spawn_registry_file (state.rs:556), save (1117), load (1217), strict
(1186), plan_file (578), resumable_file (395), load_resumable (401),
save_resumable (408), restore_resumable (541), record_harness_session
(375), record_arrived_binding (1139), record_spawn_entry
(main.rs:21361), merge_spawn_registry (spawn.rs:1671),
reap_dead_registry_rows_on (pane.rs:442), seat_adopt (swarm.rs:501),
save_agent_names (1327), publish_agent_bindings (1343), load_agent_names
(1395; doorbell_host.rs:817), load_captain_alias (1412),
load_session_topology (1510). = 20 sites.

## E. Env/session re-derivation (fold into SeatSetup::derive)

- E1 `pane_env_for_launch` (pane.rs:2748-2758).
- E2 `plane_launch_env` (hc.rs:88-140): reads HC_SESSION, HOME, PATH,
  XDG_*, TORON_* from process env.
- E3 `apply_opencode_model_pin` (hc.rs:274-294): merges into
  OPENCODE_CONFIG_CONTENT (two-sided merge: A1/A2 order benign today).
- E4 `resume_args` (seat_resume.rs:17-41): recorded id + standalone gate-39.
- E5 `resume_launch_args` (145-148), E6 `resume_launch_args_with_card`
  (44-53): + plugin dirs + crew card.
- E7 `mint_harness_session` (spawn.rs:2401-2420): ChosenId only; clock+pid
  seed (2445-2453). Spawn mints; resume/relaunch use recorded (E4 errors
  when missing).
- E8 `capture_harness_session` fallback (captain_directory.rs:193).
- E9 `crew_card_args_for` (spawn.rs:2458-2468) +
  `default_crew_card_path` (2470-2474, HOME read).
- E10 `standalone_arg` (harness_registry.rs:207), `session_resume`
  (195), `events_client` (440), `plugin_dir_args` (531), `canonical`
  (393).
- E11 `bare_id` strip (seat_resume.rs:12-14).
- E12 `with_recorded_harness` (spawn.rs:1659-1664).

## F. Events edge (env/clock/disk reads become derive() inputs)

- F1 `prepare_seat_events_before_launch` (spawn.rs:2345-2399): HOME,
  XDG_DATA_HOME, TORON_MCP_URL, chrono now (2354), pi settings disk
  (2377-2386), delivery-log resolve (2376).
- F2 `SeatEventsSpec` (1777-1791): already a value; built once per path.
- F3 `plan_seat_events` (1940-2103): PURE (spec in, effects out).
- F4 `interpret_seat_events` (2120-2180): edge (token cli, fs writes).
- F5 `prepare_seat_events` (2184-2204): plan+interpret glue.
- F6 `ensure_seat_events_token` (1704-1741): journal keyed (project, pin).
- F7 `token_path` (events_tokens.rs:356-360):
  `events-tokens/{san(project)}-{san(pin)}.token`.
- F8 `seat_delivery_log_sidecar` (2291-2301) + `resolve_seat_delivery_log`
  (2310-2339): flag-write then sidecar-read.
- F9 four production prepare call sites: spawn.rs:3338, spawn.rs:4291,
  crew.rs:311, seat_resume.rs:188. (add paths A3/A4 have none.)

## G. Doorbell cursor/ack (read through SeatSetup after fix)

- G1 `pin_cursor_us` (doorbell.rs:2485-2491): wake-state since_by_pin.
- G2 `wake_state_file` (doorbell.rs:2476-2478):
  `doorbell-wake-{workspace}.json`.
- G3 `read_events_cursor` (doorbell_host.rs:316-321): `events-{pin}.cursor`.
- G4 `write_events_cursor` (323-329). G5 journal append (333-359).
- G6 `read_toron_cursor_via` (doorbell_host.rs:61): `toron inbox cursor`
  per (toron_bin, project, pin).
- G7 `fetch_inbox_via_cli` (3162): (toron_bin, project, workspace, pin).
- G8 sweep seeding (doorbell_host.rs:2374-2381): registry(project) +
  pin_cursor_us(workspace) -> pulled_us.
- G9 `RtHost::new(cfg, project, workspace)` (843-856); fields (547-548).
- G10 `register_workspace_subscriptions` (doorbell.rs:1145+; keyed:2111).

## H. Per-field patches to delete (folded into SeatSetup)

- H1 d6dcba47 gate 41: crew.rs slug swaps + test
  `relaunch_rebuilds_the_relaunched_seats_own_events_setup` (crew.rs:3007).
- H2 e1f33ef2 gate 42: sidecar fns (F8) + test
  `relaunch_without_the_flag_recovers_the_seats_delivery_log` +
  scripts/mutations/seat-delivery-log.spec.sh.
- H3 already-shared callees (keep, call from derive): E4-E6, E9-E11.

## Notes

- durable.rs: no seat-field set/read sites found; reserved
  precautionarily, release if untouched.
- Out of brief scope, flagged: A3/A4 (`flywheel add` hc+rex) build and
  launch seats with NO events prep, NO minted/recorded harness_session,
  and model pin applied directly. An added opencode seat cannot resume
  (E4 errors) and carries no events door. Captain to rule scope.
- C5 is the sharpest stem leak after C1: toron reservation namespace.

## Bead-2 leftover-stem audit (add paths + hook stem into SeatSetup)

All launch paths now derive one SeatSetup and launch only from it; the
registry stem survives only where the registry file is the namespace.

- Converted: `cmd_add` hc + `cmd_add_rex` derive/persist/launch-from-setup
  and record the minted `harness_session` via the new 8th
  `record_added_seat` arg (needle:
  `every_launch_path_assembles_argv_from_one_place`, now 4 paths).
- Converted: hook trampoline (`main.rs` HookTrampoline) resolves the
  reservation project through `pre_edit::project_for_pin` (setup slug,
  fail-closed `None`); the retained `find_seat_by_pin` read supplies only
  the harness kind for `hook_allowed` (needle:
  `hook_reservation_names_the_spawn_slug_not_the_registry_stem`).
- Converted: added seats relaunch/resume from their sidecar with the
  recorded session (needle:
  `added_seat_relaunches_and_resumes_from_its_sidecar`).
- Already on setup (747e91ff): `cmd_resume`, `crew relaunch`,
  `resume_all` pass the stem as the `setup_for_pin` lookup key only.
- Correctly stem-keyed (registry files are stem-keyed, not leftovers):
  `seat_adopt`, `restore_resumable`, `adopt_key`,
  `arrive_rebind_project` → `seat_adopt`, and all test fixtures.
- Deleted as dead: `harness_launch_args`, `harness_registry::plugin_dir_args`
  (derive owns plan+plugin+card+session assembly now), and the
  `harness_launch_args_is_the_same_for_every_harness_spelling` test.
- Addendum: `prepare_seat_events` keeps the pre-747e91ff HOME-unset
  fail-closed edge (warn + doorbell fallback, no mint) in the effectful
  interpreter; gather/derive stay pure and total (needle:
  `home_unset_skips_events_with_doorbell_fallback`).

## Gate-45 follow-up: harness-launch inventory (SeatLaunch gate)

Compiler gate: `SeatLaunch` (seat_setup.rs) has a private field and only
`spawn(&SeatSetup)` / `resume(&SeatSetup)` constructors, so a launch
function that takes it cannot be called with hand-rolled argv. Retyped
(seats only): `start_agent_with_retry`, `start_agent_with_retry_profile`,
`start_agent_with_retry_dyn_profile`, `rex_env_command`,
`prepare_rex_launch_command`, `rex_launch_script_contents`
(test-only backdoor: `SeatLaunch::for_tests`, `#[cfg(test)]` — prod cannot
call it). Raw non-seat twins: `rex_command_raw`,
`prepare_rex_command_raw`, `rex_script_contents_raw`.

Converted (each launches from a setup now):
- `cmd_recover` (main.rs): `setup_for_pin` + `SeatLaunch::resume`, rex
  via `resume_launch_build` + `pane_run`, hc via
  `start_agent_with_retry_dyn_profile` (needle:
  `recover_respawn_reopens_the_recorded_session_on_a_private_server`).
- `crew-control relaunch` hc (crew.rs): `setup_for_pin` + `SeatLaunch::resume`.
- `respawn_binding` hc + rex (internal.rs): recorded seat resumes via
  `setup_for_pin`; rebind derives a transient setup for the new harness
  (recorded session carries over, never persisted over the primary);
  unregistered seat derives transiently, never persisted.
- Pane-crew compose hc + rex (pane.rs `spawn_crew_into`,
  `spawn_crew_into_rex`): `setup_for_spawn_plan` (fresh session minted +
  sidecar persisted) + `SeatLaunch::spawn`; rate-limit fallback derives
  transiently (persist=false: the pin keeps its primary setup).
- Spawn-drain jobs hc + rex (pane.rs `launch_spawn_job_hc/rex`): same
  pattern via `setup_for_spawn_plan`.
- Env-pin hop rex (envpin_hop.rs): transient setup for the next harness.
  The hc arm stays a direct split+`agent_start`: a pane's env is fixed at
  split, so the pin rides the split env there by design.
- Tests pass exact argv via `SeatLaunch::for_tests` (poisoned-arg guard,
  taken-name retry, rex command rendering, spill tests).
- Needles restated for the new spelling:
  `every_launch_path_assembles_argv_from_one_place` accepts
  `setup.argv_launch` or `SeatLaunch::spawn|resume(&setup)`;
  bd-k56p6 M1 breaks the `SeatLaunch::spawn(&setup)` constructor.

Listed with reason (not seats, stay off the gate):
- Profile/squad try-outs (profile.rs, squad.rs): direct backend
  `agent_start` for one-shot dry runs, never registered.
- Headless runs (headless.rs `Command::new("pi")`): no pane, no seat.
- Opencode API probe (harness_api.rs `Command::new("opencode")`): reads
  the session/model, never launches a seat.
- Burst shell probe (burst.rs): `prepare_rex_command_raw` with `sh -c`,
  a shell probe, never a harness.
- Peer/boot primes (spawn.rs `pane_run(&prev, &prime)`,
  `pane_run(&pane_id, &peer_args[0])`): prompt text into a live seat pane,
  not launches. Recipe fallback (`try_recipe_launch*`): transport inside
  the retry loop, fed the SeatLaunch argv by its callers.
