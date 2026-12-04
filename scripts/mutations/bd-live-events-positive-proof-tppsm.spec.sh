# Sourced by scripts/verify-mutations.sh.
# bd-live-events-positive-proof-tppsm / bd-events-plugins-uniform-05zl7:
# v1 load-marker verifier invariants.

CARGO_ARGS=(-p flywheel --bin flywheel)
TEST_FILTER=(
    events_proof::tests::manifest_lists_target_harnesses_with_exact_plugin_metadata
    events_proof::tests::v1_verifier_reads_load_marker_and_cursors_for_all_harnesses
    events_proof::tests::v1_verifier_liveness_report_only_and_marker_required
    events_proof::tests::v1_verifier_rejects_missing_subscriptions
    events_proof::tests::v1_verifier_requires_cursor_past_zero
    events_proof::tests::v1_marker_older_than_seat_start_fails
    events_proof::tests::delivery_log_reads_plugin_event_ids_not_a_doorbell_journal
)

PROOF=src/events_proof.rs

mutation "P1  dead pid becomes hard gate" \
    file=$PROOF \
    expect=events_proof::tests::v1_verifier_liveness_report_only_and_marker_required \
    find=$'    let pid_alive = crate::daemon::process_alive(pid as u32);\n    let ppid_alive = ppid.is_some_and(|ppid| crate::daemon::process_alive(ppid as u32));\n    let detail = if pid_alive {\n        format!("pid {pid} alive")\n    } else {\n        match ppid {\n            Some(ppid) if ppid_alive => {\n                format!("pid {pid} exited (ppid {ppid} alive)")\n            }\n            Some(ppid) => format!("pid {pid} exited (ppid {ppid} dead)"),\n            None => format!("pid {pid} exited"),\n        }\n    };' \
    replace=$'    if !crate::daemon::process_alive(pid as u32) {\n        bail!("{plugin} load marker pid {pid} is not running");\n    }\n    let detail = format!("pid {pid} alive");'

mutation "P2  marker freshness check removed" \
    file=$PROOF \
    expect=events_proof::tests::v1_marker_older_than_seat_start_fails \
    find='    ensure_not_before_seat_start(&marker_path, seat_dir, plugin, "load marker")?;' \
    replace='    let _ = (&marker_path, seat_dir, plugin);'

mutation "P3  cursor past-zero check removed" \
    file=$PROOF \
    expect=events_proof::tests::v1_verifier_requires_cursor_past_zero \
    find='        if cursor_rows.is_empty() {' \
    replace='        if false {'

mutation "P4  subscriptions check removed" \
    file=$PROOF \
    expect=events_proof::tests::v1_verifier_rejects_missing_subscriptions \
    find='    if !has_subscriptions {' \
    replace='    if false {'

mutation "P5  manifest drops load-marker record path" \
    file=$PROOF \
    expect=events_proof::tests::manifest_lists_target_harnesses_with_exact_plugin_metadata \
    find='                positive_record_rel_path: record_path,' \
    replace='                positive_record_rel_path: None,'
