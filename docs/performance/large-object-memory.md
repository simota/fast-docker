# Memory of flows that move one large object

Baseline `4ea35e6e7240c18386cdd23524d7dda855d34dfe`. The measured candidate changes `src/api.rs`, `src/build.rs`,
`src/buildkit.rs`, `src/h2.rs`, `src/managed.rs`, `src/registry.rs`, `src/transfer.rs`
and `src/watch.rs`.

## Goal and diagnosis

An object larger than the memory of the host could not be pushed, copied out,
exported or added from a URL, and the VM on macOS has 2048 MiB by default. Peak
memory must not depend on the object size, with the same bytes delivered, no
flow slower, and pull, save, load, cp, commit and import unchanged.

Peak RSS of the baseline was the object size plus about 9 MiB in four places
that read a whole file or response before sending or storing it: layer upload
(`push`, `plugin push`), `GET /containers/{id}/archive` (`docker cp` out),
`GET /containers/{id}/export`, and `ADD URL` in the CLI builder. An out-of-memory
kill in the API flows takes the engine process down with every client on it.

`docker buildx build` had a fifth cause. The HTTP/2 receiver returned window
credit when a frame arrived, not when it was consumed, so a context sent faster
than the disk accepts it queued without bound. A fast disk hides this.

Per-container processes were measured first and ruled out: a shim, its DNS
process and its port proxy each hold about 0.4 MiB of anonymous memory.

## Change

- Layer uploads stream from disk with a declared length and are reread after an
  auth challenge. Archive and export responses go from the spooled file to the
  socket. `ADD URL` hashes and writes 64 KiB at a time.
- Stream credit is returned as messages are consumed, so an unread stream holds
  at most 4 MiB. Connection credit is still returned on arrival, so one slow
  stream does not stop the others.
- `sync_dir` keeps at most 64 file requests outstanding, because fsutil stops
  reading at 128 queued requests and a full window could then block both sides.
  This is a precaution: without the limit, buildx 0.39.1 still completed 100,000
  files.
- `compose watch` compares files in chunks. This was not measured.

## Reproduction

Build each revision with `cargo build --release` and run nothing else. As root:

```sh
B="--binary before=PATH --binary after=target/release/fast-docker"
scripts/bench_memory.py $B --flows push,cp-api,export-api,add-url --sizes 256,1024 --trials 3
scripts/bench_memory.py $B --flows push,cp-api,export-api,add-url --sizes 1024 --trials 2 --limit-mib 256
scripts/bench_memory.py $B --flows cp-api --readers 4 --sizes 512 --trials 3
scripts/bench_memory.py $B --flows buildx,buildx-many,pull,save,load,cp-in,cp-out,commit,import --sizes 256 --trials 3
truncate -s 6G slow.img && mkfs.ext4 -q slow.img && mkdir -p slow && mount -o loop,sync slow.img slow
scripts/bench_memory.py $B --flows buildx --sizes 64,256 --trials 2 --work-dir slow
```

Linux 6.18 x86_64 VM, 4 CPUs at 2.1 GHz, 16 GB, ext4, rustc 1.100.1, docker
29.10.2 with buildx 0.39.1. The registry, the URL and every client are local.
Objects are random bytes in one file. Each trial uses a fresh store and a fresh
engine process, the source is in the page cache, and binaries alternate order.
Downloaded and stored content is checked by SHA-256, a pushed layer by digest.

## Results

Median [min, max]. Peak is VmHWM of the engine or `ru_maxrss` of the command.

| Flow | Object | Trials | Peak MiB before | Peak MiB after | Seconds before | Seconds after |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| push | 256 MiB | 5 | 265.0 [264.7, 265.0] | 8.9 [8.8, 9.0] | 0.47 [0.46, 0.48] | 0.32 [0.30, 0.34] |
| push | 1 GiB | 3 | 1033.5 [1033.5, 1033.8] | 9.0 [8.7, 9.0] | 2.04 [2.02, 2.04] | 1.47 [1.46, 1.48] |
| cp out, API | 1 GiB | 3 | 1032.6 [1032.5, 1032.8] | 9.1 [8.9, 9.1] | 4.43 [4.07, 4.67] | 3.64 [3.61, 3.74] |
| export, API | 1 GiB | 3 | 1031.8 [1031.6, 1031.8] | 8.9 [8.1, 9.0] | 4.15 [3.99, 4.19] | 3.58 [3.51, 3.67] |
| ADD URL | 256 MiB | 5 | 264.4 [264.1, 264.4] | 57.5 [52.3, 66.7] | 1.57 [1.53, 1.60] | 1.57 [1.55, 1.61] |
| ADD URL | 1 GiB | 3 | 1032.4 [1032.2, 1032.4] | 70.5 [60.1, 70.8] | 6.95 [6.92, 7.06] | 6.78 [6.64, 6.83] |
| 4 parallel cp out | 4 x 512 MiB | 3 | 2056.8 [2056.7, 2057.0] | 9.2 [9.1, 9.3] | 6.90 [6.64, 7.17] | 6.88 [6.61, 6.96] |
| buildx, sync disk | 64 MiB | 7 | 59.9 [58.9, 63.0] | 40.6 [40.4, 41.2] | 6.92 [6.57, 7.61] | 6.78 [6.39, 7.63] |
| buildx, sync disk | 256 MiB | 2 | 223.9 [216.0, 231.9] | 44.0 [40.9, 47.1] | 28.75 [25.02, 32.48] | 30.57 [29.46, 31.68] |
| buildx, fast disk | 256 MiB | 5 | 63.5 [57.3, 71.6] | 68.5 [53.4, 74.0] | 2.17 [2.15, 2.24] | 2.18 [2.10, 2.22] |

In a 256 MiB memory cgroup with a 1 GiB object, push, cp out, export and ADD URL
completed 0 of 8 trials before (every one killed) and 8 of 8 after.

Pull, save, load, cp, commit and import at 256 MiB stayed within the spread of
the baseline. CPU seconds of a 1 GiB push went from 0.89 to 0.37.

## Limits

- The 40 to 80 MiB left in the flows that create a layer is `ParGz` in `src/image.rs`:
  4 MiB chunks, one per CPU. It is bounded by the CPU count, not the object. A
  different chunk size changes layer digests.
- Archive and export still spool the whole tar under the data root first, so they
  need free disk of that size and send no byte until the tar is complete.
- Two concurrent archive requests on one stopped container can fail because both
  mount its overlay upper directory. Both revisions failed 15 of 40 trials with
  8 readers. The benchmark gives every reader its own container.
- Uploads over TLS, remote registries and arm64 were not measured.
