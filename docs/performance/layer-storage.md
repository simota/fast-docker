# Time to store image layers

Baseline `3b250f2c8eb59136650b6d97367e8e02b46af7ef`. The measured candidate changes `src/image.rs`,
`src/build.rs`, `src/transfer.rs`, `src/managed.rs` and `src/util.rs`, and adds
`src/layer.rs` and `src/copyplan.rs`.

## Goal and diagnosis

A survey of the everyday commands found the lifecycle ones already in
milliseconds (run, exec, ps, stop, compose up). The waits of a second or more
were all commands that store a layer: pull, load, build and commit. An unchanged
build of 20,000 files took almost a second to find that everything was cached.

Target: pull and load of images of 100 MB and more, build, cached build and commit
at least 1.5 times faster on 4 CPUs, with the same stored layers and
digests, the same checks and syncs before a layer becomes visible, no more CPU
time, no loss on one CPU, and memory that does not depend on the layer size. The
factor was fixed after a first prototype, not before it.

Causes, from `perf` and system call counts:

- One thread per layer received, hashed, wrote, decompressed, hashed again and
  unpacked in turn. A pull could not be faster than its largest layer at that
  rate, and layers ran in groups of six that waited for the slowest.
- The tar reader resolved the parent of every entry again: 755,438 `readlink`
  calls in one pull of python:3.12.
- `load` stored one layer at a time.
- `build` and `commit` wrote a temporary tar and read it back. `COPY` also copied
  its files to a staging directory first, even when the result was cached.

## Change

- Receiving, blob writing, decompression, hashing and unpacking of one layer run
  at the same time, joined by queues of at most eight 128 KiB blocks.
- Layers go to six workers, largest first. Workers after the first run at lower
  CPU priority, so the largest layer finishes early. `load` uses the same workers,
  two of them when a layer is uncompressed and has to be compressed.
- A parent directory that was checked to be inside the layer is not checked again
  until an entry is replaced or removed.
- `build`, `commit` and `import` stream into the layer without a temporary tar.
- `COPY` and `ADD` of local files look in the cache first and then write the layer
  from the source files. Heredocs, URLs, archives and paths that overlap in a
  way the plan does not model take the previous path.
- Compression jobs are counted for the whole process instead of per layer.

A whiteout below a symbolic link that leaves the layer deleted files of the host.
The differential tests found this in the baseline. It is now an error.

## Reproduction

Build each revision with `cargo build --release` and run nothing else. As root:

```sh
scripts/bench_layers.py fetch IMAGES library/alpine:3.20 library/python:3.12-slim library/python:3.12 library/node:22 library/postgres:16
B="--binary before=PATH --binary after=target/release/fast-docker --images IMAGES"
P="--image library/python:3.12"
scripts/bench_layers.py run $B --flows pull --trials 7
scripts/bench_layers.py run $B $P --flows load,build,build-cached,commit --trials 7
scripts/bench_layers.py run $B $P --flows load-plain --trials 5
scripts/bench_layers.py run $B $P --flows pull --rate-mb 125 --trials 5
scripts/bench_layers.py run $B $P --image library/node:22 --image library/postgres:16 --flows pull-together --trials 5
scripts/bench_layers.py run $B --image library/python:3.12-slim --cpus 1 --trials 5
```

Linux 6.18 x86_64 VM, 4 CPUs at 2.1 GHz, 15 GB, ext4, rustc 1.100.1. The registry
is local. Each trial starts after a sync with an empty store, except the cached
build and the commit. Sources are in the page cache and binaries alternate order.
In the first trial every stored layer (names, types, modes, owners, times,
extended attributes, hard links, contents) and blob digest of both binaries is
compared. Build layers carry the build time, so their times and digests are not.

## Results

Median [min, max] seconds, medians of CPU seconds and peak RSS.

| Flow | Trials | Seconds before | Seconds after | Speedup, 95% interval | CPU s | Peak MiB |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| pull python:3.12 | 7 | 5.02 [4.74, 5.28] | 3.27 [3.03, 3.42] | 1.53 (1.47-1.63) | 8.01 to 7.92 | 10 to 28 |
| pull node:22 | 7 | 4.64 [4.28, 4.87] | 2.97 [2.67, 3.29] | 1.56 (1.44-1.65) | 8.29 to 7.70 | 10 to 26 |
| pull postgres:16 | 7 | 3.24 [3.15, 3.63] | 1.56 [1.51, 1.71] | 2.08 (1.93-2.32) | 3.08 to 3.20 | 10 to 26 |
| pull python:3.12-slim | 7 | 0.79 [0.78, 0.92] | 0.54 [0.50, 0.58] | 1.45 (1.43-1.56) | 0.97 to 0.97 | 10 to 18 |
| pull alpine:3.20 | 7 | 0.14 [0.13, 0.16] | 0.11 [0.11, 0.11] | 1.32 (1.22-1.41) | 0.08 to 0.08 | 10 to 12 |
| pull python:3.12 at 125 MB/s | 5 | 5.36 [5.14, 5.73] | 3.96 [3.82, 4.07] | 1.36 (1.30-1.46) | 7.85 to 7.51 | 10 to 22 |
| three pulls together | 5 | 7.02 [6.44, 7.66] | 5.52 [5.30, 5.70] | 1.27 (1.17-1.39) | 19.28 to 18.32 | 10 to 28 each |
| load python:3.12 | 7 | 9.35 [8.82, 10.70] | 3.88 [3.54, 4.69] | 2.41 (2.16-2.64) | 7.93 to 8.15 | 9 to 27 |
| load, uncompressed layers | 5 | 8.40 [7.81, 9.21] | 5.47 [5.29, 5.97] | 1.54 (1.41-1.68) | 16.00 to 14.07 | 66 to 89 |
| build, 20,000 files | 7 | 4.74 [3.99, 5.71] | 0.81 [0.75, 0.85] | 5.84 (5.29-6.95) | 2.52 to 1.16 | 21 to 27 |
| the same build, cached | 7 | 0.87 [0.86, 1.23] | 0.19 [0.18, 0.24] | 4.55 (4.48-6.06) | 0.81 to 0.18 | 9 to 9 |
| commit, 256 MiB | 7 | 1.99 [1.95, 2.09] | 1.05 [0.96, 1.10] | 1.90 (1.83-2.13) | 3.62 to 3.06 | 81 to 83 |

Pinned to one CPU, 5 trials: pull python:3.12-slim 1.11 to 0.95 s, load 1.15 to
0.89 s, build 4.78 to 1.17 s, cached build 0.94 to 0.22 s, commit 4.02 to 2.94 s.

## Limits

- The 1.5 factor is not reached at 125 MB/s, where receiving the image alone takes
  about 3.4 s, by three pulls that share the CPUs, by the two images under 100 MB,
  or on one CPU by pull, load and commit.
- Median CPU time rose by 3% for load of python:3.12 and 4% for pull of
  postgres:16, inside the spread of the trials, and fell or stayed equal elsewhere.
- Pull and load use 10 to 20 MiB more memory. The amount follows the number of
  workers and queues, not the size of a layer. Loading uncompressed layers uses
  about 23 MiB more at the median and up to 103 MiB in one trial.
- Images were measured from a local registry. TLS and a remote registry were not.
- The remaining limit of a pull is decompression of its largest layer, one gzip
  stream on one core. Decoding one stream on several cores needs a decoder that
  guesses block starts, and more CPU time and memory.

## Rejected

The `zlib-rs` backend of flate2 lowered the CPU time of the decompression thread by
about 19%, but pull time changed by a factor of 1.02, 95% interval 0.98 to 1.06. The
dependency was not changed.
