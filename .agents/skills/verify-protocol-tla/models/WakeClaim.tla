---- MODULE WakeClaim ----
\* bd-svw08 / ADR-0024: a claim intent is journaled before the O_EXCL marker,
\* the marker carries an owner, and an owed wake is re-emitted through A1 on
\* resume unless a terminal row closes it. Four invariants, one broken config
\* each. Boundary: two wake ids, one doorbell workspace and one foreign claimer.
\*
\* Rust correspondence:
\*   claim intent row + resume fold + terminal rows  crates/doorbell-rt/src/brain.rs
\*   claim_wake owner                                crates/doorbell-rt/src/host.rs
\*   O_EXCL marker                                   src/wake_rung.rs
\*   foreign claim (wx)                              extensions/pi-flywheel-events/src/claim.ts
EXTENDS Naturals, TLC

CONSTANTS Bug
\* Bug \in {"none", "no-claim-intent", "ignore-owner", "no-sent-row",
\*          "no-expiry"}. "none" is the decision; each other value is a
\* negative fixture that removes one fence.

Ids == {"w1", "w2"}
MaxAge == 2

VARIABLES phase, owner, hadIntent, sent, terminal, age, ring, bad

vars == <<phase, owner, hadIntent, sent, terminal, age, ring, bad>>

Init ==
    /\ phase = [i \in Ids |-> "free"]
    /\ owner = [i \in Ids |-> "none"]
    /\ hadIntent = [i \in Ids |-> FALSE]
    /\ sent = [i \in Ids |-> FALSE]
    /\ terminal = [i \in Ids |-> "none"]
    /\ age = [i \in Ids |-> 0]
    /\ ring = [i \in Ids |-> 0]
    /\ bad = {}

\* Journal-first: the intent row is written before the marker exists.
WatchIntent(i) ==
    /\ Bug /= "no-claim-intent"
    /\ phase[i] = "free"
    /\ phase' = [phase EXCEPT ![i] = "intent"]
    /\ hadIntent' = [hadIntent EXCEPT ![i] = TRUE]
    /\ UNCHANGED <<owner, sent, terminal, age, ring, bad>>

\* The broken variant claims first, leaving no witness for a crash.
WatchNoIntent(i) ==
    /\ Bug = "no-claim-intent"
    /\ phase[i] = "free"
    /\ phase' = [phase EXCEPT ![i] = "claimed"]
    /\ owner' = [owner EXCEPT ![i] = "ours"]
    /\ UNCHANGED <<hadIntent, sent, terminal, age, ring, bad>>

ForeignClaim(i) ==
    /\ phase[i] = "free"
    /\ phase' = [phase EXCEPT ![i] = "claimed"]
    /\ owner' = [owner EXCEPT ![i] = "foreign"]
    /\ UNCHANGED <<hadIntent, sent, terminal, age, ring, bad>>

Claim(i) ==
    /\ phase[i] = "intent"
    /\ phase' = [phase EXCEPT ![i] = "claimed"]
    /\ owner' = [owner EXCEPT ![i] = "ours"]
    /\ UNCHANGED <<hadIntent, sent, terminal, age, ring, bad>>

Journal(i) ==
    /\ phase[i] = "claimed"
    /\ owner[i] /= "foreign"
    /\ phase' = [phase EXCEPT ![i] = "decided"]
    /\ UNCHANGED <<owner, hadIntent, sent, terminal, age, ring, bad>>

Fsync(i) ==
    /\ phase[i] = "decided"
    /\ phase' = [phase EXCEPT ![i] = "durable"]
    /\ UNCHANGED <<owner, hadIntent, sent, terminal, age, ring, bad>>

\* Queue writes the Sent row before the pane sees the prompt.
Queue(i) ==
    /\ phase[i] = "durable"
    /\ owner[i] /= "foreign"
    /\ ring[i] = 0
    /\ phase' = [phase EXCEPT ![i] = "queued"]
    /\ sent' = [sent EXCEPT ![i] = Bug /= "no-sent-row"]
    /\ ring' = [ring EXCEPT ![i] = 1]
    /\ UNCHANGED <<owner, hadIntent, terminal, age, bad>>

Deliver(i) ==
    /\ phase[i] = "queued"
    /\ owner[i] /= "foreign"
    /\ phase' = [phase EXCEPT ![i] = "done"]
    /\ terminal' = [terminal EXCEPT ![i] = "Delivered"]
    /\ UNCHANGED <<owner, hadIntent, sent, age, ring, bad>>

Shed(i) ==
    /\ phase[i] = "queued"
    /\ phase' = [phase EXCEPT ![i] = "free"]
    /\ owner' = [owner EXCEPT ![i] = "none"]
    /\ terminal' = [terminal EXCEPT ![i] = "Shed"]
    /\ UNCHANGED <<hadIntent, sent, age, ring, bad>>

Crash(i) ==
    /\ phase[i] \in {"intent", "claimed", "decided", "durable", "queued"}
    /\ phase' = [phase EXCEPT ![i] = "crashed"]
    /\ UNCHANGED <<owner, hadIntent, sent, terminal, age, ring, bad>>

\* Re-emit an owed wake only when our dead instance owned the marker and no
\* ring has happened yet. The owner check is the cross-host double-ring fence.
ResumeOwed(i) ==
    /\ phase[i] = "crashed"
    /\ hadIntent[i]
    /\ ring[i] = 0
    /\ (owner[i] = "ours" \/ Bug = "ignore-owner")
    /\ phase' = [phase EXCEPT ![i] = "queued"]
    /\ sent' = [sent EXCEPT ![i] = TRUE]
    /\ bad' = bad \cup (IF Bug = "ignore-owner" /\ owner[i] = "foreign" THEN {"ForeignRing"} ELSE {})
    /\ UNCHANGED <<owner, hadIntent, terminal, age, ring>>

\* A crash with no intent row is the loss this ADR exists to prevent.
ResumeLost(i) ==
    /\ phase[i] = "crashed"
    /\ ~hadIntent[i]
    /\ owner[i] /= "foreign"
    /\ phase' = [phase EXCEPT ![i] = "lost"]
    /\ bad' = bad \cup {"LostWake"}
    /\ UNCHANGED <<owner, hadIntent, sent, terminal, age, ring>>

\* A foreign claim with no intent row is not a loss: the other host rings it.
ResumeForeignNoIntent(i) ==
    /\ phase[i] = "crashed"
    /\ ~hadIntent[i]
    /\ owner[i] = "foreign"
    /\ phase' = [phase EXCEPT ![i] = "done"]
    /\ terminal' = [terminal EXCEPT ![i] = "Released"]
    /\ UNCHANGED <<owner, hadIntent, sent, age, ring, bad>>

\* A foreign-owned marker stays foreign; we do not re-emit it.
ResumeForeign(i) ==
    /\ phase[i] = "crashed"
    /\ hadIntent[i]
    /\ owner[i] = "foreign"
    /\ Bug /= "ignore-owner"
    /\ phase' = [phase EXCEPT ![i] = "done"]
    /\ terminal' = [terminal EXCEPT ![i] = "Released"]
    /\ UNCHANGED <<owner, hadIntent, sent, age, ring, bad>>

\* The sent row is the evidence that stops a replay after a ring.
ResumeSent(i) ==
    /\ phase[i] = "crashed"
    /\ ring[i] > 0
    /\ sent[i]
    /\ phase' = [phase EXCEPT ![i] = "done"]
    /\ terminal' = [terminal EXCEPT ![i] = "Delivered"]
    /\ UNCHANGED <<owner, hadIntent, sent, age, ring, bad>>

\* Without the Sent row the same crash replays a wake that already rang.
ReplayDelivered(i) ==
    /\ Bug = "no-sent-row"
    /\ phase[i] = "crashed"
    /\ ring[i] > 0
    /\ hadIntent[i]
    /\ phase' = [phase EXCEPT ![i] = "queued"]
    /\ bad' = bad \cup {"ReplayDelivered"}
    /\ UNCHANGED <<owner, hadIntent, sent, terminal, age, ring>>

Tick(i) ==
    /\ terminal[i] = "none"
    /\ age[i] < MaxAge
    /\ age' = [age EXCEPT ![i] = @ + 1]
    /\ UNCHANGED <<phase, owner, hadIntent, sent, terminal, ring, bad>>

Sweep(i) ==
    /\ terminal[i] = "none"
    /\ age[i] = MaxAge
    /\ Bug /= "no-expiry"
    /\ terminal' = [terminal EXCEPT ![i] = "Expired"]
    /\ phase' = [phase EXCEPT ![i] = "done"]
    /\ UNCHANGED <<owner, hadIntent, sent, age, ring, bad>>

\* Without expiry an owed intent never reaches a terminal row.
SweepNoExpiry(i) ==
    /\ Bug = "no-expiry"
    /\ terminal[i] = "none"
    /\ age[i] = MaxAge
    /\ bad' = bad \cup {"UnboundedOwed"}
    /\ UNCHANGED <<phase, owner, hadIntent, sent, terminal, age, ring>>

Idle == UNCHANGED vars

Next ==
    \/ \E i \in Ids : WatchIntent(i) \/ WatchNoIntent(i) \/ ForeignClaim(i)
                      \/ Claim(i) \/ Journal(i) \/ Fsync(i) \/ Queue(i)
                      \/ Deliver(i) \/ Shed(i) \/ Crash(i)
                      \/ ResumeOwed(i) \/ ResumeLost(i) \/ ResumeForeignNoIntent(i)
                      \/ ResumeForeign(i)
                      \/ ResumeSent(i) \/ ReplayDelivered(i)
                      \/ Tick(i) \/ Sweep(i) \/ SweepNoExpiry(i)
    \/ Idle

Spec == Init /\ [][Next]_vars

TypeOK ==
    /\ \A i \in Ids : phase[i] \in {"free", "intent", "claimed", "decided", "durable", "queued", "crashed", "done", "lost"}
    /\ \A i \in Ids : owner[i] \in {"none", "ours", "foreign"}
    /\ \A i \in Ids : terminal[i] \in {"none", "Delivered", "Shed", "Released", "Expired"}
    /\ \A i \in Ids : age[i] \in 0..MaxAge

NoLostWake == "LostWake" \notin bad
NoForeignRing == "ForeignRing" \notin bad
NoReplayAfterDelivery == "ReplayDelivered" \notin bad
BoundedOwed == "UnboundedOwed" \notin bad

====
