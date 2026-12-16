// governed-by: ADR-0012
//! Host seams — everything flywheel-shaped the brain needs, behind traits.
//! bd-asr2.5 binds the real `workspace::tick`, spawn registry, hc prompt,
//! and toron mailbox here without touching brain logic.

use crate::msg::BrainMsg;
use std::collections::BTreeMap;

/// Effect intents the brain journals, then executes through the [`Host`].
#[derive(Debug, Clone)]
pub enum Effect {
    /// The only delivery intent: a plain-language note for one seat. The
    /// sink sends it as toron mail; toron serve decides the wake.
    Notify { pin: String, line: String },
    /// Loud miss: journal + stderr, never silent `Ok(())`. Pin is
    /// first-class (bd-z5ou, same shape as the workspace `Cmd::Audit`);
    /// pin-less misses (fact without captain, registry ambiguity) use "".
    Audit {
        kind: String,
        pin: String,
        detail: serde_json::Value,
    },
    /// bd-bk9t: a wake for a pin with no prompt route (subscribed, never
    /// spawned, so no pane). Not a Prompt — the sink cannot deliver it — and
    /// not an Audit, because the wake is real and must reach the human. The
    /// brain folds it into the digest batch; `why` names the skip in the
    /// journal row.
    Digest {
        pin: String,
        line: String,
        why: String,
    },
}

/// Flywheel-shaped capabilities the brain orchestrates. All synchronous:
/// sensors do I/O off-loop and deliver results back as messages (pipe).
pub trait Host: Send {
    /// Host step: gather state, fold the pure cores, and emit effect intents.
    fn tick(&mut self, msg: &BrainMsg) -> Vec<Effect>;
    /// Wall-clock unix secs (enters tick only as payload, replayable).
    fn now_unix(&self) -> u64;
    /// Doorbell index for watch-line analysis (classification/targeting). Used
    /// for observability (journal) and must reflect the same index tick uses.
    fn doorbell_index(&self) -> Option<&doorbell_core::SelfIndex> {
        None
    }
    /// Restart the wake consumer with backoff (GS-007 never-deaf rule).
    /// The brain calls this on `Died`; results re-enter as watch Msgs.
    ///
    /// Returns `true` when this call actually took the restart slot, i.e. a
    /// restart was performed; `false` when the death coalesced into one
    /// already pending (every real host is single-flight). The brain journals
    /// a restart row only for `true`, so the row and the `/health` count mean
    /// restarts, not deaths (bd-watch-restart-metric-8dvf).
    fn restart_wake(&mut self) -> bool;
    /// Binary-generation gate (.5: `WatcherGen`; default allows).
    fn inject_allowed(&self, _pin: &str) -> bool {
        true
    }
    /// Does `pin` have a prompt route — a pane/target the sink can reach?
    /// bd-bk9t: a digest batch for a pin with no route has nowhere to be
    /// shipped. The hc sink MISSES an unknown pin and still returns
    /// `Ok`, so flushing would stamp a `Delivered` receipt (and a hear
    /// stamp) for a wake nobody received. The brain keeps those batches
    /// journal-recorded only — read them with `flywheel doorbell digest`.
    /// Default true: only a host with a routing table can answer.
    fn has_route(&self, _pin: &str) -> bool {
        true
    }
    /// The sink a wake for `pin` must go to, named as a registered adapter.
    ///
    /// bd-8ulu: the subscription row's `sink` is the operator's choice
    /// (identity x scope x sink), so it outranks the workspace-wide default.
    /// `None` means "no row names one" and the brain falls back to
    /// [`crate::brain::BrainConfig::main_sink`] — the default keeps every
    /// pre-existing single-sink deployment working unchanged.
    fn sink_for(&self, _pin: &str) -> Option<String> {
        None
    }
    /// Pins this brain owns (.5: spawn registry + role binds).
    fn pins(&self) -> Vec<String> {
        Vec::new()
    }
    /// Pins with a pane to ring RIGHT NOW (bd-3vkpe). A ring for a pin with no
    /// pane has nothing to ring, so it must never age into "unanswered".
    ///
    /// `None` means "this host cannot tell" — the brain then keeps every ring,
    /// exactly as before. Only an authoritative answer may drop one, because a
    /// transient empty plane must never resolve a live crew's wake.
    fn live_pins(&self) -> Option<Vec<String>> {
        None
    }
    /// The captain pin this brain escalates observe findings to (bd-jhz8x.2).
    /// `None` = this host cannot say, and the escalation is JOURNALED rather
    /// than dropped.
    fn captain_pin(&self) -> Option<String> {
        None
    }
    /// Npub for hear tracking (.5: SelfIndex; default unknown).
    fn pin_npub(&self, _pin: &str) -> Option<String> {
        None
    }
    /// Last-known status for the transition gate (.5: Model statuses).
    fn prev_status(&self, _pin: &str) -> Option<String> {
        None
    }
    /// Per-sweep maintenance: registry/index refresh, forwarder respawn.
    /// Returns presence rows (pin, state) for trusted-edge ticks.
    fn sweep_maintenance(&mut self) -> Vec<(String, String)> {
        Vec::new()
    }
    /// Live role-bind/fact drains at the top of each sweep.
    fn drain_role_bounds(&mut self) -> Vec<(String, String)> {
        Vec::new()
    }
    /// Peek each `(pin, since)` inbox for the observe arms. A host that
    /// peeks off the loop answers later with [`BrainMsg::Observed`] and
    /// returns nothing here; a host with no mailbox peeks nothing.
    fn observe_inbox(
        &mut self,
        _targets: Vec<(String, String)>,
    ) -> Vec<(String, Vec<serde_json::Value>)> {
        Vec::new()
    }

    fn drain_facts(&mut self) -> Vec<String> {
        Vec::new()
    }
}

/// In-memory host for tests and the determinism proof.
pub struct MockHost {
    pub now: u64,
    /// Pins the brain owns (fetch_all_inbox iterates these).
    pub pin_list: Vec<String>,
    /// Scripted tick replies, popped per call; exhausted → empty.
    pub script: std::collections::VecDeque<Vec<Effect>>,
    pub tick_log: Vec<String>,
    pub restarts: u32,
    /// Single-flight gate, mirroring `FileHost`: while a restart is pending,
    /// further deaths coalesce instead of scheduling their own. Tests clear it
    /// to model the gate reopening.
    pub restart_pending: bool,
    /// Last-known status per pin, recorded at tick time (mirrors the
    /// real hosts so `prev_status` ordering is testable at the brain).
    pub statuses: BTreeMap<String, String>,
    /// Pins with no prompt route (`has_route` false) — bd-bk9t tests.
    pub unroutable: std::collections::BTreeSet<String>,
    /// Pin → npub, for hear-tracker seeding (`Host::pin_npub`).
    pub npubs: std::collections::BTreeMap<String, String>,
    /// Test-only pin index returned by `Host::doorbell_index` so watch lines
    /// target real pins in the simulation.
    #[cfg(test)]
    index: doorbell_core::SelfIndex,
}

impl MockHost {
    pub fn new(now: u64) -> Self {
        Self {
            now,
            pin_list: Vec::new(),
            script: Default::default(),
            tick_log: Vec::new(),
            restarts: 0,
            restart_pending: false,
            statuses: Default::default(),
            unroutable: Default::default(),
            npubs: Default::default(),
            #[cfg(test)]
            index: doorbell_core::SelfIndex::default(),
        }
    }

    /// Register a pin for watch-line targeting in tests.
    #[cfg(test)]
    pub(crate) fn seed_pin(&mut self, pin: &str, npub: Option<&str>) {
        self.index
            .insert_pin(pin.to_string(), npub.map(str::to_string));
    }
}

impl Host for MockHost {
    fn tick(&mut self, msg: &BrainMsg) -> Vec<Effect> {
        self.tick_log.push(format!("{msg:?}"));
        if let BrainMsg::PlaneStatus { pin, status, .. } = msg {
            self.statuses.insert(pin.clone(), status.clone());
        }
        self.script.pop_front().unwrap_or_default()
    }

    fn doorbell_index(&self) -> Option<&doorbell_core::SelfIndex> {
        #[cfg(test)]
        return Some(&self.index);
        #[cfg(not(test))]
        None
    }

    fn prev_status(&self, pin: &str) -> Option<String> {
        self.statuses.get(pin).cloned()
    }

    fn pin_npub(&self, pin: &str) -> Option<String> {
        self.npubs.get(pin).cloned()
    }

    fn now_unix(&self) -> u64 {
        self.now
    }

    fn pins(&self) -> Vec<String> {
        self.pin_list.clone()
    }

    fn restart_wake(&mut self) -> bool {
        if self.restart_pending {
            return false;
        }
        self.restart_pending = true;
        self.restarts += 1;
        true
    }

    fn has_route(&self, pin: &str) -> bool {
        !self.unroutable.contains(pin)
    }
}
