// governed-by: ADR-0012
//! Host seams — everything flywheel-shaped the brain needs, behind traits.
//! bd-asr2.5 binds the real `workspace::tick`, spawn registry, hc prompt,
//! and toron mailbox here without touching brain logic.

use crate::msg::BrainMsg;
use std::collections::BTreeMap;

/// Effect intents the brain journals, then executes through the [`Host`].
/// Mirrors `doorbell-core::DoorbellAction` plus the live loop's extra arms.
#[derive(Debug, Clone)]
pub enum Effect {
    /// The only delivery intent; sinks translate it (P1 corollary).
    Prompt {
        pin: String,
        line: String,
        /// The bus event id to claim before this Prompt is delivered.
        event_id: Option<String>,
    },
    /// Fetch plane-P inbox off-loop; rows re-enter as `InboxFetched`.
    /// Signal only (bd-z5ou): per-pin cursors live in the brain.
    FetchInbox,
    /// Read the pin's committed toron pull cursor; the answer re-enters
    /// as `ToronCursor` (bd-yc6jf). Emitted at most once per parked burst.
    ReadToronCursor { pin: String },
    /// Run the ack-SLA scan; results re-enter as `SlaFired`.
    CheckAckSla,
    /// Restart the watch child with backoff.
    RestartWatch,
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
    /// Claim a wake id before its Prompt is journaled or budgeted. A lost
    /// claim (`false`) drops that Prompt on every path. Default allows, so a
    /// host without a shared rung keeps its old behaviour.
    fn claim_wake(&self, _id: Option<&str>) -> bool {
        true
    }
    /// Record our identity in a marker this host just won, so a restarted
    /// host can tell its own owed wakes from a foreign claimer's.
    fn mark_wake_owner(&mut self, _id: &str) {}
    /// Owner recorded in the marker by our dead predecessor, used to decide
    /// whether an owed wake may be re-emitted. `None` means foreign or absent.
    fn wake_marker_owner(&self, _id: &str) -> Option<String> {
        None
    }
    /// Bound the shared claim store on a sweep. Returns the number removed.
    fn sweep_wake_rungs(&self, _now_secs: u64) -> usize {
        0
    }
    /// Wall-clock unix secs (enters tick only as payload, replayable).
    fn now_unix(&self) -> u64;
    /// Doorbell index for watch-line analysis (classification/targeting). Used
    /// for observability (journal) and must reflect the same index tick uses.
    fn doorbell_index(&self) -> Option<&doorbell_core::SelfIndex> {
        None
    }
    /// Plane-P inbox rows for one pin (F6: shared borrow — fetch needs no
    /// &mut; pipe worker in .5 calls this off-loop, immediate here).
    fn fetch_inbox(&self, pin: &str, since: &str) -> Vec<serde_json::Value>;
    /// The pin's committed toron pull cursor in rumor-time micros, or None
    /// when toron cannot answer (bd-yc6jf). Fail-open by contract: the
    /// caller rings anyway and audits the miss. Default is None — a host
    /// without a toron subprocess never suppresses a wake it cannot prove
    /// consumed.
    fn read_toron_cursor(&self, _pin: &str) -> (Option<i64>, Vec<String>) {
        (None, Vec::new())
    }
    /// Ask for the cursor read off the brain's loop. `true` means the host
    /// took the request and the answer arrives later as a
    /// [`BrainMsg::ToronCursor`](crate::msg::BrainMsg::ToronCursor); `false`
    /// (the default) leaves the read to the caller, inline.
    fn read_toron_cursor_detached(&mut self, _pin: &str) -> bool {
        false
    }
    fn scan_ack_sla(&mut self) -> Vec<String>;
    /// Fetch the inbox rows for `pins` and hand them to the brain.
    ///
    /// The host decides HOW they arrive: returned INLINE (the default —
    /// hosts whose fetch is in-process and cheap) or delivered later as
    /// [`BrainMsg::InboxFetched`](crate::msg::BrainMsg::InboxFetched)
    /// messages when the host DETACHED the fetch.
    ///
    /// bd-1i8c: the brain is a SINGLE-SERIAL writer. A host that SHELLS OUT
    /// must detach the fetch (return nothing and deliver the rows as
    /// messages): an inline subprocess parked the brain for the whole scan
    /// (one CLI per pin, each with its own ceiling), so the wake channel
    /// filled and real wake lines were DROPPED (live: 196,167 forwarded,
    /// 27,791 brain_full, 1,879 dropped, 45 events lost).
    fn fetch_inbox_detached(
        &mut self,
        pins: Vec<(String, String)>,
    ) -> Vec<(String, Vec<serde_json::Value>)> {
        pins.into_iter()
            .map(|(pin, since)| {
                let rows = self.fetch_inbox(&pin, &since);
                (pin, rows)
            })
            .filter(|(_, rows)| !rows.is_empty())
            .collect()
    }
    /// Mail ids this pin's plugin logged as delivered (bd-qcnuo): the
    /// delivery-log rung facts the brain feeds back after a fetch fold,
    /// keyed by mail id whether or not the unread inbox still shows them.
    /// Default: no plugin deliveries (hosts without a plugin seam).
    fn plugin_deliveries(&self, _pin: &str) -> Vec<String> {
        Vec::new()
    }
    /// Scan the ack-SLA and hand the overdue ids to the brain. Same
    /// contract as [`Host::fetch_inbox_detached`]: returned INLINE by
    /// default, or delivered later as
    /// [`BrainMsg::SlaFired`](crate::msg::BrainMsg::SlaFired) when the host
    /// detached the scan. A host that SHELLS OUT must detach it — the scan
    /// is minutes-scale and must never sit inside the serial dispatch.
    fn scan_ack_sla_detached(&mut self) -> Vec<String> {
        self.scan_ack_sla()
    }
    /// Restart the wake consumer with backoff (GS-007 never-deaf rule).
    /// The brain calls this on `Died`; results re-enter as watch Msgs.
    ///
    /// Returns `true` when this call actually took the restart slot, i.e. a
    /// restart was performed; `false` when the death coalesced into one
    /// already pending (every real host is single-flight). The brain journals
    /// a `RestartWatch` row only for `true`, so the row and the `/health`
    /// count mean restarts, not deaths (bd-watch-restart-metric-8dvf).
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
    fn drain_facts(&mut self) -> Vec<String> {
        Vec::new()
    }
}

/// In-memory host for tests and the determinism proof.
pub struct MockHost {
    pub now: u64,
    pub inbox: std::collections::HashMap<(String, String), Vec<serde_json::Value>>,
    pub sla: Vec<String>,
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
    /// Scripted plugin delivery-log ids for `plugin_deliveries` (bd-qcnuo tests).
    pub scripted_plugin_deliveries: Vec<String>,
    /// Scripted toron cursor answer for `read_toron_cursor` (bd-yc6jf tests).
    /// None models toron not answering (fail-open: ring anyway).
    pub toron_cursor: Option<i64>,
    /// Ids consumed at `toron_cursor`, for the bd-686h exact rule.
    pub toron_cursor_ids: Vec<String>,
    /// When set, cursor reads are detached: the host records the request and
    /// the answer is dispatched later as a `ToronCursor` message.
    pub detach_cursor_reads: bool,
    /// Pins whose cursor read was handed to the detached lane.
    pub detached_reads: Vec<String>,
    /// Event ids whose claim is lost, so a test can prove the gate drops the
    /// Prompt before the budget and journal.
    pub lost_claims: std::collections::BTreeSet<String>,
    /// Wake markers held by this host, keyed by event id (ADR-0024).
    pub wake_owners: BTreeMap<String, String>,
    /// Test-only pin index returned by `Host::doorbell_index` so watch lines
    /// target real pins in the simulation.
    #[cfg(test)]
    index: doorbell_core::SelfIndex,
    /// Inbox probes served (bd-0uzrq.20): the fake host's fetch counter, so a
    /// test can prove the backoff bounds the work instead of trusting a
    /// journal row that only the non-empty fetches produce.
    pub fetch_calls: std::sync::atomic::AtomicUsize,
}

impl MockHost {
    pub fn new(now: u64) -> Self {
        Self {
            now,
            inbox: Default::default(),
            sla: Vec::new(),
            pin_list: Vec::new(),
            script: Default::default(),
            tick_log: Vec::new(),
            restarts: 0,
            restart_pending: false,
            statuses: Default::default(),
            unroutable: Default::default(),
            npubs: Default::default(),
            scripted_plugin_deliveries: Vec::new(),
            toron_cursor: None,
            toron_cursor_ids: Vec::new(),
            detach_cursor_reads: false,
            detached_reads: Vec::new(),
            lost_claims: std::collections::BTreeSet::new(),
            wake_owners: BTreeMap::new(),
            fetch_calls: std::sync::atomic::AtomicUsize::new(0),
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

    /// Tick through the REAL `doorbell-core` reducer: the same-Msg-log →
    /// same-Effects proof the Phase-1 parity harness asserts.
    pub fn with_core(now: u64) -> (Self, CoreReducer) {
        (Self::new(now), CoreReducer::default())
    }
}

impl Host for MockHost {
    fn claim_wake(&self, id: Option<&str>) -> bool {
        id.is_none_or(|id| !self.lost_claims.contains(id) && !self.wake_owners.contains_key(id))
    }

    fn mark_wake_owner(&mut self, id: &str) {
        self.wake_owners.insert(id.to_string(), "w".to_string());
    }

    fn wake_marker_owner(&self, id: &str) -> Option<String> {
        self.wake_owners.get(id).cloned()
    }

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

    fn fetch_inbox(&self, pin: &str, since: &str) -> Vec<serde_json::Value> {
        self.fetch_calls
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.inbox
            .get(&(pin.to_string(), since.to_string()))
            .cloned()
            .unwrap_or_default()
    }

    fn plugin_deliveries(&self, _pin: &str) -> Vec<String> {
        self.scripted_plugin_deliveries.clone()
    }

    fn read_toron_cursor(&self, _pin: &str) -> (Option<i64>, Vec<String>) {
        if self.detach_cursor_reads {
            panic!("a detached host must not be read inline");
        }
        (self.toron_cursor, self.toron_cursor_ids.clone())
    }

    fn read_toron_cursor_detached(&mut self, pin: &str) -> bool {
        if self.detach_cursor_reads {
            self.detached_reads.push(pin.to_string());
        }
        self.detach_cursor_reads
    }

    fn pins(&self) -> Vec<String> {
        self.pin_list.clone()
    }

    fn scan_ack_sla(&mut self) -> Vec<String> {
        std::mem::take(&mut self.sla)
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

/// Reducer-backed tick for the determinism proof: [`BrainMsg`] maps onto
/// `doorbell-core` messages 1:1 for the arms the core owns.
#[derive(Default)]
pub struct CoreReducer {
    pub model: doorbell_core::DoorbellModel,
}

impl CoreReducer {
    pub fn tick_effects(&mut self, msg: &BrainMsg) -> Vec<Effect> {
        use doorbell_core::{DoorbellAction, DoorbellMsg};
        let core_msg = match msg {
            BrainMsg::PluginDelivered { pin, mid } => DoorbellMsg::PluginDelivered {
                pin: pin.clone(),
                mid: mid.clone(),
            },
            BrainMsg::Watch(line) => DoorbellMsg::WatchNdjson { line: line.clone() },
            BrainMsg::PlaneStatus {
                pin,
                status,
                now_us,
            } => DoorbellMsg::PlaneStatus {
                pin: pin.clone(),
                status: status.clone(),
                now_us: *now_us,
            },
            BrainMsg::Fact { summary } => DoorbellMsg::Fact {
                summary: summary.clone(),
            },
            BrainMsg::AckSlaTick { now } => DoorbellMsg::AckSlaTick { now: *now },
            BrainMsg::PromptRefused {
                pin,
                line,
                event_id,
            } => DoorbellMsg::PromptRefused {
                pin: pin.clone(),
                line: line.clone(),
                event_id: event_id.clone(),
            },
            BrainMsg::Died => DoorbellMsg::WatchDied,
            BrainMsg::EventsHint {
                event_id,
                pin,
                line,
                mid,
            } => DoorbellMsg::EventsHint {
                event_id: event_id.clone(),
                pin: pin.clone(),
                line: line.clone(),
                mid: mid.clone(),
            },
            BrainMsg::EventsGap { pin } => DoorbellMsg::EventsGap { pin: pin.clone() },
            BrainMsg::ToronCursor {
                pin,
                cursor_us,
                cursor_ids,
                read_at_secs,
            } => DoorbellMsg::ToronCursor {
                pin: pin.clone(),
                cursor_us: *cursor_us,
                cursor_ids: cursor_ids.clone(),
                read_at_secs: *read_at_secs,
            },
            BrainMsg::Sweep { now } => DoorbellMsg::Sweep {
                now_us: now.saturating_mul(1_000_000),
            },
            BrainMsg::EventsAckDeadline { .. }
            | BrainMsg::RoleBound { .. }
            | BrainMsg::Presence { .. }
            | BrainMsg::InboxFetched { .. }
            | BrainMsg::SlaFired { .. }
            | BrainMsg::Degraded { .. }
            | BrainMsg::Delivered { .. }
            | BrainMsg::Ask { .. }
            | BrainMsg::Shutdown => return vec![],
        };
        let (next, actions) = doorbell_core::tick(&self.model, &core_msg);
        self.model = next;
        actions
            .into_iter()
            .map(|a| match a {
                DoorbellAction::Prompt {
                    pin,
                    line,
                    event_id,
                } => Effect::Prompt {
                    event_id,
                    pin,
                    line,
                },
                DoorbellAction::FetchInbox => Effect::FetchInbox,
                DoorbellAction::ReadToronCursor { pin } => Effect::ReadToronCursor { pin },
                DoorbellAction::CheckAckSla => Effect::CheckAckSla,
                DoorbellAction::RestartWatch => Effect::RestartWatch,
                DoorbellAction::FactMiss { why } => Effect::Audit {
                    kind: "fact_miss".into(),
                    pin: String::new(),
                    detail: serde_json::json!({ "why": why }),
                },
                DoorbellAction::Audit { kind, pin, detail } => Effect::Audit {
                    kind,
                    pin,
                    detail: serde_json::json!(detail),
                },
                DoorbellAction::Digest { pin, line, why } => Effect::Digest { pin, line, why },
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use doorbell_core::{QueuedWake, WakeKind};

    #[test]
    fn plane_status_uses_the_held_clock() {
        const PIN: &str = "BlueRidge";
        const NOW_US: u64 = 1_700_000_000_000_000;
        let mut reducer = CoreReducer::default();
        reducer.model.statuses.insert(PIN.into(), "active".into());
        reducer.model.queues.insert(
            PIN.into(),
            vec![QueuedWake {
                kind: WakeKind::AtIdle,
                event_id: None,
                mid: None,
                key: String::new(),
                core: String::new(),
                thread: None,
                line: "[wake] new mail".into(),
                count: 1,
                created_us: Some(NOW_US as i64),
                pin: PIN.into(),
                project: "demo".into(),
            }],
        );

        reducer.tick_effects(&BrainMsg::PlaneStatus {
            pin: PIN.into(),
            status: "idle".into(),
            now_us: NOW_US,
        });

        assert_eq!(
            reducer.model.draining.get(PIN).map(|d| d.stamp_us),
            Some(NOW_US),
            "PlaneStatus must use the host-provided instant"
        );
    }
}
