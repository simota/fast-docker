# Listing running containers among many stopped ones

## Goal and verdict

Store: **N = 10,000 containers, R = 10 running** (on one user network), the
rest exited. Each path below must be **≥ 100× faster** (median wall time, same
store, same machine) than at `51ad660`, with the lower bound of the 95%
bootstrap CI of the median ratio also ≥ 100×:

| Path | Verdict (3 runs, seeds 1–3) |
| - | - |
| CLI `fdock ps` (new process per call) | **achieved**: 124.0–126.9×, CI lower bounds 122.8–124.6× |
| Engine API `GET /containers/json` | **achieved**: 112.3–115.3×, CI lower bounds 111.4–114.3× |
| Embedded DNS, A query for a peer name from inside a container | **achieved**: 292.1–301.4×, CI lower bounds 282.3–297.8× |

Baseline cause: all three loaded and parsed every container (`config.json`,
`state.json`, `/proc` liveness) and then kept the running ones, so each call
cost O(N) (~77–80 ms at N = 10,000) however few containers ran. The DNS server
did this for every query.

## Results (`results/live-listing.json`)

Medians in ms; baseline 30 runs, candidate 200 runs per path, shuffled.
Outputs of both binaries compared before and after timing (ps and API rows
without the clock-dependent `Status`/`RunningFor`; DNS answer bytes).

| Run | Path | Baseline | Candidate (p90) | Speedup | 95% CI |
| - | - | - | - | - | - |
| N=10,000 seed 1 | cli | 78.95 | 0.637 (0.871) | 124.0× | 122.8–125.4 |
| | api | 76.94 | 0.685 (0.807) | 112.3× | 111.4–113.3 |
| | dns | 76.83 | 0.262 (0.351) | 293.6× | 289.3–298.1 |
| N=10,000 seed 2 | cli | 78.86 | 0.621 (0.865) | 126.9× | 124.6–128.1 |
| | api | 78.05 | 0.677 (0.784) | 115.3× | 114.3–116.5 |
| | dns | 77.75 | 0.258 (0.343) | 301.4× | 297.8–304.4 |
| N=10,000 seed 3 | cli | 79.61 | 0.632 (0.880) | 125.9× | 124.3–127.4 |
| | api | 78.26 | 0.685 (0.796) | 114.3× | 113.2–115.4 |
| | dns | 78.39 | 0.268 (0.367) | 292.1× | 282.3–306.6 |
| N=1,000 seed 1 | cli | 7.89 | 0.615 (0.688) | 12.8× | 12.6–13.0 |
| | api | 7.37 | 0.675 (0.778) | 10.9× | 10.7–11.2 |
| | dns | 6.78 | 0.252 (0.281) | 26.9× | 26.3–27.1 |

Candidate times are flat from N = 1,000 to 10,000: what remains is O(R) (per
row: image record loads, networks, mounts, rendering) plus process start.
Harness floor: `true` 0.174–0.181 ms, `fdock --version` 0.285–0.300 ms.
One-time live-index build on the first `ps` by the new version: 25.6–26.3 ms
at N = 10,000.

Environment: Docker Desktop 29.8.2 LinuxKit VM (kernel 7.0.14-linuxkit,
4 vCPU, aarch64), `scripts/dev.sh` container, store on the ext4 data volume,
release build.

The speedup is a property of the ratio N/R. With every container running
there is nothing to skip; `ps -a`, `?all=1`, `--latest` and `--last` still
load every container.

## What changed

1. **Live index** (`src/container.rs`, module `index`): `containers/.idx/r/<id>`
   (empty files) plus marker `r1`. `Container::update_state_in` (every
   state.json write, under the container's lock) adds the entry before writing
   a `running`/`restarting` state and removes it after writing any other
   state; `remove_dir_in` removes it with the container.
2. `list_live_in` loads only the indexed containers and keeps those
   `Container::live` accepts (`running()` or `restarting`), newest first. A
   store without the marker is indexed once by reading every state.json.
3. `ps` without `-a`/`-l`/`-n`, `GET /containers/json` without `all`, and the
   DNS server's peer list use `list_live`.

## Invariants

| Id | Statement | Evidence |
| - | - | - |
| L1 (completeness) | For every container directory `<id>` whose state.json status is `running` or `restarting`, `.idx/r/<id>` exists (once marker `r1` exists) | Every state write goes through `update_state_in` under the container's flock: entry added before a live state is written, removed only after a non-live state is written. **Tested**: differential property test with crash injection after each step (400 sequences); under real concurrency by `tests/compat/live_stress.py` |
| L2 (soundness) | `list_live_in` = `list_all_in` filtered by `Container::live`, same order | Follows from L1 (`load_in` only turns `running`/`restarting` into `exited`, never the reverse) and filtering every entry. **Tested**, not formally proven: `container::live_tests` |

Detection power (`tests/mutants_live.sh`): 9/9 mutants killed. Killed by the
differential property: entry written after the state, no migration,
unfiltered entries, unsorted output, no entry, entry removed while live,
`restarting` not indexed. `keep_entry_on_exit` and `stale_entry_on_rm` only
leave stale entries; the differential property passes on them (equivalent in
output) and `live_entries_follow_the_layout` kills them.

### Assumptions and known limits

- After marker `r1` exists, every state writer must maintain the index. An
  **older fdock** (CLI or `__shim`) that writes a running state after the
  upgrade leaves that container out of `ps`/API/DNS until a newer writer
  updates its state. Shims of containers already running at the first new
  `ps` are covered: they were indexed then, and old shims never remove
  entries. Deleting `containers/.idx/r1` rebuilds the index on the next call.
- Stale entries (a container whose process died without a state write) cost
  one load per call until its next state write or removal.

## Maintained conditions (base `51ad660` vs. candidate, same environment)

Binaries: baseline sha256 `1c15fa6d…aa02`, candidate `6869f6bf…246b`.

| Check | Result |
| - | - |
| `cargo clippy --all-targets -- -D warnings` | clean |
| `cargo test` | 100 passed, 2 ignored (includes `container::live_tests`, `container::lookup_tests`) |
| `tests/mutants_live.sh` | 9/9 killed |
| `tests/e2e.sh` / `tests/e2e_net.sh` | 128/0 and 34/0 on both |
| `tests/e2e_api.sh` | 57/9 on both, identical failing set |
| `tests/compat/cli_api_parity.sh` | 45/4 on both, identical failing set |
| `tests/compat/live_stress.py --seconds 90` | 2,702 lifecycle ops, 9,885,448 locked state checks (2,057,571 live), 0 violations; final `ps` equal to baseline |
| Write path, 80 shuffled pairs (base/cand median ratio) | `run --rm alpine true` 4.41 vs 4.49 ms, 0.982 [0.912, 1.076]; `run -d` + `stop -t 0` + `rm` 6.82 vs 7.00 ms, 0.974 [0.953, 1.010]: not resolved either way |

## Re-running

```sh
scripts/dev.sh bash        # then, inside:
git archive 51ad660 | (mkdir -p /tmp/base && tar -x -C /tmp/base) && (cd /tmp/base && cargo build --release)
cargo build --release
scripts/bench_live.py --baseline /tmp/base/target/release/fdock --candidate target/release/fdock \
    --root-parent /var/lib/fdock --containers 10000 --running 10 --seed 1 --output out.json
cargo test container::live_tests
tests/mutants_live.sh
tests/compat/live_stress.py --baseline /tmp/base/target/release/fdock --candidate target/release/fdock \
    --root-parent /var/lib/fdock --seconds 90
```
