#!/usr/bin/env python3
"""Inductive proof of the election and of the commit in src/swarm.rs, for any number of
managers, terms and writes. The steps are those of tests/formal/tla/Swarm.tla. A write is
named by the revision it makes; `holds(r, w)` says the store of revision r contains it.

Each obligation is "the invariants and one step imply one invariant after the step", and
is proved when its negation is unsat. `unknown` and `sat` both count as not proved.
`--break NAME` takes one condition out of a step; the proof must then not go through.

State: `at`, `as` is the revision of a manager's store and `ot`, `os` that of its file rev.
`acked(v, r)`: v told the leader of the term of r, before it knew a later term, that its
store has r. `ldof`, `won`, `cq` and `pb` are witnesses: the leader of a term, its votes,
the managers behind a commit, and managers that left a term without a write."""

import argparse
import sys
import time

from z3 import (And, BoolSort, Const, Consts, DeclareSort, ForAll, Function, If, Implies, IntSort, Ints, MultiPattern, Not, Or,
                Solver, sat, unsat)

Node, Quorum = DeclareSort("Node"), DeclareSort("Quorum")
I, B = IntSort(), BoolSort()
member = Function("member", Node, Quorum, B)
v, c, d, n = Consts("v c d n", Node)
q, p = Consts("q p", Quorum)
t, s, t1, s1, s2 = Ints("t s t1 s1 s2")
meet = Function("meet", Quorum, Quorum, Node)
QUORUMS_MEET = ForAll([q, p], And(member(meet(q, p), q), member(meet(q, p), p)))

SIG = {
    "term": (Node, I), "ldr": (Node, B), "cand": (Node, B), "lock": (Node, B),
    "at": (Node, I), "as": (Node, I), "ot": (Node, I), "os": (Node, I),
    "vote": (Node, Node, I, B),
    "req": (Node, I, B), "rt": (Node, I, I), "rs": (Node, I, I),
    "read": (Node, Node, I, B), "et": (Node, Node, I, I), "es": (Node, Node, I, I),
    "pend": (Node, B), "pt": (Node, I), "ps": (Node, I),
    "led": (I, Node, B), "ldof": (I, Node), "won": (I, Quorum),
    "made": (I, I, B), "holds": (I, I, I, I, B), "pb": (I, I, I, I, Quorum),
    "acked": (Node, I, I, B), "committed": (I, I, B), "cq": (I, I, Quorum),
}
BREAKS = ["vote_twice", "vote_ignores_rev", "vote_reads_rev_early", "lead_without_term_check",
          "commit_without_quorum", "commit_without_leader_check", "write_takes_new_term", "quorums_do_not_meet"]


def geq(at, as_, bt, bs):
    return Or(at > bt, And(at == bt, as_ >= bs))


def put(a, name, where, value):
    old = a[name]
    a[name] = lambda *args: If(And([x == w for x, w in zip(args, where)]), value, old(*args))


def invariants(a, known=False):
    term, ldr, cand, lock, at, as_, ot, os = (a[k] for k in ("term", "ldr", "cand", "lock", "at", "as", "ot", "os"))
    vote, req, rt, rs, read, et, es = (a[k] for k in ("vote", "req", "rt", "rs", "read", "et", "es"))
    pend, pt, ps, led, ldof, won = (a[k] for k in ("pend", "pt", "ps", "led", "ldof", "won"))
    made, holds, pb, acked, committed, cq = (a[k] for k in ("made", "holds", "pb", "acked", "committed", "cq"))
    later = t >= 2
    return {
        "positive": ForAll([n], term(n) >= 1),
        "vote_once": ForAll([v, c, d, t], Implies(And(vote(v, c, t), vote(v, d, t)), c == d)),
        "vote_term": ForAll([v, c, t], Implies(vote(v, c, t), t <= term(v))),
        "vote_read": ForAll([v, c, t], Implies(And(vote(v, c, t), later), And(
            req(c, t), Or(v == c, And(read(v, c, t), geq(rt(c, t), rs(c, t), et(v, c, t), es(v, c, t))))))),
        "read_term": ForAll([v, c, t], Implies(read(v, c, t), term(v) >= t)),
        "read_acks": ForAll([v, c, t, t1, s1], Implies(
            And(read(v, c, t), t1 < t, acked(v, t1, s1)), geq(et(v, c, t), es(v, c, t), t1, s1))),
        "req_term": ForAll([c, t], Implies(req(c, t), t <= term(c))),
        "req_kept": ForAll([c, t], Implies(And(req(c, t), term(c) == t), geq(at(c), as_(c), rt(c, t), rs(c, t)))),
        "led_votes": ForAll([t, n, v], Implies(And(led(t, n), member(v, won(t))), vote(v, n, t)),
                            patterns=[MultiPattern(led(t, n), member(v, won(t)))] if known else []),
        "led_one": ForAll([t, n], Implies(led(t, n), ldof(t) == n)),
        "led_term": ForAll([t, n], Implies(led(t, n), And(1 <= t, t <= ot(n)))),
        "leader": ForAll([n], Implies(ldr(n), And(led(term(n), n), ot(n) == term(n), at(n) == ot(n), as_(n) == os(n)))),
        "writer": ForAll([n], Implies(lock(n), And(led(ot(n), n), at(n) == ot(n), as_(n) == os(n)))),
        "candidate": ForAll([n], Implies(cand(n), And(Not(ldr(n)), Not(pend(n)), at(n) < term(n)))),
        "own_le_applied": ForAll([n], And(geq(at(n), as_(n), ot(n), os(n)), at(n) <= term(n))),
        "own_led": ForAll([n], Implies(ot(n) >= 1, led(ot(n), n))),
        "made_led": ForAll([t, s], Implies(made(t, s), And(
            led(t, ldof(t)), Implies(ot(ldof(t)) == t, s <= os(ldof(t)))))),
        "store_made": ForAll([n], made(at(n), as_(n))),
        "pending": ForAll([n], Implies(pend(n), And(
            made(pt(n), ps(n)), ldof(pt(n)) != n, Implies(at(n) == pt(n), as_(n) <= ps(n))))),
        "ack": ForAll([v, t, s], Implies(acked(v, t, s), And(made(t, s), geq(at(v), as_(v), t, s)))),
        "holds_self": ForAll([t, s], Implies(made(t, s), holds(t, s, t, s))),
        "holds_term": ForAll([t, s, s1], Implies(And(made(t, s), made(t, s1), s1 <= s), holds(t, s, t, s1))),
        "holds_or_passed": ForAll([t, s, t1, s1, v], Implies(
            And(made(t, s), made(t1, s1), t1 < t, Not(holds(t, s, t1, s1)), member(v, pb(t, s, t1, s1))),
            And(term(v) > t1, Not(acked(v, t1, s1))))),
        "commit": ForAll([t, s], Implies(committed(t, s), made(t, s))),
        "commit_acks": ForAll([t, s, v], Implies(And(committed(t, s), member(v, cq(t, s))), acked(v, t, s))),
        "OneLeaderPerTerm": ForAll([t, c, d], Implies(And(led(t, c), led(t, d)), c == d)),
        "CommittedSurvives": ForAll([n, t, s], Implies(
            And(ldr(n), committed(t, s), term(n) > t), holds(at(n), as_(n), t, s))),
    }


def initial():
    """One manager leads term 1 and every manager has the revision 1:1."""
    first = Const("first", Node)
    false = lambda *_: And(False)
    zero = lambda *_: 0 * t
    a = {k: Function(k + "_0", *sig) for k, sig in SIG.items()}
    a |= {k: false for k in ("cand", "lock", "req", "read", "pend", "acked", "committed")}
    a |= {k: (lambda *_: 0 * t + 1) for k in ("term", "at", "as")}
    a |= {
        "ldr": lambda x: x == first, "ot": lambda x: If(x == first, 1, 0), "os": lambda x: If(x == first, 1, 0),
        "vote": lambda _, y, z: And(y == first, z == 1), "led": lambda x, y: And(x == 1, y == first),
        "ldof": lambda _: first, "made": lambda x, y: And(x == 1, y == 1),
        "holds": lambda x, y, z, w: And(x == 1, y == 1, z == 1, w == 1),
        "rt": zero, "rs": zero, "et": zero, "es": zero, "pt": zero, "ps": zero,
    }
    return a


def steps(a, broken=(), tag=""):
    m, k = Consts(f"m{tag} k{tag}", Node)
    Q = Const("Q" + tag, Quorum)
    T, S = Ints(f"T{tag} S{tag}")
    term, ldr, cand, lock, at, as_, ot, os = (a[x] for x in ("term", "ldr", "cand", "lock", "at", "as", "ot", "os"))
    on = lambda name: name in broken

    def step(guard, change):
        b = dict(a)
        change(b)
        return And(guard), b

    def raise_term(b):
        put(b, "term", [m], T)
        put(b, "ldr", [m], And(False))

    def campaign(b):
        new = term(m) + 1
        put(b, "term", [m], new)
        put(b, "cand", [m], And(True))
        put(b, "vote", [m, m, new], And(True))
        put(b, "req", [m, new], And(True))
        put(b, "rt", [m, new], at(m))
        put(b, "rs", [m, new], as_(m))

    def vote_read(b):
        put(b, "read", [m, k, T], And(True))
        put(b, "et", [m, k, T], at(m))
        put(b, "es", [m, k, T], as_(m))

    def make(b, rt_, rs_):
        """The store of m, changed by one write, becomes the revision (rt_, rs_)."""
        base = (at(m), as_(m))
        new = lambda x, y: And(x == rt_, y == rs_)
        b["made"] = lambda x, y: Or(a["made"](x, y), new(x, y))
        b["holds"] = lambda x, y, z, w: If(new(x, y), Or(new(z, w), a["holds"](*base, z, w)), And(a["holds"](x, y, z, w), Not(new(z, w))))
        for name, value in (("at", rt_), ("ot", rt_), ("as", rs_), ("os", rs_)):
            put(b, name, [m], value)

    def lead(b):
        rev = (term(m), as_(m) + 1)
        make(b, *rev)
        put(b, "ldr", [m], And(True))
        put(b, "cand", [m], And(False))
        put(b, "led", [term(m), m], And(True))
        put(b, "ldof", [term(m)], m)
        put(b, "won", [term(m)], Q)
        b["pb"] = lambda x, y, z, w: If(And(z == rev[0], w == rev[1]), a["won"](x), If(
            And(x == rev[0], y == rev[1]), If(at(m) > z, a["pb"](at(m), as_(m), z, w), Q), a["pb"](x, y, z, w)))

    def write_end(b):
        rev = (term(m) if on("write_takes_new_term") else ot(m), os(m) + 1)
        make(b, *rev)
        put(b, "lock", [m], And(False))
        b["pb"] = lambda x, y, z, w: If(And(z == rev[0], w == rev[1]), a["won"](x), If(
            And(x == rev[0], y == rev[1]), a["pb"](at(m), as_(m), z, w), a["pb"](x, y, z, w)))

    def sync(b):
        b["acked"] = lambda x, y, z: Or(a["acked"](x, y, z), And(x == m, y == term(k), a["made"](y, z), geq(at(m), as_(m), y, z)))
        put(b, "pend", [m], And(True))
        put(b, "pt", [m], ot(k))
        put(b, "ps", [m], os(k))

    def receive(b):
        put(b, "pend", [m], And(False))
        put(b, "term", [m], a["pt"](m))
        put(b, "ldr", [m], And(False))
        put(b, "at", [m], a["pt"](m))
        put(b, "as", [m], a["ps"](m))

    def commit(b):
        put(b, "committed", [T, S], And(True))
        put(b, "cq", [T, S], Q)
        put(b, "acked", [m, T, S], And(True))

    later_voters = lambda led_: ("voters of a later term are in it", ForAll([t, s, v], Implies(
        And(a["made"](t, s), t > led_, member(v, a["won"](t))), term(v) > led_)))
    lemmas = {
        "Lead": [
            ("voter", ForAll([k], Implies(a["led"](T, k), a["vote"](meet(a["won"](T), Q), k, T)))),
            ("same voter", ForAll([k], Implies(a["led"](T, k), a["vote"](meet(a["won"](T), Q), m, T)))),
            ("term without a leader", ForAll([k], Not(a["led"](T, k)))),
            ("term without a revision", ForAll([s], Not(a["made"](T, s)))),
            later_voters(T),
            ("voters are in the term", ForAll([v], Implies(member(v, Q), term(v) >= T))),
            ("votes know no newer write", ForAll([v, t1, s1], Implies(
                And(member(v, Q), t1 < T, a["acked"](v, t1, s1)), geq(at(m), as_(m), t1, s1)))),
        ],
        "WriteEnd": [
            ("new revision", Not(a["made"](ot(m), os(m) + 1))),
            later_voters(ot(m)),
        ],
    }
    votes = lambda T_: ForAll([v], Implies(member(v, Q), a["vote"](v, m, T_)))
    return lemmas, {
        "Campaign": step([Not(ldr(m)), Not(cand(m)), Not(a["pend"](m))], campaign),
        "GiveUp": step([cand(m)], lambda b: put(b, "cand", [m], And(False))),
        "RaiseTerm": step([T > term(m)], raise_term),
        "Resign": step([ldr(m)], lambda b: put(b, "ldr", [m], And(False))),
        "VoteRead": step([m != k, Not(a["vote"](m, k, T)), a["req"](k, T)] + ([] if on("vote_reads_rev_early") else [term(m) >= T]), vote_read),
        "VoteGrant": step(
            [m != k, a["req"](k, T), a["read"](m, k, T), term(m) == T]
            + ([] if on("vote_twice") else [ForAll([d], Implies(a["vote"](m, d, T), d == k))])
            + ([] if on("vote_ignores_rev") else [geq(a["rt"](k, T), a["rs"](k, T), a["et"](m, k, T), a["es"](m, k, T))]),
            lambda b: put(b, "vote", [m, k, T], And(True))),
        "Lead": step([cand(m), Not(lock(m)), T >= 2, votes(T), T <= term(m) if on("lead_without_term_check") else
                      And(T == term(m), a["vote"](m, m, T))], lead),
        "WriteBegin": step([ldr(m), Not(lock(m))], lambda b: put(b, "lock", [m], And(True))),
        "WriteEnd": step([lock(m)], write_end),
        "Sync": step([m != k, ldr(k), Not(lock(k)), term(m) <= term(k), Not(ldr(m)), Not(cand(m)), Not(a["pend"](m))], sync),
        "Receive": step([a["pend"](m), Not(lock(m)), a["pt"](m) >= term(m)], receive),
        "ReceiveStale": step([a["pend"](m), a["pt"](m) < term(m)], lambda b: put(b, "pend", [m], And(False))),
        "Commit": step(
            [a["made"](T, S), T == ot(m), S <= os(m)]
            + ([] if on("commit_without_leader_check") else [ldr(m), T == term(m)])
            + ([] if on("commit_without_quorum") else [ForAll([v], Implies(member(v, Q), Or(v == m, a["acked"](v, T, S))))]), commit),
    }


def survives(b):
    """CommittedSurvives after a step for one arbitrary leader and write, with the two
    invariants that prove it, themselves obligations of the step, at the manager that is
    both in the quorum of the commit and in the quorum that left the term of the write."""
    leader, term_, seq = Const("leader", Node), *Ints("term_ seq")
    rev = (b["at"](leader), b["as"](leader))
    left, acks = b["pb"](*rev, term_, seq), b["cq"](term_, seq)
    both = meet(left, acks)
    goal = Implies(And(b["ldr"](leader), b["committed"](term_, seq), b["term"](leader) > term_), b["holds"](*rev, term_, seq))
    used = [
        b["made"](*rev), Implies(b["ldr"](leader), rev[0] == b["term"](leader)),
        Implies(b["committed"](term_, seq), And(b["made"](term_, seq), Implies(member(both, acks), b["acked"](both, term_, seq)))),
        Implies(And(b["made"](*rev), b["made"](term_, seq), term_ < rev[0], Not(b["holds"](*rev, term_, seq)), member(both, left)),
                Not(b["acked"](both, term_, seq))),
    ]
    return used, goal


def prove(assumptions, goal, timeout):
    solver = Solver()
    solver.set("timeout", timeout, "auto_config", False, "mbqi", False)
    solver.add(*assumptions, Not(goal))
    return solver.check()


def reachable():
    """The steps, one after another from the first state, lead to a commit in term 1 and
    one in term 2, so the assumptions of the proof are not contradictory."""
    path = ["WriteBegin", "WriteEnd", "Sync", "Receive", "Sync", "Commit", "Receive",
            "Campaign", "RaiseTerm", "VoteRead", "VoteGrant", "Lead", "Sync", "Receive", "Sync", "Commit"]
    solver = Solver()
    solver.set("timeout", 60000)
    nodes = Consts("first second", Node)
    solver.add(nodes[0] != nodes[1], ForAll([v], Or([v == x for x in nodes])), ForAll([q, v], member(v, q)))
    a = initial()
    for i, name in enumerate(path):
        guard, a = steps(a, tag=f"_{i}")[1][name]
        solver.add(guard)
    T1, S1, T2, S2 = Ints("T_5 S_5 T_15 S_15")
    solver.add(T1 == 1, S1 == 2, T2 == 2, a["committed"](T1, S1), a["committed"](T2, S2))
    return solver.check()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--break", dest="broken", choices=BREAKS, action="append", default=[])
    parser.add_argument("--timeout", type=int, default=20000, help="milliseconds for one obligation")
    options = parser.parse_args()
    axioms = [] if "quorums_do_not_meet" in options.broken else [QUORUMS_MEET]
    a = {k: Function(k, *sig) for k, sig in SIG.items()}
    before = list(invariants(a, known=True).values())
    obligations = [("Init", name, axioms, goal) for name, goal in invariants(initial()).items()]
    lemmas, actions = steps(a, options.broken)
    for step, (guard, b) in actions.items():
        known = axioms + before + [guard]
        for name, lemma in lemmas.get(step, []):
            obligations.append((step, "lemma: " + name, list(known), lemma))
            known.append(lemma)
        for name, goal in invariants(b).items():
            used, goal = survives(b) if name == "CommittedSurvives" else ([], goal)
            obligations.append((step, name, (axioms + used) if used else known, goal))
    start, open_, proved = time.time(), [], 0
    for step, name, assumptions, goal in obligations:
        answer = prove(assumptions, goal, options.timeout)
        if answer != unsat:
            open_.append(f"{step}/{name}: {answer}")
        proved += answer == unsat
    for line in open_:
        print("not proved", line)
    if (answer := reachable()) != sat:
        open_.append("reachable")
        print("no run reaches a commit in two terms:", answer)
    print(f"{proved} of {len(obligations)} obligations proved in {time.time() - start:.1f}s")
    return 1 if open_ else 0


if __name__ == "__main__":
    sys.exit(main())
