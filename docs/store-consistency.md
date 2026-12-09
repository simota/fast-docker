# Concurrent container-store integrity

## Goal fixed before implementation

Base: `a7f6a574e27992c98f0550dcaec8919660f08f48` (2026-12-09).
The initial checkout was clean; all 176 file blobs, modes, the tree, and the
original signed commit were verified against GitHub. No repository AGENTS.md
or open issue/pull request was present at investigation time.

**Wall:** fdock is daemonless, but its CLI processes, Engine API threads and
shims share a store without a common transaction boundary. `save_in` both
creates and replaces records; config readers can overwrite later changes;
the state lock is inside the directory that removal deletes. Index and state
read failures can be treated as absence. The recent indexing improvements
therefore do not yet provide a reliable basis for concurrent clients.

**Goal:** current-version writers preserve independent successful metadata
updates, cannot resurrect or modify a removed container incarnation through
an old handle, and maintain the lookup/live/attribute indexes. A failure to
read the data needed for a destructive decision must stop that decision.
The goal includes connecting the real CLI/API/shim configuration writers,
not merely introducing unused storage helpers.

### Candidate comparison and priority

| Candidate | User value / enabling effect | Evidence and proof | Work and risk |
| --- | --- | --- | --- |
| Concurrent store integrity (selected) | Makes parallel API/CLI changes and indexed discovery reliable; protects existing data | Stale whole-record writes, removable state lock, error-to-empty paths; prove with controlled races, process tests, real CLI/API and independent store oracles | Change storage operations and every config writer; lock order, ID reuse and performance are material risks |
| Complete existing log deployment gates | Establishes the measured log improvement on real deployments | `performance/log-history.md` resume checkpoint; privileged Linux, labels/ACLs, slow readers and macOS checks | Requires supported deployment environments; numerical tests alone cannot close it |
| Complete CLI lookup >=100x | Improves high-container-count interactive use | `performance/container-lookup.md` records 64–81x and process startup floor; identical before/after harness | Frontend/process-model change and full compatibility evidence |
| Restore effective CI and compatibility coverage | Makes future releases reviewable and reproducible | Recent runs failed without any runner or steps; execute actual jobs and E2E | Runner availability plus substantive compatibility failures, not a YAML-only fix |

Integrity takes priority because normal concurrent writers can invalidate the
correctness assumptions of the existing performance work. The outstanding
CLI >=100x and log deployment goals are **inherited and remain uncompleted**;
this work does not replace their criteria or claim their results. Historical
repository-wide optimization candidates remain withdrawn.

## Acceptance conditions

1. Concurrent independent config updates, including rename plus resource or
   restart-policy changes, retain every successful change. Read-modify-write
   happens after acquiring the same container lock used by deletion.
2. Completed deletion is not undone by an old config/state writer. Explicit
   creation can reuse the deterministic managed-plugin ID; old handles cannot
   update or delete that new incarnation. Duplicate create is rejected.
3. When operations quiesce, name/prefix/live/label/volume lookups agree with
   an independent scan of committed records. Existing ordering, ambiguity,
   liveness and index-before-record crash invariants remain valid.
4. Concurrent atomic replacements in one process or different processes never
   share a temporary file or publish partial content. Failed replacement
   cleans up its temporary file and leaves the prior target intact.
5. Missing optional initial state and unused index buckets remain supported.
   Malformed JSON, unreadable directories and other I/O failures are reported;
   they cannot silently reset state or authorize volume removal/pruning.
6. Existing stores migrate and normal CLI/API output and error behavior remain
   compatible. Bounded lookups and updates do not reintroduce scans of all
   stored containers. Compare small and 10,000-container stores with the same
   binaries/workload, recording latency and the actual work performed.
7. Run the relevant existing unit/property/mutation checks, Clippy, production
   build, real CLI/API concurrency/failure checks and available integration
   suites. A check that cannot run is an outstanding gate, never a pass.

## Preserved boundaries and unresolved assumptions

- The supported writer set is this version. The previously documented
  restriction on concurrently using old binaries remains; migrating an old
  store is different from arbitrary old writers ignoring the lock protocol.
- An already-running older shim still participates in state locking: new
  state updates and removal take `.locks/<id>` and then the legacy
  `<id>/.lock`, and read state after taking the legacy lock. This preserves
  the previously supported upgrade case; it does not make arbitrary old
  config writers safe.
- This is process-level atomic metadata replacement, not a new power-loss
  durability guarantee. Neither fsync durability nor automatic detection of
  arbitrary external store edits is claimed.
- Kernel resource transactions, simultaneous start requests and cgroup/network
  side effects require their own lifecycle coordination. Do not generalize
  this metadata goal into a claim that every lifecycle race is solved.
- Verify the incarnation representation against legacy records and managed
  plugin ID reuse, all lock ordering, and migration/write interleavings.
- Read failures that previously looked like absence may now surface to users;
  correct failure is required to preserve their data.
- The stable lock file is deliberately retained after deletion. It costs one
  inode for each distinct ID ever created, including temporary containers.
  Reusing an ID reuses its lock. Unlinking it while another process may be
  waiting would split the lock and violate the deletion guarantee; no online
  lock-file garbage collection is claimed.
- Linux privileged/rootless and macOS execution capability must be established
  experimentally; lack of a local executable is not evidence of impossibility.

## Milestones

1. Capture the unchanged code, test baseline and actual execution constraints.
2. Separate explicit creation from locked updates/deletion; connect every
   production config writer; prove controlled races and incarnation safety.
3. Make atomic replacement independent per operation and propagate read errors
   through indexed queries and destructive decisions.
4. Exercise actual CLI/API operations, crash boundaries, existing regression
   and mutation tests; compare indexed work and small/large-store latency.
5. Review the complete diff, document verified outcomes and unresolved gates,
   and preserve a concrete continuation checkpoint if any gate remains.

## Implementation

`create` now creates a new incarnation and rejects a committed record at the
same ID. The optional `incarnation` field remains empty when an old record is
read; newly created records receive a new token even if both ID and creation
timestamp are reused. Docker inspect output does not expose this field.

`update_config` takes the stable lock, reads the latest record, verifies its
identity, applies the requested fields and publishes the result. Callers no
longer replace config from an earlier snapshot. State updates and removal
share this lock and the legacy state lock. Removal validates identity and
current running state before releasing resources or anonymous volumes.
Config indexes precede config publication; live entries precede a live state
and follow publication of a stopped state; removal deletes the record before
removing entries. Interrupted operations may leave extra candidates, which
readers validate, but must not leave committed unindexed records.

CLI/API resource changes, rename, network attachment changes, dynamic port
allocation, build/SBOM/plugin creation and shim refresh use these operations.
Network connect/disconnect recheck their preconditions inside the update
lock. Boot recovery prepares every record before committing its marker and
keeps the original incarnation through restart. Plugin and Swarm cleanup
also retain the identity of the record that initiated the operation.

Atomic replacement reserves a unique sibling temporary file using
`create_new`, writes its complete contents and renames it onto the target.
Concurrent calls cannot share the previous stem-based temporary path.
Write/rename failures clean up only the file owned by that operation.

Only an absent optional state file or index bucket means absence. Parse,
directory and other read failures propagate. Container lookup misses have a
separate error type so CLI object fallback and API 404 handling cannot hide
store failures. Store failures return HTTP 500; a failure after wait-stream
headers produces `StatusCode: -1` and `Error.Message` in the existing stream.
Volume/image/plugin deletion and pruning stop before destructive work when
their required container reads fail. DNS returns SERVFAIL instead of an empty
answer or forwarding a failed local lookup; failed refreshes preserve the old
cache and are retried.

## Validation record

Status: **interrupted; the full goal is not complete**. Implementation and the
available checks below are verified, but the deployment and exact read-work
gates remain open. The original acceptance conditions are unchanged.

### Correctness and detection power

- The unchanged base passed 104 tests and Clippy. The reviewed candidate
  passes 137 tests in both debug and release profiles, Clippy with warnings
  denied, and the unchanged production release build. Both retain the same two
  ignored, opt-in benchmark server drivers. The integration harness invokes
  one of those drivers explicitly when selecting socketpair transport.
- Both final debug and release integration runs completed 30 rounds: 240 independent
  successful config updates, 30 eight-client same-name creation races, 30
  update/delete races, independent network changes and eight-client same-
  network connect/disconnect races. Direct JSON reads and CLI/HTTP output
  agree; the two-service Compose create/update/down path also passes.
- The existing lookup stress test completes 480 concurrent create/rename/
  remove operations, then compares 308 references across 57 remaining
  containers with no baseline/candidate differences. Production CLI help and
  parser output agree across 142 command paths and 284 invocations.
- The unchanged base fails the same parallel-update test in its first round:
  successful swap and quota updates disappear. It also returns HTTP 200 for
  malformed state that the candidate rejects with HTTP 500.
- A partially integrated implementation preserved independent changes but
  allowed six of eight simultaneous connects to the same network to succeed.
  Rechecking the condition under the lock fixes this; the same test now
  requires exactly one success for both connect and disconnect.
- Deliberately damaged state, an in-use config, volume-index directories and
  all three index markers are rejected. Volume payload bytes are preserved.
  A store failure during streamed wait is returned as an error, and failed
  boot recovery does not commit its marker.
- Controlled tests cover stale handles, same-ID/same-timestamp replacement,
  removal during updates, old-shim dual locking, migration interleavings,
  plugin disable/force-remove and corrupted state. Full property tests retain
  400 generated cases each and strict crash assertions.
- Mutation checks detected 29 distinct injected bugs: 20 lookup/store and
  nine live-index mutants. The two affected lock mutants and the new legacy-
  lock mutant were run after adding dual locking. Compilation or execution
  errors are not counted as detected mutants. Final crash-assertion tightening
  is covered by the full property run; it was not a fresh run of all mutants.
- Replacing only atomic-write code with the original implementation makes
  three of nine utility tests fail: content isolation and cleanup after
  rename/write failure. The candidate passes the same tests, including
  subprocess concurrency and a real partial-write failure under RLIMIT_FSIZE.

### Scaling measurements and counterchecks

Three runs use the same production binaries and final harness, separate
logical stores, identical warmups, alternating baseline/candidate pairs and
an independent full-config/state oracle. Timing excludes fixture setup,
migration, validation and process-accounting probes. The first two runs use
30 pairs per operation at N=10 and N=10,000 in opposite size orders. A third
run uses a different seed and 100 pairs at N=10 to investigate one signal.

Every normal-output/mutation oracle and full-store before/after audit passes.
After timing, a separate store copy with an unrelated malformed record still
supports all ten bounded operations. Eight negative controls require normal
error rejection when the malformed record is necessary; all pass on the
candidate. The baseline ignores corruption in a full listing and permits
reuse of a corrupted record's name. This black-box check is evidence about
access isolation, not an exact count of opens or reads.

| Signal | First observation | Countercheck |
| --- | --- | --- |
| Candidate rename, N=10,000 / N=10 | 1.609 [1.215, 1.857] | Reversed size order: 1.014 [0.904, 1.164] |
| Candidate resource update, N=10,000 / N=10 | 1.259 [1.104, 1.647] | Reversed size order: 1.104 [0.880, 1.329] |
| Generated-name create at N=10, candidate / baseline | Reversed run: 1.156 [1.030, 1.276] | Independent seed, 100 pairs: 1.015 [0.876, 1.212] |

Intervals are nominal 95% percentile bootstrap intervals; paired binary ratios
resample paired indices. No multiple-comparison correction was applied. The
first size effects also occurred in the baseline and did not reproduce with
reversed order. The isolated generated-name signal likewise did not reproduce:
the independent run's medians are baseline 4.445 ms and candidate 4.511 ms,
difference +0.066 ms [-0.586, +0.873]. The candidate's named-create size ratio
is about 1.07–1.08 in both size orders, with one interval excluding 1; this
observation is retained too. These results do not prove equivalence, absence
of regressions or zero size effect. No latency threshold was added afterward.

All raw samples and outliers are retained in lossless gzip archives. See the
[complete comparison](store-consistency-results/benchmark-summary.json),
[readable tables](store-consistency-results/benchmark-summary.md) and
[archive hashes](store-consistency-results/benchmark-archives.json). Exact
read-work remains unavailable in every operation/variant/size combination,
so all three runs deliberately return exit 2 (`partial_missing_read_work`).
wait4 CPU/fault samples are supplementary and are not substituted for that
missing measurement. API performance is not inferred from CLI measurements.

### Failures and unavailable checks

The first unchanged-base test run on the host's default `/tmp` failed two ACL
tests with Unsupported(95) and one ordering assertion whose ID sets were
equal. Moving the fixture directory to workspace storage made the unchanged
suite pass without skipping tests. The new store explicitly orders equal
timestamps by ID, which also removes the independent index/scan tie ambiguity.

An initial integration fault test had not initialized the attribute marker,
so a failed index migration correctly fell back to a full scan and returned
409 for an in-use volume. The test now establishes and checks the marker
before damaging the index. Another harness error reused a connection after
a wait response explicitly sent `Connection: close`; it now retires that
client. Neither correction relaxes the production failure assertion.

The original CLI-help comparison reported success after both binaries failed
rootless setup and only one command path was visited. The harness now fails
if help cannot be enumerated. Under a user namespace the debug binaries both
expose pre-existing Clap duplicate-option panics (`history -H`, service
create/update `host`); this debug check is a failure, not a compatibility pass.
The production release comparison passes all 142 paths. A negative control
also confirms that the corrected harness now rejects failed rootless setup
instead of calling it a one-path compatibility pass.

Ordinary user namespaces support real import/create CLI processes and
socketpairs, but probes established the following actual restrictions:

| Required capability | Observed result | Gate that remains open |
| --- | --- | --- |
| Writable delegated cgroup v2 | Private mount readable; child mkdir denied | Live container lifecycle and cgroup integration |
| Netlink sockets | EPERM in a private network namespace | Real endpoint/DNS/network integration |
| Public Unix socket listener | `listen` returns EPERM | Public CLI/API parity and the default integration transport |
| Multi-UID/GID runtime setup | Unmapped ownership, then devpts/setgroups/readonly-bind failures in controlled probes | Normal images and rootless/full runtime compatibility |
| macOS Virtualization.framework | Linux host only | macOS VM E2E and inherited log deployment gates |
| ptrace and child `/proc/PID/io` | Both denied | Exact per-operation metadata-open/read-syscall measurement |

Inherited log deployment gates and the unmet CLI >=100x target remain as
recorded in their original performance documents. Recent main CI jobs failed
without an assigned runner or any executed step; the available response does
not establish the administrative cause. Changing test results or repeatedly
rerunning unchanged infrastructure would not resolve this.

## Evidence and reproduction

All recorded binaries use Rust 1.100.1 and the existing Cargo.lock. Production
flags remain `opt-level=3`, fat LTO, one codegen unit, `panic=abort` and stripping.
The build/test driver hashes the source before and after all five quality
commands and reports `source_unchanged: true`.
Display logs normalize trailing whitespace only; the changed logs' original
bytes are retained losslessly in `store-consistency-results/logs-original.json.gz`,
with raw/display hashes in `store-consistency-results/logs-format.json`.

| Check | Evidence |
| --- | --- |
| Unmodified baseline tests/build | [baseline-quality.json](store-consistency-results/baseline-quality.json), [baseline-release-build.json](store-consistency-results/baseline-release-build.json) |
| Final debug/release tests, Clippy and builds | [candidate-quality.json](store-consistency-results/candidate-quality.json), [debug log](store-consistency-results/candidate-debug-tests.log), [release log](store-consistency-results/candidate-release-tests.log) |
| Real CLI plus production HTTP handler concurrency | [debug](store-consistency-results/concurrency-debug.json), [release](store-consistency-results/concurrency-release.json); both explicitly identify socketpair transport |
| Original implementation fails the same oracle | [lost updates](store-consistency-results/baseline-lost-update.json), [hidden read error](store-consistency-results/baseline-hidden-read-error.json) |
| Atomic-write negative control | [summary](store-consistency-results/atomic-negative-control.json), [original-code failures](store-consistency-results/atomic-previous-tests.log) |
| Mutation detection | [lookup/store](store-consistency-results/mutants-lookup.log), [live](store-consistency-results/mutants-live.log), [dual-lock recheck](store-consistency-results/mutants-lock-compat.log) |
| Existing compatibility checks | [lookup stress](store-consistency-results/lookup-stress.log), [release CLI help](store-consistency-results/cli-help-release.log), [pre-existing debug failure](store-consistency-results/cli-help-debug-failure.log) |
| Actual environment and CI limits | [environment](store-consistency-results/environment.json), [baseline probes](store-consistency-results/baseline-environment-checkpoint.json), [CI job state](store-consistency-results/ci-baseline.json) |

For local checks, use a temporary directory on a filesystem supporting the
ACL semantics exercised by the existing tests. In this session that was
workspace storage; default `/tmp` did not support them. Run:

```sh
cargo test --locked
cargo test --locked --release
cargo clippy --locked --all-targets -- -D warnings
cargo build --locked --release
tests/mutants_lookup.sh
tests/mutants_live.sh
```

The default metadata integration run uses the real public Unix listener:

```sh
sudo python3 tests/compat/store_consistency.py \
  --binary target/release/fdock --rounds 30 \
  --output store-consistency-unix.json
```

Where listener creation is unavailable but Unix socketpairs are allowed,
`cargo test --release --no-run` prints the test-binary path. Passing that path
as `--api-test-binary` explicitly selects the existing test server driver.
Run under `unshare --user --map-root-user` if the host permits ordinary user
namespaces. This alternative is the transport used in the recorded results;
it does not satisfy the public-listener or live-container gates. CI is now
configured to run the default public-listener test before the existing
CLI/API parity suite.

## Changes to the working method

| Observed problem | Rule applied during this work | Observed effect / status |
| --- | --- | --- |
| A storage helper alone did not preserve identity in its callers | Trace refresh and cleanup paths from the original handle; recheck destructive preconditions inside the same lock | Boot, shim, plugin, Swarm and removal paths no longer bypass identity checks. Controlled replacement/cleanup tests pass. Adopted for this change. |
| A new property oracle could accidentally weaken crash assertions | Keep missing-record idempotence separate from present-record failure, with independent fixture observation | Unconditional result discards were removed; both full 400-case property tests pass with strict assertions. Adopted. |
| Fault injection hit migration fallback or a closed test connection instead of the intended branch | Assert the test's stage preconditions and follow the real transport lifecycle before interpreting a failure | The same HTTP 500 / wait error assertions now run against the intended branches. No assertion was relaxed. Adopted. |
| A comparison could pass while neither binary reached argument parsing | Require successful help enumeration before claiming interface compatibility | Missing rootless prerequisites now fail the harness; release enumerates all 142 paths. Adopted. |
| A timing signal could depend on size order or one sample set | Preserve raw observations, reverse size order, then independently repeat a specific signal before changing code | Initial rename/update size effects and the isolated generated-name create signal did not reproduce. No speculative code change or relaxed threshold was used. Applied; retain this control in future comparisons. |

## Continuation checkpoint

The largest remaining barrier is execution on supported deployment platforms,
not missing source implementation. The committed code, scripts and evidence
in this branch are the continuation state. Do not reset the goal to another
small optimization or describe the available metadata checks as full E2E.

| Acceptance condition | Current status |
| --- | --- |
| Independent successful metadata changes retained | Verified by controlled tests and concurrent CLI/HTTP operations; live shim/kernel integration still required |
| Old handles cannot mutate/remove a replacement | Verified for store operations, cleanup, boot and plugin paths, including identical ID/timestamp reuse |
| Index and record agreement, migration/crash ordering | Verified by independent oracles, property/crash tests and mutation detection; live lifecycle stress remains open |
| Whole atomic writes and failure cleanup | Verified across threads/processes and real partial-write/rename failures |
| Read failures cannot permit destructive decisions | Verified by actual CLI/HTTP and store/image/plugin/DNS fault tests; live network transport remains open |
| Preserve bounded operation behavior | Normal output and the unrelated-corruption/negative-control checks pass; latency and exact read-work limitations are recorded separately |
| Required integration and platform gates | Not complete: public Unix API parity, privileged/rootless runtime/network, macOS and functioning remote CI |

### First actions on resumption

1. Compare the branch, recorded source/binary hashes and current working tree;
   preserve any later user changes. Re-run the quality commands above if code
   or build inputs changed.
2. On an authorized Linux host with writable cgroup v2, netlink, Unix socket
   binding and normal UID/GID support, run the default metadata test above and
   `tests/compat/cli_api_parity.sh` with `FDOCK=target/release/fdock` and a Docker
   CLI. The existing `scripts/dev.sh bash` is the repository's privileged
   development environment when Docker is available.
3. Run `tests/e2e.sh`, `tests/e2e_api.sh`, `tests/e2e_net.sh`,
   `tests/e2e_build.sh`, `tests/e2e_plugin.sh`, `tests/e2e_checkpoint.sh` with
   CRIU, `tests/e2e_buildkit.sh`, both Swarm E2E suites, the existing
   live-index stress/DNS freshness suites and the Compose differential suite.
   Run
   `tests/e2e_rootless.sh` with working subordinate UID/GID helpers. Retain
   failures and investigate them; do not skip cases to close this checkpoint.
4. Exercise an already-running baseline shim with current CLI/API state
   changes and stop/remove, in addition to the controlled dual-lock tests.
   This is the supported upgrade case; arbitrary simultaneous old CLI
   configuration writers remain unsupported as previously documented.
5. Repeat `scripts/bench_store.py --containers 10 10000 --samples 30` and the
   reversed order on a host permitting its read-work probes, using separately
   built baseline/current release binaries and build provenance records.
   Record actual metadata-open/read counts, with the same output oracles.
6. Run `tests/e2e_macos.sh` on the supported macOS platform and close the
   inherited log-history deployment gates from their existing checkpoint.
   The older CLI >=100x objective remains unmet and requires its own unchanged
   numerical proof.
7. Check remote CI runner availability and execute the real workflow. An
   administratively failed, step-less job is not a code-validation pass.

No broad rollback is required. Keep the original goal and address the unmet
conditions above; completion requires their evidence.
