# Sourced by scripts/verify-mutations.sh.
# bd-vg7wu: the pi verifier must report the pid stamped by the plugin's load
# marker. Dropping it leaves the live kill step with no pid to kill.

CARGO_ARGS=(--bin flywheel)
TEST_FILTER=(pi_receipt_carries_the_live_load_marker_pid)

mutation "M1 pi receipt drops the marker pid" \
    file=src/events_proof.rs \
    expect=pi_receipt_carries_the_live_load_marker_pid \
    find=$'            path: legacy_file.display().to_string(),\n            pid: Some(pid),' \
    replace=$'            path: legacy_file.display().to_string(),\n            pid: None,'

mutation "M2 a dead pi marker pid is a hard gate again" \
    file=src/events_proof.rs \
    expect=pi_receipt_carries_the_live_load_marker_pid \
    find=$'    let detail = if crate::daemon::process_alive(pid as u32) {\n        format!("pid {pid} alive")\n    } else {\n        match ppid {\n            Some(ppid) if crate::daemon::process_alive(ppid as u32) => {\n                format!("pid {pid} exited (ppid {ppid} alive)")\n            }\n            Some(ppid) => format!("pid {pid} exited (ppid {ppid} dead)"),\n            None => format!("pid {pid} exited"),\n        }\n    };' \
    replace=$'    if !crate::daemon::process_alive(pid as u32) {\n        bail!("{plugin} load marker pid {pid} is not alive");\n    }\n    let detail = format!("pid {pid} alive");'
