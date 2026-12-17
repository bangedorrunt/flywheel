//! Pure crew core: wake text, presence words, the bead flood gate and the
//! persisted wake memory. No I/O, no tokio/toron/hc.

use std::collections::BTreeMap;

/// The ONE owner of agent-facing wake text (bd-ofa1s).
pub mod agent_text;
/// Fenced wake core (bd-0nem): presence words, flood gate, wake memory.
pub mod wake_core;
pub use wake_core::{PresenceVerdict, parse_presence_word};

/// bd-b2b3-serialize: `SelfIndex` is reachable from `WorkspaceModel`, which the
/// run-state checkpoint log must serialize. Both maps are pin -> npub strings;
/// npubs are public keys, so a local snapshot carries no secret.
#[derive(Debug, Default, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct SelfIndex {
    pins: BTreeMap<String, String>,
    npubs: BTreeMap<String, String>,
}

impl SelfIndex {
    pub fn insert_pin(&mut self, pin: String, npub: Option<String>) {
        if let Some(n) = npub.filter(|s| !s.is_empty()) {
            let n = n.to_lowercase();
            self.npubs.insert(n.clone(), pin.clone());
            self.pins.insert(pin, n);
        } else {
            self.pins.entry(pin).or_default();
        }
    }

    pub fn npub(&self, pin: &str) -> Option<&str> {
        let n = self.pins.get(pin)?;
        if n.is_empty() { None } else { Some(n.as_str()) }
    }
}

/// fnv1a64 (bd-z5ou): single owner of the registry-key hash. Formerly
/// duplicated byte-identically in flywheel `state` and doorbell-rt
/// `file_host` behind "mirrors" comments — the second copy is how key
/// skew goes silent.
pub fn fnv1a64(s: &str) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for b in s.bytes() {
        h ^= b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

/// Registry key (bd-z5ou): bare slugs pass through, slash paths hash to
/// `{base}-{8hex}`. Single owner; both the flywheel registry and the
/// daemon resolver read through this.
pub fn registry_key(project: &str) -> String {
    if project.contains('/') {
        let base = project.rsplit('/').next().unwrap_or(project);
        let h = fnv1a64(project);
        format!("{base}-{:08x}", (h & 0xffff_ffff) as u32)
    } else {
        project.to_string()
    }
}

/// Captain-fact promotion, split in two so both hosts share the rule
/// (bd-z5ou): `fact_captain_pin` owns the role precedence (captain, else
/// wheelhouse); `fact_prompt_line` owns the line shape. The Idle check
/// stays host-side (workspace reads its Presence map, the daemon its
/// sticky verdicts) — only the precedence + format unify.
pub fn fact_captain_pin(roles: &BTreeMap<String, String>) -> Option<String> {
    roles
        .get("captain")
        .or_else(|| roles.get("wheelhouse"))
        .cloned()
}

pub fn fact_prompt_line(summary: &str) -> String {
    format!("{} {summary}", agent_text::WAKE_PREFIX)
}

/// What a queued ring line carries, parsed back out of the line itself so the
/// queue stays plain strings across the journal. Order is the ring's priority:
/// a captain-side wake is never hidden behind a peer or machine line.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, serde::Serialize, serde::Deserialize,
)]
pub(crate) enum WakeKind {
    /// Machine chatter: journaled, never rung on its own.
    Notice,
    /// Routine mail / digest: rides the next real wake.
    Digest,
    /// Peer directive.
    Peer,
    /// Act at idle: a mail wake. Outranks a peer line, so a captain brief is
    /// never buried under peer chatter.
    AtIdle,
    /// Act now (urgent mail, release request).
    ActNow,
}

/// Why a drain was parked. `None` is a normal idle drain; `TimedOut` means the
/// events door missed its ack bound and the wake must be typed on fallback.
/// The wire form stays a bool so journals written before this split still load.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(from = "bool", into = "bool")]
pub(crate) enum EventsFallback {
    #[default]
    None,
    TimedOut,
}

impl From<bool> for EventsFallback {
    fn from(value: bool) -> Self {
        if value { Self::TimedOut } else { Self::None }
    }
}

impl From<EventsFallback> for bool {
    fn from(value: EventsFallback) -> Self {
        matches!(value, EventsFallback::TimedOut)
    }
}

/// Does this line carry urgency worth classifying as such (wake class, digest
/// escalation)? Broader than [`is_act_now_line`] on purpose: a peer request is
/// urgent enough to name, never urgent enough to interrupt.
pub fn is_urgent_line(line: &str) -> bool {
    matches!(
        agent_text::classify(line),
        WakeKind::ActNow | WakeKind::Peer
    ) || line.contains("URGENT steer")
        || line.contains("ack-sla-expired")
        || line.contains("unacked for")
        || line.starts_with("[reclassify]")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn presence_word_map_is_single_sourced() {
        for w in ["idle", "done", " IDLE "] {
            assert_eq!(parse_presence_word(w), PresenceVerdict::Idle);
        }
        for w in ["working", "busy"] {
            assert_eq!(parse_presence_word(w), PresenceVerdict::Busy);
        }
        assert_eq!(parse_presence_word("blocked"), PresenceVerdict::Blocked);
        for w in ["dead", "endpoint-dead", "endpoint"] {
            assert_eq!(parse_presence_word(w), PresenceVerdict::Dead);
        }
        for w in ["", "mystery", "null"] {
            assert_eq!(parse_presence_word(w), PresenceVerdict::Unknown);
        }
    }

    #[test]
    fn fact_promotion_prefers_captain_over_wheelhouse() {
        let mut roles = BTreeMap::new();
        assert_eq!(fact_captain_pin(&roles), None);
        roles.insert("wheelhouse".into(), "PinW".into());
        assert_eq!(fact_captain_pin(&roles).as_deref(), Some("PinW"));
        roles.insert("captain".into(), "PinC".into());
        assert_eq!(fact_captain_pin(&roles).as_deref(), Some("PinC"));
        assert_eq!(fact_prompt_line("deploy"), "[wake] deploy");
        assert!(
            is_urgent_line("[reclassify] vehicle: none (topology=open) — miss"),
            "GS-048 reclassify announce must deliver"
        );
        assert!(!is_urgent_line(
            "[wake] New message in the team room. Read it with: toron channel read"
        ));
    }
}
