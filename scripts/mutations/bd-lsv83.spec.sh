# Sourced by scripts/verify-mutations.sh. bd-lsv83 / v1.
CARGO_ARGS=(-p flywheel --bin flywheel)
TEST_FILTER=(v1_verifier_liveness_report_only_and_marker_required)

mutation "L1  load marker is ignored" \
    file=src/events_proof.rs \
    expect=v1_verifier_liveness_report_only_and_marker_required \
    find='    let (pid, liveness, _marker_mtime) = load_marker_info(&state_dir, plugin)?;' \
    replace='    let (pid, liveness, _marker_mtime): (u64, String, std::time::SystemTime) = (1, "pid 1 alive".to_string(), std::time::SystemTime::UNIX_EPOCH);'

mutation "L2  dead marker pid becomes hard gate" \
    file=src/events_proof.rs \
    expect=v1_verifier_liveness_report_only_and_marker_required \
    find=$'    let pid_alive = crate::daemon::process_alive(pid as u32);\n    let ppid_alive = ppid.is_some_and(|ppid| crate::daemon::process_alive(ppid as u32));\n    let detail = if pid_alive {\n        format!("pid {pid} alive")\n    } else {\n        match ppid {\n            Some(ppid) if ppid_alive => {\n                format!("pid {pid} exited (ppid {ppid} alive)")\n            }\n            Some(ppid) => format!("pid {pid} exited (ppid {ppid} dead)"),\n            None => format!("pid {pid} exited"),\n        }\n    };' \
    replace=$'    if !crate::daemon::process_alive(pid as u32) {\n        bail!("{plugin} load marker pid {pid} is not running");\n    }\n    let detail = format!("pid {pid} alive");'
