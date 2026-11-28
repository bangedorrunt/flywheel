---- MODULE AckExpiry ----
\* bd-2l90d: a deferred wake past the events ack bound. If the pane vanished,
\* the host escalates instead of typing into a pane nobody observes. Rust:
\*   ack-expiry ring / journal   src/doorbell_host.rs  expire_ack_deferrals
\*   one claim per event id      src/wake_rung.rs      is_rung / claim
\*   no-pane from resolved plane src/doorbell_host.rs  live_pins
EXTENDS Naturals, TLC

CONSTANTS P, AckBound, NoPane, Bug
\* Bug \in {"none", "no-expiry", "double-ring"}.

VARIABLES arrived, queued, rung, escalated, clock, rings, pinKnown, read
\* bd-2l90d reopen: a pin the host cannot name from presence OR the resolved
\* plane is "unknown" — the live GoldBluff/BrownBass/BeigeDune shape.
\* An unknown pin past the bound escalates; it is never silently skipped.

vars == <<arrived, queued, rung, escalated, clock, rings, pinKnown, read>>

Init ==
    /\ arrived = FALSE
    /\ queued = FALSE
    /\ rung = FALSE
    /\ escalated = FALSE
    /\ clock = 0
    /\ rings = 0
    /\ pinKnown = TRUE
    /\ read = FALSE

\* The seat pulled the mail before the bound. The deferral is dropped as read.
Read ==
    /\ queued
    /\ read' = TRUE
    /\ queued' = FALSE
    /\ UNCHANGED <<arrived, rung, escalated, clock, rings, pinKnown>>

\* A wake for P arrives while the events client owns the seat.
Arrive ==
    /\ ~arrived
    /\ arrived' = TRUE
    /\ IF clock > AckBound /\ Bug /= "no-expiry"
       THEN /\ rung' = TRUE
            /\ rings' = rings + 1
            /\ escalated' = IF NoPane \/ ~pinKnown THEN TRUE ELSE FALSE
            /\ queued' = FALSE
       ELSE /\ queued' = TRUE
            /\ UNCHANGED <<rung, escalated, rings>>
    /\ UNCHANGED <<clock, pinKnown, read>>

\* The ack window elapses without an at-prompt transition. At the bound the
\* queue rings once (or escalates once when the pane is gone).
Tick ==
    /\ clock < AckBound + 1
    /\ clock' = clock + 1
    /\ IF Bug = "no-expiry" \/ clock /= AckBound
          \/ ((~queued \/ read) /\ Bug /= "read-ignored")
       THEN UNCHANGED <<arrived, queued, rung, escalated, rings, pinKnown, read>>
       ELSE /\ queued' = FALSE
            /\ escalated' = IF NoPane \/ ~pinKnown THEN TRUE ELSE escalated
            /\ IF NoPane \/ ~pinKnown
               THEN /\ rung' = rung /\ rings' = rings
               ELSE /\ rung' = TRUE
                    /\ rings' = IF Bug = "double-ring" THEN rings + 2 ELSE rings + 1
            /\ UNCHANGED <<arrived, pinKnown, read>>

Idle == UNCHANGED vars

\* The host loses the pin (no presence row, no registry row, no live pane).
ForgetPin ==
    /\ pinKnown
    /\ pinKnown' = FALSE
    /\ UNCHANGED <<arrived, queued, rung, escalated, clock, rings, read>>

Next == Arrive \/ Tick \/ Read \/ ForgetPin \/ Idle
Spec == Init /\ [][Next]_vars

\* One event id is rung at most once, by the native path, the ack-expiry ring
\* or a later drain — they all share the wake_rung claim.
NoDoubleRing == rings <= 1

\* A wake may never sit in the queue after the ack window closed.
NoAckOverrun == clock <= AckBound \/ ~queued

\* No lost wake: every arrival is queued, rung or escalated.
NoLostWake == arrived => (queued \/ rung \/ escalated \/ read)

\* Once the pin is unknown, an expired wake must be escalated, never dropped.
UnknownEscalates == (~pinKnown /\ ~queued /\ arrived /\ ~rung /\ ~read) => escalated

\* bd-2l90d: once the seat pulled the mail, no expiry path may ring it.
NoRingAfterRead == read => rings = 0
====
