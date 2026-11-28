# Sourced by scripts/verify-mutations.sh. bd-2l90d live-test slicer.
CARGO_ARGS=(-p flywheel --test live_events_delivery)
TEST_FILTER=(a_fallback_ring_on_an_audit_row_is_counted)

mutation "S1  restore the substring ring filter" \
    file=tests/live_events_delivery.rs \
    expect=a_fallback_ring_on_an_audit_row_is_counted \
    find='        .filter_map(|line| {
            let doc = serde_json::from_str::<serde_json::Value>(line).ok()?;
            let actions = doc.get("actions")?.as_array()?;
            let rang = actions.iter().any(|action| {
                if let Some(prompt) = action.get("Prompt") {
                    prompt.get("pin").and_then(serde_json::Value::as_str) == Some(pin)
                        && prompt
                            .get("line")
                            .and_then(serde_json::Value::as_str)
                            .is_some_and(|text| text.contains(marker))
                } else {
                    false
                }
            });
            rang.then(|| line.clone())
        })
        .collect()' \
    replace='        .filter(|line| {
            let lower = line.to_ascii_lowercase();
            line.contains(pin)
                && (line.contains(marker) || lower.contains("prompt") || lower.contains("rung"))
                && !lower.contains("suppressed")
                && !lower.contains("deferred")
        })
        .cloned()
        .collect()'
