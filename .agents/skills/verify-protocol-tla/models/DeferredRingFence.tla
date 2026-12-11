---- MODULE DeferredRingFence ----
\* A deferred wake is dropped only when the reader cursor passed the mail or
\* the last ring already covered it. The doorbell's own inbox-fetch high-water
\* is not a read (bd-doorbell-deferred-highwater-1yzgl), and the unread head
\* is the one level the ring decision reads (bd-doorbell-unread-head-g1pua).
\* Rust correspondence (flywheel):
\*   deferred handoff row            src/doorbell.rs        append_deferred_wake_with_mail
\*   ring-time consumption check     src/doorbell.rs        deferred_mail_consumed
\*   host reads the unread head      src/inbox_ports.rs     observe
\*   fold persists last_rung         src/inbox_host.rs      Budget
EXTENDS Naturals, TLC

CONSTANTS Bug, TakeNow
\* Bug \in {"none", "fetch-highwater", "take-stamp", "drop-id", "unanswered-consumed"}:
\*   none                  drop iff nothing is unread or the last ring covered it
\*   fetch-highwater       drop when the doorbell fetched the mail (wrong signal)
\*   take-stamp            treat the take time as a newer unread offset
\*   drop-id               drop any unread mail
\*   unanswered-consumed   treat an unanswered cursor read as consumed

VARIABLES created, mailId, storedCreated, storedId, fetchPassed, unreadOffset,
          lastRung, pulled, answered, dropped, ringed

vars == <<created, mailId, storedCreated, storedId, fetchPassed, unreadOffset,
          lastRung, pulled, answered, dropped, ringed>>

Times == {1, 2}
Ids == {"a", "b"}

Init ==
    /\ created \in Times
    /\ mailId \in Ids
    /\ storedCreated = 0
    /\ storedId = ""
    /\ fetchPassed = FALSE
    /\ unreadOffset = 0
    /\ lastRung = 0
    /\ pulled = FALSE
    /\ answered = TRUE
    /\ dropped = FALSE
    /\ ringed = FALSE

\* The CLI writes the mail reference at send time, never at take time.
Defer ==
    /\ storedId = ""
    /\ storedCreated' = created
    /\ storedId' = mailId
    /\ unreadOffset' = created
    /\ UNCHANGED <<created, mailId, fetchPassed, lastRung, pulled, answered, dropped, ringed>>

\* The doorbell fetches the mail into its own log. This is NOT a recipient read.
FetchPassed ==
    /\ storedId /= ""
    /\ ~fetchPassed
    /\ fetchPassed' = TRUE
    /\ UNCHANGED <<created, mailId, storedCreated, storedId, unreadOffset, lastRung, pulled, answered, dropped, ringed>>

\* toron next pulls the mail: the unread head becomes None (offset 0).
Pull ==
    /\ storedId /= ""
    /\ ~pulled
    /\ pulled' = TRUE
    /\ unreadOffset' = 0
    /\ UNCHANGED <<created, mailId, storedCreated, storedId, fetchPassed, lastRung, answered, dropped, ringed>>

\* A different mail is pulled; this mail stays unread at its own offset.
OtherSameSecondPull ==
    /\ storedId /= ""
    /\ ~pulled
    /\ pulled' = TRUE
    /\ unreadOffset' = created
    /\ UNCHANGED <<created, mailId, storedCreated, storedId, fetchPassed, lastRung, answered, dropped, ringed>>

\* toron cannot answer: the cursor read is inconclusive.
CursorUnavailable ==
    /\ answered
    /\ answered' = FALSE
    /\ UNCHANGED <<created, mailId, storedCreated, storedId, fetchPassed, unreadOffset, lastRung, pulled, dropped, ringed>>

Take ==
    /\ storedId /= ""
    /\ ~dropped
    /\ ~ringed
    /\ LET consumed == IF Bug = "fetch-highwater" THEN fetchPassed
                       ELSE IF Bug = "unanswered-consumed" THEN ~answered
                       ELSE IF Bug = "drop-id" THEN unreadOffset > 0
                       ELSE IF ~answered THEN FALSE
                       ELSE unreadOffset = 0 \/ unreadOffset <= lastRung
       IN /\ IF consumed
             THEN /\ dropped' = TRUE
                  /\ UNCHANGED <<ringed, lastRung>>
             ELSE /\ ringed' = TRUE
                  /\ lastRung' = unreadOffset
                  /\ UNCHANGED dropped
          /\ storedCreated' = IF Bug = "take-stamp" THEN TakeNow ELSE storedCreated
          /\ storedId' = IF Bug = "drop-id" THEN "" ELSE storedId
          /\ UNCHANGED <<created, mailId, fetchPassed, unreadOffset, pulled, answered>>

Done ==
    /\ (dropped \/ ringed)
    /\ UNCHANGED vars

Next ==
    \/ Defer
    \/ FetchPassed
    \/ Pull
    \/ OtherSameSecondPull
    \/ CursorUnavailable
    \/ Take
    \/ Done

Spec == Init /\ [][Next]_vars

TypeOK ==
    /\ created \in Times
    /\ mailId \in Ids
    /\ storedCreated \in {0} \cup Times \cup {TakeNow}
    /\ storedId \in {""} \cup Ids
    /\ fetchPassed \in BOOLEAN
    /\ unreadOffset \in {0} \cup Times
    /\ lastRung \in {0} \cup Times
    /\ pulled \in BOOLEAN
    /\ answered \in BOOLEAN
    /\ dropped \in BOOLEAN
    /\ ringed \in BOOLEAN

\* The law: a deferral is dropped only after the recipient pulled that mail.
NoLostWake == dropped => pulled
\* The send-time reference survives the handoff and the take.
StoredAtSend == storedCreated = 0 \/ storedCreated = created
\* An inconclusive cursor read never drops an unpulled wake.
UnansweredRings == ~answered /\ storedId /= "" /\ ~pulled /\ (dropped \/ ringed) => ringed
====
