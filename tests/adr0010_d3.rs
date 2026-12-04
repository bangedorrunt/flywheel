//! ADR-0010 D3: Busy|Idle|Unknown|Dead verdicts; kind-9 sparse verbs.
//! Binary-only crate: structural assertions scan source (D0 pattern);
//! behavioral property tests live in src/workspace.rs unit tests.
//! Test names: adr0010_d3_* — filtered by `mbx +nightly-aarch64-apple-darwin test adr0010_d3`.

const WORKSPACE: &str = include_str!("../src/workspace.rs");
const MAIN: &str = include_str!("../src/main.rs");

#[test]
fn adr0010_d3_presence_is_sourced_verdict_enum() {
    for variant in ["Busy", "Idle", "Unknown", "Dead"] {
        assert!(
            WORKSPACE.contains(variant),
            "workspace.rs missing verdict {variant}"
        );
    }
    assert!(
        WORKSPACE.contains("source"),
        "verdicts must carry a source field"
    );
    for gone in ["    Working,", "    Blocked,", "    Done,"] {
        assert!(
            !WORKSPACE.contains(gone),
            "flat state {gone:?} must not survive as a variant"
        );
    }
}

#[test]
fn adr0010_d3_no_consumer_branch_reachable_from_unknown() {
    assert!(
        WORKSPACE.contains("Some(Presence::Idle { .. }) => true"),
        "prompt gate must prompt only on exact Idle"
    );
    assert!(
        WORKSPACE.contains("| None => false"),
        "prompt gate must refuse Unknown/missing outright, never fall back to hc"
    );
    assert!(
        WORKSPACE.contains("fn verdict_for"),
        "verdict_for(presence, plane_status, endpoint_alive) must exist"
    );
    assert!(
        WORKSPACE.contains("hc-evidence"),
        "hc-derived verdicts must be labeled evidence, not authority"
    );
    assert!(
        WORKSPACE.contains("never trusted"),
        "native idle distrust must be stated at the verdict site"
    );
}

#[test]
fn adr0010_d3_status_prints_verdict_plus_source() {
    assert!(
        MAIN.contains("status_token()") || MAIN.contains("verdict"),
        "cmd_status must render verdict per pin"
    );
    assert!(
        WORKSPACE.contains("fn status_token"),
        "Presence::status_token must render verdict(source)"
    );
}
