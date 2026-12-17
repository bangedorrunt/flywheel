// governed-by: ADR-0016
//! Pure snapshot reporting projections.
//!
//! This module consumes an assembled snapshot only. It does not read state,
//! clocks, environment, or external services.

use crate::snapshot::Snapshot;

/// Captain bearings: one-line fleet summary for TTY surfaces.
pub(crate) const COALITION_LIVE_SECS: u64 = 48 * 3600;

pub(crate) fn looks_like_pane_id(pin: &str) -> bool {
    let Some((workspace, pane)) = pin.split_once(':') else {
        return false;
    };
    !workspace.is_empty() && pane.starts_with('p')
}

pub(crate) fn fleet_joinable(pins: &[crate::snapshot::PinRow]) -> bool {
    // bd-s109e: reboot-killed panes leave the registry intact but are absent.
    pins.iter()
        .any(|pin| !looks_like_pane_id(&pin.pin) && !pin.pin.is_empty() && pin.status != "dead")
}

pub(crate) fn coalition_is_live(created_at: &str, now_unix: u64) -> bool {
    let Ok(timestamp) = chrono::DateTime::parse_from_rfc3339(created_at) else {
        return false;
    };
    now_unix.saturating_sub(timestamp.timestamp() as u64) < COALITION_LIVE_SECS
}

/// Wave11 projection hub — pure serializers over `&Snapshot`, no I/O.
/// Doors call these; the fixture test asserts they agree on core facts.
/// Wave11 projection hub — pure serializers over `&Snapshot`, no I/O.
/// `progress` is live (progress door); `status_core`/`robot`/`serve` are
/// pure cores proven by the wave11 fixture (residual: global fleet doors
/// keep current shape until per-project scoping lands).
#[allow(dead_code)]
pub(crate) fn status_core(snap: &Snapshot) -> serde_json::Value {
    crate::snapshot::status_core_counts(snap)
}

#[allow(dead_code)]
pub(crate) fn progress(snap: &Snapshot) -> serde_json::Value {
    crate::snapshot::progress_view(snap)
}

#[allow(dead_code)]
pub(crate) fn robot(snap: &Snapshot) -> serde_json::Value {
    crate::snapshot::robot_view(snap)
}

#[allow(dead_code)]
pub(crate) fn serve(snap: &Snapshot) -> serde_json::Value {
    crate::snapshot::serve_view(snap)
}

pub(crate) fn bearings_line(snap: &Snapshot) -> String {
    let join = if snap.joinable { " JOINABLE" } else { "" };
    format!(
        "fleet: {} pins{join}{}",
        snap.pins.len(),
        if snap.degraded.is_empty() {
            String::new()
        } else {
            format!(" (degraded: {})", snap.degraded.join(","))
        }
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seat(name: &str, status: &str) -> crate::snapshot::PinRow {
        crate::snapshot::PinRow {
            pin: name.into(),
            status: status.into(),
            verdict: String::new(),
            source: "hc".into(),
            since: String::new(),
            bead: None,
            reservations: Vec::new(),
            pane_id: format!("{name}-pane"),
            kind: None,
            cwd: None,
            pending: false,
            npub: None,
            last_active_ts_us: None,
            identity_pin: None,
            observed_pin: None,
        }
    }

    #[test]
    fn dead_registered_seats_are_not_a_joinable_fleet() {
        let dead = vec![
            seat("CrewOne", "dead"),
            seat("CrewTwo", "dead"),
            seat("CrewThree", "dead"),
        ];
        assert!(
            !fleet_joinable(&dead),
            "only dead seats are not a fleet to join"
        );
        let mut mixed = dead;
        mixed.push(seat("CrewLive", "idle"));
        assert!(fleet_joinable(&mixed), "one live seat is joinable");
    }

    #[test]
    fn bearings_are_deterministic_and_surface_degradation() {
        let snapshot = Snapshot {
            schema: "flywheel-snapshot.v1".into(),
            generated_at: 1,
            workspace: "w".into(),
            freshness_epoch: 1,
            pins: Vec::new(),
            lanes: Vec::new(),
            mail: crate::snapshot::MailCounts {
                owed: 0,
                acked: 0,
                resulted: 0,
                degraded: false,
            },
            degraded: vec!["mail".into()],
            joinable: true,
            held_paths: Vec::new(),
            coalitions: Vec::new(),
            launch_pending: 0,
            loop_state: Default::default(),
            project: String::new(),
            workspace_id: String::new(),
            progress: serde_json::Value::Null,
            runs: Vec::new(),
            fleet_workspaces: Vec::new(),
            fleet_agents: Vec::new(),
            diagnostics: Vec::new(),
        };
        assert_eq!(
            bearings_line(&snapshot),
            "fleet: 0 pins JOINABLE (degraded: mail)"
        );
    }
}
