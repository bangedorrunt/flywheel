# Sourced by scripts/verify-mutations.sh. bd-lsv83.
CARGO_ARGS=(-p flywheel --bin flywheel)
TEST_FILTER=(
    claude_verifier_accepts_the_real_cursors_layout
    claude_receipt_carries_the_live_bridge_pid_and_fails_dead
)

mutation "L1  the claude load marker is ignored again" \
    file=src/events_proof.rs \
    expect=claude_receipt_carries_the_live_bridge_pid_and_fails_dead \
    find='    let (pid, liveness, _marker_mtime) = load_marker_info(&state_dir, "claude_plugin")?;' \
    replace='    let (pid, liveness, _marker_mtime): (u64, String, std::time::SystemTime) = (0, String::new(), std::time::SystemTime::UNIX_EPOCH);'

mutation "L2  a dead marker pid is a hard gate again" \
    file=src/events_proof.rs \
    expect=claude_receipt_carries_the_live_bridge_pid_and_fails_dead \
    find=$'    let detail = if crate::daemon::process_alive(pid as u32) {\n        format!("pid {pid} alive")\n    } else {\n        match ppid {\n            Some(ppid) if crate::daemon::process_alive(ppid as u32) => {\n                format!("pid {pid} exited (ppid {ppid} alive)")\n            }\n            Some(ppid) => format!("pid {pid} exited (ppid {ppid} dead)"),\n            None => format!("pid {pid} exited"),\n        }\n    };' \
    replace=$'    if !crate::daemon::process_alive(pid as u32) {\n        bail!("{plugin} load marker pid {pid} is not alive");\n    }\n    let detail = format!("pid {pid} alive");'
