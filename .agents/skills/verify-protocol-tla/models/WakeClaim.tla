---- MODULE WakeClaim ----
\* bd-svw08 / ADR-0024: claim intent before the O_EXCL marker, owner-tagged
\* marker, owed re-emission through the gate, one terminal row per intent.
\* The Bug constant changes ONLY a protocol step. No action writes a verdict;
\* every invariant reads phase, owner, sent, terminal, age or ring.
\* Assumption: enqueue and the Sent row are one atomic step in this model. In
\* the real host a crash between them can ring twice; that duplicate is the
\* accepted at-least-once side of the tradeoff, not a model result.
\*
\* Rust correspondence:
\*   intent row + resume fold + terminal rows  crates/doorbell-rt/src/brain.rs
\*   claim_wake owner                          crates/doorbell-rt/src/host.rs
\*   O_EXCL marker                             src/wake_rung.rs
\*   foreign claim (wx)                        extensions/pi-flywheel-events/src/claim.ts
EXTENDS Naturals, TLC

CONSTANTS Bug
\* Bug \in {"none", "no-claim-intent", "ignore-owner", "no-sent-row",
\*          "no-expiry", "terminal-before-fallback-ring", "fallback-owner-check"}.
\* Each value changes
\* one protocol step below.

Ids == {"w1", "w2"}
MaxAge == 2
MaxRing == 2

VARIABLES phase, owner, hadIntent, sent, terminal, age, ring, ourRing, theirRing,
          fallback, ackTimedOut, cursorUnread

vars == <<phase, owner, hadIntent, sent, terminal, age, ring, ourRing, theirRing,
          fallback, ackTimedOut, cursorUnread>>

Init ==
    /\ phase = [i \in Ids |-> "free"]
    /\ owner = [i \in Ids |-> "none"]
    /\ hadIntent = [i \in Ids |-> FALSE]
    /\ sent = [i \in Ids |-> FALSE]
    /\ terminal = [i \in Ids |-> "none"]
    /\ age = [i \in Ids |-> 0]
    /\ ring = [i \in Ids |-> 0]
    /\ ourRing = [i \in Ids |-> FALSE]
    /\ theirRing = [i \in Ids |-> FALSE]
    /\ fallback = [i \in Ids |-> FALSE]
    /\ ackTimedOut = [i \in Ids |-> FALSE]
    /\ cursorUnread = [i \in Ids |-> FALSE]

WatchIntent(i) ==
    /\ Bug /= "no-claim-intent"
    /\ phase[i] = "free"
    /\ phase' = [phase EXCEPT ![i] = "intent"]
    /\ hadIntent' = [hadIntent EXCEPT ![i] = TRUE]
    /\ UNCHANGED <<owner, sent, terminal, age, ring, ourRing, theirRing, fallback, ackTimedOut, cursorUnread>>

\* The only change: mark the marker without journaling the intent.
WatchNoIntent(i) ==
    /\ Bug = "no-claim-intent"
    /\ phase[i] = "free"
    /\ phase' = [phase EXCEPT ![i] = "claimed"]
    /\ owner' = [owner EXCEPT ![i] = "ours"]
    /\ UNCHANGED <<hadIntent, sent, terminal, age, ring, ourRing, theirRing, fallback, ackTimedOut, cursorUnread>>

ForeignClaim(i) ==
    /\ phase[i] = "free"
    /\ phase' = [phase EXCEPT ![i] = "claimed"]
    /\ owner' = [owner EXCEPT ![i] = "foreign"]
    /\ UNCHANGED <<hadIntent, sent, terminal, age, ring, ourRing, theirRing, fallback, ackTimedOut, cursorUnread>>

\* The intent row survives while the marker is still free; another claimer can
\* take it before we do. Keep the intent witness at hadIntent.
ReleaseIntent(i) ==
    /\ phase[i] = "intent"
    /\ phase' = [phase EXCEPT ![i] = "free"]
    /\ UNCHANGED <<owner, hadIntent, sent, terminal, age, ring, ourRing, theirRing, fallback, ackTimedOut, cursorUnread>>

Claim(i) ==
    /\ phase[i] = "intent"
    /\ phase' = [phase EXCEPT ![i] = "claimed"]
    /\ owner' = [owner EXCEPT ![i] = "ours"]
    /\ UNCHANGED <<hadIntent, sent, terminal, age, ring, ourRing, theirRing, fallback, ackTimedOut, cursorUnread>>

Journal(i) ==
    /\ phase[i] = "claimed"
    /\ owner[i] /= "foreign"
    /\ phase' = [phase EXCEPT ![i] = "decided"]
    /\ UNCHANGED <<owner, hadIntent, sent, terminal, age, ring, ourRing, theirRing, fallback, ackTimedOut, cursorUnread>>

Fsync(i) ==
    /\ phase[i] = "decided"
    /\ phase' = [phase EXCEPT ![i] = "durable"]
    /\ UNCHANGED <<owner, hadIntent, sent, terminal, age, ring, ourRing, theirRing, fallback, ackTimedOut, cursorUnread>>

\* The only change: no Sent row after enqueue.
Queue(i) ==
    /\ phase[i] = "durable"
    /\ owner[i] /= "foreign"
    /\ ring[i] = 0
    /\ phase' = [phase EXCEPT ![i] = "queued"]
    /\ sent' = [sent EXCEPT ![i] = Bug /= "no-sent-row"]
    /\ UNCHANGED <<owner, hadIntent, terminal, age, ring, ourRing, theirRing, fallback, ackTimedOut, cursorUnread>>

OurRing(i) ==
    /\ phase[i] = "queued"
    /\ (owner[i] /= "foreign" \/ Bug = "ignore-owner")
    /\ ring[i] < MaxRing
    /\ (ring[i] = 0 \/ (Bug = "no-sent-row" /\ ~sent[i]))
    /\ ~(terminal[i] = "Delivered" /\ sent[i])
    /\ ring' = [ring EXCEPT ![i] = @ + 1]
    /\ ourRing' = [ourRing EXCEPT ![i] = TRUE]
    /\ UNCHANGED <<phase, owner, hadIntent, sent, terminal, age, theirRing, fallback, ackTimedOut, cursorUnread>>

RecordDelivered(i) ==
    /\ phase[i] = "queued"
    /\ ring[i] > 0
    /\ phase' = [phase EXCEPT ![i] = "done"]
    /\ terminal' = [terminal EXCEPT ![i] = "Delivered"]
    /\ UNCHANGED <<owner, hadIntent, sent, age, ring, ourRing, theirRing, fallback, ackTimedOut, cursorUnread>>

TheirRing(i) ==
    /\ phase[i] = "claimed"
    /\ owner[i] = "foreign"
    /\ theirRing' = [theirRing EXCEPT ![i] = TRUE]
    /\ phase' = [phase EXCEPT ![i] = "done"]
    /\ terminal' = [terminal EXCEPT ![i] = "Delivered"]
    /\ UNCHANGED <<owner, hadIntent, sent, age, ring, ourRing, fallback, ackTimedOut, cursorUnread>>

Shed(i) ==
    /\ phase[i] = "queued"
    /\ phase' = [phase EXCEPT ![i] = "done"]
    /\ owner' = [owner EXCEPT ![i] = "none"]
    /\ terminal' = [terminal EXCEPT ![i] = "Shed"]
    /\ UNCHANGED <<hadIntent, sent, age, ring, ourRing, theirRing, fallback, ackTimedOut, cursorUnread>>

Crash(i) ==
    /\ phase[i] \in {"intent", "claimed", "decided", "durable", "queued", "owed"}
    /\ phase' = [phase EXCEPT ![i] = "crashed"]
    /\ UNCHANGED <<owner, hadIntent, sent, terminal, age, ring, ourRing, theirRing, fallback, ackTimedOut, cursorUnread>>

\* The ring happened but its terminal row did not reach the journal.
CrashAfterRing(i) ==
    /\ phase[i] = "queued"
    /\ ring[i] > 0
    /\ terminal[i] = "none"
    /\ phase' = [phase EXCEPT ![i] = "crashed"]
    /\ UNCHANGED <<owner, hadIntent, sent, terminal, age, ring, ourRing, theirRing, fallback, ackTimedOut, cursorUnread>>

\* The only change: the owner check is dropped, so a foreign marker is replayed.
ResumeOwed(i) ==
    /\ phase[i] = "crashed"
    /\ hadIntent[i]
    /\ ring[i] = 0
    /\ ~sent[i]
    /\ (owner[i] = "ours" \/ Bug = "ignore-owner")
    /\ phase' = [phase EXCEPT ![i] = "owed"]
    /\ UNCHANGED <<owner, hadIntent, sent, terminal, age, ring, ourRing, theirRing, fallback, ackTimedOut, cursorUnread>>

\* No intent row exists, so the resume has nothing to re-emit and closes the
\* wake without a ring. Reachable only under "no-claim-intent".
ResumeNoIntent(i) ==
    /\ phase[i] = "crashed"
    /\ ~hadIntent[i]
    /\ owner[i] /= "foreign"
    /\ phase' = [phase EXCEPT ![i] = "done"]
    /\ UNCHANGED <<owner, hadIntent, sent, terminal, age, ring, ourRing, theirRing, fallback, ackTimedOut, cursorUnread>>

ResumeForeign(i) ==
    /\ phase[i] = "crashed"
    /\ owner[i] = "foreign"
    /\ Bug /= "ignore-owner"
    /\ phase' = [phase EXCEPT ![i] = "done"]
    /\ terminal' = [terminal EXCEPT ![i] = "Released"]
    /\ UNCHANGED <<owner, hadIntent, sent, age, ring, ourRing, theirRing, fallback, ackTimedOut, cursorUnread>>

ResumeSent(i) ==
    /\ phase[i] = "crashed"
    /\ ring[i] > 0
    /\ sent[i]
    /\ phase' = [phase EXCEPT ![i] = "done"]
    /\ UNCHANGED <<owner, hadIntent, sent, terminal, age, ring, ourRing, theirRing, fallback, ackTimedOut, cursorUnread>>

\* With no Sent row a ring is not evidence, so a crashed wake is replayed.
ReplayUnsent(i) ==
    /\ Bug = "no-sent-row"
    /\ phase[i] = "crashed"
    /\ ring[i] > 0
    /\ ~sent[i]
    /\ hadIntent[i]
    /\ phase' = [phase EXCEPT ![i] = "owed"]
    /\ UNCHANGED <<owner, hadIntent, sent, terminal, age, ring, ourRing, theirRing, fallback, ackTimedOut, cursorUnread>>

QueueOwed(i) ==
    /\ phase[i] = "owed"
    /\ ~sent[i]
    /\ ring[i] < MaxRing
    /\ owner[i] /= "foreign" \/ Bug = "ignore-owner"
    /\ phase' = [phase EXCEPT ![i] = "queued"]
    /\ sent' = [sent EXCEPT ![i] = Bug /= "no-sent-row"]
    /\ UNCHANGED <<owner, hadIntent, terminal, age, ring, ourRing, theirRing, fallback, ackTimedOut, cursorUnread>>

Tick(i) ==
    /\ phase[i] = "owed"
    /\ age[i] < IF Bug = "no-expiry" THEN MaxAge + 1 ELSE MaxAge
    /\ age' = [age EXCEPT ![i] = @ + 1]
    /\ UNCHANGED <<phase, owner, hadIntent, sent, terminal, ring, ourRing, theirRing, fallback, ackTimedOut, cursorUnread>>

\* The only change: stale owed intents are not expired.
Sweep(i) ==
    /\ phase[i] = "owed"
    /\ age[i] = MaxAge
    /\ Bug /= "no-expiry"
    /\ phase' = [phase EXCEPT ![i] = "done"]
    /\ terminal' = [terminal EXCEPT ![i] = "Expired"]
    /\ UNCHANGED <<owner, hadIntent, sent, age, ring, ourRing, theirRing, fallback, ackTimedOut, cursorUnread>>

\* bd-doorbell-read-fallback-cnwtr: ack timed out and a fresh toron cursor read
\* shows the mail unread. That arm rings even with a foreign marker and writes
\* no terminal row before the ring; a receipt closes it afterwards.
AckTimeout(i) ==
    /\ phase[i] \in {"claimed", "owed"}
    /\ ~ackTimedOut[i]
    /\ ackTimedOut' = [ackTimedOut EXCEPT ![i] = TRUE]
    /\ UNCHANGED <<phase, owner, hadIntent, sent, terminal, age, ring, ourRing,
                   theirRing, fallback, cursorUnread>>

CursorUnread(i) ==
    /\ ~cursorUnread[i]
    /\ cursorUnread' = [cursorUnread EXCEPT ![i] = TRUE]
    /\ UNCHANGED <<phase, owner, hadIntent, sent, terminal, age, ring, ourRing,
                   theirRing, fallback, ackTimedOut>>

FallbackRing(i) ==
    /\ Bug /= "terminal-before-fallback-ring"
    /\ phase[i] \in {"claimed", "owed"}
    /\ ackTimedOut[i]
    /\ cursorUnread[i]
    /\ ring[i] < MaxRing
    /\ phase' = [phase EXCEPT ![i] = "queued"]
    /\ fallback' = [fallback EXCEPT ![i] = TRUE]
    /\ ring' = [ring EXCEPT ![i] = @ + 1]
    /\ ourRing' = [ourRing EXCEPT ![i] = TRUE]
    /\ UNCHANGED <<owner, hadIntent, sent, terminal, age, theirRing,
                   ackTimedOut, cursorUnread>>

\* The broken arm closes the wake before it rings, leaving neither a ring nor
\* a real receipt: the intent is lost.
FallbackTerminalBeforeRing(i) ==
    /\ Bug = "terminal-before-fallback-ring"
    /\ phase[i] \in {"claimed", "owed"}
    /\ ackTimedOut[i]
    /\ cursorUnread[i]
    /\ phase' = [phase EXCEPT ![i] = "done"]
    /\ fallback' = [fallback EXCEPT ![i] = TRUE]
    /\ UNCHANGED <<owner, hadIntent, sent, terminal, age, ring, ourRing,
                   theirRing, ackTimedOut, cursorUnread>>

\* bd-doorbell-read-fallback-cnwtr review: the fallback intent is journaled
\* before the ring. A crash in that window leaves a foreign marker and an owed
\* fallback; replay must ring it without needing an owner we never held.
FallbackIntent(i) ==
    /\ phase[i] \in {"claimed", "owed"}
    /\ ackTimedOut[i]
    /\ cursorUnread[i]
    /\ ~fallback[i]
    /\ fallback' = [fallback EXCEPT ![i] = TRUE]
    /\ UNCHANGED <<phase, owner, hadIntent, sent, terminal, age, ring, ourRing,
                   theirRing, ackTimedOut, cursorUnread>>

FallbackIntentCrash(i) ==
    /\ phase[i] \in {"claimed", "owed"}
    /\ fallback[i]
    /\ ring[i] = 0
    /\ phase' = [phase EXCEPT ![i] = "crashed"]
    /\ UNCHANGED <<owner, hadIntent, sent, terminal, age, ring, ourRing, theirRing,
                   fallback, ackTimedOut, cursorUnread>>

ResumeFallback(i) ==
    /\ Bug /= "fallback-owner-check"
    /\ phase[i] = "crashed"
    /\ fallback[i]
    /\ hadIntent[i]
    /\ ring[i] = 0
    /\ ~sent[i]
    /\ phase' = [phase EXCEPT ![i] = "queued"]
    /\ ring' = [ring EXCEPT ![i] = @ + 1]
    /\ ourRing' = [ourRing EXCEPT ![i] = TRUE]
    /\ UNCHANGED <<owner, hadIntent, sent, terminal, age, theirRing,
                   fallback, ackTimedOut, cursorUnread>>

\* Keeping the owner check on fallbacks closes the wake with neither a ring nor
\* a real receipt: the lost wake the fallback exists to prevent.
ResumeFallbackOwnerChecked(i) ==
    /\ Bug = "fallback-owner-check"
    /\ phase[i] = "crashed"
    /\ fallback[i]
    /\ hadIntent[i]
    /\ ring[i] = 0
    /\ phase' = [phase EXCEPT ![i] = "done"]
    /\ UNCHANGED <<owner, hadIntent, sent, terminal, age, ring, ourRing, theirRing,
                   fallback, ackTimedOut, cursorUnread>>

Idle == UNCHANGED vars

Next ==
    \/ \E i \in Ids : WatchIntent(i) \/ WatchNoIntent(i) \/ ForeignClaim(i)
                      \/ ReleaseIntent(i) \/ Claim(i) \/ Journal(i) \/ Fsync(i) \/ Queue(i)
                      \/ OurRing(i) \/ RecordDelivered(i) \/ TheirRing(i) \/ Shed(i)
                      \/ Crash(i) \/ CrashAfterRing(i)
                      \/ ResumeOwed(i) \/ ResumeNoIntent(i) \/ ResumeForeign(i)
                      \/ ResumeSent(i) \/ ReplayUnsent(i) \/ QueueOwed(i)
                      \/ Tick(i) \/ Sweep(i)
                      \/ AckTimeout(i) \/ CursorUnread(i)
                      \/ FallbackRing(i) \/ FallbackTerminalBeforeRing(i)
                      \/ FallbackIntent(i) \/ FallbackIntentCrash(i)
                      \/ ResumeFallback(i) \/ ResumeFallbackOwnerChecked(i)
    \/ Idle

Spec == Init /\ [][Next]_vars

TypeOK ==
    /\ \A i \in Ids : phase[i] \in {"free", "intent", "claimed", "decided", "durable", "queued", "owed", "crashed", "done"}
    /\ \A i \in Ids : owner[i] \in {"none", "ours", "foreign"}
    /\ \A i \in Ids : terminal[i] \in {"none", "Delivered", "Shed", "Released", "Expired"}
    /\ \A i \in Ids : age[i] \in 0..MaxAge + 1
    /\ \A i \in Ids : ring[i] \in 0..MaxRing
    /\ \A i \in Ids : fallback[i] \in BOOLEAN
    /\ \A i \in Ids : ackTimedOut[i] \in BOOLEAN
    /\ \A i \in Ids : cursorUnread[i] \in BOOLEAN

\* A closed wake has a ring or a terminal row; an intent without either is lost.
NoLostWake == \A i \in Ids : phase[i] /= "done" \/ ourRing[i] \/ theirRing[i] \/ terminal[i] /= "none"

\* A fallback wake rings past a foreign marker; every other ring still refuses
\* a marker owned by another claimer.
NoForeignRing == \A i \in Ids : fallback[i] \/ owner[i] /= "foreign" \/ ~ourRing[i]

\* One ring per wake; a Sent row with Delivered must not be followed by another.
NoReplayAfterDelivery == \A i \in Ids : ring[i] <= 1

\* An owed intent is closed by the sweep at MaxAge; it cannot age past the bound.
BoundedOwed == \A i \in Ids : phase[i] /= "owed" \/ age[i] <= MaxAge

====
