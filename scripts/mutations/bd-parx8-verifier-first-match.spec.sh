# Sourced by scripts/verify-mutations.sh.
# bd-parx8: verifier must not accept first cursor row at 0 when another is past 0.

CARGO_ARGS=(--bin flywheel)
TEST_FILTER=(v1_verifier_requires_cursor_past_zero)

mutation "M1 cursor verifiers fall back to the first cursor row" \
    file=src/events_proof.rs \
    expect=v1_verifier_requires_cursor_past_zero \
    find=$'    let cursor = if let Some((_, _, c)) = cursor_rows\n        .iter()\n        .find(|(_, _, c)| cursor_past_zero(Some(c)))\n    {\n        Some(c.clone())' \
    replace=$'    let cursor = if let Some((_, _, c)) = cursor_rows\n        .iter()\n        .find(|_| true)\n    {\n        Some(c.clone())'
