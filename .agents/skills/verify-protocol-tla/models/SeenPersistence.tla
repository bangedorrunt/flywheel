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
\* Bug \in {"none","ack-before-store","no-lock","no-cursor-check","no-rollforward","newest-wins"}.
\* "none"             = Store then CursorWrite; CAS roll-forward on Restart/AckPending.
\* "ack-before-store" = CursorWrite may happen before Store (cursor advances before durable store).
\* "no-lock"          = bridges may enter critical section concurrently.
\* "no-cursor-check"  = reconnect/scan ignores durable cursor (starts at 0).
\* "no-rollforward"   = gate-free: no cursor roll-forward (bug).
\* "newest-wins"      = broken roll-forward: set cursor to item.cursor ignoring prevCursor.

VARIABLES dSeenQ, dPending, crashPending, pCur, pPrev, dCursor, pc, ev, bw, delivered, repeat, hostAckWindow, cursorRegressed, lock, sp

vars == <<dSeenQ, dPending, crashPending, pCur, pPrev, dCursor, pc, ev, bw, delivered, repeat, hostAckWindow, cursorRegressed, lock, sp>>

Range(seq) == {seq[i] : i \in DOMAIN seq}
InSeen(e) == e \in Range(dSeenQ)
MaxEvent == CHOOSE m \in Events : \A e \in Events : e <= m
WOf == [e \in Events |-> IF e \in W1Events THEN W1Watch ELSE W2Watch]
MaxSet(S) == IF S = {} THEN 0 ELSE CHOOSE m \in S : \A x \in S : x <= m
CASStep(cur, e) == IF cur >= pPrev[e] /\ cur < pCur[e] THEN pCur[e] ELSE cur
\* Apply compare-and-set roll-forward in ascending event order (deterministic).
RECURSIVE CASRollForwardWatch(_, _)
CASRollForwardWatch(curW, pendW) ==
    LET es == {e \in pendW : TRUE}
    IN IF es = {} THEN curW
       ELSE LET e1 == CHOOSE e \in es : \A x \in es : e <= x
                rest == es \ {e1}
            IN CASRollForwardWatch(CASStep(curW, e1), rest)
RollForward(cur, pend) ==
    [w \in Watches |->
        IF Bug = "no-rollforward" THEN cur[w]
        ELSE IF Bug = "newest-wins" THEN MaxSet({cur[w]} \cup {pCur[e] : e \in {x \in pend : WOf[x] = w}})
        ELSE CASRollForwardWatch(cur[w], {e \in pend : WOf[e] = w})]

Init ==
    /\ dSeenQ = << >>
    /\ dPending = {}
    /\ crashPending = {}
    /\ pCur = [e \in Events |-> 0]
    /\ pPrev = [e \in Events |-> 0]
    /\ dCursor = [w \in Watches |-> 0]
    /\ pc = [b \in Bridges |-> "idle"]
    /\ ev = [b \in Bridges |-> 0]
    /\ bw = [b \in Bridges |-> CHOOSE w \in Watches : TRUE]
    /\ delivered = {}
    /\ repeat = FALSE
    /\ hostAckWindow = 0
    /\ cursorRegressed = FALSE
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
    /\ UNCHANGED <<dSeenQ, dPending, pCur, pPrev, dCursor, ev, delivered, repeat, hostAckWindow, cursorRegressed, crashPending>>

\* Fetch next in-order event for bridge's watch, not durably seen or pending.
Fetch(b, e) ==
    /\ pc[b] = "fetch"
    /\ CanEnter(b)
    /\ ev[b] = 0
    /\ e = sp[b] + 1
    /\ e \in Events
    /\ WOf[e] = bw[b]
    /\ ~InSeen(e)
    /\ e \notin dPending
    /\ ev' = [ev EXCEPT ![b] = e]
    /\ sp' = [sp EXCEPT ![b] = e]
    /\ pc' = [pc EXCEPT ![b] = "fetched"]
    /\ UNCHANGED <<dSeenQ, dPending, pCur, pPrev, dCursor, bw, delivered, repeat, hostAckWindow, lock, cursorRegressed, crashPending>>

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
    /\ UNCHANGED <<dSeenQ, dPending, pCur, dCursor, ev, bw, delivered, repeat, cursorRegressed, pPrev, hostAckWindow, crashPending>>

\* Already-seen or already-pending in-order event: advance stream past it.
FetchDropSeen(b, e) ==
    /\ pc[b] = "fetch"
    /\ CanEnter(b)
    /\ ev[b] = 0
    /\ e = sp[b] + 1
    /\ e \in Events
    /\ WOf[e] = bw[b]
    /\ InSeen(e) \/ e \in dPending
    /\ sp' = [sp EXCEPT ![b] = e]
    /\ IF e >= MaxEvent
          THEN /\ pc' = [pc EXCEPT ![b] = "idle"]
               /\ lock' = IF Bug = "no-lock" \/ lock /= b THEN lock ELSE "none"
          ELSE /\ pc' = [pc EXCEPT ![b] = "fetch"]
               /\ lock' = lock
    /\ UNCHANGED <<dSeenQ, dPending, pCur, dCursor, ev, bw, delivered, repeat, cursorRegressed, pPrev, hostAckWindow, crashPending>>

\* End of stream.
FetchEnd(b) ==
    /\ pc[b] = "fetch"
    /\ CanEnter(b)
    /\ ev[b] = 0
    /\ sp[b] >= MaxEvent
    /\ pc' = [pc EXCEPT ![b] = "idle"]
    /\ lock' = IF Bug = "no-lock" \/ lock /= b THEN lock ELSE "none"
    /\ UNCHANGED <<dSeenQ, dPending, pCur, dCursor, ev, bw, delivered, repeat, sp, cursorRegressed, pPrev, hostAckWindow, crashPending>>

\* Store: persist seen+pending under lock (before cursor write).
Store(b) ==
    /\ pc[b] = "fetched"
    /\ CanEnter(b)
    /\ ev[b] /= 0
    /\ dSeenQ' = AppendBounded(dSeenQ, ev[b])
    /\ dPending' = dPending \cup {ev[b]}
    /\ pCur' = [pCur EXCEPT ![ev[b]] = ev[b]]
    /\ pPrev' = [pPrev EXCEPT ![ev[b]] = dCursor[bw[b]]]
    /\ pc' = [pc EXCEPT ![b] = "stored"]
    /\ UNCHANGED <<dCursor, ev, bw, delivered, repeat, hostAckWindow, lock, sp, cursorRegressed, crashPending>>

\* CursorWrite: durable cursor advances in same lock hold. Crash allowed between Store and this.
CursorWrite(b) ==
    /\ ev[b] /= 0
    /\ CanEnter(b)
    /\ IF Bug = "ack-before-store"
          THEN pc[b] = "fetched"
          ELSE pc[b] = "stored"
    /\ dCursor' = [dCursor EXCEPT ![bw[b]] = IF ev[b] > @ THEN ev[b] ELSE @]
    /\ pc' = [pc EXCEPT ![b] = "cursorWritten"]
    /\ UNCHANGED <<dSeenQ, dPending, pCur, pPrev, ev, bw, delivered, repeat, hostAckWindow, lock, sp, cursorRegressed, crashPending>>

\* Broken path: store after cursor write.
StoreAfterCursorWrite(b) ==
    /\ Bug = "ack-before-store"
    /\ pc[b] = "cursorWritten"
    /\ CanEnter(b)
    /\ ev[b] /= 0
    /\ dSeenQ' = AppendBounded(dSeenQ, ev[b])
    /\ dPending' = dPending \cup {ev[b]}
    /\ pCur' = [pCur EXCEPT ![ev[b]] = ev[b]]
    /\ pPrev' = [pPrev EXCEPT ![ev[b]] = dCursor[bw[b]]]
    /\ pc' = [pc EXCEPT ![b] = "stored-after-cw"]
    /\ UNCHANGED <<dCursor, ev, bw, delivered, repeat, hostAckWindow, lock, sp, cursorRegressed, crashPending>>

\* Deliver to consumer. Redelivery of durable-pending item is HostAckWindow, not repeat.
Deliver(b) ==
    /\ pc[b] \in {"stored", "cursorWritten", "stored-after-cw"}
    /\ ev[b] /= 0
    /\ LET e == ev[b]
           isRedelivery == e \in delivered
           isHostAckWindow == isRedelivery /\ e \in crashPending
       IN /\ repeat' = (repeat \/ (isRedelivery /\ ~isHostAckWindow))
          /\ hostAckWindow' = hostAckWindow + (IF isHostAckWindow THEN 1 ELSE 0)
          /\ delivered' = delivered \cup {e}
          /\ pc' = [pc EXCEPT ![b] = "delivered"]
    /\ UNCHANGED <<dSeenQ, dPending, pCur, pPrev, dCursor, ev, bw, lock, sp, cursorRegressed, crashPending>>

\* AckPending: remove from durable pending and apply CAS roll-forward.
AckPending(b) ==
    /\ pc[b] = "delivered"
    /\ CanEnter(b)
    /\ ev[b] /= 0
    /\ LET e == ev[b]
           np == dPending \ {e}
           w == WOf[e]
           nc == IF Bug = "no-rollforward" THEN dCursor
                 ELSE IF Bug = "newest-wins" THEN [dCursor EXCEPT ![w] = pCur[e]]
                 ELSE LET cur1 == CASStep(dCursor[w], e)
                      IN [dCursor EXCEPT ![w] = CASRollForwardWatch(cur1, {x \in np : WOf[x] = w})]
       IN /\ lock' = IF Bug = "no-lock" THEN lock ELSE b
          /\ dPending' = np
          /\ crashPending' = crashPending \ {e}
          /\ dCursor' = nc
          /\ cursorRegressed' = (cursorRegressed \/ \E w2 \in Watches : nc[w2] < dCursor[w2])
          /\ pc' = [pc EXCEPT ![b] = "done"]
    /\ UNCHANGED <<dSeenQ, pCur, pPrev, ev, bw, delivered, repeat, hostAckWindow, sp>>

\* Drain deliver: deliver durable-pending item (restart drain / gate-free path).
\* Only redeliver crash-window items (HostAckWindow); non-window redelivery is a repeat.
DrainDeliver(b, e) ==
    /\ pc[b] = "idle"
    /\ e \in dPending
    /\ CanEnter(b)
    /\ \A x \in Bridges : ev[x] /= e
    /\ ~(e \in delivered) \/ e \in crashPending
    /\ LET isRedelivery == e \in delivered
           isHostAckWindow == isRedelivery /\ e \in crashPending
       IN /\ lock' = IF Bug = "no-lock" THEN lock ELSE b
          /\ bw' = [bw EXCEPT ![b] = WOf[e]]
          /\ ev' = [ev EXCEPT ![b] = e]
          /\ repeat' = (repeat \/ (isRedelivery /\ ~isHostAckWindow))
          /\ hostAckWindow' = hostAckWindow + (IF isHostAckWindow THEN 1 ELSE 0)
          /\ delivered' = delivered \cup {e}
          /\ pc' = [pc EXCEPT ![b] = "delivered"]
    /\ UNCHANGED <<dSeenQ, dPending, pCur, pPrev, dCursor, sp, cursorRegressed, crashPending>>

ReleaseLock(b) ==
    /\ pc[b] \in {"stored", "cursorWritten", "stored-after-cw"}
    /\ lock = b
    /\ lock' = "none"
    /\ UNCHANGED <<dSeenQ, dPending, crashPending, pCur, pPrev, dCursor, pc, ev, bw, delivered, repeat, hostAckWindow, sp, cursorRegressed>>

Release(b) ==
    /\ pc[b] = "done"
    /\ pc' = [pc EXCEPT ![b] = "idle"]
    /\ ev' = [ev EXCEPT ![b] = 0]
    /\ lock' = IF Bug = "no-lock" \/ lock /= b THEN lock ELSE "none"
    /\ UNCHANGED <<dSeenQ, dPending, pCur, pPrev, dCursor, bw, delivered, repeat, hostAckWindow, sp, cursorRegressed, crashPending>>

\* Crash/restart: volatile state lost; durable seen/cursors/pending survive.
\* Pending is exactly durable dPending (no rebuild from seen). Delivered lost unless
\* protected by its watch's durable cursor. Roll-forward from durable pending on restart.
Crash ==
    /\ LET np == dPending
           nc == RollForward(dCursor, np)
       IN /\ pc' = [b \in Bridges |-> "idle"]
          /\ ev' = [b \in Bridges |-> 0]
          /\ lock' = "none"
          /\ sp' = [b \in Bridges |-> 0]
          /\ delivered' = delivered
          /\ dPending' = np
          /\ crashPending' = np
          /\ dCursor' = nc
          /\ cursorRegressed' = (cursorRegressed \/ \E w \in Watches : nc[w] < dCursor[w])
    /\ UNCHANGED <<dSeenQ, pCur, pPrev, bw, repeat, hostAckWindow, crashPending>>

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
    \/ \E b \in Bridges : AckPending(b)
    \/ \E b \in Bridges, e \in Events : DrainDeliver(b, e)
    \/ \E b \in Bridges : ReleaseLock(b)
    \/ \E b \in Bridges : Release(b)
    \/ Crash

Spec == Init /\ [][Next]_vars

TypeOK ==
    /\ dSeenQ \in Seq(Events)
    /\ Len(dSeenQ) <= MaxSeen
    /\ dPending \subseteq Events
    /\ crashPending \subseteq Events
    /\ pCur \in [Events -> 0..MaxEvent]
    /\ pPrev \in [Events -> 0..MaxEvent]
    /\ dCursor \in [Watches -> 0..MaxEvent]
    /\ pc \in [Bridges -> {"idle","fetch","fetched","stored","cursorWritten","stored-after-cw","delivered","done"}]
    /\ ev \in [Bridges -> Events \cup {0}]
    /\ bw \in [Bridges -> Watches]
    /\ delivered \subseteq Events
    /\ repeat \in BOOLEAN
    /\ hostAckWindow \in Nat
    /\ cursorRegressed \in BOOLEAN
    /\ lock \in Bridges \cup {"none"}
    /\ sp \in [Bridges -> 0..MaxEvent]

\* No event delivered twice, except HostAckWindow redelivery (item still in durable pending at crash).
NoRepeat == repeat = FALSE

\* Every event covered by its watch's durable cursor was delivered or is durably pending.
NoLoss == \A e \in Events : e <= dCursor[WOf[e]] => e \in delivered \/ e \in dPending

\* Watch cursor never moves backwards.
CursorMonotonic == cursorRegressed = FALSE

\* Witness (should be reachable): A event stored, crashed before CursorWrite, delivered
\* from pending, then evicted by B traffic while A cursor still 0; A reconnect refetches.
WitnessTwoWatchEviction ==
    ~(\E e \in W1Events :
        /\ e \in delivered
        /\ e \notin Range(dSeenQ)
        /\ dCursor[W1Watch] < e
        /\ e \notin dPending)

====
