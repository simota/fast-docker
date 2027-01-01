# Invariants, proofs and counterexamples

Invariants the code relied on without stating them, at the places where another party decides the input: the container behind the DNS resolver, the peer of an HTTP/2 connection, the caller who chooses subnets, addresses and ports, the other side of the macOS VM socket, and the other managers of a swarm.

## Run

```
tests/formal/run.sh install     # z3-solver 5.5.0, TLC 1.7.4, Kani 0.66.0 into ~/.cache/fast-docker-formal (FORMAL_TOOLS)
tests/formal/run.sh smt         # 25 s
tests/formal/run.sh tla         # 45 s, needs Java
tests/formal/run.sh tla-full    # 6 min: also the complete searches
tests/formal/run.sh kani        # 3 min, 8 GB; `kani HARNESS` runs one
```

None of it is part of `make check`: the tools are not dependencies of the product. Every command exits with 1 when a proof is missing, a search is not complete, or a model with a known defect passes.

## What each kind of evidence means

| Kind | Meaning |
|---|---|
| proved (code) | Kani: the product's own source, included by path, for every input of the stated domain. Trusts Kani, CBMC and the Rust semantics Kani uses |
| proved (model) | z3: an inductive invariant of a model, for any number of managers, terms and writes. Trusts z3 and that the model matches `src/swarm.rs` |
| bounded (model) | TLC: every reachable state of a model within the stated constants |
| tested (code) | proptest against a model written from the definition, with a mutant that restores the defect ([tests/bug_pbt/README.md](../bug_pbt/README.md)) |

## Invariants

Type: P precondition, Q postcondition, I invariant, L progress.

| # | Type | Invariant | Code | Evidence | Counterexample found |
|---|---|---|---|---|---|
| D1 | Q | An accepted question ends inside the message and within 255 bytes | `src/dns_wire.rs` | proved (code), every message length | G-89 |
| D2 | Q | Exactly the whole questions are accepted; the reply repeats them | `src/dns_wire.rs` | tested | G-89 |
| D3 | Q | A name is encoded within RFC 1035 limits or not at all; a reverse name has four octets | `src/dns_wire.rs` | tested | G-90 |
| H1 | Q | Padding is removed exactly, or refused | `src/h2.rs` | proved (code), payloads up to 8 bytes | none |
| H2 | Q | Every status message decodes without a panic | `src/h2.rs` | tested | G-87 |
| H3 | L | A sender that waits for credit ends when credit comes, or the stream or the connection ends | `src/h2.rs` | bounded (model `Flow`), tested for the reset | G-88 |
| H4 | Q | HPACK integers: no failed check, and decoding undoes encoding | `src/hpack.rs` | proved (code), every buffer; round trip below 2^35 | none |
| H5 | Q | Protobuf: a field ends inside the buffer, every step advances, varints round trip | `src/proto.rs` | proved (code), fields in buffers up to 24 bytes, any length value | none |
| N1 | Q | An address is a host address exactly when it is in the block and not reserved | `src/ipam.rs` | proved (code), every IPv4 and IPv6 block and address | G-93, G-94 |
| N2 | Q | The automatic search tries host addresses only, and every one of IPv4 | `src/ipam.rs` | proved (code), every block; the search itself for blocks up to 8 addresses | G-94 |
| N3 | Q | Blocks overlap exactly when they share an address | `src/ipam.rs` | proved (code), every pair | none (`/0` overflowed in `allocate`, G-94) |
| N4 | I | An address has one owner, is inside, and is not the gateway | `src/network.rs` | tested over sequences of operations | G-94, G-96 |
| N5 | P | Leases that cannot be read are not "no leases" | `src/network.rs` | tested | G-95 |
| N6 | P | A subnet is a whole block with its gateway inside; MAC and port ranges are well formed | `src/network.rs` | tested | G-91, G-92, G-93 |
| V1 | Q | VM frames of a fixed size round trip; bodies of 0, 3, 4 and 5 bytes of every kind but Dial are accepted or refused as documented | `src/vmproto.rs` | proved (code) | none |
| V2 | I | Withheld VM memory never exceeds the first amount or the memory of the VM | `src/vmmemory.rs` | proved (code), by induction, for guest values up to the memory of the VM | none |
| V3 | I, L | The unread bytes stay within the window, and everything arrives | `src/vmflow.rs` | bounded (model `Flow`) for a peer that keeps the protocol | none |
| S1 | I | `OneLeaderPerTerm`: a term has at most one leader | `src/swarm.rs` | proved (model); rules tested | G-99, G-100, G-102 |
| S2 | I | `CommittedSurvives`: every later leader has every committed write | `src/swarm.rs` | proved (model); rules tested | G-97, G-98 |
| S3 | I | `RevNamesState`: the same revision is the same state, which lets `sync_node` send nothing | `src/swarm.rs` | bounded (model): 3 managers, 2 terms, 1 write | G-99 |
| S4 | I | A step-down keeps the changes of other writers | `src/swarm.rs` | tested | G-101 |
| S5 | I | The leader of an older term is not followed | `src/swarm.rs` | tested | G-103 |
| S6 | I | Every replicated change is a new revision | `src/swarm.rs` | tested for overlay networks | G-104 |
| S7 | L | No section under the store lock takes that lock again | `src/swarm.rs` | tested by `tests/e2e_swarm.sh` and `tests/e2e_swarm_multi.sh` | a draft of the G-104 fix |

Each G number is a record in `tests/bug_pbt/bugs/` with the fix, a property test, and a mutant.

## Assumptions

- **The swarm models** have a fixed set of managers, messages that may be late or lost but not forged (peers have certificates), and writes of a file that survive a crash of the process. A step of the model is a section under `lock` or `raft.lock`. `tla/Swarm.tla` has separate steps for a request, its handling and its answer.
- **The z3 proof** counts an acknowledgement for the leader of the term in which it was given. TLC checks the map that replicas carry between leaders. `smt/swarm_induction.py` also finds a run that commits in two terms, so its assumptions do not contradict each other, and eight models that each lack one condition are no longer provable.
- **Kani** does not model threads. `tests/formal/anyhow` replaces the text of errors, not where they occur.
- **`Flow`** treats one stream with a window of 4, chunks of 3 and 11 bytes.

## How the models map to the code

| `Swarm` | `src/swarm.rs` |
|---|---|
| `term`, `voted`, `ldr` | `raft.json`: `Term`, `VotedFor`, and `Leader` is this node |
| `own` | the file `rev`, read by `own_rev` |
| `srev` | `_rev` of `state.json`: the replica applied last |
| `store` | the objects, as the set of writes they contain |
| `acks` | `_rev` of every manager in the `nodes` objects |
| `lock` | a writer holds the file lock of the store |
| `Campaign`, `Elected` | `candidacy`, `become_leader` |
| `VoteBegin`, `VoteRead`, `VoteEnd` | `handle_vote`: lower the term, read the revision, grant |
| `Lower`, `SaveRev`, `Resign` | `step_down`: `raft.json`, then `_rev`; without a new term |
| `WriteBegin`, `WriteEnd` | `lock_as_leader`, then the write and `bump_rev` |
| `Commit` | `commit` |
| `Sync`, `SyncLower`, `Receive` | `sync_node` at the leader, and `agent_sync` at the manager |

`Flow` is one direction of a stream: `Give` is `CONSUMED` in `src/vmflow.rs` and `WINDOW_UPDATE` in `src/h2.rs`, and `Reset` is `RST_STREAM`. A sender asleep on the condition variable looks at the window again only after a notification. `Bugs` restores the behaviour before the fix of each named defect.

The Kani harnesses take buffers as long as the longest input their code reads in one call, and assert that it reads no more: 271 bytes and one more for a DNS question, 7 for an HPACK integer, 10 for a varint.

## Not proved

- Changes of the set of managers (join, leave, promote, demote, `--force-new-cluster`) are in no model. Raft needs a rule for them, and the code replaces the set in one write.
- Power loss: a vote is renamed into place without `fsync`, so a machine that loses power may vote twice.
- That `src/swarm.rs` refines the model. The link is the mapping in `tla/Swarm.tla` and the property tests of each rule.
- Liveness of an election. Only the safety of what an election leads to is checked.
- A guest that reports more free memory than the VM has, and a `vmflow` peer that ignores the window.
- HTTP/2: the window this side grants is not enforced against a peer that ignores it.
- The HPACK Huffman decoder and the whole-header decoder have tests, not proofs. `Dial` frames and frame bodies over 5 bytes have tests.
- Not reviewed for implicit invariants here: the image and layer store, registry authentication, the runtime (namespaces, mounts, seccomp), logs, Compose, and plugins.

## Experiment log

| Hypothesis | Result |
|---|---|
| The election and commit rules are safe as written | Refuted: five separate defects, each of which alone breaks an invariant in TLC in a run of at most 15 states. Each was then shown on the code (G-97, G-98, G-99) |
| Following the leader of an older term loses a committed write | Not supported: the complete search with `StaleReplica` (3 managers, 2 terms, 1 write, 6.0 million states) has no violation. The wrong leader in `raft.json` was still fixed (G-103) |
| The vote may read the revision before it knows the term | Not provable: with `vote_reads_rev_early` the induction fails, because an acknowledgement may come between the two. No run that loses a write was searched for |
| z3 proves the invariants with quantified frame conditions | Too slow. States as functions, named witnesses for quorums and pattern-based instantiation prove all obligations in one second |
| The assumptions of the induction are satisfiable | The first two runs given to z3 were unsatisfiable because the runs lacked steps, not because of the invariants; the corrected run is found |
| Proofs, models and unit tests are enough to accept the swarm fixes | Refuted: all passed while `swarm init` waited for its own lock. `tests/e2e_swarm.sh` found it. The models take a step under a lock as atomic and cannot show a lock taken twice |
| The proofs notice a defect in the code they cover | Seven changed conditions in the sources, one of which passed: the HPACK harness did not state that an integer has at most seven bytes. It does now, and the change is found |
| One Kani harness covers every frame of up to 10 bytes | It needs over 12 GB. Six harnesses with fixed sizes replace it and narrow the claim to those sizes |
