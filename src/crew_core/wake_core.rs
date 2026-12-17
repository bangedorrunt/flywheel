// governed-by: ADR-0035
//! Fenced wake core (ADR-0035, bd-0nem): presence words, the bead flood
//! gate and the persisted wake memory. **std + serde only**: no tokio, no
//! Nostr client types, no filesystem, clock, env, or sibling imports
//! (fenced by test below).

use std::collections::{BTreeMap, BTreeSet};

/// One presence-word verdict (bd-z5ou): the single owner of the
/// 20001/jsonl state-word map. Both hosts read through this — the
/// workspace `Presence` adds the evidence source, the daemon host reads
/// the verdict directly. blocked reads as Busy (occupied, digest not
/// prompt); done reads as Idle; anything unparseable is Unknown.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum PresenceVerdict {
    Idle,
    Busy,
    /// A permission/question/auth dialog is open: typing would answer it on
    /// the operator's behalf, so this is never a typing target (bd-6qae0).
    Blocked,
    Dead,
    Unknown,
}

pub fn parse_presence_word(s: &str) -> PresenceVerdict {
    match s.trim().to_ascii_lowercase().as_str() {
        "idle" | "done" => PresenceVerdict::Idle,
        "working" | "busy" => PresenceVerdict::Busy,
        "blocked" => PresenceVerdict::Blocked,
        "dead" | "endpoint-dead" | "endpoint" => PresenceVerdict::Dead,
        _ => PresenceVerdict::Unknown,
    }
}

/// More than this many previously-unseen ready beads in ONE poll is the
/// runaway-create signature (bd-eign.2: 40 junk beads in ~4 min; legit
/// ADR-0022 waves are 5-6). Matches the retired `bead_flood_verdict`.
pub(crate) const FLOOD_NEW_THRESHOLD: usize = 6;

/// The persisted wake memory: the flood guard's seen-set, WaitCorr holds
/// and the captain digest batch.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct WakeModel {
    /// Bead ids the flood guard already counted (pause absorbs them).
    pub flood_seen: BTreeSet<String>,
    /// WaitCorr holds: corr -> needed-by unix secs.
    pub waits: BTreeMap<String, u64>,
    /// Captain-relevant wakes awaiting the afk digest batch.
    pub digests: Vec<DigestEntry>,
}

impl WakeModel {
    /// True when nothing is tracked (serde skip guard for ActiveLoop).
    pub fn is_empty(&self) -> bool {
        self.flood_seen.is_empty() && self.waits.is_empty() && self.digests.is_empty()
    }
}

/// The flood guard's verdict (bd-0cet plane: dispatch Proceed vs Pause).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FloodGate {
    /// At or below threshold (or nothing unseen) — dispatch proceeds.
    Proceed,
    /// Over threshold — pause dispatch this poll; the listed ids are
    /// now absorbed, so a legit batch dispatches next poll while a
    /// runaway minting fresh ids keeps pausing.
    Pause { unseen: Vec<String> },
}

/// Pure flood gate (bd-0cet): unseen candidates join the table's memory
/// and the verdict follows the shared threshold. Deterministic in the
/// candidate list — same ids, same verdict, every replay.
pub fn flood_decide(mut table: WakeModel, candidate_ids: &[String]) -> (WakeModel, FloodGate) {
    let mut unseen = Vec::new();
    for id in candidate_ids {
        if table.flood_seen.insert(id.clone()) {
            unseen.push(id.clone());
        }
    }
    if unseen.len() > FLOOD_NEW_THRESHOLD {
        (table, FloodGate::Pause { unseen })
    } else {
        (table, FloodGate::Proceed)
    }
}

/// The one `why` projection (Spec 5): the verdict plus its evidence in
/// a single line — the loop's CRITICAL log and any operator `why` read
/// the same string.
pub fn why_flood(decision: &FloodGate, total: usize, unseen: usize) -> String {
    match decision {
        FloodGate::Proceed => {
            format!("flood gate proceed: {unseen}/{total} unseen (threshold {FLOOD_NEW_THRESHOLD})")
        }
        FloodGate::Pause { .. } => {
            format!(
                "flood gate PAUSE: {unseen}/{total} unseen over threshold {FLOOD_NEW_THRESHOLD} — runaway bead creation suspected (bd-eign.2); pausing dispatch this poll"
            )
        }
    }
}

/// One captain-relevant wake awaiting the digest batch.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct DigestEntry {
    pub seq: u64,
    /// Last wall-clock seen when recorded (0 = before any clock Msg).
    pub at_unix: u64,
    pub kind: String,
    pub pin: String,
    pub detail: String,
}

/// Digest detail is bounded: prompt lines can be long, the queue is not
/// a log. Truncation is marked.
pub fn digest_detail_truncate(detail: &str) -> String {
    const MAX: usize = 200;
    if detail.len() <= MAX {
        return detail.to_string();
    }
    format!("{}…[{} chars]", &detail[..MAX], detail.len())
}

#[cfg(test)]
mod wake_core_flood_tests {
    use super::{FloodGate, WakeModel, flood_decide, why_flood};

    #[test]
    fn red_table_starts_empty_and_roundtrips() {
        let t = WakeModel::default();
        assert!(t.is_empty());
        let v = serde_json::to_value(&t).expect("serializes");
        let back: WakeModel = serde_json::from_value(v).expect("parses");
        assert_eq!(t, back);
    }

    #[test]
    fn red_seven_new_ids_pause_then_proceed() {
        let ids: Vec<String> = (0..7).map(|i| format!("bd-n{i}")).collect();
        let (t, d) = flood_decide(WakeModel::default(), &ids);
        assert!(matches!(d, FloodGate::Pause { .. }), "7 new trips");
        assert_eq!(t.flood_seen.len(), 7);
        let (t2, d2) = flood_decide(t, &ids);
        assert!(
            matches!(d2, FloodGate::Proceed),
            "known batch dispatches next poll"
        );
        assert_eq!(t2.flood_seen.len(), 7);
    }

    #[test]
    fn red_runaway_fresh_ids_keep_pausing() {
        let fresh: Vec<String> = (0..7).map(|i| format!("bd-r{i}")).collect();
        let (_, d) = flood_decide(WakeModel::default(), &fresh);
        assert!(matches!(d, FloodGate::Pause { .. }));
        let one = ["bd-only".to_string()];
        let (_, d2) = flood_decide(WakeModel::default(), &one);
        assert!(matches!(d2, FloodGate::Proceed), "1 new proceeds");
    }

    #[test]
    fn why_names_counts() {
        let w = why_flood(
            &FloodGate::Pause {
                unseen: vec!["a".to_string()],
            },
            7,
            1,
        );
        assert!(w.contains('7') && w.contains('1'), "why names counts: {w}");
    }
}

#[cfg(test)]
mod wake_core_tests_bd_0nem {
    /// Standalone-build fence: this file's IMPORTS must never touch the
    /// runtime (tokio, Nostr clients, sibling backends). Scoped to `use`
    /// lines so doc prose may name what is forbidden.
    #[test]
    fn core_source_has_no_runtime_imports() {
        let src = include_str!("wake_core.rs");
        let shipped = src
            .split("#[cfg(test)]")
            .next()
            .expect("test module marker");
        let imports: Vec<&str> = shipped
            .lines()
            .map(str::trim)
            .filter(|l| l.starts_with("use "))
            .collect();
        assert!(!imports.is_empty(), "fence must see the use lines");
        for banned in [
            "tokio",
            "nostr",
            "flywheel",
            "doorbell",
            "hc",
            "sqlx",
            "axum",
            "rmcp",
            "parking_lot",
            "crate::",
            "super::",
        ] {
            for line in &imports {
                assert!(
                    !line.contains(banned),
                    "wake_core.rs imports banned `{banned}`: {line}"
                );
            }
        }
    }
}
