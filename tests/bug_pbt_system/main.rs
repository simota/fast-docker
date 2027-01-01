//! System property tests for past bugs whose contract is only observable with real
//! containers, networks or the Engine API. Every test is `#[ignore]`: run them with
//! `scripts/bug_pbt_system.sh` (root; mounts cgroup2 privately when needed).
//! Each submodule covers the bugs named in its doc comment; see tests/bug_pbt/bugs.

mod build_cache;
mod api;
mod common;
mod volumes_g1;
mod create_g4a;
mod transfer_g6b;
mod network;
mod compose_g8;
mod plugins_g8;
mod container_files;
mod lifecycle;
mod machine_g9;

#[test]
#[ignore = "system: needs root and cgroup2 (scripts/bug_pbt_system.sh)"]
fn harness_runs_a_container_and_answers_the_api() {
    let mut s = common::Sys::new();
    let o = s.fast_docker(&["run", "--rm", "--network", "none", common::IMAGE, "echo", "hello"]);
    assert_eq!(o.stdout, "hello\n", "{:?}", o);
    let (status, _, body) = s.api("GET", "/_ping", None);
    assert_eq!((status, body.as_str()), (200, "OK"));
}
