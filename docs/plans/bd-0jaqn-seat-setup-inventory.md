# bd-0jaqn SeatSetup inventory (Step 0)

Root mechanism: `state::find_seat_by_pin` returns the registry **file stem**
(a path-hashed key, never the slug). Sites spending that string as an
identity token diverge from sites spending the CLI slug. Registry-keyed file
ops converge anyway (`spawn_registry_key` maps both spellings to one file)
and are marked SAFE.

77 sites: 9 launch paths (A) + 5 stem/key producers (B) + 9 stem consumers (C)
+ 20 convergent registry ops (D) + 12 env/session derivations (E) + 9 events
edge sites (F) + 10 doorbell cursor/ack sites (G) + 3 patches to delete (H).

## A. Launch paths (build env+argv+events, then launch)

| # | Path | Build | Project spelling |
|---|------|-------|------------------|
| A1 | spawn hc (`cmd_spawn` spawn.rs:2725) | env `plane_launch_env` 3332, model pin AFTER events 3351-3353, prepare 3338, mint 3382, entry 3494-3505, launch `start_agent_with_retry_profile` 3390 | slug |
| A2 | spawn rex (`cmd_spawn_rex` spawn.rs:3837) | `pane_env_for_launch` (model pin INSIDE, before events) 4281-4285, prepare 4291, mint 4307, entry 4409-4424, `rex_env_command` 4308 + pane_run | slug |
| A3 | add hc (`cmd_add` spawn.rs:705) | env 864 + MCP_PIN 865-869 + model pin 870-872; entry via `record_added_seat` 937-948; NO prepare call, NO mint, NO harness_session | slug, events unwired |
| A4 | add rex (`cmd_add_rex` spawn.rs:390) | env 536 + MCP_PIN 537-541 + model pin 542-544; `prepare_rex_launch_command` 559; entry via `record_added_seat` 593-604; NO prepare, NO mint, NO session | slug, events unwired |
| A5 | relaunch retype (`relaunch_seat_on_rex` crew.rs:272) | recorded args 306, env model None 307, prepare 311-318, command 319; adopt 335, pane_run 336-338 | CLI slug (gate 41) |
| A6 | respawn fresh shell (crew.rs:436-520) | reuses A5 command; split dir 451, adopt 471, bind 488-494, mail clear 496-500 | slug (gate 41); adopt uses stem (SAFE) |
| A7 | seat resume (`cmd_resume` seat_resume.rs:161) | recorded args 183, env model None 184, prepare 188-195, adopt 204, restore 202, exec 205 | **STEM (divergent)** |
| A8 | resume-all (`cmd_resume_all` seat_resume.rs:238) | reap 240, `load_resumable` 241, plan 209-234, delegates `flywheel seat resume <pin>` 270 | CLI project + pin; no own build |
| A9 | hook trampoline (main.rs:4105-4146) | `find_seat_by_pin` 4108 → `pre_edit::acquire` 4129, `lease_reason` 4128 | STEM (see C5/C6) |

A3/A4 are outside the briefed four; listed for a scope ruling. Added seats
have no events wiring and no `harness_session`, so a later resume/relaunch of
an added seat fails the recorded-id gate (E4).

## B. Stem/key producers

- B1 `find_seat_by_pin` (state.rs:349-371): returns `path.file_stem()` (366).
- B2 `find_resumable_by_pin` (state.rs:517-537): same stem shape (533).
- B3 `spawn_registry_key_with` (state.rs:299-316): dir-join hit →
  `state_key(abs)` = `{base}-{hash}`; else slug passthrough. Both spellings
  converge (test state.rs:4461).
- B4 `registry_key` (doorbell-core lib.rs:253-261): slash path →
  `{base}-{8hex}`, bare slug passthrough. Single owner (bd-z5ou).
- B5 `state_key` (state.rs:270-272): delegates to B4.

## C. Stem consumers

- C1 A7 prepare `&project` (seat_resume.rs:192) — DIVERGENT (stem as identity).
- C2 A5/A6 `seat_adopt(&seat_project)` (crew.rs:335,471) — SAFE (keyed).
- C3 A7 `seat_adopt` + `restore_resumable` (seat_resume.rs:202-204) — SAFE.
- C4 `restore_resumable` shelf→live (state.rs:541-554) — SAFE (keyed).
- C5 A9 `pre_edit::acquire(&stem)` → `toron reserve acquire --project <stem>`
  (pre_edit.rs:154-167) — DIVERGENT: toron project namespace has no
  stem/slug convergence; leases land under the wrong project.
- C6 A9 `lease_reason` → `current_bead_for_pin(stem)` (crew.rs:1397 via
  pre_edit.rs:134-138) — reads crew inbox under the stem; verify in impl.
- C7 arrive `seat_adopt(&seat_project)` (main.rs:12564-12568) — SAFE.
- C8 `project_for_pin` (pre_edit.rs:83-85) — passes stem through to C5/C6.
- C9 gate-41 test pins stem≠slug (crew.rs:3050-3056) — keep as needle.

## D. Convergent registry ops (SAFE either spelling)

`spawn_registry_file` (state.rs:556), `save_`/`load_`/`load_strict`
(1117/1217/1186), `plan_file` (578), `resumable_file` (395),
`load_`/`save_resumable` (401/408), `record_harness_session` (375),
`record_arrived_binding` (1139), `record_spawn_entry` (main.rs:21361),
`merge_spawn_registry` (spawn.rs:1671), `reap_dead_registry_rows_on`
(pane.rs:442), `seat_adopt` (swarm.rs:501), `save_agent_names` (1327),
`publish_agent_bindings` (1343), `load_agent_names` (1395; doorbell_host:817),
`load_captain_alias` (1412), `load_session_topology` (1510),
`register_workspace_subscriptions` (doorbell.rs:1145, keyed at 2111).

## E. Env/session derivation (re-derived per path today)

- E1 `pane_env_for_launch` (pane.rs:2748-2758): plane env + optional model pin.
- E2 `plane_launch_env` (hc.rs:88-140): HC_SOCKET_PATH/SESSION, FLYWHEEL_*,
  AGENT_NAME/FLYWHEEL_MAIL_AS, carried HOME/PATH/XDG_*/TORON_* env.
- E3 `apply_opencode_model_pin` (hc.rs:274-294): merges model into
  OPENCODE_CONFIG_CONTENT; both merge directions additive (hc.rs:271,
  spawn.rs:11327) + application-site test (pane.rs:7408-7474).
- E4 `resume_args` (seat_resume.rs:17-41): recorded id or typed refusal;
  standalone flag re-added here (gate 39, 37-39).
- E5/E6 `resume_launch_args` (145-148) + `_with_card` (44-53): + plugin dirs
  + crew card; card path default reads HOME (spawn.rs:2470-2474).
- E7 `mint_harness_session` (spawn.rs:2401-2420): ChosenId kinds only
  (opencode ses-*, claude uuid); standalone re-added here too (2407-2411).
- E8 `capture_harness_session` fallback (captain_directory.rs:193): env read.
- E9 `crew_card_args_for` (spawn.rs:2458-2468).
- E10 registry reads (pure of kind): `session_resume` / `standalone_arg` /
  `events_client` / `plugin_dir_args` / `canonical` (harness_registry.rs
  :195/:207/:440/:531/:393).
- E11 `bare_id` prefix strip (seat_resume.rs:11-14).
- E12 `with_recorded_harness` (spawn.rs:1659-1664): fills entry.harness.

Divergence: E7 mints at spawn (A1/A2) vs E4 requires recorded at
relaunch/resume (A5/A7) vs A3/A4 record nothing; model pin applied in A1
after events, in A2 before events (via E1), in A5/A7 never.

## F. Events prep edge (becomes SeatSetup inputs + persist)

- F1 `prepare_seat_events_before_launch` (spawn.rs:2345-2399): reads HOME,
  XDG_DATA_HOME, TORON_MCP_URL, clock, pi settings file, delivery-log
  resolve. Four production callers: A1 3338, A2 4291, A5 crew.rs:311, A7
  seat_resume.rs:188.
- F2 `SeatEventsSpec` (spawn.rs:1777-1791): already a value; built per path.
- F3 `plan_seat_events` (spawn.rs:1940-2103): PURE (spec → effects).
- F4 `interpret_seat_events` (spawn.rs:2120-2180): edge IO (token cli, fs).
- F5 `prepare_seat_events` (spawn.rs:2184-2204): plan+interpret glue, fail-open.
- F6 `ensure_seat_events_token` (spawn.rs:1704-1741): journal keyed
  (project, pin).
- F7 `token_path(state_dir, project, pin)` (events_tokens.rs:356-360).
- F8 `seat_delivery_log_sidecar` (spawn.rs:2291-2301) + `resolve_seat_delivery_log`
  (2310-2339): flag-write at spawn, sidecar recovery on relaunch/resume.
- F9 `#[cfg(test)] provision_seat_*` (spawn.rs:1744-1773): test-only.

## G. Doorbell cursor/ack (read-only; doorbell_host.rs + doorbell-core/rt are BrightCliff's)

- G1 `pin_cursor_us(state_dir, workspace, pin)` (doorbell.rs:2485-2491).
- G2 `wake_state_file` (doorbell.rs:2476-2478): `doorbell-wake-{workspace}.json`.
- G3/G4 `read/write_events_cursor` (doorbell_host.rs:316-329): `events-{pin}.cursor`.
- G5 `append_events_journal` (doorbell_host.rs:333-359): `events-{pin}.jsonl`.
- G6 `read_toron_cursor_via(toron_bin, project, pin)` (doorbell_host.rs:61; call 2865).
- G7 `fetch_inbox_via_cli(toron_bin, project, workspace, pin)` (:3162).
- G8 sweep seeding: registry rows by project + cursor by workspace (:2374-2381).
- G9 `RtHost { project, workspace }` (:543-548) via `new(cfg, project, workspace)` (:843).
- G10 parse rumor-time micros (:399); boot-drain/pulled_us feed (:2369-2381).

## H. Per-field patches to delete (behavior folds into SeatSetup)

- H1 d6dcba47 (gate 41): A5/A6 slug swaps (crew.rs:302-318,446-497) + needle
  `relaunch_rebuilds_the_relaunched_seats_own_events_setup` (crew.rs:3007).
- H2 e1f33ef2 (gate 42): F8 fns + flag branch (spawn.rs:2289-2339,2371-2376)
  + needle `relaunch_without_the_flag_recovers_the_seats_delivery_log`
  + `scripts/mutations/seat-delivery-log.spec.sh`.
- H3 Gate-39 duplication: `standalone_arg` inserted in both E7 (2407-2411)
  and E4 (37-39); `bare_id` (E11); crew-card default HOME read (E5/E9).

## Legacy fallback shape

Rows predating session support carry `harness_session: None` (legacy rows no
harness): fallback derives from the registry entry with the **slug** (never
the stem), then persists the derived SeatSetup so the next launch loads it.

## Reserved with no sites

`src/durable.rs`: no seat-field set/read found (loop resume semantics only).
Release the reservation if SeatSetup never touches it.
