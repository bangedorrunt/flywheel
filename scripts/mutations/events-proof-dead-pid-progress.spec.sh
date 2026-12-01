# Sourced by scripts/verify-mutations.sh.
# bd-lsv83: liveness is report-only; readiness allows cursor 0 without
# --require-cursor, while delivery proof still requires cursor/seen evidence.

CARGO_ARGS=(--bin flywheel)
TEST_FILTER=(restamp_on_persist_layout_marker_newest_pid_dead_passes readiness_all_cursors_zero_passes_without_require_cursor readiness_all_cursors_zero_fails_with_require_cursor)

mutation "D1  dead marker pid is a hard gate again" \
    file=src/events_proof.rs \
    expect=restamp_on_persist_layout_marker_newest_pid_dead_passes \
    find=$'    let detail = if crate::daemon::process_alive(pid as u32) {\n        format!("pid {pid} alive")\n    } else {\n        match ppid {\n            Some(ppid) if crate::daemon::process_alive(ppid as u32) => {\n                format!("pid {pid} exited (ppid {ppid} alive)")\n            }\n            Some(ppid) => format!("pid {pid} exited (ppid {ppid} dead)"),\n            None => format!("pid {pid} exited"),\n        }\n    };' \
    replace=$'    if !crate::daemon::process_alive(pid as u32) {\n        bail!("{plugin} load marker pid {pid} is not alive");\n    }\n    let detail = format!("pid {pid} alive");'

mutation "D2  readiness requires cursor past 0 again" \
    file=src/events_proof.rs \
    expect=readiness_all_cursors_zero_passes_without_require_cursor \
    find=$'    if !require_cursor {\n        return Ok(rows.first().map(|(_, _, cursor)| cursor.clone()));\n    }' \
    replace=$'    if false {\n        return Ok(rows.first().map(|(_, _, cursor)| cursor.clone()));\n    }'
