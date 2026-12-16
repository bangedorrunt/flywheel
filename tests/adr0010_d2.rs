// governed-by: ADR-0010 D2 (bd-8jlv) — Wave A.1 gate.
//! The only ack is the cursor `toron next` commits; re-presenting an
//! unacked wake is toron serve's job (ADR-0049), not the workspace's.

const WORKSPACE: &str = include_str!("../src/workspace.rs");

/// D2 mint (retired): `Msg::WakeAck` had no sender outside tests; the only ack
/// is the cursor `toron next` commits (bd-doorbell-daemon-sink-wake-only-yfqz).
/// The variant must not come back as a second ack path.
#[test]
fn adr0010_d2_wake_ack_variant_is_retired() {
    assert!(
        !WORKSPACE.contains("WakeAck {"),
        "Msg::WakeAck is deleted: the cursor is the one ack"
    );
}
