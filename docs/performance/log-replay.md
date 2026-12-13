# Engine API log replay

Baseline `b4696142e2f056df886c6a1b1329da8abe7da422`. The measured candidate changes
`src/api.rs`, `src/logs.rs` and `src/shim.rs`. SHA-256 of the unstaged source diff
from that revision was `07dfc9099891ff087fe8b87f13525b202ec131c1b8e85cdfc9c31a3c993ce8f4`.

## Goal and diagnosis

Finish four concurrent full histories within the old single-reader median at
500k and 2m records, with lower full-history server CPU, peak server RSS under
32 MiB, immediate first output and follow delivery, and byte-identical results.
Measure from Unix socket connect through EOF for the last reader.

At 500k rows with one reader, the initial three-trial median was 391.8 ms.
Selecting no records with `--until 1` still took 200.8 ms. This diagnostic
isolated scanning and parsing from most output costs. In a separate paired run,
batching alone cut the median from 384.9 to 216.5 ms and median client receive
calls from 268,564 to 3,226. Socket writes did not register in process syscw
on this kernel. Use client receive calls and CPU to check the transfer costs.

Each API reader reserves 16 KiB for output. Sparse non-follow results after
the first payload can wait until buffer flush or EOF. The normal JSON shape
decodes directly. Other shapes pay for a second parse to retain existing
semantics. Every byte still passes UTF-8 validation. Once a file contains
more lines than the requested suffix, the exact count no longer changes
selection. Full replay only needs to distinguish empty and nonempty histories.

## Reproduction

Run from the repository root on the candidate with fresh output paths.
Use the same release profile for both builds and run no other benchmark.

```sh
git archive b469614 | scripts/dev.sh bash -ec '
  mkdir /tmp/base
  tar -xf - -C /tmp/base
  cd /tmp/base
  cargo build --release --target-dir /src/target/log-base
'
scripts/dev.sh bash -ec '
  cargo build --release
  compare_logs() {
    python3 scripts/bench_logs.py --work-dir /tmp \
      --baseline target/log-base/release/fast-docker --baseline-revision b469614 \
      --candidate target/release/fast-docker --build-label "cargo build --release" \
      --concurrency 1,4 "$@"
  }
  compare_logs --rows 10000,500000,2000000 --trials 7 --output target/warm.json
  compare_logs --rows 500000 --trials 5 --cache evict-advisory --output target/evict.json
  compare_logs --rows 10000 --rotations 0 --stream stderr --timestamps --details \
    --since 1767225602 --until 1767225609 --tails 0,all --trials 3 --output target/filter.json
  compare_logs --rows 10000 --tails all --trials 24 --output target/first.json
  compare_logs --rows 500000 --tails 100 --trials 12 --cache evict-advisory --output target/tail.json
'
```

Docker Desktop Linux 7.0.14 aarch64, four CPUs, 8,320,299,008 bytes of VM
memory, overlayfs, rustc 1.100.1. Each trial starts a release service, pings
it once and releases one or four clients together. ABBA alternates the order.
The default warm run reads the files before each trial. Synthetic json-file
records mix both streams, Unicode, escapes, attributes and variable lengths
across three rotations and an active file. The 2m fixture is 347,797,434 bytes.
All 940 responses in 376 trials matched the independent wire digest and size.

## Results

Warm batch milliseconds, median [min, max] across seven trials per binary.
CPU is median server milliseconds across all readers in the trial, with 10 ms
accounting resolution. Concurrent readers share a trial.

| Rows | Tail | Readers | Before | After | CPU before / after |
| ---: | ---: | ---: | ---: | ---: | ---: |
| 10k | all | 4 | 18.10 [15.76, 22.51] | 5.92 [3.61, 7.47] | 30 / 10 |
| 500k | all | 1 | 388.48 [384.72, 390.62] | 143.77 [142.80, 145.04] | 380 / 130 |
| 500k | all | 4 | 698.76 [695.83, 730.72] | 164.90 [156.75, 167.58] | 1770 / 540 |
| 2m | all | 1 | 1544.60 [1518.32, 1638.77] | 574.12 [569.88, 593.96] | 1530 / 560 |
| 2m | all | 4 | 3127.50 [3041.64, 3330.55] | 730.81 [724.45, 836.77] | 7880 / 2460 |
| 2m | 100 | 4 | 84.86 [81.97, 112.63] | 32.12 [29.54, 44.15] | 310 / 100 |

At 2m rows and four readers, full replay reached 10.95 million records/s
from 2.56 million. Median first payload moved from 71.99 to 27.79 ms.
Maximum warm server VmHWM was 7.92 MiB before and 7.82 MiB after.
The small four-reader first payload moved from 0.79 to 0.93 ms in seven
trials and from 0.66 to 0.58 ms in 24 additional trials. Treat it as noisy.

After advisory eviction at 500k rows and four readers, full replay went from
766.51 to 185.03 ms over five trials. Tail 100 went from 21.30 to 11.98 ms
and from 20.96 to 11.10 ms in the separate 12-trial check. Guest read bytes
were 86,949,888 for both binaries. Host cache state is unknown.

## Verification and resumption

On ARM64, both revisions passed all 78 API and 128 CLI E2E cases. Use an
isolated data volume mounted at a short path such as `/d` for the store.
An overlay-backed temporary root failed nested overlay mounts and a long
volume path exceeded the attach socket path limit. Discard those setups
for runtime checks. Docker CLI 27.5.1 reported the same four parity failures
on both revisions (two restart conflicts, capabilities and resource warnings).

Reference checks, the bug ledger, Clippy with warnings denied and the release
build passed. Native `make check` had 585 passing tests, 20 ignored and one
failure. The B-33 pull test also failed on unmodified ARM64 because its index
generator puts amd64 first and can omit arm64. The cross-built amd64 B-33
test and all four new tests passed. The emulated amd64 compiler crashed
before a complete amd64 check. Run `make check` on native Linux amd64 and
compare `tests/compat/cli_api_parity.sh` with the same Docker CLI version
before declaring the full repository gate green.

The remaining tail cost includes mandatory full-file validation. Preserve
the invalid-prefix and rotation checks when measuring any future change.
Repeat both variants if the input, build or host changes. For small requests
report the spread and repeat first-payload measurements separately from
completion when they disagree.
