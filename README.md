# fast-docker: daemonless Docker alternative in Rust

[![CI](https://github.com/simota/fast-docker/actions/workflows/ci.yml/badge.svg?branch=main)](https://github.com/simota/fast-docker/actions/workflows/ci.yml)
[![License: Apache-2.0](https://img.shields.io/badge/license-Apache--2.0-blue.svg)](LICENSE)

fast-docker is an open source, Docker-compatible container engine written in Rust. One binary provides a docker-style CLI, the Docker Engine API, Docker Compose, a Dockerfile builder and Swarm. `fast-docker run` on Linux needs no background daemon. On macOS (Apple Silicon), containers run in a Linux VM that fast-docker manages through Virtualization.framework, with no Docker Desktop.

## Features

- **Daemonless containers**: `fast-docker run`, `exec`, `logs` and `ps` work without a `dockerd` process
- **Docker Engine API** 1.40 to 1.57: point the docker CLI at it with `DOCKER_HOST` ([setup](#build-and-install))
- **Docker Compose** built in: `fast-docker compose up`, including [compose watch](docs/compose-watch.md)
- **Dockerfile builds**: `fast-docker build`, and BuildKit endpoints for `docker buildx`
- **Docker Swarm**: services, stacks, secrets, configs and overlay networks
- **Rootless containers** through user namespaces and `slirp4netns`
- **Bounded memory**: pushing a 1 GiB layer peaks at about 9 MiB of memory ([method and results](docs/performance/large-object-memory.md))
- **Checkpoint and restore** with CRIU
- **macOS**: VM lifecycle with `fast-docker machine`, and a menu bar icon

## Quick start

Linux (cgroup v2, `iptables`):

```sh
git clone https://github.com/simota/fast-docker.git
cd fast-docker
make build
sudo install -m 0755 target/release/fast-docker /usr/local/bin/fast-docker
sudo fast-docker run --rm alpine echo hello
```

macOS (Apple Silicon), after installing the [requirements](#requirements):

```sh
git clone https://github.com/simota/fast-docker.git
cd fast-docker
make install PREFIX="$HOME/.local"
export PATH="$HOME/.local/bin:$PATH"
fast-docker machine start
fast-docker run --rm alpine echo hello
```

## Requirements

- Rust stable with clippy: `rust-toolchain.toml` (rustup installs it on the first `cargo` run)
- `python3` for `make check`
- Linux containers: `docker` on the host for `scripts/dev.sh` (`scripts/Dockerfile.dev`: Rust, docker CLI 27.5.1, compose v2.32.4, buildx v0.20.1)
- macOS install: `zig`, `rustup target add aarch64-unknown-linux-musl`

## Verify

- `make check`: `scripts/check_refs.py`, `tests/bug_pbt/ledger.py`, clippy with warnings denied, `cargo test`; passes when it exits 0. CI runs it on Linux and macOS.
- On macOS it covers the macOS build only; `scripts/dev.sh make check` covers the Linux code and `tests/bug_pbt_system`

## Build and install

- Install a release (Linux x86_64 and aarch64): `curl -fsSL "https://github.com/simota/fast-docker/releases/latest/download/fast-docker-$(uname -s)-$(uname -m).tar.gz" | sudo tar -xz --no-same-owner -C /usr/local`
- Install a release (macOS, Apple Silicon): `mkdir -p "$HOME/.local"`, then the same `curl` piped to `tar -xz -C "$HOME/.local"`
- VM image (macOS): the first `fast-docker machine start` or container command after an install or upgrade runs `scripts/vm-assets.sh`, which downloads the Linux kernel and packages from Alpine Linux (`ALPINE_MIRROR` selects a mirror) into `~/.fast-docker/vm`
- Release archive: `make dist` writes `target/dist/fast-docker-<OS>-<arch>.tar.gz` (Linux needs `musl-gcc` and `rustup target add <arch>-unknown-linux-musl`); pushing a `v<version>` tag that matches `Cargo.toml` attaches the archives and `SHA256SUMS` to its GitHub release (`.github/workflows/release.yml`)
- Build (Linux, privileged dev container): `scripts/dev.sh cargo build --release`
- Install (Linux): `make install` (`PREFIX`, default `/usr/local`; `DESTDIR` for staging), `make uninstall`
- Install (macOS, Apple Silicon; needs `zig` and `rustup target add aarch64-unknown-linux-musl`): `make install`; then `fast-docker machine start|stop|status|rm` (`--cpus`, `--memory` MiB), Docker API at `unix://$HOME/.fast-docker/docker.sock`
- Docker Engine API socket: `fast-docker system service --socket /var/run/fast-docker.sock`, then `DOCKER_HOST=unix:///var/run/fast-docker.sock docker ...`

## Commands

- Start with `fast-docker --help`, then use `fast-docker run --help` for examples. On macOS, `fast-docker machine COMMAND --help` shows options without starting, stopping or deleting the VM. Unexpected machine arguments are rejected.
- In a terminal, default lists such as `fast-docker ps -a`, `fast-docker images` and `fast-docker compose ps` switch to labelled records when columns do not fit. Set `NO_COLOR=1` for plain text. For scripts, pipe the output or select an explicit format such as `--format json`.
- Compose does not simulate changes. Commands with `compose --dry-run` exit with an error before execution. Use `fast-docker compose config` to inspect the project configuration.
- Compose: `fast-docker compose --help`
- Compose watch (`develop.watch`: `sync`, `sync+restart`, `sync+exec`, `restart`, `rebuild`): `fast-docker compose watch [--no-up] [--prune=false] [--quiet] [SERVICE...]` or `fast-docker compose up --watch`; rules, failure behavior and limits in [docs/compose-watch.md](docs/compose-watch.md)
- Engine selection, in the docker CLI's order: `-H HOST` or `--context NAME` (before the command), `DOCKER_HOST`, `DOCKER_CONTEXT`, `currentContext` in `config.json`, then fast-docker's own engine; `unix://` and `tcp://` (TLS from the context, or `DOCKER_TLS_VERIFY` and `DOCKER_CERT_PATH`)
- Contexts, stored as the docker CLI stores them: `fast-docker context ls|show|inspect|use|create|update|rm`; `fast-docker context use default` returns to fast-docker's own engine
- Snapshots and volumes of a compose project: `fast-docker compose commit [-a AUTHOR] [-m MSG] [-c INSTR]... [-p=false] [--index N] SERVICE [REPO[:TAG]]` and `fast-docker compose volumes [-q] [--format table|json|TEMPLATE] [SERVICE...]`; `commit`, `compose commit` and `POST /commit` share `transfer::commit`
- Disk usage and build cache: `fast-docker system df [-v] [--format json|TEMPLATE]` (same figures as `GET /system/df`); `fast-docker builder du [--verbose]`, `fast-docker builder prune [--filter ...] [--keep-storage SIZE]` (selection in `build::select_cache`, shared with `POST /build/prune`, BuildKit `Prune` and `system prune`)

## Tests

- Tests of one feature: [docs/feature-map.md](docs/feature-map.md)
- Unit tests, as root: `cargo test` (any profile; also `scripts/dev.sh cargo test --release`); from a non-root shell set `CARGO_TARGET_<TRIPLE>_RUNNER="sudo -E"`, as CI does
- CI (`.github/workflows/ci.yml`) runs `make check` and the CLI/API parity check
- CLI/API parity (inside `scripts/dev.sh bash`, or any root shell with cgroup v2 and a docker CLI): `FAST_DOCKER=target/release/fast-docker DOCKER=docker-cli tests/compat/cli_api_parity.sh` runs the same commands through `fast-docker` and through the docker CLI against fast-docker's Engine API and fails on any difference
- Compose differential check against docker compose on the same engine (inside `scripts/dev.sh bash`, with `fast-docker system service --socket /var/run/docker.sock` running): `tests/compat/compose_diff.py [CASE...]`
- Past-bug property tests: `cargo test bug_pbt`; records, mutants and system tests in [tests/bug_pbt/README.md](tests/bug_pbt/README.md)
- Proofs and model checks (Kani, TLA+, z3) with the list of invariants they cover: [tests/formal/README.md](tests/formal/README.md)
- Container store (contract S1-S5 and index invariants in `src/container.rs`): `cargo test container::`
  - Mutation checks: `tests/mutants_lookup.sh`, `tests/mutants_live.sh`
  - As root against a real binary: `tests/compat/lookup_stress.py`, `tests/compat/live_stress.py`, `tests/compat/dns_freshness.sh`, `python3 tests/compat/store_consistency.py --binary target/release/fast-docker --output store-consistency.json`
- CLI help parity between two binaries: `tests/compat/cli_help_diff.py OLD NEW`
- Commands on another engine, against the docker CLI (needs a context for a real Docker Engine; it creates and removes objects there and initializes a swarm): `REF=docker FAST_DOCKER=target/release/fast-docker tests/compat/remote_engine.sh CONTEXT [CASE...]`
- Compose watch unit tests: `cargo test watch::`
- macOS E2E: `tests/e2e_macos.sh`
- E2E suites (inside `scripts/dev.sh bash`):
  - `tests/e2e.sh`, `tests/e2e_build.sh`, `tests/e2e_api.sh`, `tests/e2e_net.sh`
  - `tests/e2e_checkpoint.sh` (needs `criu`)
  - `tests/e2e_plugin.sh` (needs `python3`; fixtures in `tests/plugin/`)
  - `tests/e2e_buildkit.sh` (needs the `docker-buildx` CLI plugin)
  - `tests/e2e_swarm.sh` (drives swarm through `docker-cli`)
  - `tests/e2e_swarm_multi.sh` (nodes in network namespaces; external CA fixture in `tests/swarm/`)
  - `tests/e2e_compose_watch.sh`, `tests/e2e_compose_commit.sh`
  - `tests/compat/diff.py REF_DOCKER_HOST FAST_DOCKER_DOCKER_HOST` (runs the same docker CLI cases against a reference Docker engine and fast-docker and diffs normalized output)
  - `tests/e2e_rootless.sh` (run as a non-root user with `/etc/subuid` entries, `uidmap` and `slirp4netns`)
- Benchmark against Docker Engine (on any host with `docker`; private `dockerd` in a disposable container): `scripts/bench_vs_docker.sh [--rounds N] [--only OPERATION] [--output FILE]`
- Other benchmarks: `scripts/bench*` (each `--help` or header comment gives usage), e.g. `N=20 scripts/bench.sh fast-docker|docker`

## Source map

Entry and interfaces

- `src/main.rs` — module list and entry point
- `src/cli.rs` — docker-compatible CLI
- `src/api.rs` — Docker Engine API server
- `src/context.rs` — engine selection, the context store and `context` commands, on Linux and macOS
- `src/engine.rs` — connection to the selected engine (in-process, `unix://`, `tcp://`, TLS) and the Engine API client
- `src/cli/remote.rs`, `src/remote.rs` — CLI commands on another engine; streams, copies, builds and stats shared with compose
- `src/engine_swarm.rs` — swarm calls on fast-docker's own store or on another engine
- `src/errdefs.rs` — typed errors: invalid parameters, ordinary container lookup failures and store read failures; the API preserves read failures as 500 responses
- `src/filters.rs` — list and prune filters (`--filter k=v` and `?filters=`): accepted keys, value validation and matching for containers, images, networks, volumes and prunes, shared by the CLI and the API
- `src/events.rs` — event log for `events` / `GET /events`
- `src/inspect.rs`, `src/template.rs`, `src/format.rs` — inspect JSON, Go templates, `--format` output
- `src/util.rs` — data root, ID generation and shared helpers

Containers

- `src/container.rs` — container store: contract S1-S5, explicit creation, incarnation-checked config/state updates and deletion under `containers/.locks/<id>`; `find`, `list_live`, the store indexes (`containers/.idx`) and the `.gen` generation token
- `src/ops.rs` — create (with `validate_create`, the daemon-side checks shared by `run`/`create` and `POST /containers/create`) / start / stop / kill / rm / volumes / prune
- `src/runtime.rs`, `src/mounts.rs`, `src/security.rs`, `src/cgroup.rs` — namespaces, rootfs, caps + seccomp, cgroup v2
- `src/shim.rs` — per-container monitor (logs, attach socket, restart policy, health probes)
- `src/exec.rs`, `src/health.rs`, `src/init.rs` — exec, HEALTHCHECK, `--init`
- `init/docker_init.rs` — static `docker-init` (`--init`), compiled by `build.rs` and embedded in fast-docker
- `src/term.rs`, `src/tty.rs` — PTY pumping, window size and signal forwarding; raw mode
- `src/logs.rs` — json-file logs
- `src/logdrivers.rs`, `src/logdrivers/cloud.rs` — log drivers (`DRIVERS`) and their option validation; Splunk, awslogs and gcplogs sinks
- `src/checkpoint.rs` — CRIU checkpoint/restore
- `src/rootless.rs` — rootless mode (user namespace pause process, slirp4netns)
- `src/plugins.rs`, `src/managed.rs` — plugin protocol client (VolumeDriver, NetworkDriver, IpamDriver, authz) and managed plugins (`plugin install/create/enable`)

Networking

- `src/dns_forward.rs` — DNS forwarding over UDP and TCP and the Mac's nameservers, shared by the embedded DNS and the macOS VM host
- `src/network.rs`, `src/ipam.rs`, `src/netlink.rs`, `src/dns.rs`, `src/dns_wire.rs` — bridge networks (IPv4/IPv6, multi-network, connect/disconnect), IPAM, port publishing, embedded DNS at 127.0.0.11

Images and builds

- `src/image.rs`, `src/registry.rs`, `src/reference.rs` — image store and registry client
- `src/layer.rs` — stores one layer: receiving, hashing, decompressing and writing files run at the same time, shared by pull, load, build, commit and import
- `src/transfer.rs` — cp / diff / commit / save / load / export / import / push / login
- `src/build.rs` — Dockerfile builder
- `src/copyplan.rs` — the files a `COPY` puts in its layer, written to the layer without a copy on disk first
- `src/frontend.rs` — Dockerfile lint rules and `--call outline|targets|check` / `--check`
- `src/buildkit.rs`, `src/h2.rs`, `src/hpack.rs`, `src/hpack_tables.rs`, `src/proto.rs` — BuildKit gRPC endpoints `/grpc` and `/session` for `docker buildx` (HTTP/2, HPACK, protobuf)
- `src/sbom.rs` — SBOM attestation: runs the scanner image (`DEFAULT_SCANNER`) over the built image

Compose

- `src/compose.rs` — `compose` (project loading, interpolation, Engine API client over an in-process socketpair)
- `src/compose_load.rs`, `src/compose_model.rs`, `src/compose_yaml.rs` — project loading, typed model and YAML as compose-go v2.4.7 does them
- `src/compose_schema.rs`, `src/compose-spec.json` — validation of each file against the vendored compose-spec schema
- `src/watch.rs` — `compose watch`: `develop.watch` rules, inotify watcher (polling on FUSE/virtiofs/NFS or with `FAST_DOCKER_WATCH_POLL=1`), host-to-container sync

Swarm

- `src/swarm.rs` — swarm: state store, scheduler, `__swarmd` (leader reconciler, node agent, leader election), VXLAN overlay, ingress proxy, service logs
- `src/swarm_rpc.rs` — encrypted node-to-node RPC on port 2377
- `src/swarm_ca.rs` — swarm root CA, node certificates, join token fingerprints
- `src/swarm_cli.rs` — `swarm`, `node`, `service`, `secret`, `config` subcommands
- `src/stack.rs` — `stack deploy/ls/ps/services/rm` (compose file → swarm specs)

macOS

- `src/machine.rs` — macOS: Virtualization.framework VM host, command and API forwarding over vsock, connections to other engines, port forwarding
- `src/machine_args.rs` — macOS: the `machine` command line, parsed before anything acts on the VM
- `src/menubar.rs` — macOS menu bar icon: VM state and running container count, drawn by a child of the VM host process
- `src/polled.rs` — stream reads that wait with `poll`: on macOS a blocked `recv` can miss the end of a half-closed Unix stream
- `src/vmflow.rs` — flow control on every vsock connection, so a client that stops reading cannot stall the VM
- `src/vmmemory.rs` — macOS: how much of its memory the VM may use now, through the balloon
- `src/vmguest.rs`, `src/vmproto.rs` — VM guest init and vsock agent; frame protocol shared with the host
- `scripts/vm-assets.sh` — VM kernel and initramfs (Alpine `linux-virt`, minirootfs, guest `fast-docker`)

Tests

- `src/bug_pbt/` — past-bug property tests (`cargo test bug_pbt`)

## License

Apache-2.0: [LICENSE](LICENSE)
