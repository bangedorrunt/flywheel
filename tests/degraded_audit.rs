// governed-by: bd-z7w0 — degraded/fallback marker survey ledger.
//! Every degraded/fallback marker, its disposition, and when it fires.
//! Reachable markers are KEPT and their firing condition is pinned here;
//! deletions happen only with an unreachability proof, one commit each.
//! The Recover operator stays (rule). Functional reachability tests live
//! beside the code as degraded_audit_* unit tests; this file pins the
//! ledger structurally so a deletion without its proof fails loudly.
//!
//! Test anchor: `mbx test degraded_audit`.

const DAEMON: &str = include_str!("../src/daemon.rs");
const MAIN: &str = include_str!("../src/main.rs");
const PANE: &str = include_str!("../src/pane.rs");
const AGENTS: &str = include_str!("../AGENTS.md");
const ORCHESTRATION: &str = include_str!("../docs/agent-instructions/orchestration.md");
const CHANGELOG: &str = include_str!("../CHANGELOG.md");

/// The survey ledger: (marker, disposition, fires-when). A marker removed
/// from the code without updating this ledger fails here first.
const LEDGER: &[(&str, &str, &str)] = &[
    (
        "bypassed-no-effect-runner",
        "KEEP",
        "dry arms: run without --execute",
    ),
    (
        "Recover operator",
        "STAYS",
        "rule: supervised recovery, never deleted",
    ),
];

#[test]
fn degraded_audit_ledger_markers_present_in_code_or_docs() {
    for (marker, disposition, fires) in LEDGER {
        let needle = match *marker {
            "bypassed-no-effect-runner" => "bypassed-no-effect-runner",
            "Recover operator" => "fn cmd_recover",
            _ => unreachable!("ledger marker without a probe: {marker}"),
        };
        let haystacks = [DAEMON, MAIN, PANE, AGENTS, ORCHESTRATION, CHANGELOG];
        assert!(
            haystacks.iter().any(|h| h.contains(needle)),
            "{disposition} marker vanished without proof: {marker} (fires: {fires})"
        );
    }
}

#[test]
fn degraded_audit_no_deletion_without_proof() {
    assert_eq!(LEDGER.len(), 2, "survey covers both markers");
    for (marker, disposition, fires) in LEDGER {
        assert!(
            matches!(*disposition, "KEEP" | "STAYS"),
            "only proven-dead branches delete (none proven yet): {marker}"
        );
        assert!(!fires.is_empty(), "every row names when it fires: {marker}");
    }
}
