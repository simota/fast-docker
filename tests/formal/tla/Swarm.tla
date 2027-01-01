------------------------------- MODULE Swarm -------------------------------
(* Election and replication of the swarm managers, src/swarm.rs.             *)
(* One step is one critical section of the code; a request, its handling and *)
(* its answer are separate steps, so any other step may come between them.   *)
(*                                                                           *)
(*   term, voted, ldr   raft.json: Term, VotedFor, Leader = this node        *)
(*   own                the file rev         (own_rev)                       *)
(*   srev               state.json _rev      (the replica applied last)      *)
(*   store              the objects, as the set of writes they contain       *)
(*   acks               the _rev of every manager in the nodes objects       *)
(*   lock               the file lock of the store is held by a writer       *)
(*                                                                           *)
(* Bugs selects the behaviour before the fix of each named defect.           *)
EXTENDS Naturals, FiniteSets, TLC
CONSTANTS Node, None, MaxTerm, MaxWrites, Bugs
VARIABLES term, voted, ldr, own, srev, store, acks, lock,
          cand, reqs, grants, hand, elect, step, reply, pend, committed, led, nw

vars == <<term, voted, ldr, own, srev, store, acks, lock, cand, reqs, grants,
          hand, elect, step, reply, pend, committed, led, nw>>
raftv == <<term, voted, ldr>>
storev == <<own, srev, store, acks>>

Zero == <<0, 0>>
Geq(a, b) == a[1] > b[1] \/ (a[1] = b[1] /\ a[2] >= b[2])
Max(a, b) == IF Geq(a, b) THEN a ELSE b
Applied(n) == Max(own[n], srev[n])
Quorum(Q) == 2 * Cardinality(Q) > Cardinality(Node)
First == CHOOSE n \in Node : TRUE

Init ==
  /\ term = [n \in Node |-> 1]
  /\ voted = [n \in Node |-> IF n = First THEN n ELSE None]
  /\ ldr = [n \in Node |-> n = First]
  /\ own = [n \in Node |-> IF n = First THEN <<1, 1>> ELSE Zero]
  /\ srev = [n \in Node |-> IF n = First THEN Zero ELSE <<1, 1>>]
  /\ store = [n \in Node |-> {}]
  /\ acks = [n \in Node |-> [m \in Node |-> <<1, 1>>]]
  /\ lock = [n \in Node |-> FALSE]
  /\ cand = [n \in Node |-> FALSE]
  /\ reqs = {}
  /\ grants = {}
  /\ hand = [v \in Node |-> [c \in Node |-> None]]
  /\ elect = [n \in Node |-> FALSE]
  /\ step = [n \in Node |-> FALSE]
  /\ reply = [n \in Node |-> None]
  /\ pend = {}
  /\ committed = {}
  /\ led = {<<1, First>>}
  /\ nw = 0

(* campaign: candidacy, then the vote requests *)
Campaign(n) ==
  /\ ~ldr[n] /\ ~cand[n] /\ reply[n] = None /\ term[n] < MaxTerm
  /\ term' = [term EXCEPT ![n] = @ + 1]
  /\ voted' = [voted EXCEPT ![n] = n]
  /\ cand' = [cand EXCEPT ![n] = TRUE]
  /\ reqs' = reqs \cup {[c |-> n, t |-> term[n] + 1, rev |-> Applied(n)]}
  /\ grants' = grants \cup {<<n, n, term[n] + 1>>}
  /\ UNCHANGED <<ldr, storev, lock, hand, elect, step, reply, pend, committed, led, nw>>

GiveUp(n) ==
  /\ cand[n] /\ ~elect[n]
  /\ cand' = [cand EXCEPT ![n] = FALSE]
  /\ UNCHANGED <<raftv, storev, lock, reqs, grants, hand, elect, step, reply, pend, committed, led, nw>>

(* step_down, first part: raft.json *)
Lower(n, t) ==
  /\ term' = [term EXCEPT ![n] = t]
  /\ voted' = [voted EXCEPT ![n] = None]
  /\ ldr' = [ldr EXCEPT ![n] = FALSE]
  /\ step' = [step EXCEPT ![n] = @ \/ ldr[n]]

(* step_down, second part: _rev under the lock of the store *)
SaveRev(n) ==
  /\ step[n] /\ ~lock[n]
  /\ srev' = [srev EXCEPT ![n] = Max(@, own[n])]
  /\ step' = [step EXCEPT ![n] = FALSE]
  /\ UNCHANGED <<raftv, own, store, acks, lock, cand, reqs, grants, hand, elect, reply, pend, committed, led, nw>>

(* handle_vote: lower the term; read the revision; grant *)
VoteBegin(v, r) ==
  /\ v # r.c /\ hand[v][r.c] = None /\ r.t >= term[v]
  /\ <<v, r.c, r.t>> \notin grants
  /\ hand' = [hand EXCEPT ![v][r.c] =
        [r |-> r, read |-> "VoteStaleRev" \in Bugs, at |-> srev[v]]]
  /\ IF r.t > term[v] THEN Lower(v, r.t) ELSE UNCHANGED <<raftv, step>>
  /\ UNCHANGED <<storev, lock, cand, reqs, grants, elect, reply, pend, committed, led, nw>>

VoteRead(v, c) ==
  /\ hand[v][c] # None /\ ~hand[v][c].read
  /\ hand' = [hand EXCEPT ![v][c].read = TRUE, ![v][c].at = Applied(v)]
  /\ UNCHANGED <<raftv, storev, lock, cand, reqs, grants, elect, step, reply, pend, committed, led, nw>>

VoteEnd(v, c) ==
  LET h == hand[v][c] IN
  /\ h # None /\ h.read
  /\ hand' = [hand EXCEPT ![v][c] = None]
  /\ IF term[v] = h.r.t /\ voted[v] \in {None, c} /\ Geq(h.r.rev, h.at)
       THEN /\ voted' = [voted EXCEPT ![v] = c]
            /\ grants' = grants \cup {<<v, c, h.r.t>>}
       ELSE UNCHANGED <<voted, grants>>
  /\ UNCHANGED <<term, ldr, storev, lock, cand, reqs, elect, step, reply, pend, committed, led, nw>>

Lead(n, t) ==
  /\ ldr' = [ldr EXCEPT ![n] = TRUE]
  /\ own' = [own EXCEPT ![n] = <<t, Applied(n)[2] + 1>>]
  /\ led' = led \cup {<<t, n>>}
  /\ cand' = [cand EXCEPT ![n] = FALSE]

Won(n) == cand[n] /\ Quorum({v \in Node : <<v, n, term[n]>> \in grants}) /\ voted[n] = n

Elected(n) ==
  /\ "LeadWithoutTermCheck" \notin Bugs /\ Won(n) /\ ~lock[n]
  /\ Lead(n, term[n])
  /\ UNCHANGED <<term, voted, srev, store, acks, lock, reqs, grants, hand, elect, step, reply, pend, committed, nw>>

ElectedCheck(n) ==
  /\ "LeadWithoutTermCheck" \in Bugs /\ Won(n) /\ ~elect[n]
  /\ elect' = [elect EXCEPT ![n] = TRUE]
  /\ UNCHANGED <<raftv, storev, lock, cand, reqs, grants, hand, step, reply, pend, committed, led, nw>>

ElectedLate(n) ==
  /\ elect[n] /\ ~lock[n]
  /\ Lead(n, term[n])
  /\ elect' = [elect EXCEPT ![n] = FALSE]
  /\ UNCHANGED <<term, voted, srev, store, acks, lock, reqs, grants, hand, step, reply, pend, committed, nw>>

(* a writer: the check of the leader under the lock, then the write and its rev *)
WriteBegin(n) ==
  /\ ldr[n] /\ ~lock[n] /\ nw < MaxWrites
  /\ lock' = [lock EXCEPT ![n] = TRUE]
  /\ UNCHANGED <<raftv, storev, cand, reqs, grants, hand, elect, step, reply, pend, committed, led, nw>>

WriteEnd(n) ==
  LET rev == <<IF "WriteInNewTerm" \in Bugs THEN term[n] ELSE own[n][1], own[n][2] + 1>> IN
  /\ lock[n] /\ nw < MaxWrites
  /\ lock' = [lock EXCEPT ![n] = FALSE]
  /\ nw' = nw + 1
  /\ store' = [store EXCEPT ![n] = @ \cup {nw + 1}]
  /\ own' = [own EXCEPT ![n] = rev]
  /\ pend' = pend \cup {[n |-> n, rev |-> rev, w |-> nw + 1]}
  /\ UNCHANGED <<raftv, srev, acks, cand, reqs, grants, hand, elect, step, reply, committed, led>>

(* commit: the acknowledgements, then the check that this node still leads *)
Commit(p) ==
  /\ \/ "CommitWithoutQuorum" \in Bugs
     \/ Quorum({m \in Node : m = p.n \/ Geq(acks[p.n][m], p.rev)})
  /\ \/ "CommitAfterLoss" \in Bugs
     \/ ldr[p.n] /\ term[p.n] = p.rev[1]
  /\ pend' = pend \ {p}
  /\ committed' = committed \cup {[w |-> p.w, t |-> p.rev[1]]}
  /\ UNCHANGED <<raftv, storev, lock, cand, reqs, grants, hand, elect, step, reply, led, nw>>

(* sync_node at the leader l for the manager f, answering what agent_sync sent *)
Sync(f, l) ==
  /\ f # l /\ ldr[l] /\ ~lock[l] /\ term[f] <= term[l]
  /\ ~ldr[f] /\ ~cand[f] /\ reply[f] = None
  /\ reply' = [reply EXCEPT ![f] = [t |-> term[l], rev |-> own[l], store |-> store[l],
        acks |-> [acks[l] EXCEPT ![f] = srev[f]], same |-> srev[f] = own[l]]]
  /\ acks' = [acks EXCEPT ![l][f] = srev[f]]
  /\ UNCHANGED <<raftv, own, srev, store, lock, cand, reqs, grants, hand, elect, step, pend, committed, led, nw>>

(* sync_node learns a newer term from the manager f *)
SyncLower(f, l) ==
  /\ f # l /\ ldr[l] /\ term[f] > term[l]
  /\ Lower(l, term[f])
  /\ UNCHANGED <<storev, lock, cand, reqs, grants, hand, elect, reply, pend, committed, led, nw>>

Receive(f) ==
  LET m == reply[f] IN
  /\ m # None /\ ~lock[f] /\ ~step[f]
  /\ reply' = [reply EXCEPT ![f] = None]
  /\ IF m.t < term[f] /\ "StaleReplica" \notin Bugs
       THEN UNCHANGED <<raftv, storev>>
       ELSE /\ term' = [term EXCEPT ![f] = IF m.t > @ THEN m.t ELSE @]
            /\ voted' = [voted EXCEPT ![f] = IF m.t > term[f] THEN None ELSE @]
            /\ UNCHANGED <<ldr, own>>
            /\ IF m.same
                 THEN UNCHANGED <<srev, store, acks>>
                 ELSE /\ srev' = [srev EXCEPT ![f] = m.rev]
                      /\ store' = [store EXCEPT ![f] = m.store]
                      /\ acks' = [acks EXCEPT ![f] = m.acks]
  /\ UNCHANGED <<lock, cand, reqs, grants, hand, elect, step, pend, committed, led, nw>>

(* check_quorum: step_down without a new term *)
Resign(n) ==
  /\ ldr[n]
  /\ ldr' = [ldr EXCEPT ![n] = FALSE]
  /\ step' = [step EXCEPT ![n] = TRUE]
  /\ UNCHANGED <<term, voted, storev, lock, cand, reqs, grants, hand, elect, reply, pend, committed, led, nw>>

Next ==
  \/ \E n \in Node : Campaign(n) \/ GiveUp(n) \/ SaveRev(n) \/ Elected(n) \/ ElectedCheck(n)
        \/ ElectedLate(n) \/ WriteBegin(n) \/ WriteEnd(n) \/ Receive(n) \/ Resign(n)
  \/ \E v \in Node, r \in reqs : VoteBegin(v, r)
  \/ \E v, c \in Node : VoteRead(v, c) \/ VoteEnd(v, c) \/ Sync(v, c) \/ SyncLower(v, c)
  \/ \E p \in pend : Commit(p)

Spec == Init /\ [][Next]_vars

OneLeaderPerTerm == \A a, b \in led : a[1] = b[1] => a[2] = b[2]
CommittedSurvives == \A n \in Node, c \in committed : ldr[n] /\ term[n] > c.t => c.w \in store[n]
(* what sync_node relies on when it sends no replica for an equal revision *)
RevNamesState == \A n, m \in Node :
  (~lock[n] /\ ~lock[m] /\ Applied(n) = Applied(m)) => store[n] = store[m]

(* states the checks must reach for their result to mean anything *)
NeverCommitsInTwoTerms == ~\E a, b \in committed : a.t # b.t
Symmetry == Permutations(Node \ {First})
=============================================================================
