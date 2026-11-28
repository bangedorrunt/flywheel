//! Events-door silent deferral + fresh-cursor fallback statechart
//! (bd-doorbell-read-fallback-cnwtr).
//!
//! During `EVENTS_ACK_BOUND_US` an events-door pin defers silently (even when
//! `waking == 0`, which means never connected, not crashed). After the bound, an
//! idle pane asks toron for a fresh `inbox_cursor` read and rings only when
//! still idle and unread (failing open on cursor read errors), ignoring any
//! foreign wake-rung claim.

use serde::{Deserialize, Serialize};
use toron_core::kernel::{ActionQueue, Cmd as CmdTrait, Durability, Machine, StatechartDefinition};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum EventsReadFallbackState {
    Init,
    Deferred,
    CheckingCursor,
    Consumed,
    Rung,
    /// bd-2l90d: no pane in the resolved plane, so the captain was told.
    Escalated,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum EventsReadFallbackEvent {
    Arrive,
    PaneIdle(bool),
    ForeignClaim,
    AckWindowElapsed,
    ToronNext,
    CursorUnreadOrFailed,
    CursorPassed,
    /// bd-2l90d: the ack bound expired with a live pane — ring once.
    AckExpired,
    /// bd-2l90d: the ack bound expired with no pane — escalate once.
    AckExpiredNoPane,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct EventsReadFallbackContext {
    pub pane_idle: bool,
    pub window_elapsed: bool,
    pub foreign_claim: bool,
    pub rings: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum EventsReadFallbackCmd {
    ReadToronCursor,
    RingFallback,
}

impl CmdTrait for EventsReadFallbackCmd {
    fn durability(&self) -> Durability {
        Durability::Ephemeral
    }
}

pub struct EventsReadFallbackProgramDef;

impl StatechartDefinition for EventsReadFallbackProgramDef {
    type State = EventsReadFallbackState;
    type Event = EventsReadFallbackEvent;
    type Context = EventsReadFallbackContext;
    type Cmd = EventsReadFallbackCmd;
    type Msg = EventsReadFallbackEvent;
    type Err = String;

    fn machine() -> Machine<Self::State, Self::Event, Self::Context, Self::Cmd> {
        Machine::builder(
            EventsReadFallbackState::Init,
            EventsReadFallbackContext::default(),
        )
        .state(EventsReadFallbackState::Init, |node| {
            let arrive = node
                .transition(EventsReadFallbackState::Deferred)
                .on(|e| matches!(e, EventsReadFallbackEvent::Arrive));
            node.on(arrive)
        })
        .state(EventsReadFallbackState::Deferred, |node| {
            let set_idle = node
                .transition(EventsReadFallbackState::Deferred)
                .on(|e| matches!(e, EventsReadFallbackEvent::PaneIdle(_)))
                .guard(|ctx, e| {
                    matches!(e, EventsReadFallbackEvent::PaneIdle(idle) if !(*idle && ctx.window_elapsed))
                })
                .action(|ctx, e, _| {
                    if let EventsReadFallbackEvent::PaneIdle(idle) = e {
                        ctx.pane_idle = *idle;
                    }
                });
            let idle_check = node
                .transition(EventsReadFallbackState::CheckingCursor)
                .on(|e| matches!(e, EventsReadFallbackEvent::PaneIdle(true)))
                .guard(|ctx, _| ctx.window_elapsed)
                .action(|ctx, _, q: &mut ActionQueue<_, _>| {
                    ctx.pane_idle = true;
                    q.exec(EventsReadFallbackCmd::ReadToronCursor);
                });
            let foreign = node
                .transition(EventsReadFallbackState::Deferred)
                .on(|e| matches!(e, EventsReadFallbackEvent::ForeignClaim))
                .action(|ctx, _, _| {
                    ctx.foreign_claim = true;
                });
            let toron_next = node
                .transition(EventsReadFallbackState::Consumed)
                .on(|e| matches!(e, EventsReadFallbackEvent::ToronNext));
            let ack_ring = node
                .transition(EventsReadFallbackState::Rung)
                .on(|e| matches!(e, EventsReadFallbackEvent::AckExpired))
                .action(|ctx, _, q: &mut ActionQueue<_, _>| {
                    ctx.rings += 1;
                    q.exec(EventsReadFallbackCmd::RingFallback);
                });
            let ack_escalate = node
                .transition(EventsReadFallbackState::Escalated)
                .on(|e| matches!(e, EventsReadFallbackEvent::AckExpiredNoPane));
            let timeout_idle = node
                .transition(EventsReadFallbackState::CheckingCursor)
                .on(|e| matches!(e, EventsReadFallbackEvent::AckWindowElapsed))
                .guard(|ctx, _| ctx.pane_idle)
                .action(|ctx, _, q: &mut ActionQueue<_, _>| {
                    ctx.window_elapsed = true;
                    q.exec(EventsReadFallbackCmd::ReadToronCursor);
                });
            let timeout_busy = node
                .transition(EventsReadFallbackState::Deferred)
                .on(|e| matches!(e, EventsReadFallbackEvent::AckWindowElapsed))
                .guard(|ctx, _| !ctx.pane_idle)
                .action(|ctx, _, _| {
                    ctx.window_elapsed = true;
                });
            node.on(set_idle)
                .on(idle_check)
                .on(foreign)
                .on(toron_next)
                .on(ack_ring)
                .on(ack_escalate)
                .on(timeout_idle)
                .on(timeout_busy)
        })
        .state(EventsReadFallbackState::CheckingCursor, |node| {
            let passed = node
                .transition(EventsReadFallbackState::Consumed)
                .on(|e| matches!(e, EventsReadFallbackEvent::CursorPassed));
            let busy = node
                .transition(EventsReadFallbackState::Deferred)
                .on(|e| matches!(e, EventsReadFallbackEvent::PaneIdle(false)))
                .action(|ctx, _, _| {
                    ctx.pane_idle = false;
                });
            // Foreign claim never gates fallback when unread or cursor read fails.
            let unread = node
                .transition(EventsReadFallbackState::Rung)
                .on(|e| matches!(e, EventsReadFallbackEvent::CursorUnreadOrFailed))
                .guard(|ctx, _| ctx.pane_idle)
                .action(|ctx, _, q: &mut ActionQueue<_, _>| {
                    ctx.rings += 1;
                    q.exec(EventsReadFallbackCmd::RingFallback);
                });
            node.on(passed).on(busy).on(unread)
        })
        .final_state(EventsReadFallbackState::Consumed, |node| node)
        .final_state(EventsReadFallbackState::Rung, |node| node)
        .final_state(EventsReadFallbackState::Escalated, |node| node)
        .build()
    }

    fn init_event() -> Self::Event {
        EventsReadFallbackEvent::Arrive
    }

    fn extract_event(msg: &Self::Msg) -> Option<Self::Event> {
        Some(msg.clone())
    }

    fn failure(_failure: &toron_core::kernel::Failure<Self::Err>) -> Self::Msg {
        EventsReadFallbackEvent::CursorUnreadOrFailed
    }
}

pub fn build_events_read_fallback_machine() -> Machine<
    EventsReadFallbackState,
    EventsReadFallbackEvent,
    EventsReadFallbackContext,
    EventsReadFallbackCmd,
> {
    EventsReadFallbackProgramDef::machine()
}

#[cfg(test)]
mod tests {
    use super::*;
    use toron_core::kernel::MachineState;

    fn run(
        events: &[EventsReadFallbackEvent],
    ) -> (
        EventsReadFallbackState,
        Vec<EventsReadFallbackCmd>,
        EventsReadFallbackContext,
    ) {
        let machine = build_events_read_fallback_machine();
        let mut ms = MachineState::at(
            EventsReadFallbackState::Init,
            EventsReadFallbackContext::default(),
        );
        let mut cmds = Vec::new();
        for e in events {
            let out = machine.step_state(&ms, e);
            cmds.extend(out.commands.clone());
            ms = MachineState::at(out.configuration.primary().cloned().unwrap(), out.context);
        }
        (
            ms.configuration.primary().cloned().unwrap(),
            cmds,
            ms.context,
        )
    }

    #[test]
    fn no_double_ring_after_toron_next() {
        let (state, cmds, ctx) = run(&[
            EventsReadFallbackEvent::Arrive,
            EventsReadFallbackEvent::PaneIdle(true),
            EventsReadFallbackEvent::AckWindowElapsed,
            EventsReadFallbackEvent::CursorPassed,
        ]);
        assert_eq!(state, EventsReadFallbackState::Consumed);
        assert_eq!(ctx.rings, 0);
        assert!(matches!(
            cmds.as_slice(),
            [EventsReadFallbackCmd::ReadToronCursor]
        ));
    }

    #[test]
    fn unread_idle_with_foreign_claim_rings_fallback() {
        let (state, cmds, ctx) = run(&[
            EventsReadFallbackEvent::Arrive,
            EventsReadFallbackEvent::ForeignClaim,
            EventsReadFallbackEvent::PaneIdle(true),
            EventsReadFallbackEvent::AckWindowElapsed,
            EventsReadFallbackEvent::CursorUnreadOrFailed,
        ]);
        assert_eq!(state, EventsReadFallbackState::Rung);
        assert_eq!(ctx.rings, 1);
        assert!(matches!(
            cmds.as_slice(),
            [
                EventsReadFallbackCmd::ReadToronCursor,
                EventsReadFallbackCmd::RingFallback
            ]
        ));
    }

    #[test]
    fn bd_2l90d_ack_expiry_rings_once_or_escalates() {
        let (state, cmds, ctx) = run(&[
            EventsReadFallbackEvent::Arrive,
            EventsReadFallbackEvent::AckExpired,
        ]);
        assert_eq!(state, EventsReadFallbackState::Rung);
        assert_eq!(ctx.rings, 1, "one event id, one ring");
        assert!(cmds.contains(&EventsReadFallbackCmd::RingFallback));

        let (state, cmds, ctx) = run(&[
            EventsReadFallbackEvent::Arrive,
            EventsReadFallbackEvent::AckExpiredNoPane,
        ]);
        assert_eq!(state, EventsReadFallbackState::Escalated);
        assert_eq!(ctx.rings, 0, "a gone pane is not typed into");
        assert!(!cmds.contains(&EventsReadFallbackCmd::RingFallback));
    }
}
