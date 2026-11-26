---- MODULE EventsReadFallback ----
\* Events-door silent deferral + fresh-cursor fallback (bd-doorbell-read-fallback-cnwtr).
\*
\* Rust correspondence (flywheel):
\*   silent defer during EVENTS_ACK_BOUND_US    crates/doorbell-core/src/lib.rs  tick(WatchNdjson/InboxRows/PlaneStatus)
\*   idle + timeout asks ReadToronCursor        crates/doorbell-core/src/lib.rs  tick(Sweep)
\*   fresh cursor decides consumed vs ring      crates/doorbell-core/src/lib.rs  tick(ToronCursor)
\*   fallback bypasses foreign claim gate       crates/doorbell-rt/src/brain.rs   claim_effects
\*
\* Design law: waking == 0 means "never connected", not "crashed" — it never
\* bypasses EVENTS_ACK_BOUND_US.
EXTENDS Naturals, TLC

CONSTANTS Bug
\* Bug \in {"none", "ignore-cursor", "ring-early", "drop-unread", "foreign-gates",
\*          "same-second-swallow"}:
\*   "none"           protocol as specified
\*   "ignore-cursor"  fallback rings even when fresh inbox_cursor already passed mail
\*   "ring-early"     waking == 0 or idle arrival rings inside EVENTS_ACK_BOUND_US
\*   "drop-unread"    cursor read failure / unread stays silent instead of failing toward delivery
\*   "foreign-gates"  foreign wake-rung claim blocks the fallback prompt
\*   "same-second-swallow"  same-second mail counted consumed without id membership

VARIABLES phase, windowElapsed, paneIdle, waking, cursorPassed, cursorAnswer, foreignClaim, rings,
          sameSecond, idInCursor

vars == <<phase, windowElapsed, paneIdle, waking, cursorPassed, cursorAnswer, foreignClaim, rings,
          sameSecond, idInCursor>>

Init ==
    /\ phase = "init"
    /\ windowElapsed = FALSE
    /\ paneIdle \in BOOLEAN
    /\ waking \in {0, 1}
    /\ cursorPassed = FALSE
    /\ cursorAnswer = "none"
    /\ foreignClaim = FALSE
    /\ rings = 0
    /\ sameSecond \in BOOLEAN
    /\ idInCursor \in BOOLEAN

\* Mail arrives for an events-door pin. Good protocol always defers silently
\* inside EVENTS_ACK_BOUND_US even when idle or waking == 0.
Arrive ==
    /\ phase = "init"
    /\ IF Bug = "ring-early" /\ (waking = 0 \/ paneIdle)
       THEN /\ phase' = "done"
            /\ rings' = rings + 1
            /\ UNCHANGED <<windowElapsed, paneIdle, waking, cursorPassed, cursorAnswer, foreignClaim, sameSecond, idInCursor>>
       ELSE /\ phase' = "deferred"
            /\ UNCHANGED <<windowElapsed, paneIdle, waking, cursorPassed, cursorAnswer, foreignClaim, rings, sameSecond, idInCursor>>

\* Pane transitions between working (~paneIdle) and idle (paneIdle).
SetPaneIdle(b) ==
    /\ phase \in {"deferred", "checking"}
    /\ b \in BOOLEAN
    /\ paneIdle' = b
    /\ UNCHANGED <<phase, windowElapsed, waking, cursorPassed, cursorAnswer, foreignClaim, rings, sameSecond, idInCursor>>

\* Seat connects (waking = 1) or foreign bridge writes a wake-rung claim.
SeatConnect ==
    /\ phase = "deferred"
    /\ waking = 0
    /\ waking' = 1
    /\ UNCHANGED <<phase, windowElapsed, paneIdle, cursorPassed, cursorAnswer, foreignClaim, rings, sameSecond, idInCursor>>

ForeignClaimTaken ==
    /\ phase = "deferred"
    /\ ~foreignClaim
    /\ foreignClaim' = TRUE
    /\ UNCHANGED <<phase, windowElapsed, paneIdle, waking, cursorPassed, cursorAnswer, rings, sameSecond, idInCursor>>

\* Agent runs `toron next` inside or before fallback: inbox_cursor passes mail.
ToronNext ==
    /\ phase \in {"deferred", "checking"}
    /\ ~cursorPassed
    /\ cursorPassed' = TRUE
    /\ UNCHANGED <<phase, windowElapsed, paneIdle, waking, cursorAnswer, foreignClaim, rings, sameSecond, idInCursor>>

\* EVENTS_ACK_BOUND_US expires.
AckWindowElapse ==
    /\ phase = "deferred"
    /\ ~windowElapsed
    /\ windowElapsed' = TRUE
    /\ UNCHANGED <<phase, paneIdle, waking, cursorPassed, cursorAnswer, foreignClaim, rings, sameSecond, idInCursor>>

\* After EVENTS_ACK_BOUND_US, only an idle pane requests a fresh toron cursor read.
StartCursorCheck ==
    /\ phase = "deferred"
    /\ windowElapsed
    /\ paneIdle
    /\ phase' = "checking"
    /\ UNCHANGED <<windowElapsed, paneIdle, waking, cursorPassed, cursorAnswer, foreignClaim, rings, sameSecond, idInCursor>>

\* Pane went busy again before cursor returned -> back to deferred queue.
CheckingBecameWorking ==
    /\ phase = "checking"
    /\ ~paneIdle
    /\ phase' = "deferred"
    /\ UNCHANGED <<windowElapsed, paneIdle, waking, cursorPassed, cursorAnswer, foreignClaim, rings, sameSecond, idInCursor>>

\* Fresh toron cursor answers while pane is still idle.
ResolveCursorRead(ans) ==
    /\ phase = "checking"
    /\ paneIdle
    /\ ans \in {"read", "unread", "unreachable"}
    /\ (ans = "read") <=> (cursorPassed
                            /\ (~sameSecond \/ idInCursor \/ Bug = "same-second-swallow"))
    /\ cursorAnswer' = ans
    /\ phase' = "done"
    /\ IF ans = "read"
       THEN rings' = IF Bug = "ignore-cursor" THEN rings + 1 ELSE rings
       ELSE IF (Bug = "foreign-gates" /\ foreignClaim) \/ (Bug = "drop-unread" /\ ~foreignClaim /\ ans = "unreachable")
            THEN UNCHANGED rings
            ELSE rings' = rings + 1
    /\ UNCHANGED <<windowElapsed, paneIdle, waking, cursorPassed, foreignClaim, sameSecond, idInCursor>>

Done ==
    /\ phase = "done"
    /\ UNCHANGED vars

Next ==
    \/ Arrive
    \/ \E b \in BOOLEAN : SetPaneIdle(b)
    \/ SeatConnect
    \/ ForeignClaimTaken
    \/ ToronNext
    \/ AckWindowElapse
    \/ StartCursorCheck
    \/ CheckingBecameWorking
    \/ \E a \in {"read", "unread", "unreachable"} : ResolveCursorRead(a)
    \/ Done

Spec == Init /\ [][Next]_vars

TypeOK ==
    /\ phase \in {"init", "deferred", "checking", "done"}
    /\ windowElapsed \in BOOLEAN
    /\ paneIdle \in BOOLEAN
    /\ waking \in {0, 1}
    /\ cursorPassed \in BOOLEAN
    /\ cursorAnswer \in {"none", "read", "unread", "unreachable"}
    /\ foreignClaim \in BOOLEAN
    /\ rings \in {0, 1, 2}
    /\ sameSecond \in BOOLEAN
    /\ idInCursor \in BOOLEAN

\* (1) No double ring after `toron next`: an earlier-second mail is consumed;
\* in the cursor's own second only a mail whose id is in cursor_ids is.
NoDoubleRingAfterToronNext ==
    /\ (cursorAnswer = "read") => (rings = 0)
    /\ rings <= 1

\* (2) Silent during EVENTS_ACK_BOUND_US (including waking == 0 "never connected").
SilentDuringAckWindow ==
    (~windowElapsed) => (rings = 0)

\* (3) Unread (or unreachable cursor = fail toward delivery) and idle rings after timeout.
UnreadIdleRingsOnTimeout ==
    (phase = "done" /\ ~foreignClaim /\ cursorAnswer \in {"unread", "unreachable"}) => (rings = 1)

\* (4) Foreign wake-rung claims never suppress fallback when unread and idle.
ForeignClaimNeverGatesFallback ==
    (phase = "done" /\ foreignClaim /\ cursorAnswer \in {"unread", "unreachable"}) => (rings = 1)

\* (5) toron bd-686h: in the cursor's own second, only id membership makes a
\* mail consumed. Counting it consumed without that membership loses the wake.
CursorIdsDecideSameSecond ==
    ~(phase = "done" /\ cursorAnswer = "read" /\ sameSecond /\ ~idInCursor)

====
