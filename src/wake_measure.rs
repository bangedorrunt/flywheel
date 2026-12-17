//! flywheel's side of toron's wake log (`toron_core::wake_measure`, read by
//! `toron wake-report`): one line per note typed on toron's fallback order.
//! The adapters' deliveries are counted by toron's events stream.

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
