//! Pure step-to-seat binder (ADR-0022 D8).
//!
//! Answers "which live seat serves this step". Decision only: no wiring into
//! the engine or the doorbell, no I/O. The reconciler (D7) and the SeatMachine
//! come later. Each binding is journaled with the step's effect key elsewhere;
//! journaling is NOT in this slice.

use serde::{Deserialize, Serialize};

use crate::kernel::{SeatHarness, SeatRole};
use crate::stages::StageContext;

/// A step's needs, from its stage contract with step overrides.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StepNeed {
    pub step: String,
    pub role: String,
    pub harness: Option<String>,
    pub model: Option<String>,
    /// StageMode vocabulary (`read-only` | `workspace-write` | `isolated`).
    pub mode: Option<String>,
    pub context: StageContext,
    /// Pins that authored the work a review/verify step checks (the steps its
    /// stage contract `reads` were bound to). Empty = no author constraint.
    #[serde(default)]
    pub reviews_author: std::collections::BTreeSet<String>,
    /// The pin invoking the compose run (`AGENT_NAME`), if any. A Warm step
    /// prefers its invoker's own idle seat over the alphabetical first idle
    /// match, so a seat running work in its own session keeps the step
    /// instead of yielding to an older leftover. Never overrides the author
    /// exclusion above: the caller wins only inside the non-author set.
    #[serde(default)]
    pub caller: Option<String>,
}

/// Where a live seat runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum SeatPlacement {
    #[default]
    Pane,
    Headless,
}

/// A live seat.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LiveSeat {
    pub pin: String,
    pub role: SeatRole,
    pub harness: SeatHarness,
    pub model: Option<String>,
    /// StageMode vocabulary (`read-only` | `workspace-write` | `isolated`).
    pub mode: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    #[serde(default)]
    pub placement: SeatPlacement,
    pub idle: bool,
    /// The harness can start a new session in the same pane.
    pub fresh_session: bool,
    /// Last time the seat went idle, ms since epoch. Absent = unknown,
    /// so `__bind-seat` / `__reconcile-seats` input stays compatible.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idle_since_ms: Option<u64>,
}

/// Binder policy.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BindPolicy {
    pub crew_max: usize,
    pub headless_allowed: bool,
}

/// Binding outcome, first match wins in D8 table order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "binding", rename_all = "kebab-case")]
pub enum Binding {
    Reuse { pin: String },
    FreshSession { pin: String },
    Other { pin: String },
    Headless,
    Spawn,
    Patch { pin: String, fields: Vec<String> },
    Wait { reason: String },
}

fn matches(need: &StepNeed, seat: &LiveSeat) -> bool {
    if need.role != seat.role.as_str() {
        return false;
    }
    if let Some(h) = &need.harness
        && seat.harness.as_str() != h
    {
        return false;
    }
    if let Some(m) = &need.model
        && seat.model.as_deref() != Some(m.as_str())
    {
        return false;
    }
    if let Some(mode) = &need.mode
        && seat.mode.as_deref() != Some(mode.as_str())
    {
        return false;
    }
    true
}

fn is_author(need: &StepNeed, pin: &str) -> bool {
    need.reviews_author.contains(pin)
}

fn diff_fields(need: &StepNeed, seat: &LiveSeat) -> Vec<String> {
    let mut fields = Vec::new();
    if let Some(h) = &need.harness
        && seat.harness.as_str() != h
    {
        fields.push("harness".to_string());
    }
    if let Some(m) = &need.model
        && seat.model.as_deref() != Some(m.as_str())
    {
        fields.push("model".to_string());
    }
    if let Some(mode) = &need.mode
        && seat.mode.as_deref() != Some(mode.as_str())
    {
        fields.push("mode".to_string());
    }
    fields
}

/// Pure fold: which live seat serves this step. Candidates are pin-ordered,
/// so a replay binds the same way. Never borrows another role's seat.
pub fn bind(need: &StepNeed, seats: &[LiveSeat], policy: &BindPolicy) -> Binding {
    let mut same_role: Vec<&LiveSeat> = seats
        .iter()
        .filter(|s| s.role.as_str() == need.role)
        .collect();
    same_role.sort_by(|a, b| a.pin.cmp(&b.pin));

    let non_author: Vec<&LiveSeat> = same_role
        .iter()
        .filter(|s| !is_author(need, &s.pin))
        .copied()
        .collect();

    let idle_matching: Vec<&LiveSeat> = non_author
        .iter()
        .filter(|s| s.idle && matches(need, s))
        .copied()
        .collect();

    if need.context == StageContext::Warm {
        // A seat composing work for immediate run keeps its own step when
        // it is an idle same-role candidate; otherwise the alphabetical
        // first idle match wins as before.
        let reuse = match need.caller.as_deref() {
            Some(caller) => idle_matching
                .iter()
                .find(|s| s.pin.as_str() == caller)
                .or_else(|| idle_matching.first()),
            None => idle_matching.first(),
        };
        if let Some(seat) = reuse {
            return Binding::Reuse {
                pin: seat.pin.clone(),
            };
        }
    }

    if need.context == StageContext::Fresh {
        if let Some(seat) = idle_matching.iter().find(|s| s.fresh_session) {
            return Binding::FreshSession {
                pin: seat.pin.clone(),
            };
        }
        if let Some(seat) = idle_matching.first() {
            return Binding::Other {
                pin: seat.pin.clone(),
            };
        }
        if policy.headless_allowed {
            return Binding::Headless;
        }
        if seats.len() < policy.crew_max {
            return Binding::Spawn;
        }
    }

    if !non_author.is_empty() && idle_matching.is_empty() {
        let mut mismatched: Vec<(&LiveSeat, Vec<String>)> = Vec::new();
        for seat in &non_author {
            let fields = diff_fields(need, seat);
            if !fields.is_empty() {
                mismatched.push((seat, fields));
            }
        }
        if mismatched.len() == non_author.len() {
            let (seat, fields) = &mismatched[0];
            return Binding::Patch {
                pin: seat.pin.clone(),
                fields: fields.clone(),
            };
        }
    }

    if need.context == StageContext::Warm {
        if policy.headless_allowed {
            return Binding::Headless;
        }
        if seats.len() < policy.crew_max {
            return Binding::Spawn;
        }
    }

    Binding::Wait {
        reason: "no seat within crew_max".to_string(),
    }
}

/// Thin JSON edge for the `__bind-seat` verb and the future D7 reconciler.
/// `bind` stays pure; this only translates JSON in/out.
#[derive(Debug, serde::Deserialize)]
struct BindRequest {
    need: StepNeed,
    seats: Vec<LiveSeat>,
    policy: BindPolicy,
}

pub fn bind_json(input: &str) -> anyhow::Result<String> {
    let req: BindRequest = serde_json::from_str(input)?;
    let binding = bind(&req.need, &req.seats, &req.policy);
    Ok(serde_json::to_string(&binding)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::stages::StageContext;

    fn need(role: &str, context: StageContext) -> StepNeed {
        StepNeed {
            step: "s".to_string(),
            role: role.to_string(),
            harness: Some("h".to_string()),
            model: None,
            mode: None,
            context,
            reviews_author: std::collections::BTreeSet::new(),
            caller: None,
        }
    }

    fn seat(pin: &str, role: &str, idle: bool, fresh: bool) -> LiveSeat {
        LiveSeat {
            pin: pin.to_string(),
            role: role.to_string().into(),
            harness: "h".to_string().into(),
            model: None,
            mode: None,
            effort: None,
            placement: SeatPlacement::Pane,
            idle,
            fresh_session: fresh,
            idle_since_ms: None,
        }
    }

    fn policy(max: usize, headless: bool) -> BindPolicy {
        BindPolicy {
            crew_max: max,
            headless_allowed: headless,
        }
    }

    #[test]
    fn seat_binder_warm_idle_reuse() {
        let need = need("coder", StageContext::Warm);
        let seats = vec![
            seat("b", "coder", true, false),
            seat("a", "coder", true, false),
        ];
        assert_eq!(
            bind(&need, &seats, &policy(5, false)),
            Binding::Reuse {
                pin: "a".to_string()
            }
        );
    }

    /// The gate-10 compose shape: the seat running the compose (the caller)
    /// is an idle same-role candidate alongside an alphabetically earlier
    /// leftover. The caller keeps its own step instead of yielding to the
    /// leftover.
    #[test]
    fn seat_binder_warm_prefers_the_callers_own_idle_seat() {
        let mut need = need("coder", StageContext::Warm);
        need.caller = Some("LilacBeaver".to_string());
        let seats = vec![
            seat("LilacBeaver", "coder", true, false),
            seat("AzureBeaver", "coder", true, false),
        ];
        assert_eq!(
            bind(&need, &seats, &policy(5, false)),
            Binding::Reuse {
                pin: "LilacBeaver".to_string()
            }
        );
    }

    /// The caller preference needs an idle seat: a busy caller falls back
    /// to the alphabetical first idle match.
    #[test]
    fn seat_binder_warm_busy_caller_falls_back_to_first_idle() {
        let mut need = need("coder", StageContext::Warm);
        need.caller = Some("LilacBeaver".to_string());
        let seats = vec![
            seat("LilacBeaver", "coder", false, false),
            seat("AzureBeaver", "coder", true, false),
        ];
        assert_eq!(
            bind(&need, &seats, &policy(5, false)),
            Binding::Reuse {
                pin: "AzureBeaver".to_string()
            }
        );
    }

    #[test]
    fn seat_binder_busy_seat_not_reused() {
        let need = need("coder", StageContext::Warm);
        let seats = vec![seat("a", "coder", false, false)];
        assert_ne!(
            bind(&need, &seats, &policy(1, false)),
            Binding::Reuse {
                pin: "a".to_string()
            }
        );
        assert_eq!(
            bind(&need, &seats, &policy(1, false)),
            Binding::Wait {
                reason: "no seat within crew_max".to_string()
            }
        );
    }

    #[test]
    fn seat_binder_fresh_with_session_gives_new_session() {
        let need = need("coder", StageContext::Fresh);
        let seats = vec![seat("a", "coder", true, true)];
        assert_eq!(
            bind(&need, &seats, &policy(5, false)),
            Binding::FreshSession {
                pin: "a".to_string()
            }
        );
    }

    #[test]
    fn seat_binder_fresh_without_session_prefers_other_idle() {
        let need = need("coder", StageContext::Fresh);
        let seats = vec![
            seat("a", "coder", true, false),
            seat("b", "coder", true, false),
        ];
        assert_eq!(
            bind(&need, &seats, &policy(5, false)),
            Binding::Other {
                pin: "a".to_string()
            }
        );
    }

    #[test]
    fn seat_binder_fresh_without_idle_gives_headless_when_allowed() {
        let need = need("coder", StageContext::Fresh);
        let seats = vec![LiveSeat {
            pin: "a".to_string(),
            role: "coder".to_string().into(),
            harness: "h".to_string().into(),
            model: None,
            mode: None,
            effort: None,
            placement: SeatPlacement::Pane,
            idle: false,
            fresh_session: false,
            idle_since_ms: None,
        }];
        assert_eq!(bind(&need, &seats, &policy(5, true)), Binding::Headless);
    }

    #[test]
    fn seat_binder_fresh_without_idle_spawns_under_crew_max() {
        let need = need("coder", StageContext::Fresh);
        let seats = vec![LiveSeat {
            pin: "a".to_string(),
            role: "coder".to_string().into(),
            harness: "h".to_string().into(),
            model: None,
            mode: None,
            effort: None,
            placement: SeatPlacement::Pane,
            idle: false,
            fresh_session: false,
            idle_since_ms: None,
        }];
        let got = bind(&need, &seats, &policy(2, false));
        assert!(
            matches!(got, Binding::Spawn | Binding::Wait { .. }),
            "every seat is an author, so never Reuse: {got:?}"
        );
    }

    #[test]
    fn seat_binder_reviewer_never_author() {
        let mut need = need("reviewer", StageContext::Warm);
        need.reviews_author.insert("a".to_string());
        let seats = vec![seat("a", "reviewer", true, false)];
        let got = bind(&need, &seats, &policy(2, false));
        assert_ne!(
            got,
            Binding::Reuse {
                pin: "a".to_string()
            }
        );
        assert_eq!(got, Binding::Spawn);
    }

    /// bd-6setu.2: the author set is a SET — a review step refuses every pin
    /// bound to a step it reads, not just the first one.
    #[test]
    fn seat_binder_reviewer_refuses_every_author_in_the_set() {
        let mut need = need("reviewer", StageContext::Warm);
        need.reviews_author.insert("a".to_string());
        need.reviews_author.insert("b".to_string());
        let seats = vec![
            seat("a", "reviewer", true, false),
            seat("b", "reviewer", true, false),
        ];
        let got = bind(&need, &seats, &policy(2, false));
        assert!(
            matches!(got, Binding::Spawn | Binding::Wait { .. }),
            "every seat is an author, so never Reuse: {got:?}"
        );
    }

    #[test]
    fn seat_binder_mismatch_gives_patch_naming_fields() {
        let need = StepNeed {
            step: "s".to_string(),
            role: "coder".to_string(),
            harness: Some("h2".to_string()),
            model: Some("m2".to_string()),
            mode: Some("isolated".to_string()),
            context: StageContext::Warm,
            reviews_author: std::collections::BTreeSet::new(),
            caller: None,
        };
        let seats = vec![LiveSeat {
            pin: "a".to_string(),
            role: "coder".to_string().into(),
            harness: "h1".to_string().into(),
            model: Some("m1".to_string()),
            mode: Some("read-only".to_string()),
            effort: None,
            placement: SeatPlacement::Pane,
            idle: true,
            fresh_session: false,
            idle_since_ms: None,
        }];
        assert_eq!(
            bind(&need, &seats, &policy(5, false)),
            Binding::Patch {
                pin: "a".to_string(),
                fields: vec![
                    "harness".to_string(),
                    "model".to_string(),
                    "mode".to_string()
                ]
            }
        );
    }

    #[test]
    fn seat_binder_at_crew_max_waits() {
        let need = need("coder", StageContext::Fresh);
        let seats = vec![LiveSeat {
            pin: "a".to_string(),
            role: "coder".to_string().into(),
            harness: "h".to_string().into(),
            model: None,
            mode: None,
            effort: None,
            placement: SeatPlacement::Pane,
            idle: false,
            fresh_session: false,
            idle_since_ms: None,
        }];
        assert_eq!(
            bind(&need, &seats, &policy(1, false)),
            Binding::Wait {
                reason: "no seat within crew_max".to_string()
            }
        );
    }

    #[test]
    fn seat_binder_never_borrows_other_role() {
        let need = need("coder", StageContext::Warm);
        let seats = vec![seat("b", "reviewer", true, false)];
        assert_eq!(
            bind(&need, &seats, &policy(1, false)),
            Binding::Wait {
                reason: "no seat within crew_max".to_string()
            }
        );
    }

    #[test]
    fn seat_binder_pin_order_deterministic() {
        let need = need("coder", StageContext::Warm);
        let a_first = vec![
            seat("a", "coder", true, false),
            seat("b", "coder", true, false),
        ];
        let b_first = vec![
            seat("b", "coder", true, false),
            seat("a", "coder", true, false),
        ];
        assert_eq!(
            bind(&need, &a_first, &policy(5, false)),
            bind(&need, &b_first, &policy(5, false))
        );
    }

    #[test]
    fn seat_binder_json_round_trip() {
        let need = need("coder", StageContext::Warm);
        let seats = vec![seat("a", "coder", true, false)];
        let policy = policy(5, false);
        let input = serde_json::json!({"need": need, "seats": seats, "policy": policy}).to_string();
        let out = bind_json(&input).expect("valid json binds");
        let binding: Binding = serde_json::from_str(&out).expect("binding json parses");
        assert_eq!(
            binding,
            Binding::Reuse {
                pin: "a".to_string()
            }
        );
        assert!(out.contains("\"binding\":\"reuse\""), "tagged reuse: {out}");
    }

    #[test]
    fn seat_binder_json_malformed_errors() {
        assert!(bind_json("not json").is_err());
        assert!(bind_json("{\"need\":{}}").is_err());
    }
}
