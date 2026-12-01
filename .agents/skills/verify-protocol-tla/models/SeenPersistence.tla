---- MODULE SeenPersistence ----
\* MCP Events seen-persistence on one seat, two bridges (bd-events-plugins-uniform-05zl7).
\* Rust/TS correspondence (../mcp-events, docs/plans/mcp-events-unify.md, docs/state-layout.md):
\*   store-before-ack         persist event/seen/pending before cursor checkpoint/ack
\*   seen bounded dedup       seen.json bounded set; restart reloads seen+cursors under lock
\*   seat-shared lock         lock+seen prevent redelivery across two bridges on one seat
\* Boundary: two bridges, one seat, small fixed event ids, crash/restart. Transport,
\* fsync errors, cursor encoding, and seen eviction policy are abstracted; seen is bounded
\* by MaxSeen. "Acked" is the durable cursor checkpoint. "Pending" is durably stored and
\* awaiting delivery. "Delivered" is the volatile consumer effect lost on crash.
EXTENDS Naturals, FiniteSets, TLC

CONSTANTS Bridges, Events, MaxSeen, Bug
\* Bug \in {"none", "ack-before-store", "no-lock"}.
\* "none"             = store before ack; lock required for the seat critical section.
\* "ack-before-store" = cursor checkpoint (ack) may be written before seen+pending store.
\* "no-lock"          = two bridges may enter the critical section concurrently.

VARIABLES dSeen, dPending, dAcked, pc, ev, delivered, repeat, lock

vars == <<dSeen, dPending, dAcked, pc, ev, delivered, repeat, lock>>

Init ==
    /\ dSeen = {}
    /\ dPending = {}
    /\ dAcked = {}
    /\ pc = [b \in Bridges |-> "idle"]
    /\ ev = [b \in Bridges |-> 0]
    /\ delivered = {}
    /\ repeat = FALSE
    /\ lock = "none"

CanEnter(b) == Bug = "no-lock" \/ lock = "none" \/ lock = b

\* Bridge acquires seat lock and enters fetch phase.
Acquire(b) ==
    /\ pc[b] = "idle"
    /\ CanEnter(b)
    /\ lock' = IF Bug = "no-lock" THEN lock ELSE b
    /\ pc' = [pc EXCEPT ![b] = "fetch"]
    /\ UNCHANGED <<dSeen, dPending, dAcked, ev, delivered, repeat>>

\* Fetch an event not durably seen/acked. Without lock, two bridges can fetch same event.
Fetch(b, e) ==
    /\ pc[b] = "fetch"
    /\ CanEnter(b)
    /\ ev[b] = 0
    /\ e \notin dSeen
    /\ e \notin dAcked
    /\ ev' = [ev EXCEPT ![b] = e]
    /\ pc' = [pc EXCEPT ![b] = "fetched"]
    /\ UNCHANGED <<dSeen, dPending, dAcked, delivered, repeat, lock>>

\* Already-seen/acked event: drop and release.
FetchDrop(b, e) ==
    /\ pc[b] = "fetch"
    /\ CanEnter(b)
    /\ ev[b] = 0
    /\ e \in dSeen \/ e \in dAcked
    /\ pc' = [pc EXCEPT ![b] = "idle"]
    /\ lock' = IF Bug = "no-lock" \/ lock /= b THEN lock ELSE "none"
    /\ UNCHANGED <<dSeen, dPending, dAcked, ev, delivered, repeat>>

\* Store-before-ack: persist seen+pending durably.
Store(b) ==
    /\ pc[b] = "fetched"
    /\ CanEnter(b)
    /\ ev[b] /= 0
    /\ Cardinality(dSeen) < MaxSeen \/ ev[b] \in dSeen
    /\ dSeen' = dSeen \cup {ev[b]}
    /\ dPending' = dPending \cup {ev[b]}
    /\ pc' = [pc EXCEPT ![b] = "stored"]
    /\ UNCHANGED <<dAcked, ev, delivered, repeat, lock>>

\* Ack/checkpoint cursor. Correct only after store; broken path allows before store.
Ack(b) ==
    /\ ev[b] /= 0
    /\ CanEnter(b)
    /\ IF Bug = "ack-before-store"
          THEN pc[b] = "fetched"
          ELSE pc[b] = "stored"
    /\ dAcked' = dAcked \cup {ev[b]}
    /\ pc' = [pc EXCEPT ![b] = "acked"]
    /\ UNCHANGED <<dSeen, dPending, ev, delivered, repeat, lock>>

\* Broken path: after ack-before-store, the bridge still persists seen+pending late.
StoreAfterAck(b) ==
    /\ Bug = "ack-before-store"
    /\ pc[b] = "acked"
    /\ CanEnter(b)
    /\ ev[b] /= 0
    /\ Cardinality(dSeen) < MaxSeen \/ ev[b] \in dSeen
    /\ dSeen' = dSeen \cup {ev[b]}
    /\ dPending' = dPending \cup {ev[b]}
    /\ pc' = [pc EXCEPT ![b] = "stored-after-ack"]
    /\ UNCHANGED <<dAcked, ev, delivered, repeat, lock>>

\* Deliver to consumer. Delivering the same event twice is a repeat.
Deliver(b) ==
    /\ pc[b] \in {"stored", "acked", "stored-after-ack"}
    /\ CanEnter(b)
    /\ ev[b] /= 0
    /\ repeat' = (repeat \/ ev[b] \in delivered)
    /\ delivered' = delivered \cup {ev[b]}
    /\ dPending' = dPending \ {ev[b]}
    /\ pc' = [pc EXCEPT ![b] = "done"]
    /\ UNCHANGED <<dSeen, dAcked, ev, lock>>

\* Release seat lock after work is done or dropped.
Release(b) ==
    /\ pc[b] = "done"
    /\ pc' = [pc EXCEPT ![b] = "idle"]
    /\ ev' = [ev EXCEPT ![b] = 0]
    /\ lock' = IF Bug = "no-lock" \/ lock /= b THEN lock ELSE "none"
    /\ UNCHANGED <<dSeen, dPending, dAcked, delivered, repeat>>

\* Crash/restart: volatile bridge state is lost; durable seen/pending/acked survive.
\* Volatile delivery effect is lost unless durably acked. Any seen-but-not-acked event
\* becomes durably pending again so restart can replay it.
Crash ==
    /\ pc' = [b \in Bridges |-> "idle"]
    /\ ev' = [b \in Bridges |-> 0]
    /\ lock' = "none"
    /\ delivered' = delivered \cap dAcked
    /\ dPending' = dPending \cup (dSeen \ dAcked)
    /\ UNCHANGED <<dSeen, dAcked, repeat>>

Next ==
    \/ \E b \in Bridges : Acquire(b)
    \/ \E b \in Bridges, e \in Events : Fetch(b, e)
    \/ \E b \in Bridges, e \in Events : FetchDrop(b, e)
    \/ \E b \in Bridges : Store(b)
    \/ \E b \in Bridges : Ack(b)
    \/ \E b \in Bridges : StoreAfterAck(b)
    \/ \E b \in Bridges : Deliver(b)
    \/ \E b \in Bridges : Release(b)
    \/ Crash

Spec == Init /\ [][Next]_vars

TypeOK ==
    /\ dSeen \subseteq Events
    /\ dPending \subseteq Events
    /\ dAcked \subseteq Events
    /\ pc \in [Bridges -> {"idle", "fetch", "fetched", "stored", "acked", "stored-after-ack", "done"}]
    /\ ev \in [Bridges -> Events \cup {0}]
    /\ delivered \subseteq Events
    /\ repeat \in BOOLEAN
    /\ lock \in Bridges \cup {"none"}

\* No event is delivered to the consumer twice.
NoRepeat == repeat = FALSE

\* Every acked event was delivered or is still pending durably.
NoLoss == \A e \in dAcked : e \in delivered \/ e \in dPending

====
