//! Step 4a: flywheel's older wake paths write one ring line each into the
//! shared day file (`toron wake-report` reads it). The adapters' deliveries
//! are counted by toron's events stream; see `toron_core::wake_measure`.
//!
//! Paths named here: `inbox-host` (comms inbox host ring), `comms-direct`
//! (a direct comms ring after a send), `mail-wake` (the NIP-17 mail wake
//! host), `doorbell` (the doorbell's plane sink: mail, events pump, cron,
//! beads poller and webhook rings all leave through it), `crew-prompt`
//! (crew/captain prompt wakes) and `peer-wake` (peer p2p wakes).

pub(crate) const INBOX_HOST: &str = "inbox-host";
pub(crate) const COMMS_DIRECT: &str = "comms-direct";
pub(crate) const MAIL_WAKE: &str = "mail-wake";
pub(crate) const DOORBELL: &str = "doorbell";
pub(crate) const CREW_PROMPT: &str = "crew-prompt";
pub(crate) const PEER_WAKE: &str = "peer-wake";
/// A note typed on toron's fallback order (ADR-0049 in toron).
pub(crate) const FALLBACK: &str = "fallback";

/// Record one delivered ring. Never fails the caller.
pub(crate) fn ring(
    path: &str,
    project: &str,
    pin: &str,
    corr: &str,
    route: Option<&str>,
    event_at_ms: Option<u64>,
) {
    toron_core::wake_measure::record(&toron_core::wake_measure::Ring {
        path,
        seat: pin,
        corr,
        project: (!project.is_empty()).then_some(project),
        route,
        event_at_ms,
    });
}
