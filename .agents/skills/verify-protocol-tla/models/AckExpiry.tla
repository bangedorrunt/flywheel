---- MODULE AckExpiry ----
\* bd-2l90d: a deferred wake past the events ack bound. If the pane vanished,
\* the host escalates instead of typing into a pane nobody observes. Rust:
\*   ack-expiry ask/decide   src/doorbell_host.rs  expire_ack_deferrals /
\*                                                 resolve_expiry_cursor
\*   one claim per event id  src/wake_rung.rs      is_rung / claim
\*   no-pane from resolved plane src/doorbell_host.rs  live_pins
\*
\* Reopen: a "read" may only use a cursor answer that arrived AFTER the
\* journaled ReadToronCursor ask. A cached cursor older than the ask is not an
\* answer and must never set `read` — the live 40af0dac ring came from deciding
\* synchronously from such a stale cache.
EXTENDS Naturals, TLC

CONSTANTS P, AckBound, NoPane, Bug
\* Bug \in {"none", "no-expiry", "double-ring", "read-ignored", "stale-read"}.

VARIABLES arrived, queued, rung, escalated, clock, rings, pinKnown, read,
          asked, answered, pulled

vars == <<arrived, queued, rung, escalated, clock, rings, pinKnown, read,
          asked, answered, pulled>>

Init ==
    /\ arrived = FALSE
    /\ queued = FALSE
    /\ rung = FALSE
    /\ escalated = FALSE
    /\ clock = 0
    /\ rings = 0
    /\ pinKnown = TRUE
    /\ read = FALSE
    /\ asked = FALSE
    /\ answered = FALSE
    /\ pulled = FALSE

\* The seat pulls the mail with `toron next`. A fact of the world, independent
\* of the host's cursor read.
Pull ==
    /\ ~pulled
    /\ pulled' = TRUE
    /\ UNCHANGED <<arrived, queued, rung, escalated, clock, rings, pinKnown,
                   read, asked, answered>>

\* The host issues ONE journaled ReadToronCursor for the parked deferral.
Ask ==
    /\ queued
    /\ ~asked
    /\ asked' = TRUE
    /\ UNCHANGED <<arrived, queued, rung, escalated, clock, rings, pinKnown,
                   read, answered, pulled>>

\* A fresh answer arrives only after the ask. A cached cursor from before the
\* ask is never an Answer: it cannot make `answered` true.
Answer ==
    /\ asked
    /\ ~answered
    /\ answered' = TRUE
    /\ UNCHANGED <<arrived, queued, rung, escalated, clock, rings, pinKnown,
                   read, asked, pulled>>

\* The host may believe the mail was pulled only when a FRESH answer says so.
\* Bug = "stale-read" drops that gate: a pull with no answer counts as read.
Read ==
    /\ queued
    /\ pulled
    /\ \/ answered
       \/ Bug = "stale-read"
    /\ read' = TRUE
    /\ queued' = FALSE
    /\ UNCHANGED <<arrived, rung, escalated, clock, rings, pinKnown, asked,
                   answered, pulled>>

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
    /\ UNCHANGED <<clock, pinKnown, read, asked, answered, pulled>>

\* The ack window elapses without an at-prompt transition. At the bound the
\* queue rings once (or escalates once when the pane is gone).
Tick ==
    /\ clock < AckBound + 1
    /\ clock' = clock + 1
    /\ IF Bug = "no-expiry" \/ clock /= AckBound
          \/ ((~queued \/ read) /\ Bug /= "read-ignored")
       THEN UNCHANGED <<arrived, queued, rung, escalated, rings, pinKnown, read,
                        asked, answered, pulled>>
       ELSE /\ queued' = FALSE
            /\ escalated' = IF NoPane \/ ~pinKnown THEN TRUE ELSE escalated
            /\ IF NoPane \/ ~pinKnown
               THEN /\ rung' = rung /\ rings' = rings
               ELSE /\ rung' = TRUE
                    /\ rings' = IF Bug = "double-ring" THEN rings + 2 ELSE rings + 1
            /\ UNCHANGED <<arrived, pinKnown, read, asked, answered, pulled>>

Idle == UNCHANGED vars

\* The host loses the pin (no presence row, no registry row, no live pane).
ForgetPin ==
    /\ pinKnown
    /\ pinKnown' = FALSE
    /\ UNCHANGED <<arrived, queued, rung, escalated, clock, rings, read, asked,
                   answered, pulled>>

Next == Arrive \/ Tick \/ Read \/ Pull \/ Ask \/ Answer \/ ForgetPin \/ Idle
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

\* bd-2l90d: the "read" belief must come from an answer taken AFTER the ask.
NoStaleRead == read => answered
====
