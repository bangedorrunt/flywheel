# Sourced by scripts/verify-mutations.sh. bd-2l90d live-test slicer.
CARGO_ARGS=(-p flywheel --test live_events_delivery)
TEST_FILTER=(
    a_fallback_ring_on_an_audit_row_is_counted
    the_expired_event_id_scopes_the_ring
    a_missing_or_foreign_journal_is_loud
    a_robot_status_row_names_the_seat_workspace
    a_fresh_seat_journal_is_waited_for_then_checked
)

mutation "S1  restore the substring ring filter" \
    file=tests/live_events_delivery.rs \
    expect=a_fallback_ring_on_an_audit_row_is_counted \
    find='            let rang = claimed
                && actions.iter().any(|action| {' \
    replace='            let lower = line.to_ascii_lowercase();
            let rang = claimed && line.contains(pin) && lower.contains("prompt") && !lower.contains("deferred");
            let _ = actions.iter().any(|action| {'

mutation "S2  journal path derived from the project again" \
    file=tests/live_events_delivery.rs \
    expect=a_missing_or_foreign_journal_is_loud \
    find='    doorbell_rt::FileStore::new(state_dir).journal_file(workspace)' \
    replace='    state_dir.join("journals").join(format!("doorbell-journal-project.jsonl"))'

mutation "S3  workspace read from the old top-level field" \
    file=tests/live_events_delivery.rs \
    expect=a_robot_status_row_names_the_seat_workspace \
    find='    doc.get("agents")
        .and_then(serde_json::Value::as_array)?' \
    replace='    doc.get("workspace_id")
        .and_then(serde_json::Value::as_array)?'

mutation "S4  no bounded wait for a fresh seat journal" \
    file=tests/live_events_delivery.rs \
    expect=a_fresh_seat_journal_is_waited_for_then_checked \
    find='    let deadline = Instant::now() + timeout;
    loop {
        let lines = journal_lines(path);
        if lines.iter().any(|line| line.contains(pin)) {
            return lines;
        }
        if Instant::now() >= deadline {
            panic!(
                "doorbell journal {} never recorded a row for {pin} within {timeout:?}",
                path.display()
            );
        }
        std::thread::sleep(Duration::from_millis(500));
    }' \
    replace='    let _ = (pin, timeout, Instant::now());
    journal_lines(path)'
