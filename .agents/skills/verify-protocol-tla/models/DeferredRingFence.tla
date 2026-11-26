---- MODULE DeferredRingFence ----
\* A deferred wake is dropped only when the toron PULL cursor passed the mail.
\* The doorbell's own inbox-fetch high-water is not a read (bd-doorbell-deferred-highwater-1yzgl).
\* Rust correspondence (flywheel):
\*   deferred handoff row            src/doorbell.rs        append_deferred_wake_with_mail
\*   ring-time consumption check     src/doorbell.rs        deferred_mail_consumed
\*   host passes the pull cursor     src/doorbell_host.rs   read_toron_pull_cursor
\*   boot refold uses the same rule  src/doorbell.rs        unrung_deferrals_after
EXTENDS Naturals, TLC

CONSTANTS Bug, TakeNow
\* Bug \in {"none", "fetch-highwater", "take-stamp", "drop-id", "unanswered-consumed"}:
\*   none                  drop iff the pull cursor passed this mail
\*   fetch-highwater       drop when the doorbell fetched the mail (wrong signal)
\*   take-stamp            replace the send-time stamp with the take-time stamp
\*   drop-id               lose the id and drop any same-second mail
\*   unanswered-consumed   treat an unanswered cursor read as consumed

VARIABLES created, mailId, storedCreated, storedId, fetchPassed, cursorUs, cursorIds,
          pulled, answered, dropped, ringed

vars == <<created, mailId, storedCreated, storedId, fetchPassed, cursorUs, cursorIds,
          pulled, answered, dropped, ringed>>

Times == {1, 2}
Ids == {"a", "b"}

Init ==
    /\ created \in Times
    /\ mailId \in Ids
    /\ storedCreated = 0
    /\ storedId = ""
    /\ fetchPassed = FALSE
    /\ cursorUs = 0
    /\ cursorIds = {}
    /\ pulled = FALSE
    /\ answered = TRUE
    /\ dropped = FALSE
    /\ ringed = FALSE

\* The CLI writes the mail reference at send time, never at take time.
Defer ==
    /\ storedId = ""
    /\ storedCreated' = created
    /\ storedId' = mailId
    /\ UNCHANGED <<created, mailId, fetchPassed, cursorUs, cursorIds, pulled, answered, dropped, ringed>>

\* The doorbell fetches the mail into its own log. This is NOT a recipient read.
FetchPassed ==
    /\ storedId /= ""
    /\ ~fetchPassed
    /\ fetchPassed' = TRUE
    /\ UNCHANGED <<created, mailId, storedCreated, storedId, cursorUs, cursorIds, pulled, answered, dropped, ringed>>

\* toron next pulls the mail: the cursor passes exactly this mail.
Pull ==
    /\ storedId /= ""
    /\ ~pulled
    /\ pulled' = TRUE
    /\ cursorUs' = created
    /\ cursorIds' = {mailId}
    /\ UNCHANGED <<created, mailId, storedCreated, storedId, fetchPassed, answered, dropped, ringed>>

\* A different mail in this second moves the cursor; this mail stays unread.
OtherSameSecondPull ==
    /\ storedId /= ""
    /\ ~pulled
    /\ cursorUs' = created
    /\ cursorIds' = Ids \ {mailId}
    /\ UNCHANGED <<created, mailId, storedCreated, storedId, fetchPassed, pulled, answered, dropped, ringed>>

\* toron cannot answer: the cursor read is inconclusive.
CursorUnavailable ==
    /\ answered
    /\ answered' = FALSE
    /\ UNCHANGED <<created, mailId, storedCreated, storedId, fetchPassed, cursorUs, cursorIds, pulled, dropped, ringed>>

Take ==
    /\ storedId /= ""
    /\ ~dropped
    /\ ~ringed
    /\ LET cid == IF Bug = "drop-id" THEN "" ELSE storedId
           stamp == IF Bug = "take-stamp" THEN TakeNow ELSE created
           sameSecond == (stamp = cursorUs)
           correct == \/ stamp < cursorUs
                      \/ (sameSecond /\ cid \in cursorIds)
           consumed == IF Bug = "fetch-highwater" THEN fetchPassed
                       ELSE IF Bug = "unanswered-consumed" THEN ~answered
                       ELSE IF Bug = "drop-id" THEN sameSecond
                       ELSE IF ~answered THEN FALSE ELSE correct
       IN /\ storedCreated' = IF Bug = "take-stamp" THEN TakeNow ELSE storedCreated
          /\ storedId' = cid
          /\ IF consumed
             THEN /\ dropped' = TRUE /\ UNCHANGED ringed
             ELSE /\ ringed' = TRUE /\ UNCHANGED dropped
          /\ UNCHANGED <<created, mailId, fetchPassed, cursorUs, cursorIds, pulled, answered>>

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
    /\ cursorUs \in {0} \cup Times
    /\ cursorIds \subseteq Ids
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
