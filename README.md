# fdock

Commands

- Build (Linux, privileged dev container): `scripts/dev.sh cargo build --release`
- Install (Linux): `make install` (`PREFIX`, default `/usr/local`; `DESTDIR` for staging), `make uninstall`
- Install (macOS, Apple Silicon; needs `zig` and `rustup target add aarch64-unknown-linux-musl`): `make install`; then `fdock machine start|stop|status|rm` (`--cpus`, `--memory` MiB), Docker API at `unix://$HOME/.fdock/docker.sock`
- macOS E2E: `tests/e2e_macos.sh`
- Compose: `fdock compose ...` (`up`, `down`, `ps`, `logs`, `exec`, `run`, `cp`, `scale`, `stats`, `events`, `push`, `export`, `attach`, `watch`, `commit`, `volumes`, ...); differential check against docker compose on the same engine (inside `scripts/dev.sh bash`, with `fdock system service --socket /var/run/docker.sock` running): `tests/compat/compose_diff.py [CASE...]`
- Unit tests: `cargo test` (any profile; also `scripts/dev.sh cargo test --release`). CI (`.github/workflows/ci.yml`) runs `scripts/check_refs.py`, `tests/bug_pbt/ledger.py`, `cargo clippy --all-targets -- -D warnings`, `cargo test` and the CLI/API parity check
- CLI/API parity (inside `scripts/dev.sh bash`, or any root shell with cgroup v2 and a docker CLI): `FDOCK=target/release/fdock DOCKER=docker-cli tests/compat/cli_api_parity.sh` runs the same commands through `fdock` and through the docker CLI against fdock's Engine API and fails on any difference
- E2E suites (inside `scripts/dev.sh bash`): `tests/e2e.sh`, `tests/e2e_build.sh`, `tests/e2e_api.sh`, `tests/e2e_net.sh`, `tests/e2e_checkpoint.sh` (needs `criu`), `tests/e2e_plugin.sh` (needs `python3`; fixtures in `tests/plugin/`), `tests/e2e_buildkit.sh` (needs the `docker-buildx` CLI plugin), `tests/e2e_swarm.sh` (drives swarm through `docker-cli`), `tests/e2e_swarm_multi.sh` (nodes in network namespaces; external CA fixture in `tests/swarm/`), `tests/compat/diff.py REF_DOCKER_HOST FDOCK_DOCKER_HOST` (runs the same docker CLI cases against a reference Docker engine and fdock and diffs normalized output), `tests/e2e_rootless.sh` (run as a non-root user with `/etc/subuid` entries, `uidmap` and `slirp4netns`)
- Benchmarks (each `--help` or header comment gives usage): `N=20 scripts/bench.sh fdock|docker`, `scripts/bench_heavy.sh fdock|docker`; many stored containers: `scripts/bench_lookup.py`, `scripts/bench_lifecycle.py`, `scripts/bench_live.py`, `scripts/bench_store.py`, `scripts/bench_dns.sh`, `scripts/bench_compose_n.sh`, `scripts/bench_compose_stop.sh`, `scripts/bench_volumes.sh`; logs: `scripts/bench_logs.py`, `scripts/bench_log_writer.py`; components: `scripts/bench_components.py`, `scripts/bench_services.py`, `scripts/bench_image_filters.py`
- Container store (contract S1-S5 and index invariants in `src/container.rs`): `cargo test container::`; mutation checks `tests/mutants_lookup.sh`, `tests/mutants_live.sh`; as root against a real binary: `tests/compat/lookup_stress.py`, `tests/compat/live_stress.py`, `tests/compat/dns_freshness.sh`, `python3 tests/compat/store_consistency.py --binary target/release/fdock --output store-consistency.json`; CLI help parity between two binaries: `tests/compat/cli_help_diff.py OLD NEW`
- Past-bug property tests: `cargo test bug_pbt`; records, mutants and system tests in [tests/bug_pbt/README.md](tests/bug_pbt/README.md)
- Compose watch (`develop.watch`: `sync`, `sync+restart`, `sync+exec`, `restart`, `rebuild`): `fdock compose watch [--no-up] [--prune=false] [--quiet] [SERVICE...]` or `fdock compose up --watch`; rules, failure behavior and limits in [docs/compose-watch.md](docs/compose-watch.md); E2E (inside `scripts/dev.sh bash`): `tests/e2e_compose_watch.sh`, unit tests: `cargo test watch::`
- Snapshots and volumes of a compose project: `fdock compose commit [-a AUTHOR] [-m MSG] [-c INSTR]... [-p=false] [--index N] SERVICE [REPO[:TAG]]` (running containers only, as docker compose) and `fdock compose volumes [-q] [--format table|json|TEMPLATE] [SERVICE...]` (project volumes; with services, those their running containers mount). `commit`, `compose commit` and `POST /commit` share one implementation: a running container is frozen (waiting until the cgroup reports `frozen`) while its layer is copied and thawed afterwards, a container the user paused stays paused, `--change` accepts moby's instruction list and digest references are refused before the container is touched, and a `commit` event is recorded. With `-p=false` a file that shrinks mid-copy fails the commit with `file shrank while it was being archived` instead of producing a malformed layer. E2E (inside `scripts/dev.sh bash`): `tests/e2e_compose_commit.sh`
- Disk usage and build cache: `fdock system df [-v] [--format json|TEMPLATE]` (same figures as `GET /system/df`); `fdock builder du [--verbose]` and `fdock builder prune [--filter until=24h|id=PREFIX|type=T|description=TEXT] [--keep-storage SIZE]` (least recently used first; the same selection serves `POST /build/prune` and BuildKit `Prune` from `docker buildx prune`); `system prune` also clears the build cache
- Docker Engine API socket: `fdock system service --socket /var/run/fdock.sock`, then `DOCKER_HOST=unix:///var/run/fdock.sock docker ...`

Source map

- `src/cli.rs` — docker-compatible CLI
- `src/machine.rs` — macOS: Virtualization.framework VM host, command and API forwarding over vsock, port forwarding
- `src/vmguest.rs`, `src/vmproto.rs` — VM guest init and vsock agent; frame protocol shared with the host
- `scripts/vm-assets.sh` — VM kernel and initramfs (Alpine `linux-virt`, minirootfs, guest `fdock`)
- `src/api.rs` — Docker Engine API server
- `src/container.rs` — container store: contract S1-S5, explicit creation, incarnation-checked config/state updates and deletion under `containers/.locks/<id>`; `find`, `list_live`, the store indexes (`containers/.idx`) and the `.gen` generation token
- `src/ops.rs` — create (with `validate_create`, the daemon-side checks shared by `run`/`create` and `POST /containers/create`) / start / stop / kill / rm / volumes / prune
- `src/filters.rs` — list and prune filters (`--filter k=v` and `?filters=`): accepted keys, value validation and matching for containers, images, networks, volumes and prunes, shared by the CLI and the API
- `src/errdefs.rs` — typed errors: invalid parameters, ordinary container lookup failures and store read failures; the API preserves read failures as 500 responses
- `src/runtime.rs`, `src/mounts.rs`, `src/security.rs`, `src/cgroup.rs` — namespaces, rootfs, caps + seccomp, cgroup v2
- `src/shim.rs` — per-container monitor (logs, attach socket, restart policy, health probes)
- `src/exec.rs`, `src/health.rs`, `src/init.rs` — exec, HEALTHCHECK, `--init`
- `src/network.rs`, `src/netlink.rs`, `src/dns.rs` — bridge networks (IPv4/IPv6, multi-network, connect/disconnect), IPAM, port publishing, embedded DNS at 127.0.0.11
- `src/checkpoint.rs` — CRIU checkpoint/restore
- `src/swarm.rs` — swarm: state store, scheduler, `__swarmd` (leader reconciler, node agent, leader election), VXLAN overlay, ingress proxy, service logs
- `src/swarm_rpc.rs` — encrypted node-to-node RPC on port 2377
- `init/docker_init.rs` — static `docker-init` (`--init`), compiled by `build.rs` and embedded in fdock
- `src/swarm_ca.rs` — swarm root CA, node certificates, join token fingerprints
- `src/swarm_cli.rs` — `swarm`, `node`, `service`, `secret`, `config` subcommands
- `src/stack.rs` — `stack deploy/ls/ps/services/rm` (compose file → swarm specs)
- `src/compose.rs` — `compose` (project loading, interpolation, Engine API client over an in-process socketpair)
- `src/watch.rs` — `compose watch`: `develop.watch` rules, inotify watcher (polling on FUSE/virtiofs/NFS or with `FDOCK_WATCH_POLL=1`), host-to-container sync
- `src/plugins.rs`, `src/managed.rs` — plugin protocol client (VolumeDriver, NetworkDriver, IpamDriver, authz) and managed plugins (`plugin install/create/enable`)
- `src/rootless.rs` — rootless mode (user namespace pause process, slirp4netns)
- `src/events.rs` — event log for `events` / `GET /events`
- `src/image.rs`, `src/registry.rs`, `src/reference.rs` — image store and registry client
- `src/build.rs` — Dockerfile builder
- `src/frontend.rs` — Dockerfile lint rules and `--call outline|targets|check` / `--check`
- `src/buildkit.rs`, `src/h2.rs`, `src/hpack.rs`, `src/hpack_tables.rs`, `src/proto.rs` — BuildKit gRPC endpoints `/grpc` and `/session` for `docker buildx` (HTTP/2, HPACK, protobuf)
- `src/transfer.rs` — cp / diff / commit / save / load / export / import / push / login
- `src/inspect.rs`, `src/format.rs`, `src/logs.rs` — inspect JSON, Go-template `--format`, json-file logs
