# Commands with many stored containers

## Wall and goal

Stopped containers accumulate on CI hosts and dev machines. At `76686ed`
almost every command loaded **every** stored container (`config.json` +
`state.json` + a `/proc` liveness check, ~19 µs each on the test VM). That
happened even when the command touched one container or one compose project:

| Path | O(N) work per call at `76686ed` |
| - | - |
| `create` / `run` (generated or explicit name) | name-conflict check + `generate_name` loaded all; network lease GC loaded all |
| `start`, `run` | lease GC on the network allocator loaded all |
| `rename` | name-conflict check loaded all |
| `ps` (running only) | loaded all, then filtered |
| embedded DNS (`127.0.0.11`) | every query loaded all to resolve peers (~490 ms server CPU per lookup at 10k) |
| `compose up/ps/down/stop` | label listing loaded all, several times per command |
| `run -v vol`, `volume ls/prune/rm`, `system df` | in-use check loaded all **per volume** |
| `network ls/rm`, `GET /networks` | in-use set loaded all, also when unused |
| `compose stop/restart/down` | services stopped one at a time, even independent ones (N-independent, but 10 s each with the default timeout) |

**Target scenario:** a store with N = 10,000 containers (10 running, the rest
exited clones), driven through the CLI (new process per command) and the
Engine API.

**Goal:** commands that touch a bounded set of containers cost the same at
N = 10,000 as at N = 10. No regression at N = 10. No change in output,
freshness or durability.

**Primary metric:** median end-to-end wall time per command, interleaved
baseline/candidate runs on the same store. **Constraint metrics:**
- latency at N = 10
- DNS server CPU per query
- one-time migration cost
- disk inodes

**Verdict: achieved** for every path in the table above, except `ps -a` and
`system df`, which must report every container and remain O(N), with
smaller constants.

## Results

The tables below compare `76686ed` with this branch **before** merging
`main`'s live index (#5). That merge replaced this branch's identical `r/`
implementation; the improvement in `ps` and DNS therefore overlaps with #5.
After the merge, re-checked at N = 10,000: `ps` ~4.5 ms, DNS 2.0 ms per
lookup, compose `up`/`ps`/`down` 16–89/7–8/176–184 ms, and DNS freshness
answers identical to the baseline.

Environment: 4 vCPU Linux 6.18 VM, ext4, release build, private mount
namespace with cgroup2 at `/sys/fs/cgroup`. Baseline `76686ed`, candidate
this branch. Medians; the CI is a bootstrap 95% interval of the speedup.

### Container lifecycle (`results/lifecycle/final-n*.json`, 20 cycles per binary, interleaved)

| Command | N=10 base → cand | N=1,000 base → cand | N=10,000 base → cand |
| - | - | - | - |
| `run --rm` | 43.0 → 39.8 ms (×1.08) | 120.8 → 38.1 ms (×3.17) | 797.0 → 42.7 ms (×18.68) |
| `run -d` | 25.6 → 29.4 ms (×0.87) | 80.9 → 27.5 ms (×2.94) | 523.0 → 29.4 ms (×17.77) |
| `create` | 4.8 → 4.2 ms (×1.16) | 50.6 → 4.3 ms (×11.75) | 499.4 → 4.0 ms (×123.40) |
| `create --name` | 4.5 → 4.0 ms (×1.13) | 29.0 → 3.6 ms (×7.99) | 249.3 → 3.9 ms (×64.56) |
| `start` | 24.6 → 11.9 ms (×2.07) | 54.7 → 13.4 ms (×4.09) | 279.8 → 27.0 ms (×10.38) |
| `rename` | 5.1 → 4.2 ms (×1.21) | 28.4 → 4.3 ms (×6.58) | 239.5 → 4.3 ms (×55.69) |
| `stop -t 0` | 7.7 → 8.6 ms (×0.89) | 9.3 → 8.0 ms (×1.17) | 12.4 → 11.3 ms (×1.10) |
| `rm` | 10.4 → 9.9 ms (×1.04) | 9.3 → 10.3 ms (×0.90) | 12.8 → 12.8 ms (×1.00) |
| `ps` | 5.1 → 3.4 ms (×1.47) | 28.6 → 4.0 ms (×7.17) | 254.7 → 3.6 ms (×71.31) |
| `ps -a` | 4.4 → 3.9 ms (×1.12) | 45.3 → 25.0 ms (×1.81) | 440.9 → 230.8 ms (×1.91) |

At N = 10 every confidence interval contains 1.0 or favours the candidate (`run -d` ×0.87 [0.71, 1.16], `stop` ×0.89 [0.65, 1.20]). `ps -a` stays O(N), because it must print
every container. Parallel loading (≤ 8 threads, ≥ 256 containers each) roughly
halves it (×1.9).

### Embedded DNS (`scripts/bench_dns.sh`, N = 10,000)

| | ms per `nslookup` (A + AAAA, incl. process start) | DNS-server CPU per lookup |
| - | - | - |
| base | 373–425 | ~700–790 ms |
| cand | 1.0–2.3 | ~0.3–1 ms |

Four alternating runs of 2×30 lookups with 10,002 stored containers, 0 failures. An empty store gives about 1.0–1.15 ms.

### Compose at N = 10,000 (`scripts/bench_compose_n.sh`, 5 rounds, ms)

| Step | N≈0 base | N≈0 cand | N=10k base | N=10k cand |
| - | - | - | - | - |
| `up -d` (fresh) | 54–68 | 49–62 | 2,918–3,713 | 55–67 (first: 276) |
| `ps` | 5–8 | 5–7 | 342–415 | 6–7 |
| `up -d` (no-op) | 11–15 | 10–15 | 2,028–2,383 | 12–15 |
| `down -v -t 0` | 169–214 | 118–156 | 2,145–2,409 | 129–232 |

The first fresh `up` of the candidate run (276 ms) is the first command after
the store was used by the baseline binary. The later ones are flat.

### Volumes at N = 10,000 (`scripts/bench_volumes.sh`)

| Command | base | cand |
| - | - | - |
| `run --rm -v benchvol:/data alpine true` | 1,336–1,522 ms | 31–52 ms |
| `volume ls --filter dangling=true` | 8,030 ms | 160 ms |
| `system df` | 16,669 ms | 516 ms |
| `volume prune -f` | 633 ms | 170 ms |
| `volume prune -a -f` | 14,158 ms | 202 ms |

The outputs of both binaries are identical, apart from random anonymous
volume names. Baseline absolutes vary about 2× between runs on this VM
(an earlier run gave 4.7 s for `volume ls`). The ratio is far outside that
variation.

### Compose stop / restart / down (`scripts/bench_compose_stop.sh`)

There are six services that ignore SIGTERM: a chain `web → api → db` plus
three independent services. With the default 10 s timeout:
- `compose stop`: **60 s → 30 s**
- `compose restart`: **60 s → 30 s**
- `compose down`: **60 s → 30 s**

Services in the same dependency level now stop concurrently, and levels run
in order. The printed stop order shows that dependents still finish before
their dependencies. This doesn't depend on N.

## What changed

1. **Name holder and lease checks** (`container::name_holder`,
   `holds_leases`): `create`, `run`, `rename` and `generate_name` resolve
   the name through the existing name index. Lease GC in
   `network::allocate` loads only the owners of existing leases.
2. **Attribute index** `containers/.idx/a/<h>/<id>`. `h` is the first 16
   bytes of SHA-256 over (kind, len(key), key, value), with one entry per
   label `k=v` and per named-volume mount. Marker `a1`. It serves
   `compose` (label `com.docker.compose.project=…`), `ps --filter label=k=v`,
   `GET /containers/json?filters=label` and `volume_in_use`.
3. **Running index**: this branch first had its own `r/<id>` index. `main`
   (#5) landed the same layout (`containers/.idx/r/<id>`, marker `r1`) as
   `list_live`; see [live-listing.md](live-listing.md). After the merge only
   `main`'s implementation remains. This branch routes more callers through
   it: the DNS peer cache, `network rm`, plugin-volume unmounts and
   `inspect`.
4. **Generation token** `containers/.gen`: 32 random hex characters,
   rewritten in place on every config/state write and every removal. The
   DNS server caches its peer list keyed on it, re-validated at most every
   1 s, and still checks liveness and network membership per query.
5. **Volume commands** compute the in-use set once per command, and only
   when needed. `volume rm` still re-checks the single volume. Network
   commands compute their in-use set only when a filter needs it.
6. **`ps` and templates**: only the fields the format prints are built.
   `Size` used to walk the rootfs for every row. Template lookups walk by
   reference instead of cloning the row per field. Large listings load
   in parallel.
7. **Compose**: `Project::levels` groups services by dependency depth.
   `stop`, `restart` and `down` handle each level concurrently.

## Invariants

These extend I1–I3 of [container-lookup.md](container-lookup.md):

| Id | Statement | How it is kept |
| - | - | - |
| A1 (completeness) | Every container with label `k=v` or named-volume mount `v` has its `a/` entry | `save_in` adds the entries before writing `config.json`. `remove_dir_in` removes them after the directory. Readers load every candidate and re-check the attribute, so stale entries are harmless |
| L1/L2 | Running index complete and `list_live` = live subset of `list_all` | Kept and tested by `main`'s live index ([live-listing.md](live-listing.md)). This branch's property test additionally checks `list_live` after every step of its own op sequences |
| G1 (freshness) | Every store write that can change a DNS answer changes `.gen` | Bumped at the end of `save_in`, `update_state_in` and `remove_dir_in`. Tested by `every_store_write_changes_the_generation`. DNS answers before/after rename, stop, start, alias, connect, disconnect and kill are byte-identical to the baseline (`tests/compat/dns_freshness.sh`) |

**Evidence:**
- `container::lookup_tests` runs differential property tests with crash
  injection between steps. It compares the index-backed and full-scan
  answers for name lookup, name holder, label queries, volume users and
  the live set after every step.
- `list_active_keeps_every_running_or_restarting_container` covers 1,100
  containers.
- `tests/mutants_lookup.sh` has **14/14 default mutants killed**, and
  `tests/mutants_live.sh` (from `main`) still has 9/9 killed after the
  merge. The lookup mutants include:
  - an index entry missing
  - the index written after config
  - entries removed before the directory
  - an unchecked label candidate
  - no migration of the attribute index

  `unchecked_volume_candidate` survives and is equivalent: volume
  candidates are filtered by the mount itself.

### Assumptions and known limits

- **Mixed versions.** An older fdock CLI or API service that creates or starts
  containers after the upgrade does not maintain `a/` or `r/`:
  - New `compose` and label filters miss containers it creates.
  - New `ps` misses containers it starts until any new-version write
    touches them.
  - Old shims that survive the upgrade are covered. The migration marks
    their containers, and shims only move them between running and
    restarting, which never unmarks.

  Remedy: delete `containers/.idx` and the next command rebuilds it. This
  is the same class as the name index.
- **One-time migration** on the first command that needs each index: about
  150 ms (`a/`) and 25 ms (`r/`) at N = 10,000.
- **Disk:** about one inode per label and per named-volume mount, plus one
  per running container. Stale `a/` entries are never collected, but they
  are removed with the container.
- **Cost per write:** each config/state write adds one `pwrite` of 32 bytes
  to `.gen`, about 0.1 ms. An earlier rename-based version cost 0.5 ms and
  regressed `create --name` at N = 10. Starting or stopping adds one
  create/unlink in `r/`.

## Correctness checks done (base vs candidate, same environment)

- `cargo test`: 89 passed before merging `main`, 104 passed (2 ignored) after. `cargo clippy --all-targets -D warnings` is clean.
- `tests/e2e.sh` 118/10, `tests/e2e_net.sh` 29/5, `tests/e2e_api.sh` 59/7
  (pass/fail). The failing sets are identical to the baseline and come from
  the environment: cgroup controllers delegated to v1, no outbound network,
  no IPv6.
- `tests/compat/cli_api_parity.sh`: 47/2 on both.
- `tests/compat/compose_diff.py`: the same 20 mismatches on both
  (differences from compose v5). The `attached up` case is flaky on both
  binaries.
- `ps` output is byte-identical across formats, and the volume command
  outputs and DNS freshness answers are identical.

## Re-running

```sh
# root, cgroup v2 at /sys/fs/cgroup; ROOTFS.tar = any rootfs for the image
scripts/bench_lifecycle.py --baseline OLD --candidate NEW --rootfs-tar ROOTFS.tar \
    --containers 10000 --cycles 20 --output out.json
FDOCK=NEW FDOCK_ROOT=STORE scripts/bench_dns.sh 1000 3   # STORE: N containers + alpine
scripts/bench_compose_n.sh NEW STORE 5
scripts/bench_volumes.sh NEW STORE /tmp/vol-new           # diff /tmp/vol-*.out
scripts/bench_compose_stop.sh NEW STORE
tests/compat/dns_freshness.sh NEW STORE                   # compare with OLD
cargo test container:: && tests/mutants_lookup.sh
```

## Remaining limits

- `ps -a`, `system df` and `GET /containers/json?all=1` must report every
  container: ~200 ms at N = 10,000, dominated by ~7 µs per file read on this
  VM.
- `volume prune` still re-checks each removed volume through the index,
  which is cheap.
- The DNS server spawns a thread per query.
- `stop` and `rm` were already N-independent. Their cost is the runtime
  itself (signals, cgroup removal, unmount).

## Method notes (what worked)

- To find hidden O(N) scans, count `config.json` opens under `strace -f -b
  execve` for one command at N = 10,000. Any count near N is a scan. `-b
  execve` keeps strace from following long-lived shims.
- Measure every added write at N = 10, not only at large N. The first
  generation token regressed small stores.
- Compare negative DNS answers only where they are deterministic. Names that
  fall through to the upstream resolver vary.
- Put mutant crash points *between* the two steps whose order matters,
  otherwise the mutant is not exercised.
