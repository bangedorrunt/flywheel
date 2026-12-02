---- MODULE SeenPersistence ----
\* MCP Events seen-persistence on one seat (bd-events-plugins-uniform-05zl7).
\* Core correspondence (../mcp-events packages/core/src/state/store.ts, state/types.ts, docs/state-layout.md):
\* model dNextSeq/pSeq = pending.json nextSeq + in-memory nextSeq (computeNextSeq max+1; missing legacy seq treated as 0)
\* model dCursorCur/dCursorSeq = cursors.json per-watch {cursor, seq} (missing seq treated as -1 in core, 0 in model; first seq advances in both)
\* model dClaim = per-bridge claims (core pending.json inflight list; max 1 item each so two bridges can hold claims at once)
\* Rust/TS correspondence (../mcp-events packages/core/src/state/store.ts, docs/state-layout.md):
\*   store-before-ack         storeBeforeAck: write pending,seen, then cursor under lock (Store/CursorWrite)
\*   seq roll-forward         rollForwardPendingCursors: item.seq > cursors[w].seq => set {cursor,seq}; never compare opaque cursors
\*   ack roll-forward         acknowledgePending: seq roll-forward before dropping acked items; write cursor then pending
\*   reload/init roll-forward initialize/reloadCheckpointsLocked: roll-forward over pending
\*   seen bounded FIFO        seen.json bounded FIFO; evict oldest when over max
\*   claim before delivery    claimPending({owner,max,ceilingMs,watchKey}) under lock; pending.inflight list; skip claimed; stale release
\*   seat-shared lock         lock+seen prevent redelivery across bridges on one seat
\*   shared seen, per-watch   seen shared across watches; cursors per watch {cursor,seq}
\* Boundary: small ordered event ids, crash/restart. Transport, fsync errors, cursor encoding
\* abstracted; seen FIFO bounded by MaxSeen. Server streams in order per watch from durable
\* cursor (reconnect at cursor). Bridges never skip events in watch stream; protocol gaps out
\* of scope. Crash allowed between Store(seen+pending,seq assigned) and CursorWrite(cursor) in
\* same lock hold. Pending items carry seq and cursor. Bug=none uses seq roll-forward.
EXTENDS Naturals, FiniteSets, Sequences, TLC

CONSTANTS Bridges, Events, Watches, W1Events, W2Events, W1Watch, W2Watch, MaxSeen, Bug
\* Bug \in {"none","ack-before-store","no-lock","no-cursor-check","no-rollforward","newest-wins",
\*          "cas-equality","no-claim","claim-overwrite"}.
\* "none"             = seq roll-forward: cursors[w]:={item.cursor,item.seq} only if item.seq>cursors[w].seq
\* "ack-before-store" = CursorWrite may happen before Store.
\* "no-lock"          = bridges may enter critical section concurrently.
\* "no-cursor-check"  = reconnect ignores durable cursor.
\* "no-rollforward"   = no cursor roll-forward (bug).
\* "newest-wins"      = broken: set cursor to item.cursor ignoring seq/prev (regression).
\* "cas-equality"     = broken: strict prevCursor equality CAS (store.ts old behavior) - hole on out-of-order ack.
\* "no-claim"         = broken: no claim before delivery; bridges can double-deliver pending item.
\* "claim-overwrite"  = broken: a new claim replaces the whole claim list (core bug just fixed);
\*                      wiped bridge redelivers outside any host-ack window.

VARIABLES dSeenQ, dPending, crashPending, pSeq, pCur, pPrev, dCursorCur, dCursorSeq, dNextSeq,
          pc, ev, bw, delivered, repeat, hostAckWindow, cursorRegressed, lock, sp,
          dClaim

vars == <<dSeenQ, dPending, crashPending, pSeq, pCur, pPrev, dCursorCur, dCursorSeq, dNextSeq,
          pc, ev, bw, delivered, repeat, hostAckWindow, cursorRegressed, lock, sp,
          dClaim>>

Range(seq) == {seq[i] : i \in DOMAIN seq}
InSeen(e) == e \in Range(dSeenQ)
MaxEvent == CHOOSE m \in Events : \A e \in Events : e <= m
MaxSeq == 2 * Cardinality(Events) + 2
WOf == [e \in Events |-> IF e \in W1Events THEN W1Watch ELSE W2Watch]
\* W1Events and W2Events must stay disjoint: core keys seen/pending by (watch, event) (bd-k6cfk item 1), so a bare model event must belong to exactly one watch.
MaxSet(S) == IF S = {} THEN 0 ELSE CHOOSE m \in S : \A x \in S : x <= m

SeqStep(w, curCur, curSeq, e) ==
    IF pSeq[e] > curSeq
    THEN [cursor |-> pCur[e], seq |-> pSeq[e]]
    ELSE [cursor |-> curCur, seq |-> curSeq]

CASEqStep(w, curCur, e) ==
    IF curCur = pPrev[e] THEN pCur[e] ELSE curCur

RECURSIVE RollForwardWatchSeq(_, _, _)
RollForwardWatchSeq(curCur, curSeq, pendW) ==
    LET es == {e \in pendW : TRUE}
    IN IF es = {} THEN [cursor |-> curCur, seq |-> curSeq]
       ELSE LET e1 == CHOOSE e \in es : \A x \in es : pSeq[e] <= pSeq[x]
                rest == es \ {e1}
                step == SeqStep(WOf[e1], curCur, curSeq, e1)
            IN RollForwardWatchSeq(step.cursor, step.seq, rest)

RECURSIVE RollForwardWatchCAS(_, _)
RollForwardWatchCAS(curCur, pendW) ==
    LET es == {e \in pendW : TRUE}
    IN IF es = {} THEN curCur
       ELSE LET e1 == CHOOSE e \in es : \A x \in es : pSeq[e] <= pSeq[x]
                rest == es \ {e1}
            IN RollForwardWatchCAS(CASEqStep(WOf[e1], curCur, e1), rest)

RollForwardCur(w, pend) ==
    LET pendW == {e \in pend : WOf[e] = w}
    IN IF Bug = "no-rollforward" THEN dCursorCur[w]
       ELSE IF Bug = "newest-wins" THEN MaxSet({dCursorCur[w]} \cup {pCur[e] : e \in pendW})
       ELSE IF Bug = "cas-equality" THEN RollForwardWatchCAS(dCursorCur[w], pendW)
       ELSE RollForwardWatchSeq(dCursorCur[w], dCursorSeq[w], pendW).cursor

RollForwardSeq(w, pend) ==
    LET pendW == {e \in pend : WOf[e] = w}
    IN IF Bug \in {"no-rollforward","newest-wins","cas-equality"} THEN dCursorSeq[w]
       ELSE RollForwardWatchSeq(dCursorCur[w], dCursorSeq[w], pendW).seq

RollForwardAllCur(pend) == [w \in Watches |-> RollForwardCur(w, pend)]
RollForwardAllSeq(pend) == [w \in Watches |-> RollForwardSeq(w, pend)]

Init ==
    /\ dSeenQ = << >>
    /\ dPending = {}
    /\ crashPending = {}
    /\ pSeq = [e \in Events |-> 0]
    /\ pCur = [e \in Events |-> 0]
    /\ pPrev = [e \in Events |-> 0]
    /\ dCursorCur = [w \in Watches |-> 0]
    /\ dCursorSeq = [w \in Watches |-> 0]
    /\ dNextSeq = 1
    /\ pc = [b \in Bridges |-> "idle"]
    /\ ev = [b \in Bridges |-> 0]
    /\ bw = [b \in Bridges |-> CHOOSE w \in Watches : TRUE]
    /\ delivered = {}
    /\ repeat = FALSE
    /\ hostAckWindow = 0
    /\ cursorRegressed = FALSE
    /\ lock = "none"
    /\ sp = [b \in Bridges |-> 0]
    /\ dClaim = [b \in Bridges |-> {}]

CanEnter(b) == Bug = "no-lock" \/ lock = "none" \/ lock = b

AppendBounded(seq, e) ==
    LET s1 == IF \E i \in DOMAIN seq : seq[i] = e THEN seq ELSE Append(seq, e)
    IN IF Len(s1) > MaxSeen THEN SubSeq(s1, 2, Len(s1)) ELSE s1

LiveClaims == UNION {dClaim[b] : b \in Bridges}

\* Acquire lock and connect stream for a watch at its durable cursor.
Acquire(b, w) ==
    /\ pc[b] = "idle"
    /\ w \in Watches
    /\ CanEnter(b)
    /\ lock' = IF Bug = "no-lock" THEN lock ELSE b
    /\ bw' = [bw EXCEPT ![b] = w]
    /\ sp' = [sp EXCEPT ![b] = IF Bug = "no-cursor-check" THEN 0 ELSE dCursorCur[w]]
    /\ pc' = [pc EXCEPT ![b] = "fetch"]
    /\ UNCHANGED <<dSeenQ, dPending, crashPending, pSeq, pCur, pPrev, dCursorCur, dCursorSeq, dNextSeq,
                   ev, delivered, repeat, hostAckWindow, cursorRegressed, dClaim>>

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
    /\ UNCHANGED <<dSeenQ, dPending, crashPending, pSeq, pCur, pPrev, dCursorCur, dCursorSeq, dNextSeq,
                   bw, delivered, repeat, hostAckWindow, lock, cursorRegressed, dClaim>>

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
    /\ UNCHANGED <<dSeenQ, dPending, crashPending, pSeq, pCur, pPrev, dCursorCur, dCursorSeq, dNextSeq,
                   ev, bw, delivered, repeat, hostAckWindow, cursorRegressed, dClaim>>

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
    /\ UNCHANGED <<dSeenQ, dPending, crashPending, pSeq, pCur, pPrev, dCursorCur, dCursorSeq, dNextSeq,
                   ev, bw, delivered, repeat, hostAckWindow, cursorRegressed, dClaim>>

FetchEnd(b) ==
    /\ pc[b] = "fetch"
    /\ CanEnter(b)
    /\ ev[b] = 0
    /\ sp[b] >= MaxEvent
    /\ pc' = [pc EXCEPT ![b] = "idle"]
    /\ lock' = IF Bug = "no-lock" \/ lock /= b THEN lock ELSE "none"
    /\ UNCHANGED <<dSeenQ, dPending, crashPending, pSeq, pCur, pPrev, dCursorCur, dCursorSeq, dNextSeq,
                   ev, bw, delivered, repeat, sp, hostAckWindow, cursorRegressed, dClaim>>

\* Store: persist seen+pending+seq under lock (before cursor write).
\* Core: storeBeforeAck appends item {seq=curr nextSeq, cursor} then writePending+writeSeen;
\* nextSeq persisted as pending.nextSeq so seq stays monotonic across restart.
Store(b) ==
    /\ pc[b] = "fetched"
    /\ CanEnter(b)
    /\ ev[b] /= 0
    /\ dNextSeq <= MaxSeq
    /\ LET e == ev[b]
       IN /\ dSeenQ' = AppendBounded(dSeenQ, e)
          /\ dPending' = dPending \cup {e}
          /\ pSeq' = [pSeq EXCEPT ![e] = dNextSeq]
          /\ pCur' = [pCur EXCEPT ![e] = e]
          /\ pPrev' = [pPrev EXCEPT ![e] = dCursorCur[bw[b]]]
          /\ dNextSeq' = dNextSeq + 1
          /\ pc' = [pc EXCEPT ![b] = "stored"]
    /\ UNCHANGED <<dCursorCur, dCursorSeq, ev, bw, delivered, repeat, hostAckWindow, lock, sp, cursorRegressed, crashPending, dClaim>>

\* CursorWrite: durable cursor advances by seq rule in same lock hold. Crash allowed between Store and this.
\* Core: storeBeforeAck cursor write if seq > curSeq (cur?.seq ?? -1) then writeCursors.
CursorWrite(b) ==
    /\ ev[b] /= 0
    /\ CanEnter(b)
    /\ IF Bug = "ack-before-store" THEN pc[b] = "fetched" ELSE pc[b] = "stored"
    /\ LET e == ev[b]
           w == bw[b]
           nc == IF Bug = "no-rollforward" THEN [cursor |-> dCursorCur[w], seq |-> dCursorSeq[w]]
                 ELSE IF Bug = "newest-wins" THEN [cursor |-> IF e > dCursorCur[w] THEN e ELSE dCursorCur[w], seq |-> dCursorSeq[w]]
                 ELSE IF Bug = "ack-before-store" THEN [cursor |-> IF e > dCursorCur[w] THEN e ELSE dCursorCur[w], seq |-> dCursorSeq[w]]
                 ELSE IF Bug = "cas-equality" THEN [cursor |-> CASEqStep(w, dCursorCur[w], e), seq |-> dCursorSeq[w]]
                 ELSE IF pSeq[e] > dCursorSeq[w] THEN [cursor |-> pCur[e], seq |-> pSeq[e]]
                 ELSE [cursor |-> dCursorCur[w], seq |-> dCursorSeq[w]]
       IN /\ dCursorCur' = [dCursorCur EXCEPT ![w] = nc.cursor]
          /\ dCursorSeq' = [dCursorSeq EXCEPT ![w] = nc.seq]
          /\ cursorRegressed' = (cursorRegressed \/ nc.cursor < dCursorCur[w])
          /\ pc' = [pc EXCEPT ![b] = "cursorWritten"]
    /\ UNCHANGED <<dSeenQ, dPending, pSeq, pCur, pPrev, dNextSeq, ev, bw, delivered, repeat, hostAckWindow, lock, sp, crashPending, dClaim>>

StoreAfterCursorWrite(b) ==
    /\ Bug = "ack-before-store"
    /\ pc[b] = "cursorWritten"
    /\ CanEnter(b)
    /\ ev[b] /= 0
    /\ dNextSeq <= MaxSeq
    /\ LET e == ev[b]
       IN /\ dSeenQ' = AppendBounded(dSeenQ, e)
          /\ dPending' = dPending \cup {e}
          /\ pSeq' = [pSeq EXCEPT ![e] = dNextSeq]
          /\ pCur' = [pCur EXCEPT ![e] = e]
          /\ pPrev' = [pPrev EXCEPT ![e] = dCursorCur[bw[b]]]
          /\ dNextSeq' = dNextSeq + 1
          /\ pc' = [pc EXCEPT ![b] = "stored-after-cw"]
    /\ UNCHANGED <<dCursorCur, dCursorSeq, ev, bw, delivered, repeat, hostAckWindow, lock, sp, cursorRegressed, crashPending, dClaim>>

\* Deliver to consumer (no-claim bug path). Bug=none uses ClaimPending/DeliverClaimed.
Deliver(b) ==
    /\ Bug \in {"no-claim", "no-lock"}
    /\ pc[b] \in {"stored", "cursorWritten", "stored-after-cw"}
    /\ ev[b] /= 0
    /\ LET e == ev[b]
           isRedelivery == e \in delivered
           isHostAckWindow == isRedelivery /\ e \in crashPending
       IN /\ repeat' = (repeat \/ (isRedelivery /\ ~isHostAckWindow))
          /\ hostAckWindow' = hostAckWindow + (IF isHostAckWindow /\ hostAckWindow < MaxSeq THEN 1 ELSE 0)
          /\ delivered' = delivered \cup {e}
          /\ pc' = [pc EXCEPT ![b] = "delivered"]
    /\ UNCHANGED <<dSeenQ, dPending, crashPending, pSeq, pCur, pPrev, dCursorCur, dCursorSeq, dNextSeq,
                   ev, bw, lock, sp, cursorRegressed, dClaim>>

\* ClaimPending: claim one unclaimed pending item under lock (max 1, so two bridges can hold claims).
\* Core: claimPending({owner, max, ceilingMs, watchKey}) returns unclaimed items (skips items in
\* any live claim), records pending.inflight list {owner/pid/itemIds/claimedAt}. Model abstraction:
\* per-bridge claims of max 1 item (core allows max/watchKey partial claims of any size).
\* Bug=no-claim skips claim; Bug=claim-overwrite replaces the whole claim list (the bug core fixed).
ClaimPending(b) ==
    /\ Bug \notin {"no-claim", "no-lock"}
    /\ pc[b] = "idle"
    /\ CanEnter(b)
    /\ dClaim[b] = {}
    /\ LET avail == {e \in dPending : e \notin LiveClaims}
       IN /\ avail /= {}
          /\ \E e \in avail :
                /\ dClaim' = IF Bug = "claim-overwrite"
                              THEN [x \in Bridges |-> IF x = b THEN {e} ELSE {}]
                              ELSE [dClaim EXCEPT ![b] = {e}]
                /\ pc' = [pc EXCEPT ![b] = "claimed"]
    /\ UNCHANGED <<dSeenQ, dPending, crashPending, pSeq, pCur, pPrev, dCursorCur, dCursorSeq, dNextSeq,
                   ev, bw, delivered, repeat, hostAckWindow, cursorRegressed, sp, lock>>

\* Deliver a claimed pending item (outside the lock; the claim is the guard).
\* Core: adapters drain only through claimPending (opencode beginBatch moved to it).
DeliverClaimed(b, e) ==
    /\ Bug \notin {"no-claim", "no-lock"}
    /\ pc[b] = "claimed"
    /\ e \in dClaim[b]
    /\ e \in dPending
    /\ LET isRedelivery == e \in delivered
           isHostAckWindow == isRedelivery /\ e \in crashPending
       IN /\ bw' = [bw EXCEPT ![b] = WOf[e]]
          /\ ev' = [ev EXCEPT ![b] = e]
          /\ repeat' = (repeat \/ (isRedelivery /\ ~isHostAckWindow))
          /\ hostAckWindow' = hostAckWindow + (IF isHostAckWindow /\ hostAckWindow < MaxSeq THEN 1 ELSE 0)
          /\ delivered' = delivered \cup {e}
          /\ pc' = [pc EXCEPT ![b] = "delivered"]
    /\ UNCHANGED <<dSeenQ, dPending, crashPending, pSeq, pCur, pPrev, dCursorCur, dCursorSeq, dNextSeq,
                   lock, sp, cursorRegressed, dClaim>>


\* Release stale/orphan claim (owner dead/expired): items redeliver once (host-ack window).
\* Core: inflightIsStale = !pidAlive(pid) \/ claimedAt older than ceilingMs (lock stale age).
\* Ceiling expiry of a live owner is not modeled.
ReleaseClaim(b) ==
    /\ dClaim[b] /= {}
    /\ dClaim' = [dClaim EXCEPT ![b] = {}]
    /\ crashPending' = crashPending \cup dClaim[b]
    /\ UNCHANGED <<dSeenQ, dPending, pSeq, pCur, pPrev, dCursorCur, dCursorSeq, dNextSeq,
                   pc, ev, bw, delivered, repeat, hostAckWindow, cursorRegressed, lock, sp>>

\* Owner death: bridge b crashes while holding a claim (the Crash action covers whole-seat
\* restart; this covers one owner dying). Claimed items re-enter the host-ack window.
BridgeCrash(b) ==
    /\ dClaim[b] /= {}
    /\ pc' = [pc EXCEPT ![b] = "idle"]
    /\ ev' = [ev EXCEPT ![b] = 0]
    /\ sp' = [sp EXCEPT ![b] = 0]
    /\ crashPending' = crashPending \cup dClaim[b]
    /\ dClaim' = [dClaim EXCEPT ![b] = {}]
    /\ lock' = IF lock = b THEN "none" ELSE lock
    /\ UNCHANGED <<dSeenQ, dPending, pSeq, pCur, pPrev, dCursorCur, dCursorSeq, dNextSeq,
                   bw, delivered, repeat, hostAckWindow, cursorRegressed>>

\* AckPending: seq advance from acked item before dropping it; clear claim.
\* Core: acknowledgePending iterates dropped ids in store order, advances cursor if
\* item.seq > curSeq, writeCursors then writePending (crash between = host-ack window).
AckPending(b) ==
    /\ pc[b] = "delivered"
    /\ CanEnter(b)
    /\ ev[b] /= 0
    /\ LET e == ev[b]
           np == dPending \ {e}
           w == WOf[e]
           ackedCur == IF pSeq[e] > dCursorSeq[w] THEN pCur[e] ELSE dCursorCur[w]
           ackedSeq == IF pSeq[e] > dCursorSeq[w] THEN pSeq[e] ELSE dCursorSeq[w]
           ncCur == IF Bug = "no-rollforward" THEN dCursorCur[w]
                    ELSE IF Bug = "newest-wins" THEN pCur[e]
                    ELSE IF Bug = "cas-equality" THEN CASEqStep(w, dCursorCur[w], e)
                    ELSE ackedCur
           ncSeq == IF Bug \in {"no-rollforward","newest-wins","cas-equality"} THEN dCursorSeq[w]
                    ELSE ackedSeq
           ncCur2 == IF Bug = "newest-wins" THEN pCur[e] ELSE ncCur
       IN /\ lock' = IF Bug = "no-lock" THEN lock ELSE b
          /\ dPending' = np
          /\ crashPending' = crashPending \ {e}
          /\ dCursorCur' = [dCursorCur EXCEPT ![w] = ncCur2]
          /\ dCursorSeq' = [dCursorSeq EXCEPT ![w] = ncSeq]
          /\ cursorRegressed' = (cursorRegressed \/ ncCur2 < dCursorCur[w])
          /\ dClaim' = [dClaim EXCEPT ![b] = @ \ {e}]
          /\ pc' = [pc EXCEPT ![b] = "done"]
          /\ ev' = [ev EXCEPT ![b] = 0]
    /\ UNCHANGED <<dSeenQ, pSeq, pCur, pPrev, dNextSeq, bw, delivered, repeat, hostAckWindow, sp>>

\* Drain deliver (no-claim bug path / legacy): direct pending delivery without claim.
DrainDeliver(b, e) ==
    /\ Bug \in {"no-claim", "no-lock"}
    /\ pc[b] = "idle"
    /\ e \in dPending
    /\ CanEnter(b)
    /\ LET isRedelivery == e \in delivered
           isHostAckWindow == isRedelivery /\ e \in crashPending
       IN /\ lock' = IF Bug = "no-lock" THEN lock ELSE b
          /\ bw' = [bw EXCEPT ![b] = WOf[e]]
          /\ ev' = [ev EXCEPT ![b] = e]
          /\ repeat' = (repeat \/ (isRedelivery /\ ~isHostAckWindow))
          /\ hostAckWindow' = hostAckWindow + (IF isHostAckWindow /\ hostAckWindow < MaxSeq THEN 1 ELSE 0)
          /\ delivered' = delivered \cup {e}
          /\ pc' = [pc EXCEPT ![b] = "delivered"]
    /\ UNCHANGED <<dSeenQ, dPending, crashPending, pSeq, pCur, pPrev, dCursorCur, dCursorSeq, dNextSeq,
                   sp, cursorRegressed, dClaim>>

ReleaseLock(b) ==
    /\ pc[b] \in {"stored", "cursorWritten", "stored-after-cw"}
    /\ lock = b
    /\ lock' = "none"
    /\ IF Bug \in {"no-claim", "no-lock"}
          THEN UNCHANGED <<dSeenQ, dPending, crashPending, pSeq, pCur, pPrev, dCursorCur, dCursorSeq, dNextSeq,
                           pc, ev, bw, delivered, repeat, hostAckWindow, sp, cursorRegressed, dClaim>>
          ELSE /\ pc' = [pc EXCEPT ![b] = "idle"]
               /\ ev' = [ev EXCEPT ![b] = 0]
               /\ UNCHANGED <<dSeenQ, dPending, crashPending, pSeq, pCur, pPrev, dCursorCur, dCursorSeq, dNextSeq,
                               bw, delivered, repeat, hostAckWindow, sp, cursorRegressed, dClaim>>

AbandonClaim(b) ==
    /\ pc[b] = "claimed"
    /\ dClaim[b] = {}
    /\ ev[b] = 0
    /\ pc' = [pc EXCEPT ![b] = "idle"]
    /\ UNCHANGED <<dSeenQ, dPending, crashPending, pSeq, pCur, pPrev, dCursorCur, dCursorSeq, dNextSeq,
                   ev, bw, delivered, repeat, hostAckWindow, cursorRegressed, lock, sp, dClaim>>

Release(b) ==
    /\ pc[b] = "done"
    /\ pc' = [pc EXCEPT ![b] = "idle"]
    /\ ev' = [ev EXCEPT ![b] = 0]
    /\ lock' = IF Bug = "no-lock" \/ lock /= b THEN lock ELSE "none"
    /\ UNCHANGED <<dSeenQ, dPending, crashPending, pSeq, pCur, pPrev, dCursorCur, dCursorSeq, dNextSeq, bw,
                   delivered, repeat, hostAckWindow, sp, cursorRegressed, dClaim>>

\* Crash/restart: volatile state lost; durable seen/cursors/pending/seq survive.
\* Roll-forward from durable pending on restart/reload. Claim lost on crash -> host-ack window.
\* Core: initialize/reloadCheckpointsLocked re-read pending/cursors, recompute nextSeq,
\* then rollForwardPendingCursors over all pending in store order.
Crash ==
    /\ LET np == dPending
           ncCur == RollForwardAllCur(np)
           ncSeq == RollForwardAllSeq(np)
       IN /\ pc' = [b \in Bridges |-> "idle"]
          /\ ev' = [b \in Bridges |-> 0]
          /\ lock' = "none"
          /\ sp' = [b \in Bridges |-> 0]
          /\ delivered' = delivered
          /\ dPending' = np
          /\ crashPending' = np \cup LiveClaims
          /\ dCursorCur' = ncCur
          /\ dCursorSeq' = ncSeq
          /\ cursorRegressed' = (cursorRegressed \/ \E w \in Watches : ncCur[w] < dCursorCur[w])
          /\ dClaim' = [b \in Bridges |-> {}]
    /\ UNCHANGED <<dSeenQ, pSeq, pCur, pPrev, dNextSeq, bw, repeat, hostAckWindow>>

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
    \/ \E b \in Bridges : ClaimPending(b)
    \/ \E b \in Bridges, e \in Events : DeliverClaimed(b, e)
    \/ \E b \in Bridges : ReleaseClaim(b)
    \/ \E b \in Bridges : BridgeCrash(b)
    \/ \E b \in Bridges : AckPending(b)
    \/ \E b \in Bridges, e \in Events : DrainDeliver(b, e)
    \/ \E b \in Bridges : ReleaseLock(b)
    \/ \E b \in Bridges : AbandonClaim(b)
    \/ \E b \in Bridges : Release(b)
    \/ Crash

Spec == Init /\ [][Next]_vars

TypeOK ==
    /\ dSeenQ \in Seq(Events)
    /\ Len(dSeenQ) <= MaxSeen
    /\ dPending \subseteq Events
    /\ crashPending \subseteq Events
    /\ pSeq \in [Events -> 0..MaxSeq]
    /\ pCur \in [Events -> 0..MaxEvent]
    /\ pPrev \in [Events -> 0..MaxEvent]
    /\ dCursorCur \in [Watches -> 0..MaxEvent]
    /\ dCursorSeq \in [Watches -> 0..MaxSeq]
    /\ dNextSeq \in 1..MaxSeq+1
    /\ pc \in [Bridges -> {"idle","fetch","fetched","stored","cursorWritten","stored-after-cw","delivered","done","claimed"}]
    /\ ev \in [Bridges -> Events \cup {0}]
    /\ bw \in [Bridges -> Watches]
    /\ delivered \subseteq Events
    /\ repeat \in BOOLEAN
    /\ hostAckWindow \in 0..MaxSeq
    /\ cursorRegressed \in BOOLEAN
    /\ lock \in Bridges \cup {"none"}
    /\ sp \in [Bridges -> 0..MaxEvent]
    /\ dClaim \in [Bridges -> SUBSET Events]
    /\ \A b \in Bridges : Cardinality(dClaim[b]) <= 1

\* No event delivered twice, except HostAckWindow redelivery (item still in durable pending at crash).
NoRepeat == repeat = FALSE

\* Every event covered by its watch's durable cursor was delivered or is durably pending.
NoLoss == \A e \in Events : e <= dCursorCur[WOf[e]] => e \in delivered \/ e \in dPending

\* Watch cursor never moves backwards.
CursorMonotonic == cursorRegressed = FALSE

\* Witness (should be reachable): A event stored, crashed before CursorWrite, delivered
\* from pending, then evicted by B traffic while A cursor still 0; A reconnect refetches.
WitnessTwoWatchEviction ==
    ~(\E e \in W1Events :
        /\ e \in delivered
        /\ e \notin Range(dSeenQ)
        /\ dCursorCur[W1Watch] < e
        /\ e \notin dPending)

====
