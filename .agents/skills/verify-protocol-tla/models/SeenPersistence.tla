---- MODULE SeenPersistence ----
\* MCP Events seen-persistence on one seat (bd-events-plugins-uniform-05zl7).
\* Rust/TS correspondence (../mcp-events packages/core/src/state/store.ts, docs/state-layout.md):
\*   store-before-ack         storeBeforeAck: write pending, seen, then cursor under one lock
\*   cursor at store          durable cursor advances in Store lock-hold, not at Ack; Ack drops pending
\*   seen bounded FIFO        seen.json bounded FIFO; evict oldest when over max
\*   restart reload           reload seen+cursors under lock; drop already-seen
\*   seat-shared lock         lock+seen prevent redelivery across bridges on one seat
\*   shared seen, per-watch   seen shared across watches; cursors per watch
\* Boundary: small ordered event ids, crash/restart. Transport, fsync errors, cursor encoding
\* abstracted; seen FIFO bounded by MaxSeen. Server streams in order per watch from durable
\* cursor (reconnect at cursor). Bridges never skip events in watch stream; protocol gaps out
\* of scope. Crash allowed between Store(seen+pending) and CursorWrite(cursor) in same lock hold.
\* Pending items carry pCur; Bug=none rolls cursor forward from pending on Restart/Ack (ack drops
\* pending); Bug=no-rollforward is gate-free (deliver+ack pending without cursor roll-forward).
EXTENDS Naturals, FiniteSets, Sequences, TLC

CONSTANTS Bridges, Events, Watches, W1Events, W2Events, W1Watch, W2Watch, MaxSeen, Bug
\* W1Events/W2Events partition Events; W1Watch/W2Watch are watch values in Watches.
\* Bug \in {"none","ack-before-store","no-lock","no-cursor-check","no-rollforward"}.
\* "none"             = Store then CursorWrite; roll-forward pending cursor on Restart/Ack.
\* "ack-before-store" = CursorWrite may happen before Store (cursor advances before durable store).
\* "no-lock"          = bridges may enter critical section concurrently.
\* "no-cursor-check"  = reconnect/scan ignores durable cursor (starts at 0).
\* "no-rollforward"   = gate-free: deliver+ack pending without cursor roll-forward (bug).

VARIABLES dSeenQ, dPending, pCur, dCursor, pc, ev, bw, delivered, repeat, lock, sp

vars == <<dSeenQ, dPending, pCur, dCursor, pc, ev, bw, delivered, repeat, lock, sp>>

Range(seq) == {seq[i] : i \in DOMAIN seq}
InSeen(e) == e \in Range(dSeenQ)
MaxEvent == CHOOSE m \in Events : \A e \in Events : e <= m
WOf == [e \in Events |-> IF e \in W1Events THEN W1Watch ELSE W2Watch]
MaxSet(S) == IF S = {} THEN 0 ELSE CHOOSE m \in S : \A x \in S : x <= m
RollForward(cur, pend, pcurs) ==
    [w \in Watches |-> MaxSet({cur[w]} \cup {pcurs[e] : e \in {x \in pend : WOf[x] = w}})]

Init ==
    /\ dSeenQ = << >>
    /\ dPending = {}
    /\ pCur = [e \in Events |-> 0]
    /\ dCursor = [w \in Watches |-> 0]
    /\ pc = [b \in Bridges |-> "idle"]
    /\ ev = [b \in Bridges |-> 0]
    /\ bw = [b \in Bridges |-> CHOOSE w \in Watches : TRUE]
    /\ delivered = {}
    /\ repeat = FALSE
    /\ lock = "none"
    /\ sp = [b \in Bridges |-> 0]

CanEnter(b) == Bug = "no-lock" \/ lock = "none" \/ lock = b

AppendBounded(seq, e) ==
    LET s1 == IF \E i \in DOMAIN seq : seq[i] = e THEN seq ELSE Append(seq, e)
    IN IF Len(s1) > MaxSeen THEN SubSeq(s1, 2, Len(s1)) ELSE s1

\* Acquire lock and connect stream for a watch at its durable cursor.
Acquire(b, w) ==
    /\ pc[b] = "idle"
    /\ w \in Watches
    /\ CanEnter(b)
    /\ lock' = IF Bug = "no-lock" THEN lock ELSE b
    /\ bw' = [bw EXCEPT ![b] = w]
    /\ sp' = [sp EXCEPT ![b] = IF Bug = "no-cursor-check" THEN 0 ELSE dCursor[w]]
    /\ pc' = [pc EXCEPT ![b] = "fetch"]
    /\ UNCHANGED <<dSeenQ, dPending, pCur, dCursor, ev, delivered, repeat>>

\* Fetch next in-order event for bridge's watch, not durably seen.
Fetch(b, e) ==
    /\ pc[b] = "fetch"
    /\ CanEnter(b)
    /\ ev[b] = 0
    /\ e = sp[b] + 1
    /\ e \in Events
    /\ WOf[e] = bw[b]
    /\ ~InSeen(e)
    /\ ev' = [ev EXCEPT ![b] = e]
    /\ sp' = [sp EXCEPT ![b] = e]
    /\ pc' = [pc EXCEPT ![b] = "fetched"]
    /\ UNCHANGED <<dSeenQ, dPending, pCur, dCursor, bw, delivered, repeat, lock>>

\* Skip an event not belonging to this watch.
FetchSkip(b, e) ==
    /\ pc[b] = "fetch"
    /\ CanEnter(b)
    /\ ev[b] = 0
    /\ e = sp[b] + 1
    /\ e \in Events
    /\ WOf[e] /= bw[b]
    /\ sp' = [sp EXCEPT ![b] = e]
    /\ IF e >= MaxEvent
          THEN /\ pc' = [pc EXCEPT ![b] = "idle"]
               /\ lock' = IF Bug = "no-lock" \/ lock /= b THEN lock ELSE "none"
          ELSE /\ pc' = [pc EXCEPT ![b] = "fetch"]
               /\ lock' = lock
    /\ UNCHANGED <<dSeenQ, dPending, pCur, dCursor, ev, bw, delivered, repeat>>

\* Already-seen in-order event: advance stream past it.
FetchDropSeen(b, e) ==
    /\ pc[b] = "fetch"
    /\ CanEnter(b)
    /\ ev[b] = 0
    /\ e = sp[b] + 1
    /\ e \in Events
    /\ WOf[e] = bw[b]
    /\ InSeen(e)
    /\ sp' = [sp EXCEPT ![b] = e]
    /\ IF e >= MaxEvent
          THEN /\ pc' = [pc EXCEPT ![b] = "idle"]
               /\ lock' = IF Bug = "no-lock" \/ lock /= b THEN lock ELSE "none"
          ELSE /\ pc' = [pc EXCEPT ![b] = "fetch"]
               /\ lock' = lock
    /\ UNCHANGED <<dSeenQ, dPending, pCur, dCursor, ev, bw, delivered, repeat>>

\* End of stream.
FetchEnd(b) ==
    /\ pc[b] = "fetch"
    /\ CanEnter(b)
    /\ ev[b] = 0
    /\ sp[b] >= MaxEvent
    /\ pc' = [pc EXCEPT ![b] = "idle"]
    /\ lock' = IF Bug = "no-lock" \/ lock /= b THEN lock ELSE "none"
    /\ UNCHANGED <<dSeenQ, dPending, pCur, dCursor, ev, bw, delivered, repeat, sp>>

\* Store: persist seen+pending under lock (before cursor write).
Store(b) ==
    /\ pc[b] = "fetched"
    /\ CanEnter(b)
    /\ ev[b] /= 0
    /\ dSeenQ' = AppendBounded(dSeenQ, ev[b])
    /\ dPending' = dPending \cup {ev[b]}
    /\ pCur' = [pCur EXCEPT ![ev[b]] = ev[b]]
    /\ pc' = [pc EXCEPT ![b] = "stored"]
    /\ UNCHANGED <<dCursor, ev, bw, delivered, repeat, lock, sp>>

\* CursorWrite: durable cursor advances in same lock hold. Crash allowed between Store and this.
CursorWrite(b) ==
    /\ ev[b] /= 0
    /\ CanEnter(b)
    /\ IF Bug = "ack-before-store"
          THEN pc[b] = "fetched"
          ELSE pc[b] = "stored"
    /\ dCursor' = [dCursor EXCEPT ![bw[b]] = IF ev[b] > @ THEN ev[b] ELSE @]
    /\ pc' = [pc EXCEPT ![b] = "cursorWritten"]
    /\ UNCHANGED <<dSeenQ, dPending, pCur, ev, bw, delivered, repeat, lock, sp>>

\* Broken path: store after cursor write.
StoreAfterCursorWrite(b) ==
    /\ Bug = "ack-before-store"
    /\ pc[b] = "cursorWritten"
    /\ CanEnter(b)
    /\ ev[b] /= 0
    /\ dSeenQ' = AppendBounded(dSeenQ, ev[b])
    /\ dPending' = dPending \cup {ev[b]}
    /\ pCur' = [pCur EXCEPT ![ev[b]] = ev[b]]
    /\ pc' = [pc EXCEPT ![b] = "stored-after-cw"]
    /\ UNCHANGED <<dCursor, ev, bw, delivered, repeat, lock, sp>>

\* Deliver to consumer. Delivering same event twice is a repeat. Drops pending (ack).
Deliver(b) ==
    /\ pc[b] \in {"stored", "cursorWritten", "stored-after-cw"}
    /\ CanEnter(b)
    /\ ev[b] /= 0
    /\ LET np == dPending \ {ev[b]}
           w == WOf[ev[b]]
           nc == IF Bug = "no-rollforward"
                 THEN dCursor
                 ELSE [dCursor EXCEPT ![w] = MaxSet({@, pCur[ev[b]]} \cup {pCur[e] : e \in {x \in np : WOf[x] = w}})]
       IN /\ repeat' = (repeat \/ ev[b] \in delivered)
          /\ delivered' = delivered \cup {ev[b]}
          /\ dPending' = np
          /\ dCursor' = nc
          /\ pc' = [pc EXCEPT ![b] = "done"]
    /\ UNCHANGED <<dSeenQ, pCur, ev, bw, lock, sp>>

\* Restart drain: deliver+ack pending item without cursor write (gate-free core behavior).
DrainPending(b, e) ==
    /\ pc[b] = "idle"
    /\ e \in dPending
    /\ CanEnter(b)
    /\ LET np == dPending \ {e}
           w == WOf[e]
           nc == IF Bug = "no-rollforward"
                 THEN dCursor
                 ELSE [dCursor EXCEPT ![w] = MaxSet({@, pCur[e]} \cup {pCur[x] : x \in {y \in np : WOf[y] = w}})]
       IN /\ lock' = IF Bug = "no-lock" THEN lock ELSE b
          /\ bw' = [bw EXCEPT ![b] = w]
          /\ repeat' = (repeat \/ e \in delivered)
          /\ delivered' = delivered \cup {e}
          /\ dPending' = np
          /\ dCursor' = nc
          /\ pc' = [pc EXCEPT ![b] = "done"]
    /\ UNCHANGED <<dSeenQ, pCur, ev, sp>>

Release(b) ==
    /\ pc[b] = "done"
    /\ pc' = [pc EXCEPT ![b] = "idle"]
    /\ ev' = [ev EXCEPT ![b] = 0]
    /\ lock' = IF Bug = "no-lock" \/ lock /= b THEN lock ELSE "none"
    /\ UNCHANGED <<dSeenQ, dPending, pCur, dCursor, bw, delivered, repeat, sp>>

\* Crash/restart: volatile state lost; durable seen/cursors survive. Delivered lost unless
\* protected by its watch's durable cursor. Seen events at/after watch cursor become pending.
Crash ==
    /\ LET delivered2 == {e \in delivered : e <= dCursor[WOf[e]]}
           np == dPending \cup {e \in Range(dSeenQ) : e >= dCursor[WOf[e]] /\ e \notin delivered2}
       IN /\ pc' = [b \in Bridges |-> "idle"]
          /\ ev' = [b \in Bridges |-> 0]
          /\ lock' = "none"
          /\ sp' = [b \in Bridges |-> 0]
          /\ delivered' = delivered2
          /\ dPending' = np
          /\ dCursor' = IF Bug = "no-rollforward" THEN dCursor ELSE RollForward(dCursor, np, pCur)
    /\ UNCHANGED <<dSeenQ, pCur, bw, repeat>>

Next ==
    \/ \E b \in Bridges, w \in Watches : Acquire(b, w)
    \/ \E b \in Bridges, e \in Events : Fetch(b, e)
    \/ \E b \in Bridges, e \in Events : FetchSkip(b, e)
    \/ \E b \in Bridges, e \in Events : FetchDropSeen(b, e)
    \/ \E b \in Bridges : FetchEnd(b)
    \/ \E b \in Bridges : Store(b)
    \/ \E b \in Bridges : CursorWrite(b)
    \/ \E b \in Bridges : StoreAfterCursorWrite(b)
    \/ \E b \in Bridges : Deliver(b)
    \/ \E b \in Bridges, e \in Events : DrainPending(b, e)
    \/ \E b \in Bridges : Release(b)
    \/ Crash

Spec == Init /\ [][Next]_vars

TypeOK ==
    /\ dSeenQ \in Seq(Events)
    /\ Len(dSeenQ) <= MaxSeen
    /\ dPending \subseteq Events
    /\ pCur \in [Events -> 0..MaxEvent]
    /\ dCursor \in [Watches -> 0..MaxEvent]
    /\ pc \in [Bridges -> {"idle","fetch","fetched","stored","cursorWritten","stored-after-cw","done"}]
    /\ ev \in [Bridges -> Events \cup {0}]
    /\ bw \in [Bridges -> Watches]
    /\ delivered \subseteq Events
    /\ repeat \in BOOLEAN
    /\ lock \in Bridges \cup {"none"}
    /\ sp \in [Bridges -> 0..MaxEvent]

\* No event is delivered to the consumer twice.
NoRepeat == repeat = FALSE

\* Every event covered by its watch's durable cursor was delivered or is durably pending.
NoLoss == \A e \in Events : e <= dCursor[WOf[e]] => e \in delivered \/ e \in dPending

\* Witness (should be reachable): A event stored, crashed before CursorWrite, delivered
\* from pending, then evicted by B traffic while A cursor still 0; A reconnect refetches.
WitnessTwoWatchEviction ==
    ~(\E e \in W1Events :
        /\ e \in delivered
        /\ e \notin Range(dSeenQ)
        /\ dCursor[W1Watch] < e
        /\ e \notin dPending)

====
