# Sourced by scripts/verify-mutations.sh.
# bd-y5dvc.8 lane A: each moved wall-clock read is swapped back; the fixed
# clock test or the host clock fence must then go RED.

CARGO_ARGS=(-p flywheel --bin flywheel --test host_clock_fence)
TEST_FILTER=(bd_y5dvc8_lanea allowlist_counts_are_exact production_hosts_use_injected_clocks)

mutation "L1  program status stamp reads the wall clock" \
    file=src/doorbell_host.rs \
    expect=bd_y5dvc8_lanea_program_status_stamp_uses_the_held_clock \
    find='                    status,
                    now_us: clock.now_micros() as u64,' \
    replace='                    status,
                    now_us: crate::doorbell::now_micros(),'

mutation "L2  presence stamp reads the wall clock" \
    file=src/doorbell_host.rs \
    expect=bd_y5dvc8_lanea_presence_stamp_uses_the_held_clock \
    find='                    status: ag.agent_status.as_str().to_string(),
                    now_us: clock.now_micros() as u64,' \
    replace='                    status: ag.agent_status.as_str().to_string(),
                    now_us: crate::doorbell::now_micros(),'

mutation "L3  hook turn state reads the wall clock" \
    file=src/doorbell_host.rs \
    expect=allowlist_counts_are_exact \
    find=$'    let state_dir = config::state_dir();\n    let now = clock.now_micros();' \
    replace=$'    let state_dir = config::state_dir();\n    let now = crate::turn_hooks::now_us();'

mutation "L4  events-lost reconcile reads the wall clock" \
    file=src/doorbell_host.rs \
    expect=production_hosts_use_injected_clocks \
    find='            status: ag.agent_status.as_str().to_string(),
            now_us: clock.now_micros() as u64,' \
    replace='            status: ag.agent_status.as_str().to_string(),
            now_us: crate::doorbell::now_micros(),'

mutation "L5  RtHost construction reads the wall clock" \
    file=src/doorbell_host.rs \
    expect=bd_y5dvc8_lanea_new_uses_the_held_clock \
    find='        let now = clock.now_unix();
        let mut model = workspace::WorkspaceModel::from_environment();' \
    replace='        let now = crate::doorbell::now_micros() as u64;
        let mut model = workspace::WorkspaceModel::from_environment();'

mutation "L6  restart_wake cursor floor reads the wall clock" \
    file=src/doorbell_host.rs \
    expect=production_hosts_use_injected_clocks \
    find='                resume.lock().ok().and_then(|g| g.clone()),
                clock.now_unix(),' \
    replace='                resume.lock().ok().and_then(|g| g.clone()),
                crate::doorbell::now_micros() as u64,'

mutation "L7  run_embedded generation stamp reads the wall clock" \
    file=src/doorbell_host.rs \
    expect=production_hosts_use_injected_clocks \
    find='    let generation = doorbell::WatcherGen::capture(&exe_path, clock.now_unix());' \
    replace='    let generation = doorbell::WatcherGen::capture(&exe_path, crate::doorbell::now_micros() as u64);'

mutation "L8  run_embedded_async cursor stamp reads the wall clock" \
    file=src/doorbell_host.rs \
    expect=production_hosts_use_injected_clocks \
    find='                doorbell_rt::wake_brain::read_cursor(&config::state_dir(), workspace),
                clock.now_unix(),' \
    replace='                doorbell_rt::wake_brain::read_cursor(&config::state_dir(), workspace),
                crate::doorbell::now_micros() as u64,'
