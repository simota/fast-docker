# Feature map

Unit tests run as root on Linux, inside `scripts/dev.sh bash` elsewhere. End-to-end suites also need `cargo build --release`.

| Feature | Entry | Logic | End-to-end tests | Run only the unit tests |
|---|---|---|---|---|
| CLI (`run`, `ps`, help) | `src/cli.rs` | `src/ops.rs`, `src/format.rs`, `src/template.rs` | `tests/e2e.sh` | `cargo test -- cli:: format:: template::` |
| Engine API | `src/api.rs` | `src/ops.rs`, `src/errdefs.rs`, `src/inspect.rs` | `tests/e2e_api.sh`, `tests/compat/cli_api_parity.sh` | `cargo test -- api:: inspect::` |
| Contexts and remote engines | `src/context.rs` | `src/engine.rs`, `src/remote.rs`, `src/cli/remote.rs` | `tests/compat/remote_engine.sh` | `cargo test -- context:: engine:: remote::` |
| Container store and lifecycle | `src/ops.rs` | `src/container.rs`, `src/shim.rs`, `src/runtime.rs`, `src/cgroup.rs` | `tests/e2e.sh`, `tests/compat/store_consistency.py` | `cargo test -- container:: ops:: shim:: runtime:: cgroup::` |
| Filters and prune | `src/filters.rs` | `src/ops.rs` | `tests/e2e.sh` | `cargo test -- filters::` |
| Logs and log drivers | `src/logs.rs` | `src/logdrivers.rs`, `src/logdrivers/cloud.rs` | `tests/e2e.sh` | `cargo test -- logs:: logdrivers::` |
| Networks and DNS | `src/network.rs` | `src/ipam.rs`, `src/netlink.rs`, `src/dns.rs`, `src/dns_wire.rs` | `tests/e2e_net.sh`, `tests/compat/dns_freshness.sh` | `cargo test -- network:: dns:: dns_wire::` |
| Images, registry, copy and commit | `src/image.rs` | `src/layer.rs`, `src/registry.rs`, `src/reference.rs`, `src/transfer.rs` | `tests/e2e.sh` | `cargo test -- image:: layer:: registry:: reference:: transfer::` |
| Dockerfile build | `src/build.rs` | `src/copyplan.rs`, `src/frontend.rs`, `src/sbom.rs` | `tests/e2e_build.sh` | `cargo test -- build:: frontend::` |
| BuildKit (`docker buildx`) | `src/buildkit.rs` | `src/h2.rs`, `src/hpack.rs`, `src/proto.rs` | `tests/e2e_buildkit.sh` | `cargo test -- buildkit:: h2:: hpack:: proto::` |
| Compose | `src/compose.rs` | `src/compose_load.rs`, `src/compose_model.rs`, `src/compose_yaml.rs`, `src/compose_schema.rs` | `tests/compat/compose_diff.py`, `tests/e2e_compose_commit.sh` | `cargo test -- compose` |
| Compose watch | `src/watch.rs` | `src/compose.rs` | `tests/e2e_compose_watch.sh` | `cargo test -- watch::` |
| Swarm and stacks | `src/swarm_cli.rs`, `src/stack.rs` | `src/swarm.rs`, `src/swarm_rpc.rs`, `src/swarm_ca.rs` | `tests/e2e_swarm.sh`, `tests/e2e_swarm_multi.sh` | `cargo test -- swarm` |
| Plugins | `src/managed.rs` | `src/plugins.rs` | `tests/e2e_plugin.sh` | `cargo test -- managed::` |
| Checkpoint and restore | `src/checkpoint.rs` | `src/runtime.rs` | `tests/e2e_checkpoint.sh` | none |
| Rootless | `src/rootless.rs` | `src/network.rs` | `tests/e2e_rootless.sh` | none |
| macOS VM and menu bar (runs on macOS) | `src/machine.rs`, `src/menubar.rs` | `src/machine_args.rs`, `src/vmproto.rs`, `src/polled.rs`, `src/vmflow.rs`, `src/vmmemory.rs`, `src/vmguest.rs` | `tests/e2e_macos.sh` | `cargo test --bins -- machine:: machine_args:: menubar:: polled:: vmflow:: vmmemory:: vmproto::` |
