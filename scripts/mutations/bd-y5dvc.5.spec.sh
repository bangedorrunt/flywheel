# Sourced by scripts/verify-mutations.sh. bd-y5dvc.5 (FB2 part 1).
# One mutation per decision the spawn-marker tests claim to cover.

CARGO_ARGS=(-p flywheel --bin flywheel)
TEST_FILTER=(
    graph_marker_is_written_after_a_successful_spawn
    a_failed_marker_write_bumps_the_loop_counter
    graph_spawn_effect_retries_with_a_new_ordinal_key
    graph_spawn_journal_decisions_live_in_the_loop
    b2_dispatch_only_starts_from_idle
    b3_a_complete_bead_stays_complete
    b4_the_same_seed_replays_the_same_phase_trace
    b1_a_failed_effect_keeps_one_key_and_is_never_reinvoked
    throttle_holds_across_successive_polls
    journal_failure_counter_lives_outside_the_poll_loop
)

# A failed spawn must not leave a marker that blocks restarts.
mutation "FB2-R1  marker written before the spawn" \
    file=src/durable.rs \
    expect=graph_marker_is_written_after_a_successful_spawn \
    find='    let child = std::process::Command::new(exe)' \
    replace='    let _ = crate::project_state::write_atomic(&marker, workflow.as_bytes());
    let child = std::process::Command::new(exe)'

# The journal bridge must actually invoke the provider, not invent success.
mutation "FB2-R3  spawn effect answers without invoking the provider" \
    file=src/effect_journal.rs \
    expect=graph_spawn_effect_retries_with_a_new_ordinal_key \
    find='            .dispatch(&req, move |_spawn_req| run_invoke(provider))' \
    replace='            .dispatch(&req, move |_req| ProviderOutcome::Delivered(serde_json::json!({})))'

# A dropped marker write must be counted, not ignored.
mutation "FB2-R2  marker write error discarded" \
    file=src/durable.rs \
    expect=graph_marker_is_written_after_a_successful_spawn \
    find='        note_journal_failure(marker_failures, "graph marker", e);' \
    replace='        let _ = e;'

# The marker-write failure must reach the shared counter.
mutation "FB2-R11  marker failure audit dropped" \
    file=src/durable.rs \
    expect=a_failed_marker_write_bumps_the_loop_counter \
    find='        note_journal_failure(marker_failures, "graph marker", e);' \
    replace='        let _ = e;'

# B1: a non-settled row must not be reported as success.
mutation "FB2-R9  non-settled effect reads as success" \
    file=src/effect_journal.rs \
    expect=b1_a_failed_effect_keeps_one_key_and_is_never_reinvoked \
    find='        Ok(res) if res.state == EffectState::Settled => res.outcome,' \
    replace='        Ok(res) => res.outcome,'

# B4: mixing a per-call value into the seed must break same-seed determinism.
mutation "FB2-R10  seed mixed with a per-call counter" \
    file=src/durable.rs \
    expect=b4_the_same_seed_replays_the_same_phase_trace \
    find='        let mut state = seed;' \
    replace='        static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let mut state = seed ^ N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);'

# B2: widening Dispatch to every phase must break the phase-transition invariant.
mutation "FB2-R7  dispatch accepted from any phase" \
    file=src/durable_transition.rs \
    expect=b2_dispatch_only_starts_from_idle \
    find='        (LoopPhase::Idle, LoopEvent::Dispatch { .. }) => Ok(LoopPhase::Dispatched),' \
    replace='        (_, LoopEvent::Dispatch { .. }) => Ok(LoopPhase::Dispatched),'

# B3: adding a Complete->Dispatch transition must break terminality.
mutation "FB2-R8  a completed bead can be dispatched again" \
    file=src/durable_transition.rs \
    expect=b3_a_complete_bead_stays_complete \
    find='        (LoopPhase::Idle, LoopEvent::Dispatch { .. }) => Ok(LoopPhase::Dispatched),' \
    replace='        (LoopPhase::Idle, LoopEvent::Dispatch { .. }) => Ok(LoopPhase::Dispatched),
        (LoopPhase::Complete, LoopEvent::Dispatch { .. }) => Ok(LoopPhase::Dispatched),'

# The effect store must be opened once, not on every spawn.
mutation "FB2-R4  effect store opened per spawn" \
    file=src/durable.rs \
    expect=graph_spawn_journal_decisions_live_in_the_loop \
    find='    let effect_dispatcher = crate::effect_journal::journal_store().map(EffectDispatcher::new);' \
    replace='    let effect_dispatcher: Option<EffectDispatcher> = None;'

# The retry ordinal must be capped at 16 and audited.
mutation "FB2-R5  retry ordinal has no cap" \
    file=src/durable.rs \
    expect=graph_spawn_journal_decisions_live_in_the_loop \
    find=$'    for n in 0..16 {\n        let key = format!("{base}:{n}");' \
    replace=$'    for n in 0..1 {\n        let key = format!("{base}:{n}");'

# An unsettled row without a marker must hold, not spawn.
mutation "FB2-R6  unsettled effect row is ignored" \
    file=src/durable.rs \
    expect=graph_spawn_journal_decisions_live_in_the_loop \
    find='                note_journal_failure(failures, "graph spawn held", why);' \
    replace='                let _ = why;'
