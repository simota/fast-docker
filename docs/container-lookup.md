# Container lookup with many containers

## Goal and verdict

Resolving one container by reference (name, full ID, short ID) with
**N = 10,000 containers** in the store must be **≥ 100× faster** (median wall
time, same store, same machine) than at `e6984107`, for both front ends:

| Front end | Verdict |
| - | - |
| Engine API `GET /containers/{ref}/json` | **achieved**: 297–351× for hits, 232× for misses (lower 95% CI bound ≥ 181×) |
| CLI `fdock inspect REF` (new process per call) | **not achieved**: 78–81× for hits, 64× for misses |

Baseline cause: `container::find` loaded and parsed every container
(`config.json` + `state.json` + `/proc` liveness) on every lookup, so every
command that names a container cost O(N) (~155 ms at N = 10,000).

## Results (`docs/container-lookup-results.json`)

N = 10,000 (9,999 cloned `created` containers + target, newest). Baseline 30
runs, candidate 200 runs per key, interleaved in random order; outputs of both
binaries compared byte-for-byte before timing. Medians in ms.

| Mode | Key | Baseline | Candidate (p90) | Speedup | 95% CI |
| - | - | - | - | - | - |
| api | name | 153.56 | 0.483 (0.919) | 318.0× | 298–336 |
| api | full ID | 156.89 | 0.447 (0.795) | 351.4× | 330–373 |
| api | short ID | 153.25 | 0.516 (0.868) | 297.1× | 281–311 |
| api | missing | 149.60 | 0.645 (1.000) | 231.9× | 181–291 |
| cli | name | 157.46 | 2.019 (2.685) | 78.0× | 74–82 |
| cli | full ID | 155.61 | 1.914 (2.727) | 81.3× | 78–85 |
| cli | short ID | 166.39 | 2.082 (2.885) | 79.9× | 76–83 |
| cli | missing | 163.56 | 2.559 (4.123) | 63.9× | 60–77 |

Harness floor (same harness): `true` 1.009 ms, `fdock --version` 1.371 ms.
One-time index build on the first lookup by the new version: 472 ms at N = 10,000.

Environment: 4 vCPU Linux 6.18 VM, ext4, release build (`lto = "fat"`),
private mount namespace with cgroup2 at `/sys/fs/cgroup`.

### Why the CLI stops short of 100×

For 100× the CLI needs ≤ ~1.57 ms per call. On this machine, spawning a
hello-world Rust binary through the same harness takes ~1.37–1.5 ms, and
`fdock --version` 1.37 ms, so a zero-work fdock would reach at most
157 / 1.37 ≈ 115×. The remaining in-process cost (medians, 100 runs)
is: clap parse 185 µs, boot checks 42 µs, lookup 117 µs, inspect JSON 167 µs,
print ~50 µs, mostly first-touch page faults (~240 minor faults vs 79 for
hello world). Closing the gap needs a different CLI front end (no clap/serde
on the hot path) or a resident process, neither of which was done. This is a
limit of the current process model on this machine, not a proof that 100× is
impossible.

## What changed

1. **Lookup index** (`src/container.rs`, module `index`), under
   `containers/.idx`: `n/<name>/<id>` and `p/<id[..3]>/<id>` (empty files),
   plus marker `v1`. `find_in` checks: exact ID directory, name entries, then
   one ID-prefix shard (prefixes shorter than 3 characters list the
   containers directory). Each candidate is loaded and checked against its
   `config.json`, so stale entries are harmless.
2. **Deferred clap subcommands** (`#[command(defer = true)]` on every
   `Subcommand` enum): only the invoked subcommand's arguments are built.
   CLI startup went from ~0.5 ms to ~0.2 ms of argument parsing.
3. `inspect::container` loads the image record once instead of twice.

Unchanged and still O(N): `ps`, `create`/`rename` name-conflict checks,
`generate_name`, prune, network inspect.

## Invariants

| Id | Statement | Evidence |
| - | - | - |
| I1 | A container directory's name equals the `id` in its `config.json` | By construction: `save_in` writes `<root>/<id>`. Test-confirmed only for states the writers produce |
| I2 (completeness) | Every container directory with a path-safe name `n` and id `i` has `n/<n>/<i>`, and `p/<i[..3]>/<i>` | Preserved by every writer: `save_in` adds entries before writing `config.json`; `remove_dir_in` removes entries only after the directory; renames never remove entries; the marker is written only after indexing every existing container. Checked by the differential property test with crash injection after each step |
| I3 (soundness) | `find_in(k)` = `find_scan(k)` (the old full-scan rule: newest exact ID/name, else unique ID prefix, same error text) | Follows from I1 + I2 and validation of every entry. **Tested**, not formally proven: `container::lookup_tests` (400 random op sequences, checks after every step), concurrent stress (3 seeds, 1,625 keys, 0 differences) |

Detection power (`tests/mutants_lookup.sh`): 7/7 plausible mutants killed
(missing prefix entry, config written before index, first exact match instead
of newest, no migration, entries removed before directory, unchecked name
hit, ambiguous prefix accepted). `unchecked_prefix_hit` survives. It is
equivalent under I1.

### Assumptions and known limits

- After the index exists, every writer of the store must maintain it. An
  **older fdock CLI creating containers after the upgrade** leaves them
  unindexed, so the new version cannot find them by name or short ID.
  Deleting `containers/.idx` rebuilds the index on the next lookup.
  Containers whose old `fdock __shim` keeps running across the upgrade are
  fine: shims never create containers, and entries outlive renames.
- The pre-existing race where `rm` deletes a directory while another process
  saves a stale copy of the same container (which re-creates the directory)
  can now also leave the resurrected container unindexed.
- Stale entries accumulate by one per rename, and one per crash during
  `rm`. They are never garbage-collected.
- Disk cost: about 2 inodes per container, plus at most 4,096 shard directories.

## Re-running

```sh
cargo build --release                        # candidate
git worktree add /tmp/base e6984107 && (cd /tmp/base && cargo build --release)
# root, cgroup v2 at /sys/fs/cgroup; any rootfs tar for the image
scripts/bench_lookup.py --baseline /tmp/base/target/release/fdock \
    --candidate target/release/fdock --rootfs-tar ROOTFS.tar \
    --containers 10000 --base-runs 30 --cand-runs 200 --output out.json
cargo test container::lookup_tests           # differential property test
tests/mutants_lookup.sh                      # detection power
tests/compat/cli_help_diff.py OLD NEW        # help/usage text unchanged (142 command paths)
tests/compat/lookup_stress.py --baseline OLD --candidate NEW --rootfs-tar ROOTFS.tar
```

Maintained-condition checks done for this change (base vs. candidate, same
environment): `cargo clippy --all-targets -D warnings` clean; `cargo test`
85 passed; `tests/e2e.sh` 117/11 and `tests/e2e_api.sh` 51/15 pass/fail with
identical failing sets (failures are environmental: no outbound network,
cgroup v2 controllers delegated to v1); `tests/compat/cli_api_parity.sh`
49/0 on both; `scripts/bench.sh` N = 20 shows no regression beyond noise.
