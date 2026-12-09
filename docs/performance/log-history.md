# Log history scaling: investigation and verification

## Final measured outcome

**The defined numerical reader and writer milestones passed. Unrestricted completion is blocked by unavailable deployment/E2E gates.**

The final code commit is `8b4cb76f9692a715ffd3f80a0917b2ad622d93b3`, compared with original production code at `9e7ae88e7c5e04555f68ba1ffb794c47b756458d`. Both binaries contain identical ignored API and writer drivers. The baseline production implementation is unchanged. Subsequent documentation commits do not change these measured source files. See `results/final-source-manifest.json`, `results/baseline-final-drivers.patch`, the build records, and raw report binary hashes.

Final validation covers **360 API trials / 900 requests**, all independently matched by complete wire SHA-256, byte count, and selected record count, plus **60 writer trials / 30 million input rows** with every retained record checked. All writer trials issued 500,000 writes totaling 99,000,000 bytes before the unchanged retention policy discarded older records. The final code passes **83 regular tests in both debug and release**, Clippy with warnings denied, and the production release build. The two ignored tests are explicit benchmark drivers, invoked by the harnesses.

The candidate code CI run [48203873317](https://github.com/simota/fast-docker/actions/runs/48203873317) failed before either job ran a step; both runner IDs are zero. This repeats the original revision’s infrastructure failure and is not evidence that the source tests failed. No cause can be established from the returned job data. Privileged CLI/API parity, container and macOS E2E, and deployment security-label behavior remain unverified.

A subsequent remote read found [PR #2](https://github.com/simota/fast-docker/pull/2) merged into main at `e6984107a82501e67fc753966f173303fb63ee2f` during this task. Its entire tree (`c1b7ae770607367962fac0b86ffc073c84b7c19c`) is identical to the measured code tree. This existing integration is preserved; the evidence and runbook are submitted separately. The merged main [CI run 48204042275](https://github.com/simota/fast-docker/actions/runs/48204042275) likewise failed with runner ID zero and no steps. Merge status does not change the unverified quality-gate verdict. Deployment status was not checked.

### Environment and workload

- Linux 6.18.64 x86_64, AMD EPYC 9V74, nine visible/affinity CPUs, MemTotal 10,206,448 KiB (about 9.73 GiB), no swap, normal soft/hard RLIMIT_NOFILE 16384. CPU/memory cgroup quota files are unavailable; no claim of exclusive host CPU allocation is made.
- Rust 1.100.1, identical release optimization settings, unchanged dependency versions, separate build directories. Candidate adds the already present xattr 1.7.0 as a direct dependency.
- ext4 workspace storage. The same four physical JSON log files are used by both variants in each main scenario. Inputs mix ASCII, Japanese, emoji, escaping, stdout/stderr, and attributes. They are deterministic synthetic application logs motivated by the existing 500k-line heavy workload, not captured production traffic.
- 10k / 500k / 2m rows occupy 1,739,006 / 86,949,370 / 347,797,434 bytes. Tail 100 returns the same 100 records and 10,440 framed bytes in the large main scenarios.
- Fresh server per trial, API ping for readiness, no log-request warmup, one/four simultaneously released clients, repeated ABBA order. Seven trials per variant/scenario for warm reads, five for eviction reads, five for each writer configuration.
- Measure request send to first **log payload** and EOF over preconnected socketpairs using the real Compose/Engine API processing path. Main/CLI/rootless initialization, listener/connect, a real container process, and macOS forwarding are outside this measurement.
- API CPU uses 10-ms process accounting ticks. RSS is post-exec process VmHWM; it excludes kernel page cache and client RSS. Response samples at concurrency four share a trial and are not four independent experiments. No p95/p99 or confidence-interval claim is made from these sample counts.

### Warm-cache response times

Values are milliseconds, median [minimum–maximum], retaining every observation. C1 has seven response observations; C4 has 28 observations within seven independent trials. The reduction is `(before − after) / before`, comparing like workloads only.

| Rows | Tail | Readers | Completion before | Completion after | Reduction | First payload before | First payload after |
| ---: | --- | ---: | ---: | ---: | ---: | ---: | ---: |
| 500,000 | 100 | 1 | 383.57 [233.97–562.67] | 45.42 [43.71–78.93] | 88.16% | 336.32 [186.76–515.60] | 45.30 [43.58–76.36] |
| 500,000 | 100 | 4 | 368.76 [313.08–605.09] | 57.22 [43.64–84.28] | 84.48% | 321.94 [264.34–551.37] | 56.67 [43.41–84.09] |
| 500,000 | all | 1 | 936.85 [821.41–1,058.65] | 818.90 [677.07–945.85] | 12.59% | 143.98 [131.69–371.91] | 47.26 [44.99–52.25] |
| 500,000 | all | 4 | 1,154.76 [843.27–1,424.63] | 992.21 [802.54–1,257.18] | 14.08% | 280.99 [207.84–411.81] | 48.89 [43.16–84.97] |
| 2,000,000 | 100 | 1 | 1,123.97 [855.41–2,192.82] | 182.24 [177.70–188.78] | 83.79% | 915.98 [644.39–1,950.53] | 182.17 [177.62–188.72] |
| 2,000,000 | 100 | 4 | 1,658.61 [1,340.22–2,791.92] | 199.00 [169.04–275.19] | 88.00% | 1,468.46 [1,145.71–2,566.85] | 198.84 [168.93–275.03] |
| 2,000,000 | all | 1 | 4,346.44 [3,688.78–4,566.72] | 3,340.81 [3,097.93–3,460.02] | 23.14% | 1,201.28 [789.10–1,663.53] | 193.68 [174.96–232.14] |
| 2,000,000 | all | 4 | 4,952.00 [4,535.26–6,911.33] | 3,567.81 [3,181.79–3,985.68] | 27.95% | 1,841.31 [1,315.78–3,243.74] | 183.17 [170.65–279.07] |

### Warm-cache resource limits

CPU is the entire server process’s median CPU time per trial, including all four requests at C4. RSS below is the **maximum** observed process peak across the seven trials. Full median/min/max data remain in the raw report.

| Rows | Tail | Readers | CPU before ms | CPU after ms | Maximum RSS before MiB | Maximum RSS after MiB |
| ---: | --- | ---: | ---: | ---: | ---: | ---: |
| 500,000 | 100 | 1 | 370.00 | 40.00 | 167.887 | 5.855 |
| 500,000 | 100 | 4 | 1,350.00 | 230.00 | 656.027 | 6.117 |
| 500,000 | all | 1 | 920.00 | 810.00 | 167.750 | 5.820 |
| 500,000 | all | 4 | 4,330.00 | 3,900.00 | 656.324 | 6.273 |
| 2,000,000 | 100 | 1 | 1,100.00 | 170.00 | 655.945 | 5.840 |
| 2,000,000 | 100 | 4 | 5,780.00 | 810.00 | 2609.145 | 6.133 |
| 2,000,000 | all | 1 | 4,240.00 | 3,280.00 | 656.098 | 5.871 |
| 2,000,000 | all | 4 | 19,150.00 | 14,120.00 | 2609.230 | 6.438 |

All 45 checks in `results/acceptance-warm.json` pass. The largest candidate RSS across all 84 warm trials is **6.4375 MiB**, under the predeclared 32-MiB limit. Large tail completion medians are 11.84–16.21% of baseline, below the 50% target. Full-history completion/CPU stay below baseline, satisfying the 110% ceiling. For 10k rows, tail C1/C4 completion changes from 4.290/7.156 ms to 1.485/1.816 ms, and full-history C1/C4 from 19.413/29.650 ms to 15.951/22.503 ms.

For 2m rows, full history, C4, correctly completed record throughput has a per-batch median of **1,399,991 → 2,121,981 records/s (+51.57%)**. Batch completion medians are 5714.321 → 3770.061 ms; these use completion of every request, not the median individual response. Do not substitute one metric for the other.

The clients do substantial work: at the same candidate condition, summed client CPU is 10.132 CPU-s, server CPU 14.120 CPU-s, and batch time 3.770 s (medians). The corresponding ratio-of-medians estimates are 2.687 client and 3.745 server cores, with nine visible CPUs and separate client processes. This is consistent with nearly four busy server workers, but does not establish that the hash-validating load generator could never limit higher throughput. Results apply to this fixed validated client workload, not an uninstrumented client or a sustained arrival-rate capacity limit.

Tail logical I/O, including small metadata/control reads, stays below one complete scan plus 256 KiB/reader (observed extra about 83.2 kB). Full-history logical I/O is two complete scans plus about 242–244 bytes/reader. Counters are kept raw; per-FD I/O attribution was not measured. Every warm trial reports zero storage-read bytes. The second pass is a real additional memory/cache read, preserving pre-output UTF-8 error behavior.

### Guest page-cache eviction

Each owned fixture is fsynced and advised DONTNEED before timing. All variants then report the same storage-read counter: 86,949,888 bytes per 500k trial or 347,799,552 bytes per 2m trial, including block rounding. Concurrent readers share the same files/cache. These inputs fit in RAM; the second pass does not issue a second storage read in this matrix. This is guest page-cache eviction, **not a claim that host/device caches are cold**.

| Rows | Tail | Readers | Completion before ms | Completion after ms | Change in median |
| ---: | --- | ---: | ---: | ---: | ---: |
| 500,000 | 100 | 1 | 407.57 [269.26–879.71] | 66.50 [50.75–151.43] | -83.68% |
| 500,000 | 100 | 4 | 396.25 [291.61–538.51] | 87.04 [77.67–103.26] | -78.03% |
| 500,000 | all | 1 | 934.70 [808.61–1,055.51] | 947.60 [769.88–977.65] | +1.38% |
| 500,000 | all | 4 | 1,261.93 [857.43–1,525.07] | 997.85 [735.06–1,199.43] | -20.93% |
| 2,000,000 | 100 | 1 | 1,264.33 [1,054.24–2,061.04] | 217.86 [206.25–643.92] | -82.77% |
| 2,000,000 | 100 | 4 | 1,529.90 [1,286.99–2,906.22] | 242.62 [184.94–527.12] | -84.14% |
| 2,000,000 | all | 1 | 3,684.53 [3,523.55–6,052.71] | 3,063.50 [2,863.48–3,314.88] | -16.86% |
| 2,000,000 | all | 4 | 4,892.37 [3,890.21–6,691.16] | 3,623.83 [3,101.72–4,444.72] | -25.93% |

The unfavorable 500k/full/C1 result is retained: median completion is **1.38% slower**, with overlapping ranges and equal median server CPU (920 ms). It remains within the declared 10% constraint; there is no claim that every condition accelerates. All 80 eviction trials / 200 responses are correct. Histories larger than available page cache could pay two storage passes; that condition was not measured.

### Writer cost and retained-output correctness

Every trial consumes the same 500k × 128-byte stdin lines through 64-KiB calls to the real LogWriter, then flushes/drops it and waits for process exit. Input is warmed; output starts empty. No fsync was added to the product. This is a writer component boundary, not container-stdout E2E or durable-write latency. Every retained row, stream, timestamp structure, ordering, file boundary, and file set is checked after timing.

| Rotation size | Max files | Completion before ms | Completion after ms | CPU before/after ms | Post-exec maximum RSS before/after MiB |
| --- | ---: | ---: | ---: | ---: | ---: |
| disabled | 1 | 765.38 [627.19–889.28] | 682.67 [594.53–783.53] | 740.57 / 667.50 | 3.699 / 4.027 |
| disabled | 3 | 758.70 [644.42–787.48] | 614.00 [557.83–802.15] | 744.93 / 608.64 | 3.766 / 4.074 |
| 10 MiB | 1 | 637.16 [610.51–710.01] | 602.29 [545.31–734.62] | 600.79 / 590.91 | 3.719 / 4.242 |
| 10 MiB | 3 | 625.27 [586.26–814.88] | 585.80 [555.85–632.29] | 621.58 / 579.50 | 3.754 / 4.113 |
| 64 KiB | 1 | 1,090.73 [1,008.84–1,326.03] | 579.39 [556.65–763.23] | 728.40 / 574.09 | 3.723 / 4.355 |
| 64 KiB | 3 | 737.16 [692.46–797.70] | 675.43 [616.82–747.90] | 686.40 / 651.47 | 3.750 / 4.016 |

The declared normal writer constraints pass (`results/acceptance-writer.json`); the separately reported frequent-rotation condition also shows no median regression. Candidate writer RSS is about 0.25–0.63 MiB higher by configuration maximum, still below 4.36 MiB overall. Each variant writes the same 99,000,000 logical bytes with the same 500,000 write calls per trial, and kernel-accounted write bytes match within each configuration. These are whole-binary comparisons: especially for rotation disabled, observed speed changes cannot be attributed specifically to inode replacement. Instruction layout/compiler effects and run variability were not isolated.

### Rotation and descriptor-pressure boundary

Both matrices below use 2m rows in **100 files** (99 rotations plus active), three trials per variant/scenario, warm cache, and identical final binaries. They are separate from the four-file main matrix. The descriptor limit changes between rows, never between variants within a row.

| Server soft FD limit | Tail | Readers | Completion before/after ms | Maximum RSS before/after MiB |
| ---: | --- | ---: | ---: | ---: |
| 16384 | 100 | 4 | 1,293.03 / 219.40 | 2913.633 / 6.211 |
| 16384 | all | 4 | 4,578.19 / 3,600.90 | 2913.422 / 6.109 |
| 32 | 100 | 4 | 1,187.69 / 972.34 | 2913.562 / 2913.961 |
| 32 | all | 4 | 4,551.81 / 4,085.31 | 2913.531 / 2913.957 |

All 120 requests across these two matrices are correct. At limit 32, requests that cannot reserve snapshots intentionally use the old buffering reader, reaching about **2.85 GiB** at C4. The memory improvement is conditional on the reservation, not universal. The reservation is conservative (up to 100 slots per history request), capped at one quarter of the soft descriptor limit and 1024 process-wide slots; it is not an OS reservation. A low-limit/high-concurrency deployment must not assume the 32-MiB main result.

Another 80 release-mode requests check 99 rotations with tail 0/1/100/all at limit 32. A further 80 check stdout/stderr selection, timestamps, details, and since/until after tail selection. All match complete wire oracles. Unit tests cover corruption, partial UTF-8 and log records, missing files, truncation, cancellation, concurrent rotation, follow identity, reservation release, ACLs, and failure cleanup.

Open snapshot descriptors keep unlinked old log inodes allocated until replay/follow-history completes or the reader is cancelled. Slow consumers plus continuing rotation can therefore retain more filesystem space than the normal configured retention. There is no extra spool, but this additional lifetime is a real disk-space tradeoff. Its long-duration peak was not measured. Attribute-restoration failures keep the old writer active and can exceed max-size; supported-file permissions/visible attributes are preserved, but hidden trusted/SELinux behavior needs a supported deployment environment.

### Process improvements tested during this task

| Observed problem | Rule applied to subsequent work | Evidence and status |
| --- | --- | --- |
| HTTP headers precede expensive log work | Define first-result latency at the first log byte, and also measure EOF | Used throughout final matrices; adopted |
| A reverse-only read would skip corruption checks | Specify malformed-prefix behavior before changing access patterns | UTF-8/partial/filter regression tests and full-wire checks pass; adopted |
| Late EMFILE fallback timed out under concurrency | Reserve before retaining descriptors; stress low limits and release follow reservations | Failed attempt retained, then corrected debug and final release matrices pass; adopted with documented RAM fallback |
| Shared Cargo output reused a wrong revision | Separate target directories; verify test lists, source manifests and executable hashes | Final pair has distinct hashes and 57/83 regular tests; adopted |
| Sandbox-root filesystem was mistaken for fixture filesystem | Record the containing mount and verify cache effects with I/O counters | ext4 identified; all eviction reads confirmed; adopted |
| wait4 RSS masked a small writer footprint | Record post-exec VmHWM separately from lifetime child usage | wait4 reports a roughly 17.28-MiB inherited floor while writer VmHWM is 3.7–4.36 MiB; adopted |
| ACL fixture assumed an unmapped UID | Check concrete namespace capabilities before selecting identities | Real ACL byte preservation/removal tested with mapped identities; distinct-user access still unverified in this namespace |

No threshold was relaxed to pass a result. Failed attempts, intermediate measurements, raw outliers, build corrections, and remaining limitations are retained. Full replay still parses and transmits every selected record, while tail still scans all bytes for compatibility; further changes would need a new measured objective, not an extension of this completed numerical milestone.


## Scope and source state

The starting revision is `9e7ae88e7c5e04555f68ba1ffb794c47b756458d`.
All 91 tracked files were retrieved at that revision, verified against their Git
blob hashes, and used to reconstruct the exact original commit and tree. The
initial worktree was clean. No existing user changes were present.

The project provides Docker-compatible CLI and Engine API operations without
a mandatory resident daemon. Important paths include container creation/start,
exec, Compose, image pull/build/transfer, and logging. The CLI, Engine API,
attach history, and Compose share `logs::read`. This investigation targets the
log-history path; its results do not describe container startup, registry
network traffic, or macOS host/VM forwarding.

## Initial candidates (not yet measured)

| Candidate | User impact | Source evidence | Main risk |
| --- | --- | --- | --- |
| Log-history buffering | Every log query, including small tails, can retain the entire history before its first payload | `src/logs.rs`: `Vec<String>`, `read_to_string`, initial `read_line` collection | Tail/filter order, corruption checks, rotation, follow |
| Repeated image metadata loading | Large image/tag inventories can make listing and summaries expensive | `src/image.rs`: `list`/`load`, descriptor queries reload repositories | Freshness and image identity |
| API archive staging | Large export/cp-out requests can create a temporary tar and then read it into memory | `src/api.rs`: export and archive handlers | Rootfs lifetime, child processes, errors during streaming |

The log candidate is common to four user-facing flows and directly matches the
existing 500,000-line heavy benchmark. The numerical goal below was recorded
after the unchanged implementation was measured, before changing production code.

## Measurement safeguards

- Same generated physical files, response content, stdout/stderr selection,
  timestamps, attributes, and tail semantics for both implementations.
- Verify the entire framed response against an independently generated SHA-256
  and byte count. Failures and incomplete responses are never throughput.
- Measure the first **log payload**, not the HTTP headers sent before log work.
- Use fresh server processes for comparable peak RSS, report startup separately,
  and retain all trials including unfavorable observations.
- Use an isolated `FDOCK_ROOT`; never delete existing containers or images.
- Run performance measurements sequentially, without simultaneous builds.
- Report the transport and build mode. The restricted-host driver uses the
  production HTTP connection path over already-connected socketpairs, as
  Compose does. It excludes CLI/rootless initialization and listen/connect.
- The fixture directory is on the workspace ext4 mount (`/dev/vdb`), reported
  by `stat -f` as `ext2/ext3`. The sandbox root is tmpfs, but that is not the
  fixture filesystem. The initial narrative confused these; raw mount records
  were correct. Warm-cache measurements do not establish cold-storage latency.

## Quality conditions

Tail counts raw records before JSON parsing, time filters, and stream selection.
Current-file UTF-8 errors must still be detected before any payload, including
errors outside the requested tail. A corrupt rotated file is omitted as a whole.
Current partial records are retained for follow but excluded from initial
history; rotated final records without a newline are included. Rotation gaps,
the existing 99-rotation limit, early consumer cancellation, and the initially
opened current inode must retain their behavior.

## Available environment and gates

The workspace initially had no Rust or Docker installation. Rust 1.100.1 was
installed under the workspace from official distribution archives, with SHA-256
checks against the stable manifest dated 2026-11-27. Dependency versions are
unchanged; the candidate also declares the already locked transitive
`xattr 1.7.0` as a direct Linux dependency. The release profile remains
opt-level 3, fat LTO, codegen-units 1.
The test executable has Rust's test-harness panic behavior; do not call it a
measurement of production-binary startup.

The original 57 unit tests and `cargo clippy --all-targets --locked -- -D warnings`
passed. Added regression tests initially could not create fixtures because the
isolated execution environment lacked its default temporary directory. Test
runs now explicitly create and use `target/test-tmp` via `TMPDIR`; this is a
test-environment correction, not a production-code fix.

The existing CI run `48194027613` failed before any steps. Re-running its check
job produced attempt 2, job `147932631378`, again with no steps and no assigned
runner. The specific cause is not available from the supported connector.
Privileged container E2E, Docker CLI parity, and macOS validation remain pending.

## Baseline and goal fixed before implementation

`results/baseline.json` contains 36 successful trials, with three trials per
scenario. Every response matched the independent wire hash and byte count.
The workload has 10,000, 500,000, and 2,000,000 mixed records in four files,
tail 100/all, and one/four simultaneous readers. File cache is warmed before
each trial. These initial medians establish the wall; the final comparison
will remeasure both binaries in alternating order on identical files.

| Records | Tail | Readers | First payload median ms | Completion median ms | Peak server RSS median MiB |
| ---: | --- | ---: | ---: | ---: | ---: |
| 500,000 | 100 | 1 | 373.841 | 421.694 | 168.18 |
| 500,000 | 100 | 4 | 377.026 | 426.317 | 650.31 |
| 2,000,000 | 100 | 1 | 683.413 | 976.877 | 656.45 |
| 2,000,000 | 100 | 4 | 1590.022 | 1784.458 | 2609.45 |
| 2,000,000 | all | 1 | 1061.787 | 4081.003 | 656.24 |
| 2,000,000 | all | 4 | 1948.881 | 5259.103 | 2609.50 |

Increasing history from 500k to 2m multiplies resident memory by approximately
four even when the selected response still contains exactly 100 records. Four
concurrent requests multiply that storage again. The measured logical input
reads cover the entire history. Together with the allocation/collection sites
in `logs::read`, this identifies whole-history materialization as the scaling
wall, rather than HTTP headers or the size of the requested response.

### Acceptance conditions

- Primary: maximum observed server RSS at most 32 MiB for the fixture's fixed
  record-size distribution across 10k/500k/2m records, tails 100/all, concurrency 1/4. Memory must
  depend on individual record size, bounded buffers, and retained file handles,
  rather than total history bytes or the requested tail count.
- Primary: tail-100 completion medians at most 50% of the paired baseline for
  both 500k and 2m histories, concurrency 1/4.
- Constraint: full-history completion and server CPU medians at most 110% of
  their paired baseline for 500k/2m, concurrency 1/4. Small-input latency must
  not exceed baseline by more than the larger of 10% or 2 ms.
- Constraint: all work and corruption checks remain; all responses must match
  the oracle. No errors, partial responses, or skipped data count as success.
- Explicit I/O budget: full replay may read data twice to preserve pre-output
  validation; tail selection may add at most 256 KiB to one complete scan per
  request in this workload. No cache or persistent index is introduced.
- Explicit descriptor budget: at most the existing 99 rotations plus the
  current file per reader, and release unneeded older snapshots while selecting
  a finite tail. Record the descriptor tradeoff and stress the rotation limit.
- Quality gates: original and new unit tests, Clippy, production release build,
  end-to-end API response checks, malformed input, partial/follow/rotation, and
  cancellation. Privileged CLI/API parity and platform E2E remain required for
  unrestricted deployment approval; their absence cannot be called success.

The correctness-driven rotation replacement adds a writer constraint, recorded
before the first writer timing: for the same 500,000 fixed 128-byte input rows,
no-rotation and 10-MiB rotation workloads with max-file 1/3 must keep median
completion and writer-process CPU within 110% of baseline, with post-exec RSS
at most 32 MiB. Use five alternating trials per variant/configuration. Also
measure frequent 64-KiB rotation separately to expose metadata-operation costs;
do not merge it with the 10-MiB workload or hide its unfavorable results. This
does not replace or relax any original reader goal.

## Decisions before implementation

An unvalidated reverse seek was rejected: it would omit UTF-8 validation of the
current-file prefix and turn some existing failures into successful responses.
The chosen hypothesis is to validate/count each file with a reusable fixed-size
buffer, retain file identities rather than every line, select the requested
suffix, then parse and emit it incrementally. Keeping a file open preserves its
identity across rename; evicting no-longer-needed finite-tail snapshots limits
handles. Expected benefits are fewer allocations, no retained history-sized
strings, and no deallocation pause after the last payload. A second read is an
explicit cost for full replay. Adopt only after same-work correctness and the
acceptance conditions above pass.

## Working rules under evaluation

1. Test the actual payload boundary before choosing a latency metric. Applied:
   HTTP-header TTFB would hide this bottleneck; the harness measures log data.
2. Establish malformed-input behavior before changing access patterns. Applied:
   prefix UTF-8 validation rules out a superficially faster suffix-only read.
3. Probe concrete runtime capabilities once and distinguish unavailable
   infrastructure from code failures. Applied: normal socket listeners are
   unavailable, but anonymous socketpairs used by Compose are available.
4. Preserve failed validation attempts and correct their cause before measuring.
   Applied: fixture-directory setup is recorded separately from code behavior.

## Correctness-driven implementation revisions

The first streaming implementation passed the stable-file tests, but review
identified two resource/concurrency cases that required revision before timing:

- Single-file rotation used in-place truncation, which could erase an already
  validated inode before replay. It now prepares a new file in the same
  directory, preserves mode/uid/gid, and atomically replaces the path. Existing
  readers retain the original inode. An externally shortened snapshot returns
  `UnexpectedEof` instead of reporting a short replay as successful.
- Simply reacting to `EMFILE` after retaining many descriptors was insufficient:
  a 99-rotation, four-reader, soft-limit-32 API check timed out. This failed
  candidate is preserved in `results/fd-pressure-debug.json`. Before opening
  snapshots, a process-wide reservation now limits retained handles to the
  smaller of one quarter of `RLIMIT_NOFILE` and 1024. Requests that cannot reserve
  their worst-case file count use the original reader before retaining handles.
  This limits our own descriptor pressure; it is not an OS reservation and does
  not guarantee availability against unrelated descriptor users. Followers
  release their history reservation and retain only two slots for inode changes.

After this revision, 96 paired correctness trials / 240 API requests passed at
soft limit 32, with 99 rotations, 100/10k records, tails 0/1/100/all, and one/four
readers. `results/fd-pressure-fixed-debug.json` deliberately compares different
build profiles for correctness only; **its timing values are not performance
evidence**.

### Explicit remaining tradeoffs

The fallback preserves existing functionality under low descriptor budgets but
also restores the original history-sized memory cost. The snapshot memory
improvement is therefore conditional on obtaining its descriptor reservation;
it is not a universal bounded-memory guarantee for low-limit/high-concurrency
environments. The original primary scenarios and numerical goals remain
unchanged and will be measured under the recorded normal limit (16384).

Open descriptors keep unlinked rotated inodes alive until replay finishes or is
cancelled. This can temporarily retain extra filesystem space during rotation,
especially with a slow consumer. No data spool/cache/index is introduced. In the
static benchmark both variants use the same existing input files; no extra copy
is moved into another file or filesystem to hide process RSS. External same-inode overwrite is not a
supported snapshot guarantee; ordinary engine rotation now replaces the inode.

The writer's replacement requires creating a file in its log directory. If
preparation fails, it removes its temporary file and keeps the old writer open
instead of discarding incoming logs; a failed rotation can exceed max-size.
Mode, ownership, and readable extended attributes are restored before the
replacement is published. Inherited access ACLs must be removed before chmod
can widen their mask, and the previous access ACL restored before other
attributes. Attribute restoration failures leave the previous writer active.
SELinux and privileged/trusted attributes still require deployment-environment
validation; an unprivileged process cannot inspect attributes hidden by the OS.

Both follow implementations record the inode of the file actually opened,
rather than the earlier path stat. This prevents a second rotation between stat
and open from causing the same opened file to be replayed twice. Apart from this
limited race fix, the descriptor-pressure fallback retains the old reader.

## Measurement-method corrections applied before final comparison

- A shared Cargo target directory reused the baseline test executable for a
  candidate test invocation. The identical binary SHA and 57 rather than 78
  regular tests exposed this before performance comparison. The mislabeled
  validation remains in `results/build-validation.json`; it is superseded by
  `results/build-isolation-correction.json`. Final builds use separate target
  directories, test-list checks, source manifests, and distinct binary hashes.
- Filesystem claims now use the mount containing the actual fixture. The
  workspace is ext4, while only the sandbox root is tmpfs. This was a narrative
  error, not a change to the measured files. An eviction probe applies fsync
  and `POSIX_FADV_DONTNEED` to the owned fixture outside request timing. Both
  variants then report 1,753,088 storage-read bytes for the same 1,739,006-byte
  four-file fixture. Final cold-cache comparisons remain separate from warm
  results and describe guest page-cache eviction, not physical-device caches.
- Writer memory now includes post-exec `/proc/self/status` VmHWM. `wait4` peak
  RSS remains separately reported because it can include pre-exec inherited
  memory and obscure the small writer's footprint.
- The intermediate 500k comparison (`results/pre-attributes-comparison.json`)
  validates the reader hypothesis, but predates the attribute/follow fixes and
  is not the final integrated performance result.
- The first integrated ACL tests failed while creating fixtures with `EINVAL`,
  before reaching rotation: `/proc/self/uid_map` exposes only `1000 0 1`, so
  `owner + 1` was not a mapped user. Fixtures now select a distinct mapped UID
  when available, or a named owner entry in a single-UID namespace. The latter
  verifies exact ACL inheritance/removal and byte preservation, not a second
  user's effective access. EACCES, EPERM and I/O failures remain errors; only
  filesystem-level EOPNOTSUPP means that no xattrs/ACL can be inherited.

## Reproduce the comparison

Use Linux, Python 3.11 or later, and the same Rust toolchain for both builds
(measured here with Rust 1.100.1). Allow at least 4 GiB of available RAM for the
four-reader 2m baseline plus fixture/cache/client overhead. The main matrix uses
the current soft descriptor limit, recorded in the report; the measured normal
limit was 16384. Do not run builds or other benchmarks at the same time.

From the candidate checkout, make a separate original worktree and apply only
the two identical ignored measurement drivers. Do not share Cargo target
directories between worktrees:

```bash
git worktree add --detach ../fdock-before 9e7ae88e7c5e04555f68ba1ffb794c47b756458d
git -C ../fdock-before apply "$PWD/docs/performance/results/baseline-final-drivers.patch"
mkdir -p target/test-tmp target/log-measurements
export TMPDIR="$PWD/target/test-tmp"

CARGO_TARGET_DIR="$PWD/target/measure-before" cargo test \
  --manifest-path ../fdock-before/Cargo.toml --locked --release --no-run \
  --message-format=json > target/log-measurements/before-build.jsonl
CARGO_TARGET_DIR="$PWD/target/measure-after" cargo test \
  --locked --release --no-run --message-format=json \
  > target/log-measurements/after-build.jsonl

FDOCK_BENCH_BEFORE=$(python3 -c 'import json,sys; print(next(x["executable"] for l in open(sys.argv[1]) if (x:=json.loads(l)).get("reason")=="compiler-artifact" and x.get("executable") and x["target"]["name"]=="fdock" and x["profile"]["test"]))' target/log-measurements/before-build.jsonl)
FDOCK_BENCH_AFTER=$(python3 -c 'import json,sys; print(next(x["executable"] for l in open(sys.argv[1]) if (x:=json.loads(l)).get("reason")=="compiler-artifact" and x.get("executable") and x["target"]["name"]=="fdock" and x["profile"]["test"]))' target/log-measurements/after-build.jsonl)
sha256sum "$FDOCK_BENCH_BEFORE" "$FDOCK_BENCH_AFTER"
"$FDOCK_BENCH_BEFORE" --list
"$FDOCK_BENCH_AFTER" --list

python3 scripts/bench_logs.py \
  --baseline "$FDOCK_BENCH_BEFORE" --candidate "$FDOCK_BENCH_AFTER" \
  --test-server --socketpair --rows 10000,500000,2000000 \
  --tails 100,all --concurrency 1,4 --trials 7 --cache warm \
  --work-dir target --output target/log-measurements/warm.json \
  --baseline-revision 9e7ae88e7c5e04555f68ba1ffb794c47b756458d \
  --candidate-revision "$(git rev-parse HEAD)" \
  --build-label 'same locked release profile and Rust toolchain; separate target directories'

python3 scripts/bench_log_writer.py \
  --baseline "$FDOCK_BENCH_BEFORE" --candidate "$FDOCK_BENCH_AFTER" \
  --rows 500000 --max-sizes 0,10485760,65536 --max-files 1,3 --trials 5 \
  --work-dir target --output target/log-measurements/writer.json \
  --baseline-revision 9e7ae88e7c5e04555f68ba1ffb794c47b756458d \
  --candidate-revision "$(git rev-parse HEAD)" \
  --build-label 'same locked release profile and Rust toolchain; separate target directories'
```

Both hashes must identify the intended different source states. The baseline
contains 57 regular tests and two ignored drivers; the candidate contains 83
regular tests and the same two drivers. Run ordinary tests and Clippy as well
as compiling the ignored drivers. The scripts refuse to overwrite reports;
use a new output filename for each run.

For the cache-eviction matrix, use `--cache evict-advisory`, 500k/2m rows, and
five trials per binary/scenario, retaining the other main parameters. Interpret
the reported `read_bytes` rather than assuming the advisory succeeded or that
the underlying host/device caches were empty. For descriptor pressure, change
only `--server-nofile 32`, use `--rotations 99`, and save a separate report.
For both 99-rotation tables use `--rows 2000000 --trials 3 --tails 100,all
--concurrency 1,4 --cache warm --rotations 99`; add `--server-nofile 32` only
to the low-limit comparison. Normal-limit results must remain a separate report.

On a supported privileged host, the API harness also accepts production
executables without `--test-server --socketpair`; that adds real listener and
client-connect setup. Rebuild both production executables equivalently and
record the changed scope. Do not mix those results with this socketpair matrix.

## Resume checkpoint

The evidence branch is `perf/log-history-evidence`; measured production code is
commit `8b4cb76f9692a715ffd3f80a0917b2ad622d93b3`, integrated by PR #2 at
`e6984107a82501e67fc753966f173303fb63ee2f` with an identical tree. The original
baseline is `9e7ae88e7c5e04555f68ba1ffb794c47b756458d`. Main numerical gates and local
quality gates are complete. Full completion is blocked by the deployment gates
listed above; low-descriptor memory fallback is an explicit measured limitation.

1. Compare current source and binary hashes against `results/final-source-manifest.json`,
   `results/final-baseline-build.json`, and `results/final-candidate-build.json`.
   The aggregate final evidence is `results/final-validation-summary.json`.
2. Make the repository's CI runners available and run the existing workflow.
   Do not repeatedly rerun jobs with no runner/steps without new infrastructure
   evidence. Preserve their actual outcome; the failure cause is currently unknown.
3. On an isolated supported Linux host with Docker CLI and required privileges,
   run the existing `tests/compat/cli_api_parity.sh`, container/API E2E, and
   production logging/rotation checks. Use `scripts/dev.sh` as documented by the
   repository when appropriate. Confirm ACL/security-label behavior under the
   deployment's actual identities and policy.
4. Run `tests/e2e_macos.sh` on supported macOS/Apple Silicon before claiming that
   platform validated. Confirm continuous writes, slow readers and retained-inode
   disk-space behavior for the intended operational workload.
5. If code, compiler, data or resource conditions change, rerun both variants
   with the same harness; do not compare a new candidate against a stale baseline.
   Otherwise retain the completed normal/cold/writer measurements and do not
   restart investigation from a smaller goal.

Rejected approaches remain rejected: suffix-only reads without prefix validation,
late descriptor fallback that can starve concurrent readers, a shared Cargo
output directory, interpreting root tmpfs as the fixture mount, counting headers
as usable log results, or treating wait4's inherited RSS as writer-only memory.
