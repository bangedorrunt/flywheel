# Sourced by scripts/verify-mutations.sh.
# bd-k56p6: v1 verifier must accept active watch subscriptions.

CARGO_ARGS=(--bin flywheel)
TEST_FILTER=(v1_verifier_rejects_missing_subscriptions)

mutation "M1 v1 verifier ignores watch subscriptions" \
    file=src/events_proof.rs \
    expect=v1_verifier_rejects_missing_subscriptions \
    find='    let has_watches = has_v1_watches(&state_dir)?;' \
    replace='    let has_watches = false;'
