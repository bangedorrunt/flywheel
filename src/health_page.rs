//! Hardening slice 2 (bd-c0ha): one captain page for a stale presence
//! heartbeat, then silence until recovery.
//!
//! The supervisor pass already pages a dead stop. This rides the same probe:
//! a heartbeat older than the
//! toron presence TTL pages only when [`pane_binding_may_clear`] says the
//! binding is an hc pane hc actually answered for, or a rex block it omitted.
//! A pin hc cannot see on purpose (freebuff, unknown harness) has no hc
//! heartbeat and is never a stall; rex lists every block it owns, so its
//! missing pane may page.

use std::collections::{BTreeMap, BTreeSet, HashSet};

/// toron's presence TTL (`toron-cli` plane.rs): a heartbeat older than this
/// is stale. The 45 minute dead-stop and 240s write-liveness windows are
/// different signals and stay separate.
pub const PRESENCE_TTL_SECS: u64 = 60;

/// What one hc-bound pin's presence row says.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HeartbeatSignal {
    /// A heartbeat inside the TTL.
    Fresh,
    /// Stale, and the binding is one hc may clear: page.
    Stale { age_secs: u64, line: String },
    /// Stale, but the binding is not hc-injectable (or terminal did not
    /// answer): keep it, never page.
    StaleKept,
}

/// One page-or-clear decision. Every variant is a state transition for
/// [`HealthHold`] and, in production, a supervisor message.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HealthEvent {
    /// An hc-bound pin's heartbeat went stale and was not already paged.
    StaleHeartbeat { pin: String, line: String },
    /// The heartbeat is fresh again (or the pin is gone): clear the hold.
    HeartbeatRecovered { pin: String },
}

/// Page-once state. Lives in the supervisor model so a replayed pass folds
/// the same holds, and a recovery clears them.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HealthHold {
    /// Pins already paged for a stale heartbeat.
    pub stale_pins: BTreeSet<String>,
}

impl HealthHold {
    /// Fold one probe snapshot. A stale eligible heartbeat pages once; a
    /// fresh beat clears. Kept heartbeats change nothing.
    pub fn observe(&mut self, heartbeats: &BTreeMap<String, HeartbeatSignal>) -> Vec<HealthEvent> {
        let mut out = Vec::new();
        for (pin, signal) in heartbeats {
            match signal {
                HeartbeatSignal::Stale { line, .. } => {
                    if self.stale_pins.insert(pin.clone()) {
                        out.push(HealthEvent::StaleHeartbeat {
                            pin: pin.clone(),
                            line: line.clone(),
                        });
                    }
                }
                HeartbeatSignal::Fresh => {
                    if self.stale_pins.remove(pin) {
                        out.push(HealthEvent::HeartbeatRecovered { pin: pin.clone() });
                    }
                }
                HeartbeatSignal::StaleKept => {}
            }
        }
        for pin in self.stale_pins.clone() {
            if !heartbeats.contains_key(&pin) {
                self.stale_pins.remove(&pin);
                out.push(HealthEvent::HeartbeatRecovered { pin });
            }
        }
        out
    }
}

/// The binding inputs for one spawn-registry pin.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HeartbeatRow {
    pub pin: String,
    pub harness: String,
    pub backend: String,
    pub pane_id: String,
}

/// Registry rows that could hold an hc pane binding. A row with no pin or
/// no pane is invisible to this probe (and to the wake layer).
pub fn registry_rows(cfg: &crate::config::Config, project: &str) -> Vec<HeartbeatRow> {
    // The serving plane, not the configured name (`pane_keep` matches
    // "hc"/"rex" exactly; `auto` is neither).
    let effective = crate::backend::resolve_plane(cfg).serving().to_string();
    let catalog = crate::profile::ProfileCatalog::load().ok();
    crate::state::load_spawn_registry(project)
        .into_iter()
        .filter_map(|e| {
            let pin = e.mail_identity.filter(|p| !p.trim().is_empty())?;
            if e.pane_id.trim().is_empty() {
                return None;
            }
            let harness = e.harness.unwrap_or_default();
            let backend = e
                .profile
                .as_deref()
                .and_then(|p| catalog.as_ref().map(|c| c.backend(p).to_string()))
                .unwrap_or_else(|| effective.clone());
            Some(HeartbeatRow {
                pin,
                harness,
                backend,
                pane_id: e.pane_id,
            })
        })
        .collect()
}

/// Latest heartbeat (unix seconds) per pin for `project`. Rows for other
/// projects are ignored; malformed lines are skipped. This reads the raw
/// projection on purpose: `toron presence list` drops rows past the TTL and
/// cannot show staleness.
pub fn latest_heartbeats(project: &str, body: &str) -> BTreeMap<String, u64> {
    let mut latest = BTreeMap::new();
    for line in body.lines() {
        let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        if v.get("project").and_then(|p| p.as_str()) != Some(project) {
            continue;
        }
        let (Some(name), Some(ts)) = (
            v.get("name").and_then(|n| n.as_str()),
            v.get("ts").and_then(serde_json::Value::as_u64),
        ) else {
            continue;
        };
        latest
            .entry(name.to_string())
            .and_modify(|t| {
                if ts > *t {
                    *t = ts;
                }
            })
            .or_insert(ts);
    }
    latest
}

/// Per-pin heartbeat signals. A pin with no projection row is absent: no
/// heartbeat is not a stall (freebuff has none by design). A stale row pages
/// only when its binding may clear.
pub fn heartbeat_signals(
    project: &str,
    now: u64,
    rows: &[HeartbeatRow],
    presence_body: &str,
    live_panes: Option<&HashSet<String>>,
) -> BTreeMap<String, HeartbeatSignal> {
    let beats = latest_heartbeats(project, presence_body);
    let mut out = BTreeMap::new();
    for row in rows {
        let Some(ts) = beats.get(&row.pin) else {
            continue;
        };
        let age = now.saturating_sub(*ts);
        let signal = if age <= PRESENCE_TTL_SECS {
            HeartbeatSignal::Fresh
        } else if crate::pane_keep::pane_binding_may_clear(
            &row.harness,
            &row.backend,
            &row.pane_id,
            live_panes,
        ) {
            HeartbeatSignal::Stale {
                age_secs: age,
                line: format!(
                    "loop-mode supervise: STALE HEARTBEAT in {project} — {} (pane {}, harness {}) has not beat for {age}s (>{PRESENCE_TTL_SECS}s) and hc no longer lists its pane",
                    row.pin, row.pane_id, row.harness
                ),
            }
        } else {
            HeartbeatSignal::StaleKept
        };
        out.insert(row.pin.clone(), signal);
    }
    out
}

/// One probe: read the presence projection, then fold the page-once state.
pub fn probe_events(
    project: &str,
    now: u64,
    presence_body: &str,
    rows: &[HeartbeatRow],
    live_panes: Option<&HashSet<String>>,
    hold: &mut HealthHold,
) -> Vec<HealthEvent> {
    hold.observe(&heartbeat_signals(
        project,
        now,
        rows,
        presence_body,
        live_panes,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pages(events: &[HealthEvent], pin: &str) -> bool {
        events
            .iter()
            .any(|e| matches!(e, HealthEvent::StaleHeartbeat { pin: p, .. } if p == pin))
    }

    fn row(pin: &str, harness: &str, backend: &str, pane: &str) -> HeartbeatRow {
        HeartbeatRow {
            pin: pin.into(),
            harness: harness.into(),
            backend: backend.into(),
            pane_id: pane.into(),
        }
    }

    #[test]
    fn a_stale_heartbeat_pages_once_and_a_mail_only_pin_does_not() {
        let live: HashSet<String> = ["w1:p1".to_string()].into_iter().collect();
        let now = 1_000_000u64;
        let stale_ts = now - PRESENCE_TTL_SECS - 1;
        let presence = format!(
            "{{\"name\":\"RustyOtter\",\"project\":\"p\",\"ts\":{stale_ts}}}\n\
             {{\"name\":\"SuperPin\",\"project\":\"p\",\"ts\":{stale_ts}}}\n\
             {{\"name\":\"PlaneDown\",\"project\":\"p\",\"ts\":{stale_ts}}}\n"
        );
        let rows = vec![
            row("RustyOtter", "opencode", "hc", "w1:p2"),
            row("FreeBuff", "freebuff", "hc", "w1:p9"),
            row("SuperPin", "opencode", "superlogical", "w1:p3"),
        ];
        let mut hold = HealthHold::default();

        let events = probe_events("p", now, &presence, &rows, Some(&live), &mut hold);
        assert!(
            pages(&events, "RustyOtter"),
            "an eligible stale heartbeat pages once: {events:?}"
        );
        assert!(
            !pages(&events, "FreeBuff"),
            "a freebuff pin with no heartbeat is not a stall"
        );
        assert!(
            pages(&events, "SuperPin"),
            "rex owns every block, so its missing pane may page"
        );
        assert!(!crate::pane_keep::pane_binding_may_clear(
            "freebuff",
            "hc",
            "w1:p9",
            Some(&live)
        ));

        let down = vec![row("PlaneDown", "opencode", "hc", "w1:p4")];
        let down_beats = heartbeat_signals("p", now, &down, &presence, None);
        assert_eq!(
            down_beats.get("PlaneDown"),
            Some(&HeartbeatSignal::StaleKept)
        );
        assert!(
            HealthHold::default().observe(&down_beats).is_empty(),
            "hc silence never pages"
        );

        let events = probe_events("p", now, &presence, &rows, Some(&live), &mut hold);
        assert!(
            events.is_empty(),
            "the next pass must not page again: {events:?}"
        );

        let fresh = format!("{{\"name\":\"RustyOtter\",\"project\":\"p\",\"ts\":{now}}}\n");
        let events = probe_events("p", now, &fresh, &rows, Some(&live), &mut hold);
        assert!(
            events.iter().any(
                |e| matches!(e, HealthEvent::HeartbeatRecovered { pin } if pin == "RustyOtter")
            ),
            "a fresh heartbeat clears the pin hold: {events:?}"
        );

        let events = probe_events("p", now, &presence, &rows, Some(&live), &mut hold);
        assert!(
            pages(&events, "RustyOtter"),
            "a second stall pages once more"
        );
    }
}
