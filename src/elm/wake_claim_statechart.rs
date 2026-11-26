//! Wake-claim statechart (bd-svw08, ADR-0024).
//!
//! A claim intent is journaled before the marker; only our own owed markers
//! may be re-emitted. Every intent ends in Delivered, Shed, Released or
//! Expired, so the resume fold stays bounded.

use serde::{Deserialize, Serialize};
use toron_core::kernel::{Cmd as CmdTrait, Durability, Machine, StatechartDefinition};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum WakeClaimState {
    Free,
    ClaimIntent,
    Claimed,
    Decided,
    Durable,
    Queued,
    Owed,
    Delivered,
    Shed,
    Released,
    Expired,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum WakeClaimEvent {
    Watch,
    Claim,
    Journal,
    Fsync,
    Enqueue,
    Receipt,
    Shed,
    Absent,
    Crash,
    Resume,
    ForeignClaim,
    Sweep,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct WakeClaimContext {
    pub intents: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum WakeClaimCmd {
    Claim,
    JournalIntent,
    JournalTerminal,
    Ring,
}

impl CmdTrait for WakeClaimCmd {
    fn durability(&self) -> Durability {
        Durability::Ephemeral
    }
}

pub struct WakeClaimProgramDef;

impl StatechartDefinition for WakeClaimProgramDef {
    type State = WakeClaimState;
    type Event = WakeClaimEvent;
    type Context = WakeClaimContext;
    type Cmd = WakeClaimCmd;
    type Msg = WakeClaimEvent;
    type Err = String;

    fn machine() -> Machine<Self::State, Self::Event, Self::Context, Self::Cmd> {
        Machine::builder(WakeClaimState::Free, WakeClaimContext::default())
            .state(WakeClaimState::Free, |node| {
                let watch = node
                    .transition(WakeClaimState::ClaimIntent)
                    .on(|e| matches!(e, WakeClaimEvent::Watch));
                node.on(watch)
            })
            .state(WakeClaimState::ClaimIntent, |node| {
                let claim = node
                    .transition(WakeClaimState::Claimed)
                    .on(|e| matches!(e, WakeClaimEvent::Claim));
                let foreign = node
                    .transition(WakeClaimState::Released)
                    .on(|e| matches!(e, WakeClaimEvent::ForeignClaim));
                let crash = node
                    .transition(WakeClaimState::Owed)
                    .on(|e| matches!(e, WakeClaimEvent::Crash));
                node.on(claim).on(foreign).on(crash)
            })
            .state(WakeClaimState::Claimed, |node| {
                let journal = node
                    .transition(WakeClaimState::Decided)
                    .on(|e| matches!(e, WakeClaimEvent::Journal));
                let crash = node
                    .transition(WakeClaimState::Owed)
                    .on(|e| matches!(e, WakeClaimEvent::Crash));
                node.on(journal).on(crash)
            })
            .state(WakeClaimState::Decided, |node| {
                let fsync = node
                    .transition(WakeClaimState::Durable)
                    .on(|e| matches!(e, WakeClaimEvent::Fsync));
                let crash = node
                    .transition(WakeClaimState::Owed)
                    .on(|e| matches!(e, WakeClaimEvent::Crash));
                node.on(fsync).on(crash)
            })
            .state(WakeClaimState::Durable, |node| {
                let enqueue = node
                    .transition(WakeClaimState::Queued)
                    .on(|e| matches!(e, WakeClaimEvent::Enqueue));
                let crash = node
                    .transition(WakeClaimState::Owed)
                    .on(|e| matches!(e, WakeClaimEvent::Crash));
                node.on(enqueue).on(crash)
            })
            .state(WakeClaimState::Queued, |node| {
                let receipt = node
                    .transition(WakeClaimState::Delivered)
                    .on(|e| matches!(e, WakeClaimEvent::Receipt));
                let shed = node
                    .transition(WakeClaimState::Shed)
                    .on(|e| matches!(e, WakeClaimEvent::Shed));
                let absent = node
                    .transition(WakeClaimState::Released)
                    .on(|e| matches!(e, WakeClaimEvent::Absent));
                let crash = node
                    .transition(WakeClaimState::Owed)
                    .on(|e| matches!(e, WakeClaimEvent::Crash));
                node.on(receipt).on(shed).on(absent).on(crash)
            })
            .state(WakeClaimState::Owed, |node| {
                let resume = node
                    .transition(WakeClaimState::Queued)
                    .on(|e| matches!(e, WakeClaimEvent::Resume));
                let expired = node
                    .transition(WakeClaimState::Expired)
                    .on(|e| matches!(e, WakeClaimEvent::Sweep));
                node.on(resume).on(expired)
            })
            .state(WakeClaimState::Delivered, |node| {
                let stay = node.transition(WakeClaimState::Delivered).on(|_| true);
                node.on(stay)
            })
            .state(WakeClaimState::Shed, |node| {
                let stay = node.transition(WakeClaimState::Shed).on(|_| true);
                node.on(stay)
            })
            .state(WakeClaimState::Released, |node| {
                let stay = node.transition(WakeClaimState::Released).on(|_| true);
                node.on(stay)
            })
            .final_state(WakeClaimState::Delivered, |node| node)
            .final_state(WakeClaimState::Shed, |node| node)
            .final_state(WakeClaimState::Released, |node| node)
            .final_state(WakeClaimState::Expired, |node| node)
            .build()
    }

    fn init_event() -> Self::Event {
        WakeClaimEvent::Watch
    }

    fn extract_event(msg: &Self::Msg) -> Option<Self::Event> {
        Some(msg.clone())
    }

    fn failure(_failure: &toron_core::kernel::Failure<Self::Err>) -> Self::Msg {
        WakeClaimEvent::Absent
    }
}

#[must_use]
pub fn build_wake_claim_machine()
-> Machine<WakeClaimState, WakeClaimEvent, WakeClaimContext, WakeClaimCmd> {
    WakeClaimProgramDef::machine()
}
