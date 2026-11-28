# Sourced by scripts/verify-mutations.sh.
# A busy peer target's directive is DEFERRED through the one handoff, never
# dropped (bd-ncgyf).
# Test-Change: a_busy_target_defers_through_the_handoff — the handoff now carries
# the mail reference; the test still proves the deferral is made.

CARGO_ARGS=(-p flywheel --bin flywheel)
TEST_FILTER=(cmd::peer::tests::a_busy_target_defers_through_the_handoff)

mutation "P1  a busy target's p2p wake is dropped instead of deferred" \
    file=src/cmd/peer.rs \
    expect=a_busy_target_defers_through_the_handoff \
    find=$'    crate::doorbell::append_deferred_wake_with_mail(\n        &crate::config::state_dir(),\n        &directive.project,\n        pin,\n        line,\n        &crate::doorbell::DeferredMailRef {\n            created_us: i64::try_from(crate::doorbell::now_micros()).ok(),\n            id: deferred_wake_id(directive),\n        },\n        Some(directive.verb),\n    )\n    .map_err(|e| anyhow::anyhow!("record the deferred p2p wake: {e}"))?;\n' \
    replace=$'    let _ = (pin, line);\n'
