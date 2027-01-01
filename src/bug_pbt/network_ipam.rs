//! Past-bug properties of addresses, MAC addresses and published ports
//! (tests/bug_pbt/bugs/G-91.json to G-96.json). The models count in plain integers
//! from the definition of a CIDR block; reserved addresses follow moby v28.5.2,
//! `libnetwork/ipams/defaultipam` `newPoolData`.

use super::*;
use proptest::prelude::*;
use proptest::test_runner::{Config, TestRunner};

fn isolated(test: &str, body: impl FnOnce()) {
    const CASE: &str = "FAST_DOCKER_BUGPBT_IPAM_CASE";
    if std::env::var(CASE).as_deref() == Ok(test) {
        body();
        return;
    }
    let root = std::env::temp_dir().join(format!("fast-docker-bugpbt-ipam-{}", util::random_id()));
    fs::create_dir_all(&root).unwrap();
    let result = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", test, "--nocapture", "--test-threads=1"])
        .env(CASE, test)
        .env("FAST_DOCKER_ROOT", &root)
        .output()
        .unwrap();
    let _ = fs::remove_dir_all(&root);
    assert!(result.status.success(), "child case failed: {}\n{}", String::from_utf8_lossy(&result.stdout), String::from_utf8_lossy(&result.stderr));
}

fn runner(cases: u32) -> TestRunner {
    TestRunner::new(Config { cases, failure_persistence: None, ..Config::default() })
}

fn fresh_store() {
    for d in ["networks", "containers"] {
        let _ = fs::remove_dir_all(util::root().join(d));
    }
    fs::create_dir_all(net_root()).unwrap();
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 2048, failure_persistence: None, ..ProptestConfig::default() })]

    /// A MAC address is six octets of two hexadecimal digits and nothing else, in one of
    /// the forms of Go's net.ParseMAC, which moby uses.
    #[test]
    fn g91_prop_a_mac_address_is_six_octets(octets in proptest::collection::vec(prop_oneof![12 => "[0-9a-fA-F]{2}", 1 => "[0-9a-fA-F]{0,3}", 1 => "[g-z+-][0-9]"], 4..9)) {
        let valid = octets.len() == 6 && octets.iter().all(|o| o.len() == 2 && o.bytes().all(|b| b.is_ascii_hexdigit()));
        let parsed = parse_mac(&octets.join(":"));
        prop_assert_eq!(parsed.is_some(), valid);
        prop_assert!(parsed.is_none_or(|m| mac_string(m) == octets.join(":").to_lowercase()));
        prop_assert_eq!(parse_mac(&octets.join("-")), parsed);
        if valid {
            prop_assert_eq!(parse_mac(&octets.chunks(2).map(|c| c.concat()).collect::<Vec<_>>().join(".")), parsed);
        }
    }

    /// docker/go-connections nat.ParsePortSpec: a range goes up, a container port is
    /// required, and two ranges have the same length.
    #[test]
    fn g92_prop_published_ranges_are_whole(host in proptest::option::of((any::<u16>(), prop_oneof![Just(0i32), -3i32..6])), container in proptest::option::of((any::<u16>(), prop_oneof![Just(0i32), -3i32..6]))) {
        let text = |r: Option<(u16, i32)>| r.map(|(a, d)| (a, (i32::from(a) + d).clamp(0, 65535) as u16)).map(|(a, b)| (a, b, if a == b { a.to_string() } else { format!("{a}-{b}") }));
        let (host, container) = (text(host), text(container));
        let spec = format!("{}:{}", host.as_ref().map_or("", |h| &h.2), container.as_ref().map_or("", |c| &c.2));
        let result = parse_publish(&spec);
        let expected = container.as_ref().filter(|(c0, c1, _)| c0 <= c1).filter(|(c0, c1, _)| host.as_ref().is_none_or(|(h0, h1, _)| h0 <= h1 && (c0 == c1 || h1 - h0 == c1 - c0)));
        prop_assert_eq!(result.is_ok(), expected.is_some(), "{}: {:?}", spec, result);
        if let (Ok(ports), Some((c0, c1, _))) = (result, expected) {
            let got: Vec<(u16, u16)> = ports.iter().map(|p| (p.host_port, p.container_port)).collect();
            let want: Vec<(u16, u16)> = (*c0..=*c1).enumerate().map(|(i, c)| (host.as_ref().map_or(0, |(h0, _, _)| h0 + i as u16), c)).collect();
            prop_assert_eq!(got, want);
        }
    }
}

#[test]
fn g91_example_junk_octet() {
    for bad in ["02:42:zz:ac:11:00:02", "02:42:ac-11:00:02", "0242.ac11", "02", ""] {
        assert_eq!(parse_mac(bad), None, "{bad}");
    }
}

#[test]
fn g92_example_ranges() {
    for spec in ["65535:1-2", "8080:90-80", "90-80:80", "8080:", "80-81:80-82"] {
        assert!(parse_publish(spec).is_err(), "{spec}");
    }
}

/// A subnet of `1 << bits` addresses around `seed`, and its first address.
fn block(seed: u32, bits: u32) -> (u64, u64) {
    let size = 1u64 << bits;
    (u64::from(seed) / size * size, size)
}

fn v4(n: u64) -> String {
    Ipv4Addr::from(n as u32).to_string()
}

/// Offsets an endpoint may have in an IPv4 block of `size` addresses.
fn usable(size: u64) -> std::ops::Range<u64> {
    if size <= 2 { 0..size } else { 1..size - 1 }
}

#[test]
fn g93_prop_a_network_has_a_whole_block_and_its_gateway_inside() {
    isolated("network::bug_pbt_ipam::g93_prop_a_network_has_a_whole_block_and_its_gateway_inside", || {
        let offset = || prop_oneof![Just(0i64), Just(1), -2i64..3, any::<i32>().prop_map(i64::from)];
        runner(400)
            .run(&(0x0b00_0000u32..0xdf00_0000, 0u32..14, offset(), proptest::option::of((offset(), any::<bool>()))), |(seed, bits, skew, gateway)| {
                fresh_store();
                let (first, size) = block(seed, bits);
                let base = first + skew.rem_euclid(size as i64) as u64;
                let gateway = gateway.map(|(o, from_end)| (first as i64 + o + if from_end { size as i64 - 1 } else { 0 }).clamp(1, i64::from(u32::MAX)) as u64);
                let opts = CreateNet { subnets: vec![format!("{}/{}", v4(base), 32 - bits)], gateways: gateway.map(v4).into_iter().collect(), ..Default::default() };
                let result = create_local("n", opts);
                let good_gateway = gateway.is_none_or(|g| g >= first && usable(size).contains(&(g - first)));
                prop_assert_eq!(result.is_ok(), base == first && good_gateway, "{:?}", result);
                if let Ok(n) = result {
                    prop_assert_eq!(n.gateway, v4(gateway.unwrap_or(first + usable(size).start)));
                }
                Ok(())
            })
            .unwrap();
    });
}

#[test]
fn g93_example_host_bits_and_foreign_gateway() {
    isolated("network::bug_pbt_ipam::g93_example_host_bits_and_foreign_gateway", || {
        let create = |subnet: &str, gateway: &str| create_local("n", CreateNet { subnets: vec![subnet.into()], gateways: vec![gateway.into()], ..Default::default() }).unwrap_err().to_string();
        assert_eq!(create("10.5.0.9/24", "10.5.0.1"), "invalid network config:\ninvalid subnet 10.5.0.9/24: it should be 10.5.0.0/24");
        assert_eq!(create("10.5.0.0/24", "10.6.0.1"), "invalid network config:\ninvalid gateway 10.6.0.1: parent subnet 10.5.0.0/24 doesn't contain this address");
    });
}

fn stored(id: &str, labels: BTreeMap<String, String>) {
    let mut c = Container { id: id.to_string(), name: id[60..].to_string(), created: 1, ..Default::default() };
    c.spec.labels = labels;
    c.create().unwrap();
    c.update_state(|s| s.status = "created".into()).unwrap();
}

fn id(i: usize) -> String {
    format!("{:064x}", 0xb000 + i)
}

#[derive(Clone, Debug)]
enum Op {
    Allocate { owner: usize, request4: Option<i64>, request6: Option<i64> },
    Release(usize),
}

fn op() -> impl Strategy<Value = Op> {
    let request = || proptest::option::weighted(0.4, -3i64..20);
    prop_oneof![
        3 => (0usize..8, request(), request()).prop_map(|(owner, request4, request6)| Op::Allocate { owner, request4, request6 }),
        1 => (0usize..8).prop_map(Op::Release),
    ]
}

/// The address of one family by the model: the requested one when it is usable and free,
/// else any usable free one.
fn allowed(request: Option<i64>, hosts: &std::ops::Range<i64>, gateway: i64, taken: &BTreeMap<i64, usize>) -> Vec<i64> {
    let free = |o: &i64| hosts.contains(o) && *o != gateway && !taken.contains_key(o);
    request.map_or_else(|| hosts.clone().filter(free).collect(), |o| Some(o).filter(free).into_iter().collect())
}

/// Every address handed out is inside the block, is not reserved, is not the gateway
/// and has one owner, for any sequence of requests and releases on small blocks.
#[test]
fn g94_prop_addresses_are_inside_free_and_not_the_gateway() {
    isolated("network::bug_pbt_ipam::g94_prop_addresses_are_inside_free_and_not_the_gateway", || {
        runner(120)
            .run(&(2u32..5, 1u32..5, 0usize..3, proptest::collection::vec(op(), 1..24)), |(bits4, bits6, gateway, ops)| {
                fresh_store();
                (0..8).for_each(|i| stored(&id(i), BTreeMap::new()));
                let (size4, size6) = (1i64 << bits4, 1i64 << bits6);
                let (hosts4, hosts6) = (1..size4 - 1, 1..size6);
                let (gw4, gw6) = (1 + gateway as i64 % (size4 - 2), 1 + gateway as i64 % (size6 - 1));
                let (first4, first6) = (0x0a7b_0040i64, 0xfd00_0000_0000_0000_0000_0000_0000_0040u128 as i128);
                let at4 = |o: i64| Ipv4Addr::from((first4 + o) as u32);
                let at6 = |o: i64| Ipv6Addr::from((first6 + i128::from(o)) as u128);
                let n = Network { id: id(99), name: "small".into(), driver: "bridge".into(), subnet: format!("{}/{}", at4(0), 32 - bits4), gateway: at4(gw4).to_string(), ipv6: true, subnet6: format!("{}/{}", at6(0), 128 - bits6), gateway6: at6(gw6).to_string(), ..Default::default() };
                util::write_json(&net_root().join("small.json"), &n).unwrap();
                let (mut taken4, mut taken6) = (BTreeMap::new(), BTreeMap::new());
                for op in ops {
                    match op {
                        Op::Allocate { owner, request4, request6 } => {
                            let before = (taken4.clone(), taken6.clone());
                            taken4.retain(|_, o| *o != owner);
                            taken6.retain(|_, o| *o != owner);
                            let (allow4, allow6) = (allowed(request4, &hosts4, gw4, &taken4), allowed(request6, &hosts6, gw6, &taken6));
                            let got = allocate(&n, &id(owner), request4.map(at4), request6.map(at6));
                            prop_assert_eq!(got.is_ok(), !allow4.is_empty() && !allow6.is_empty(), "{:?} of {:?}/{:?}", got, allow4, allow6);
                            match got {
                                Ok((ip4, ip6)) => {
                                    let o4 = i64::from(u32::from(ip4)) - first4;
                                    let o6 = (u128::from(ip6.unwrap()) as i128 - first6) as i64;
                                    prop_assert!(allow4.contains(&o4) && allow6.contains(&o6), "{} {:?}", ip4, ip6);
                                    taken4.insert(o4, owner);
                                    taken6.insert(o6, owner);
                                }
                                Err(_) => (taken4, taken6) = before,
                            }
                        }
                        Op::Release(owner) => {
                            release_ip("small", &id(owner));
                            taken4.retain(|_, o| *o != owner);
                            taken6.retain(|_, o| *o != owner);
                        }
                    }
                    let model: BTreeMap<String, String> = taken4.iter().map(|(o, w)| (at4(*o).to_string(), id(*w))).chain(taken6.iter().map(|(o, w)| (at6(*o).to_string(), id(*w)))).collect();
                    prop_assert_eq!(leases_of(&n).unwrap(), model);
                }
                Ok(())
            })
            .unwrap();
    });
}

#[test]
fn g94_example_requested_addresses() {
    isolated("network::bug_pbt_ipam::g94_example_requested_addresses", || {
        fresh_store();
        let n = Network { id: id(99), name: "small".into(), subnet: "10.5.0.0/24".into(), gateway: "10.5.0.1".into(), ..Default::default() };
        let ask = |ip: &str| allocate(&n, &id(1), Some(ip.parse().unwrap()), None).map_err(|e| e.to_string());
        assert_eq!(ask("192.168.1.1").unwrap_err(), "no configured subnet or ip-range contain the IP address 192.168.1.1");
        for reserved in ["10.5.0.0", "10.5.0.1", "10.5.0.255"] {
            assert_eq!(ask(reserved).unwrap_err(), "Address already in use");
        }
        assert_eq!(ask("10.5.0.9").unwrap().0, Ipv4Addr::new(10, 5, 0, 9));
    });
}

/// Leases that cannot be read are an error and stay as they are.
#[test]
fn g95_prop_unreadable_leases_give_out_no_address() {
    isolated("network::bug_pbt_ipam::g95_prop_unreadable_leases_give_out_no_address", || {
        runner(64)
            .run(&(1usize..6, 1usize..60, any::<bool>()), |(owners, cut, release)| {
                fresh_store();
                (0..owners).for_each(|i| stored(&id(i), BTreeMap::new()));
                let n = Network { id: id(99), name: "small".into(), subnet: "10.5.0.0/28".into(), gateway: "10.5.0.1".into(), ..Default::default() };
                util::write_json(&net_root().join("small.json"), &n).unwrap();
                for i in 0..owners {
                    allocate(&n, &id(i), None, None).unwrap();
                }
                let whole = fs::read(leases_path(&n)).unwrap();
                let torn = &whole[..whole.len() - cut.min(whole.len() - 1)];
                fs::write(leases_path(&n), torn).unwrap();
                if release {
                    release_ip("small", &id(0));
                } else {
                    prop_assert!(allocate(&n, &id(owners), None, None).is_err());
                }
                prop_assert_eq!(fs::read(leases_path(&n)).unwrap(), torn);
                Ok(())
            })
            .unwrap();
    });
}

/// The address of a live swarm task goes to the container of that task only.
#[test]
fn g96_prop_a_task_address_passes_only_to_its_container() {
    isolated("network::bug_pbt_ipam::g96_prop_a_task_address_passes_only_to_its_container", || {
        runner(48)
            .run(&(proptest::option::of(0usize..3), 0usize..3, 2u8..14), |(label, task, host)| {
                fresh_store();
                let tasks = util::root().join("swarm/tasks");
                fs::create_dir_all(&tasks).unwrap();
                util::write_json(&util::root().join("swarm/state.json"), &serde_json::json!({"NodeID": "me", "Role": "manager"})).unwrap();
                util::write_json(&tasks.join(format!("t{task}.json")), &serde_json::json!({"ID": format!("t{task}"), "DesiredState": "running", "Status": {"State": "preparing"}})).unwrap();
                let owner = format!("task-t{task}");
                prop_assert!(crate::swarm::lease_owner_live(&owner));
                stored(&id(1), label.map(|l| ("com.docker.swarm.task.id".to_string(), format!("t{l}"))).into_iter().collect());
                let n = Network { id: id(99), name: "small".into(), subnet: "10.5.0.0/28".into(), gateway: "10.5.0.1".into(), ..Default::default() };
                let ip = Ipv4Addr::new(10, 5, 0, host);
                set_leases(&n, &[(ip.to_string(), owner)].into()).unwrap();
                let got = allocate(&n, &id(1), Some(ip), None);
                prop_assert_eq!(got.is_ok(), label == Some(task), "{:?}", got);
                Ok(())
            })
            .unwrap();
    });
}
