# Sourced by scripts/verify-mutations.sh.
# Liveness is report-only: dead pid must not block progress proof.

CARGO_ARGS=(--bin flywheel)
TEST_FILTER=(v1_verifier_liveness_report_only_and_marker_required)

mutation "M1 dead pid becomes hard gate" \
    file=src/events_proof.rs \
    expect=v1_verifier_liveness_report_only_and_marker_required \
    find=$'    let pid_alive = crate::daemon::process_alive(pid as u32);\n    let ppid_alive = ppid.is_some_and(|ppid| crate::daemon::process_alive(ppid as u32));\n    let detail = if pid_alive {\n        format!("pid {pid} alive")\n    } else {\n        match ppid {\n            Some(ppid) if ppid_alive => {\n                format!("pid {pid} exited (ppid {ppid} alive)")\n            }\n            Some(ppid) => format!("pid {pid} exited (ppid {ppid} dead)"),\n            None => format!("pid {pid} exited"),\n        }\n    };' \
    replace=$'    if !crate::daemon::process_alive(pid as u32) {\n        bail!("{plugin} load marker pid {pid} is not running");\n    }\n    let detail = format!("pid {pid} alive");'
