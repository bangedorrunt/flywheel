# Sourced by scripts/verify-mutations.sh.
# bd-live-events-positive-proof-tppsm: positive MCP Events plugin delivery
# verifier and data-driven HarnessSpec manifest.

CARGO_ARGS=(-p flywheel --bin flywheel)
TEST_FILTER=(
    events_proof::tests::manifest_lists_target_harnesses_with_exact_plugin_metadata
    events_proof::tests::agy_verifier_enforces_pid_health_watch_and_optional_cursor
    events_proof::tests::claude_opencode_and_pi_verifiers_reject_inactive_and_accept_positive
)

PROOF=src/events_proof.rs

mutation "P1  verify_agy_bridge accepts degraded status.json" \
    file=$PROOF \
    expect=events_proof::tests::agy_verifier_enforces_pid_health_watch_and_optional_cursor \
    find='    if doc.get("degraded").and_then(Value::as_bool) == Some(true) {' \
    replace='    if false {'

mutation "P2  verify_agy_bridge ignores failing watch count" \
    file=$PROOF \
    expect=events_proof::tests::agy_verifier_enforces_pid_health_watch_and_optional_cursor \
    find='    if failing > 0 {' \
    replace='    if false {'

mutation "P3  verify_agy_bridge accepts zero watching subscriptions" \
    file=$PROOF \
    expect=events_proof::tests::agy_verifier_enforces_pid_health_watch_and_optional_cursor \
    find='    if top_watching == 0 && !conv_watching {' \
    replace='    if false {'

mutation "P4  require_cursor_if_requested skips missing cursor check" \
    file=$PROOF \
    expect=events_proof::tests::agy_verifier_enforces_pid_health_watch_and_optional_cursor \
    find='    if require_cursor && cursor.is_none() {' \
    replace='    if false && cursor.is_none() {'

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

mutation "P7  harness_proof_specs drops plugin metadata from HarnessSpec" \
    file=$PROOF \
    expect=events_proof::tests::manifest_lists_target_harnesses_with_exact_plugin_metadata \
    find='                    ("legacy_bridge", Some(kind), rel_dir, Some(record))' \
    replace='                    ("legacy_bridge", None, None, None)'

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
