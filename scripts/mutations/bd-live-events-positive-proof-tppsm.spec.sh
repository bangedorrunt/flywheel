# Sourced by scripts/verify-mutations.sh.
# bd-live-events-positive-proof-tppsm: positive MCP Events plugin delivery
# verifier and data-driven HarnessSpec manifest.

CARGO_ARGS=(-p flywheel --bin flywheel)
TEST_FILTER=(
    events_proof::tests::manifest_lists_target_harnesses_with_exact_plugin_metadata
    events_proof::tests::agy_verifier_enforces_pid_health_watch_and_optional_cursor
    events_proof::tests::claude_opencode_and_pi_verifiers_reject_inactive_and_accept_positive
    delivery_log_reads_plugin_event_ids_not_a_doorbell_journal
    delivery_log_flag_is_set_only_for_the_live_seat
    pi_verifier_reads_the_real_version_one_cursors_file
    claude_verifier_reads_the_npm_core_watches_file
    agy_verifier_reads_the_real_version_one_cursors_file
    events_proof::tests::agy_verifier_reads_the_real_cursor_and_pid_layout
    readiness_all_cursors_zero_passes_without_require_cursor
)

PROOF=src/events_proof.rs

mutation "P1  dead agy marker pid is a hard gate again" \
    file=$PROOF \
    expect=events_proof::tests::agy_verifier_enforces_pid_health_watch_and_optional_cursor \
    find=$'    let detail = if crate::daemon::process_alive(pid as u32) {\n        format!("pid {pid} alive")\n    } else {\n        match ppid {\n            Some(ppid) if crate::daemon::process_alive(ppid as u32) => {\n                format!("pid {pid} exited (ppid {ppid} alive)")\n            }\n            Some(ppid) => format!("pid {pid} exited (ppid {ppid} dead)"),\n            None => format!("pid {pid} exited"),\n        }\n    };' \
    replace=$'    if !crate::daemon::process_alive(pid as u32) {\n        bail!("{plugin} load marker pid {pid} is not alive");\n    }\n    let detail = format!("pid {pid} alive");' 

mutation "P2  agy verifier drops the marker pid from the receipt" \
    file=$PROOF \
    expect=events_proof::tests::agy_verifier_enforces_pid_health_watch_and_optional_cursor \
    find=$'        path: marker_path.display().to_string(),\n        pid: Some(pid),' \
    replace=$'        path: marker_path.display().to_string(),\n        pid: None,'

mutation "P3  agy verifier accepts a seat with no subscriptions" \
    file=$PROOF \
    expect=events_proof::tests::agy_verifier_reads_the_real_cursor_and_pid_layout \
    find='    if !has_cursor_subscriptions(&state_dir)? {' \
    replace='    if false {'

mutation "P4  readiness requires cursor past 0 again" \
    file=$PROOF \
    expect=readiness_all_cursors_zero_passes_without_require_cursor \
    find=$'    if !require_cursor {\n        return Ok(rows.first().map(|(_, _, cursor)| cursor.clone()));\n    }' \
    replace=$'    if false {\n        return Ok(rows.first().map(|(_, _, cursor)| cursor.clone()));\n    }'  

mutation "P5  watch_entry_is_active treats stopped or failed watches as active" \
    file=$PROOF \
    expect=events_proof::tests::claude_opencode_and_pi_verifiers_reject_inactive_and_accept_positive \
    find='    !matches!(phase_or_status, Some("failed" | "stopped" | "error"))
        && phase_or_status == Some("active")
        && entry.get("stopped").and_then(Value::as_bool) != Some(true)' \
    replace='    true'

mutation "P6  verify_opencode_inline ignores non-empty lastError" \
    file=$PROOF \
    expect=events_proof::tests::claude_opencode_and_pi_verifiers_reject_inactive_and_accept_positive \
    find='        if non_empty_str(doc.get("lastError")).is_some() {' \
    replace='        if false {'

mutation "V1  cursor parser ignores the version-one cursors array" \
    file=$PROOF \
    expect=pi_verifier_reads_the_real_version_one_cursors_file \
    find='    if let Some(rows) = doc.get("cursors").and_then(Value::as_array) {' \
    replace='    if let Some(rows) = doc.get("cursors").and_then(Value::as_array).filter(|_| false) {'

mutation "P7  harness_proof_specs drops plugin metadata from HarnessSpec" \
    file=$PROOF \
    expect=events_proof::tests::manifest_lists_target_harnesses_with_exact_plugin_metadata \
    find='                    ("plugin", Some(kind), rel_dir, Some(record))' \
    replace='                    ("plugin", None, None, None)'

mutation "P8  verify_pi_extension accepts a missing subscription id" \
    file=$PROOF \
    expect=events_proof::tests::claude_opencode_and_pi_verifiers_reject_inactive_and_accept_positive \
    find='        let sub_id = non_empty_str(doc.get("subscriptionId")).ok_or_else(|| {
            anyhow!(
                "pi_extension missing subscriptionId: {}",
                legacy_file.display()
            )
        })?;' \
    replace='        let sub_id = "sub-present".to_string();'

mutation "L1  live count reads the doorbell journal again" \
    file=$PROOF \
    expect=delivery_log_reads_plugin_event_ids_not_a_doorbell_journal \
    find='    let raw = fs::read_to_string(path)
        .with_context(|| format!("missing or unreadable delivery log: {}", path.display()))?;' \
    replace='    let raw = fs::read_to_string("/tmp/doorbell-journal.jsonl")
        .with_context(|| format!("missing or unreadable delivery log: {}", path.display()))?;'

mutation "F2  delivery-log flag leaks to fleet seats" \
    file=src/cmd/spawn.rs \
    expect=delivery_log_flag_is_set_only_for_the_live_seat \
    find='            if let Some(path) = &spec.delivery_log {' \
    replace='            if let Some(path) = Some(std::path::PathBuf::from("/tmp/fleet.jsonl")).as_ref() {'
