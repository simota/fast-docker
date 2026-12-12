//! Property tests for past bugs in network-related inspect/ps output
//! (tests/bug_pbt/bugs: A-59 published-port reporting, B-26 IPAM.Config order).
//! Expected output is built here from Docker's documented shapes.

use super::*;
use crate::container::{bracket_ip, PortBinding};
use proptest::prelude::*;
use proptest::test_runner::{Config, TestRunner};

/// A container that `running()` reports as running (its pid is this process).
fn running_with(ports: Vec<PortBinding>) -> Container {
    let mut c = Container { id: format!("{:064x}", 7), name: "p".into(), ..Default::default() };
    c.spec.ports = ports;
    c.state.status = "running".into();
    c.state.pid = std::process::id() as i32;
    c.state.pid_start = util::process_start_time(c.state.pid).unwrap();
    c
}

fn binding() -> impl Strategy<Value = PortBinding> {
    (
        prop_oneof![Just(String::new()), Just("127.0.0.1".to_string()), Just("::1".to_string()), Just("fd00::7".to_string()), Just("0.0.0.0".to_string()), Just("::".to_string())],
        1u16..=65535,
        1u16..=65535,
        prop_oneof![Just("tcp".to_string()), Just("udp".to_string())],
        any::<bool>(),
    )
        .prop_map(|(host_ip, host_port, container_port, proto, ipv6)| PortBinding { host_ip, host_port, container_port, proto, ipv6 })
}

/// Docker's host addresses for one binding: the given address, or both wildcards
/// when none was given and the IPv6 wildcard was bound too.
fn model_ips(p: &PortBinding) -> Vec<String> {
    if !p.host_ip.is_empty() {
        vec![p.host_ip.clone()]
    } else if p.ipv6 {
        vec!["0.0.0.0".into(), "::".into()]
    } else {
        vec!["0.0.0.0".into()]
    }
}

/// `ip:port` text: IPv6 addresses in brackets.
fn model_hostport(ip: &str, port: u16) -> String {
    if ip.parse::<std::net::Ipv6Addr>().is_ok() {
        format!("[{}]:{}", ip, port)
    } else {
        format!("{}:{}", ip, port)
    }
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 512, failure_persistence: None, ..ProptestConfig::default() })]

    /// A-59: every published port is reported once per host address it is bound
    /// to (both 0.0.0.0 and :: for an empty host IP bound on IPv6), in `ps`
    /// (`ip:port->cport/proto`, IPv6 bracketed) and in inspect
    /// (`HostIp` never bracketed).
    #[test]
    fn a59_prop_ports_reported_per_bound_host_address(ports in proptest::collection::vec(binding(), 0..4)) {
        let c = running_with(ports.clone());
        let expect_ps: Vec<String> = ports.iter().flat_map(|p| model_ips(p).into_iter().map(move |ip| format!("{}->{}/{}", model_hostport(&ip, p.host_port), p.container_port, p.proto))).collect();
        prop_assert_eq!(c.ports_string(), expect_ps.join(", "));
        let mut expect_map = serde_json::Map::new();
        for p in &ports {
            let entries = expect_map.entry(format!("{}/{}", p.container_port, p.proto)).or_insert_with(|| json!([]));
            for ip in model_ips(p) {
                entries.as_array_mut().unwrap().push(json!({"HostIp": ip, "HostPort": p.host_port.to_string()}));
            }
        }
        prop_assert_eq!(port_map(&c), Value::Object(expect_map));
    }
}

#[test]
fn a59_example_publish_without_host_ip() {
    let c = running_with(vec![PortBinding { host_ip: String::new(), host_port: 8080, container_port: 80, proto: "tcp".into(), ipv6: true }]);
    assert_eq!(c.ports_string(), "0.0.0.0:8080->80/tcp, [::]:8080->80/tcp");
    assert_eq!(bracket_ip("::"), "[::]");
}

// ---------------------------------------------------------------------------
// B-26 (inspect reads the container store: child process with its own FAST_DOCKER_ROOT).

fn isolated_store_case(test: &str, body: impl FnOnce()) {
    if std::env::var("FAST_DOCKER_INSPECT_NET_PBT_TEST").as_deref() == Ok(test) {
        body();
        return;
    }
    let root = std::env::temp_dir().join(format!("fast-docker-inspect-net-pbt-{}", util::random_id()));
    std::fs::create_dir_all(&root).unwrap();
    let result = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", test, "--nocapture", "--include-ignored"])
        .env("FAST_DOCKER_INSPECT_NET_PBT_TEST", test)
        .env("FAST_DOCKER_ROOT", &root)
        .output()
        .unwrap();
    std::fs::remove_dir_all(&root).unwrap();
    assert!(result.status.success(), "child case failed: {}\n{}", String::from_utf8_lossy(&result.stdout), String::from_utf8_lossy(&result.stderr));
}

/// B-26: IPAM.Config lists explicitly configured subnets before auto-assigned
/// ones, keeping IPv4 before IPv6 among equals; a family is listed only when
/// present.
#[test]
fn b26_prop_ipam_config_lists_explicit_before_auto() {
    isolated_store_case("inspect::bug_pbt_net::b26_prop_ipam_config_lists_explicit_before_auto", || {
        let strat = (any::<bool>(), any::<bool>(), any::<bool>(), any::<bool>());
        TestRunner::new(Config { cases: 64, failure_persistence: None, ..Config::default() })
            .run(&strat, |(has_v4, v4_auto, ipv6, v6_auto)| {
                let n = Network {
                    id: format!("{:064x}", 9),
                    name: "pbt".into(),
                    driver: "bridge".into(),
                    subnet: if has_v4 { "10.99.0.0/16".into() } else { String::new() },
                    gateway: if has_v4 { "10.99.0.1".into() } else { String::new() },
                    subnet_auto: v4_auto,
                    ipv6,
                    subnet6: if ipv6 { "fd00:1::/64".into() } else { String::new() },
                    gateway6: if ipv6 { "fd00:1::1".into() } else { String::new() },
                    subnet6_auto: v6_auto,
                    ..Default::default()
                };
                let v4 = json!({"Subnet": "10.99.0.0/16", "Gateway": "10.99.0.1"});
                let v6 = json!({"Subnet": "fd00:1::/64", "Gateway": "fd00:1::1"});
                let mut expect = Vec::new();
                // Explicit configs first, then auto ones; v4 before v6 within each group.
                for auto in [false, true] {
                    if has_v4 && v4_auto == auto {
                        expect.push(v4.clone());
                    }
                    if ipv6 && v6_auto == auto {
                        expect.push(v6.clone());
                    }
                }
                let got = network(&n).unwrap();
                prop_assert_eq!(&got["IPAM"]["Config"], &Value::Array(expect));
                Ok(())
            })
            .unwrap();
    });
}

#[test]
fn b26_example_explicit_v6_auto_v4() {
    isolated_store_case("inspect::bug_pbt_net::b26_example_explicit_v6_auto_v4", || {
        let n = Network { name: "x".into(), id: format!("{:064x}", 9), subnet: "10.89.0.0/16".into(), gateway: "10.89.0.1".into(), subnet_auto: true, ipv6: true, subnet6: "fd00::/64".into(), gateway6: "fd00::1".into(), ..Default::default() };
        assert_eq!(network(&n).unwrap()["IPAM"]["Config"][0]["Subnet"], "fd00::/64");
    });
}
