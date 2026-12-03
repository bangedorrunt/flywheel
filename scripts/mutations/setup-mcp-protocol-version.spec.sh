#!/usr/bin/env bash
# Sourced by scripts/verify-mutations.sh.
# pi 1.8 reads `protocol`, not `protocolVersion`; the adapter-only
# protocolVersion (or directTools) must never be written into mcp.json —
# reintroducing it must turn the witness RED.

CARGO_ARGS=(-p flywheel --bin flywheel)
TEST_FILTER=(setup_mcp_pi_entry_is_adapter_free)

mutation "P1  setup-mcp reintroduces an adapter-only protocolVersion" \
    file=src/main.rs \
    expect=setup_mcp_pi_entry_is_adapter_free \
    find='        o.insert("protocol".into(), serde_json::json!("2026-07-28"));' \
    replace='        o.insert("protocol".into(), serde_json::json!("2026-07-28")); o.insert("protocolVersion".into(), serde_json::json!("2026-07-28"));'
