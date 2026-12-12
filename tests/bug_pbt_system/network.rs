//! Bridge networks with real interfaces and iptables (A-53, A-54, A-56, A-57, A-58).
//! Interfaces are observed in /sys/class/net, rules with `iptables -C`.

use crate::common::{self, Sys};
use proptest::prelude::*;
use std::path::Path;
use std::process::Command;
use std::time::Duration;

fn iface_exists(name: &str) -> bool {
    !name.is_empty() && Path::new("/sys/class/net").join(name).exists()
}

fn is_bridge(name: &str) -> bool {
    Path::new("/sys/class/net").join(name).join("bridge").is_dir()
}

fn iptables_has(args: &[&str]) -> bool {
    Command::new("iptables").args(args).output().map(|o| o.status.success()).unwrap_or(false)
}

fn net_inspect(s: &Sys, name: &str) -> Option<serde_json::Value> {
    let o = s.fast_docker(&["network", "inspect", name]);
    if !o.ok() {
        return None;
    }
    serde_json::from_str::<serde_json::Value>(&o.stdout).ok().and_then(|v| v.get(0).cloned())
}

fn net_names(s: &Sys) -> Vec<String> {
    s.fast_docker(&["network", "ls", "--format", "{{.Name}}"]).stdout.lines().map(String::from).collect()
}

/// fast-docker names a user bridge `fdk-` + the first 11 characters of the network ID.
fn default_bridge_name(id: &str) -> String {
    format!("fdk-{}", &id[..11])
}

/// Removes a bridge interface left behind with no network (only a buggy build
/// leaves one): adopt it with a throwaway network of that bridge name and remove that.
fn reap_bridge(s: &Sys, bridge: &str) {
    if !iface_exists(bridge) {
        return;
    }
    let opt = format!("com.docker.network.bridge.name={}", bridge);
    let _ = s.fast_docker(&["network", "create", "-o", &opt, "pbt-reap"]);
    let _ = s.fast_docker(&["network", "rm", "pbt-reap"]);
}

fn container_ips(s: &Sys, ids: &[String], net: &str) -> Vec<String> {
    ids.iter()
        .map(|id| {
            let o = s.fast_docker(&["inspect", id]);
            let v: serde_json::Value = serde_json::from_str(&o.stdout).unwrap_or_default();
            v[0]["NetworkSettings"]["Networks"][net]["IPAddress"].as_str().unwrap_or_default().to_string()
        })
        .collect()
}

/// (network, bridge, subnet, enable_icc, enable_ip_masquerade) of a created network.
type Made = (String, String, String, Option<bool>, Option<bool>);

proptest! {
    #![proptest_config(common::config(6))]

    /// A-53: containers started concurrently on one network (some others created
    /// on it and not started) all get distinct IPv4 addresses.
    #[test]
    #[ignore = "system: needs root and cgroup2 (scripts/bug_pbt_system.sh)"]
    fn a53_prop_concurrent_starts_get_distinct_ips(starts in 3usize..8, idle in 0usize..3) {
        let s = Sys::new();
        prop_assert!(s.fast_docker(&["network", "create", "pbtnet"]).ok());
        for _ in 0..idle {
            prop_assert!(s.fast_docker(&["create", "--network", "pbtnet", common::IMAGE, "sleep", "60"]).ok());
        }
        let ids: Vec<String> = std::thread::scope(|sc| {
            let hs: Vec<_> = (0..starts).map(|_| sc.spawn(|| s.fast_docker(&["run", "-d", "--network", "pbtnet", common::IMAGE, "sleep", "60"]))).collect();
            hs.into_iter().map(|h| h.join().unwrap()).map(|o| { assert!(o.ok(), "{:?}", o); o.stdout.trim().to_string() }).collect()
        });
        let ips = container_ips(&s, &ids, "pbtnet");
        let distinct: std::collections::BTreeSet<&String> = ips.iter().collect();
        prop_assert!(ips.iter().all(|ip| !ip.is_empty()), "{:?}", ips);
        prop_assert_eq!(distinct.len(), ips.len(), "duplicate IPs: {:?}", ips);
    }

    /// A-54: `network rm` racing container starts on that network never leaves the
    /// network's bridge behind: once every operation has finished and the network
    /// is gone, no interface of that name exists.
    #[test]
    #[ignore = "system: needs root and cgroup2 (scripts/bug_pbt_system.sh)"]
    fn a54_prop_network_rm_racing_starts_leaves_no_bridge(
        starts in proptest::collection::vec(0u64..60, 2..6),
        rm_delay in 0u64..40,
    ) {
        let s = Sys::new();
        let mut leaked = Vec::new();
        for round in 0..3 {
            prop_assert!(s.fast_docker(&["network", "create", "racenet"]).ok());
            let id = net_inspect(&s, "racenet").unwrap()["Id"].as_str().unwrap().to_string();
            let bridge = default_bridge_name(&id);
            prop_assert!(iface_exists(&bridge));
            std::thread::scope(|sc| {
                for d in &starts {
                    let d = *d + round * 7;
                    let s = &s;
                    sc.spawn(move || {
                        std::thread::sleep(Duration::from_millis(d));
                        let _ = s.fast_docker(&["run", "-d", "--network", "racenet", common::IMAGE, "sleep", "60"]);
                    });
                }
                std::thread::sleep(Duration::from_millis(rm_delay));
                let _ = s.fast_docker(&["network", "rm", "racenet"]);
            });
            // Settle: remove every container, then the network if it is still there.
            let ids = s.ids();
            if !ids.is_empty() {
                let mut a = vec!["rm", "-f"];
                a.extend(ids.iter().map(|x| x.as_str()));
                let _ = s.fast_docker(&a);
            }
            if net_names(&s).iter().any(|n| n == "racenet") {
                prop_assert!(s.fast_docker(&["network", "rm", "racenet"]).ok());
            }
            if iface_exists(&bridge) {
                leaked.push(bridge.clone());
                reap_bridge(&s, &bridge);
            }
        }
        prop_assert!(leaked.is_empty(), "bridges left behind by removed networks: {:?}", leaked);
    }

    /// A-56: the bridge driver options are honoured. `com.docker.network.bridge.name`
    /// names the interface (1-15 characters, unique, else create fails);
    /// `enable_icc=false` drops traffic between the bridge's ports;
    /// `enable_ip_masquerade=false` leaves the subnet un-NATed. Removal takes the
    /// interface and the rules away.
    #[test]
    #[ignore = "system: needs root and cgroup2 (scripts/bug_pbt_system.sh)"]
    fn a56_prop_bridge_driver_options_are_honoured(
        nets in proptest::collection::vec((
            proptest::option::of(prop_oneof![
                3 => (0usize..3).prop_map(|i| format!("pbtbr{}", i)),
                1 => Just("pbt456789abcdef".to_string()),   // 15 characters
                1 => Just("pbt456789abcdefg".to_string()),  // 16 characters
                1 => Just(String::new()),
            ]),
            proptest::option::of(any::<bool>()),
            proptest::option::of(any::<bool>()),
        ), 1..4),
    ) {
        let s = Sys::new();
        let mut taken: Vec<String> = Vec::new();
        let mut made: Vec<Made> = Vec::new();
        for (i, (name, icc, masq)) in nets.iter().enumerate() {
            let net = format!("opt{}", i);
            let mut args: Vec<String> = vec!["network".into(), "create".into()];
            if let Some(n) = name {
                args.extend(["-o".into(), format!("com.docker.network.bridge.name={}", n)]);
            }
            if let Some(v) = icc {
                args.extend(["-o".into(), format!("com.docker.network.bridge.enable_icc={}", v)]);
            }
            if let Some(v) = masq {
                args.extend(["-o".into(), format!("com.docker.network.bridge.enable_ip_masquerade={}", v)]);
            }
            args.push(net.clone());
            let o = s.fast_docker(&args.iter().map(String::as_str).collect::<Vec<_>>());
            let valid = name.as_ref().is_none_or(|n| !n.is_empty() && n.len() <= 15 && !taken.contains(n));
            prop_assert_eq!(o.ok(), valid, "create {:?}: {:?}", args, o);
            if !valid {
                continue;
            }
            let v = net_inspect(&s, &net).unwrap();
            let id = v["Id"].as_str().unwrap().to_string();
            let bridge = name.clone().unwrap_or_else(|| default_bridge_name(&id));
            taken.push(bridge.clone());
            let subnet = v["IPAM"]["Config"][0]["Subnet"].as_str().unwrap().to_string();
            made.push((net, bridge, subnet, *icc, *masq));
        }
        for (net, bridge, subnet, icc, masq) in &made {
            prop_assert!(iface_exists(bridge) && is_bridge(bridge), "{}: no bridge {}", net, bridge);
            let drop = iptables_has(&["-C", "FORWARD", "-i", bridge, "-o", bridge, "-j", "DROP"]);
            prop_assert_eq!(drop, *icc == Some(false), "{}: icc DROP rule present = {}", net, drop);
            let nat = iptables_has(&["-t", "nat", "-C", "POSTROUTING", "-s", subnet, "!", "-o", bridge, "-j", "MASQUERADE"]);
            prop_assert_eq!(nat, *masq != Some(false), "{}: MASQUERADE present = {}", net, nat);
        }
        for (net, bridge, subnet, _, _) in &made {
            prop_assert!(s.fast_docker(&["network", "rm", net]).ok());
            prop_assert!(!iface_exists(bridge), "{} left after rm", bridge);
            prop_assert!(!iptables_has(&["-C", "FORWARD", "-i", bridge, "-o", bridge, "-j", "DROP"]));
            prop_assert!(!iptables_has(&["-t", "nat", "-C", "POSTROUTING", "-s", subnet, "!", "-o", bridge, "-j", "MASQUERADE"]));
        }
    }

    /// A-58: `network create` creates the bridge at once and reports driver errors
    /// there: it succeeds exactly when the interface exists afterwards, and a
    /// failed create leaves no network behind.
    #[test]
    #[ignore = "system: needs root and cgroup2 (scripts/bug_pbt_system.sh)"]
    fn a58_prop_create_succeeds_iff_bridge_exists(
        names in proptest::collection::vec(proptest::option::of(prop_oneof![
            2 => "pbt[a-z0-9]{1,8}",
            1 => "pbt[/: ][a-z]{1,4}",   // characters the kernel refuses in an interface name
        ]), 1..4),
    ) {
        let s = Sys::new();
        for (i, name) in names.iter().enumerate() {
            let net = format!("eager{}", i);
            let mut args = vec!["network".to_string(), "create".to_string()];
            if let Some(n) = name {
                args.extend(["-o".to_string(), format!("com.docker.network.bridge.name={}", n)]);
            }
            args.push(net.clone());
            let o = s.fast_docker(&args.iter().map(String::as_str).collect::<Vec<_>>());
            let listed = net_names(&s).contains(&net);
            if o.ok() {
                let id = net_inspect(&s, &net).unwrap()["Id"].as_str().unwrap().to_string();
                let bridge = name.clone().unwrap_or_else(|| default_bridge_name(&id));
                prop_assert!(iface_exists(&bridge), "create {} succeeded but bridge {} does not exist", net, bridge);
                prop_assert!(listed);
            } else {
                prop_assert!(!listed, "failed create {} left the network: {:?}", net, o);
                let meta = s.root.join("networks").join(format!("{}.json", net));
                prop_assert!(!meta.exists(), "{} left behind", meta.display());
            }
            let _ = s.fast_docker(&["network", "rm", &net]);
        }
    }
}

proptest! {
    #![proptest_config(common::config(3))]

    /// A-57: `swarm leave` removes only swarm-scoped networks: every local network
    /// present before leaving, docker_gwbridge (and its interface) included, is
    /// still there afterwards.
    #[test]
    #[ignore = "system: needs root and cgroup2 (scripts/bug_pbt_system.sh)"]
    fn a57_prop_swarm_leave_keeps_local_networks(locals in 0usize..3) {
        let s = Sys::new();
        for i in 0..locals {
            let name = format!("local{}", i);
            prop_assert!(s.fast_docker(&["network", "create", &name]).ok());
        }
        let init = s.fast_docker(&["swarm", "init", "--advertise-addr", "127.0.0.1"]);
        prop_assert!(init.ok(), "swarm init: {:?}", init);
        let before: Vec<(String, String)> = s.fast_docker(&["network", "ls", "--format", "{{.Name}} {{.Scope}}"]).stdout.lines()
            .filter_map(|l| l.split_once(' ').map(|(a, b)| (a.to_string(), b.to_string()))).collect();
        prop_assert!(before.iter().any(|(n, _)| n == "docker_gwbridge"), "{:?}", before);
        let leave = s.fast_docker(&["swarm", "leave", "--force"]);
        prop_assert!(leave.ok(), "swarm leave: {:?}", leave);
        let after = net_names(&s);
        for (n, scope) in &before {
            if scope != "swarm" {
                prop_assert!(after.contains(n), "{} removed by swarm leave; after = {:?}", n, after);
            }
        }
        prop_assert!(iface_exists("docker_gwbridge"), "docker_gwbridge interface removed");
        let _ = s.fast_docker(&["network", "rm", "docker_gwbridge"]);
    }
}
