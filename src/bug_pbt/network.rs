//! Property tests for past bugs in bridge networks, IPAM, subnet choice, /etc/hosts
//! and resolv.conf generation (tests/bug_pbt/bugs/*.json: A-53, A-55, A-60, B-04,
//! B-25, B-27, C-29, C-30, F-24).
//!
//! Expected values come from models written here from the definitions (CIDR blocks
//! as integer intervals computed by division, Docker 29's resolv.conf/hosts layout,
//! lease ownership rules), never from this module's helpers.

use super::*;
use proptest::prelude::*;
use proptest::test_runner::{Config, TestRunner};
use std::collections::BTreeSet;

// ---------------------------------------------------------------------------
// Child-process store isolation (FAST_DOCKER_ROOT never changes in the parent).

fn isolated_store_case(test: &str, body: impl FnOnce()) {
    if std::env::var("FAST_DOCKER_NET_PBT_TEST").as_deref() == Ok(test) {
        body();
        return;
    }
    let root = std::env::temp_dir().join(format!("fast-docker-net-pbt-{}", util::random_id()));
    fs::create_dir_all(&root).unwrap();
    let result = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", test, "--nocapture", "--include-ignored"])
        .env("FAST_DOCKER_NET_PBT_TEST", test)
        .env("FAST_DOCKER_ROOT", &root)
        .env_remove("FAST_DOCKER_BRIDGE_SUBNET")
        .env_remove("FAST_DOCKER_BRIDGE_GATEWAY")
        .output()
        .unwrap();
    fs::remove_dir_all(&root).unwrap();
    assert!(result.status.success(), "child case failed: {}\n{}", String::from_utf8_lossy(&result.stdout), String::from_utf8_lossy(&result.stderr));
}

/// Empties the (child's private) store between generated cases.
fn fresh_store() {
    let root = util::root();
    for d in ["networks", "containers", "swarm"] {
        let _ = fs::remove_dir_all(root.join(d));
    }
}

fn runner(cases: u32) -> TestRunner {
    TestRunner::new(Config { cases, failure_persistence: None, ..Config::default() })
}

// ---------------------------------------------------------------------------
// Independent IPv4 CIDR model: a block of 2^(32-len) addresses aligned by division.

fn model_range(cidr: &str) -> Option<(u64, u64)> {
    let (ip, len) = cidr.split_once('/')?;
    let octets: Vec<u64> = ip.split('.').map(|o| o.parse::<u8>().ok().map(u64::from)).collect::<Option<_>>()?;
    if octets.len() != 4 {
        return None;
    }
    let len: u64 = len.parse().ok().filter(|l| *l <= 32)?;
    let addr = octets.iter().fold(0u64, |a, o| a * 256 + o);
    let block = 1u64 << (32 - len);
    let start = addr - addr % block;
    Some((start, start + block - 1))
}

fn model_overlap(a: &str, b: &str) -> bool {
    match (model_range(a), model_range(b)) {
        (Some((a0, a1)), Some((b0, b1))) => !(a1 < b0 || b1 < a0),
        _ => false,
    }
}

/// Octets and prefix lengths at the boundaries that matter here: the 10.88-10.254
/// bridge pool, 10.0.x overlay pool, /0, /8, /15-/17, /23-/25, /31, /32.
fn octet() -> impl Strategy<Value = u8> {
    prop_oneof![Just(0u8), Just(1), Just(10), Just(87), Just(88), Just(89), Just(127), Just(128), Just(172), Just(254), Just(255), any::<u8>()]
}

fn prefix_len() -> impl Strategy<Value = u8> {
    prop_oneof![Just(0u8), Just(1), Just(7), Just(8), Just(9), Just(15), Just(16), Just(17), Just(23), Just(24), Just(25), Just(31), Just(32), 0u8..=32]
}

/// Any CIDR text (host bits may be set).
fn cidr() -> impl Strategy<Value = String> {
    (prop_oneof![3 => Just(10u8), 1 => octet()], octet(), octet(), octet(), prefix_len()).prop_map(|(a, b, c, d, l)| format!("{}.{}.{}.{}/{}", a, b, c, d, l))
}

/// A CIDR with host bits cleared (what a route or an existing network holds).
fn canonical_cidr() -> impl Strategy<Value = String> {
    cidr().prop_map(|c| {
        let (s, e) = model_range(&c).unwrap();
        let len = 32 - (e - s + 1).trailing_zeros();
        format!("{}/{}", Ipv4Addr::from(s as u32), len)
    })
}

/// Addresses near the bridge pool boundaries, mostly inside 10.0.0.0/8.
fn pool_neighbour() -> impl Strategy<Value = String> {
    prop_oneof![
        3 => canonical_cidr(),
        2 => (86u8..=92, prop_oneof![Just(15u8), Just(16), Just(17), Just(24)]).prop_map(|(b, l)| format!("10.{}.0.0/{}", b, l)),
        1 => (0u8..=255).prop_map(|c| format!("10.0.{}.0/24", c)),
        1 => Just("10.0.0.0/8".to_string()),
        1 => Just("10.128.0.0/9".to_string()),
        1 => Just("0.0.0.0/0".to_string()),
    ]
}

/// The candidates both pickers draw from, written out independently.
fn bridge_candidates() -> Vec<String> {
    (88..=254).map(|i| format!("10.{}.0.0/16", i)).collect()
}

fn overlay_candidates() -> Vec<String> {
    (0..=255).map(|i| format!("10.0.{}.0/24", i)).collect()
}

// ---------------------------------------------------------------------------
// B-25: subnet overlap and the auto-picker.

proptest! {
    #![proptest_config(ProptestConfig { cases: 2048, failure_persistence: None, ..ProptestConfig::default() })]

    /// B-25: two IPv4 subnets overlap exactly when their address blocks intersect
    /// (host bits ignored, /0 and /32 included); unparsable text never overlaps.
    #[test]
    fn b25_prop_overlap_matches_interval_model(
        a in prop_oneof![8 => cidr(), 1 => Just("garbage".to_string()), 1 => Just("10.0.0.0/33".to_string()), 1 => Just("10.0.0/8".to_string()), 1 => Just("".to_string())],
        b in cidr(),
    ) {
        prop_assert_eq!(subnets_overlap(&a, &b), model_overlap(&a, &b), "{} vs {}", a, b);
        prop_assert_eq!(subnets_overlap(&b, &a), model_overlap(&a, &b), "{} vs {}", b, a);
    }
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 1024, failure_persistence: None, ..ProptestConfig::default() })]

    /// B-25: an auto-picked subnet (bridge or overlay) never overlaps a subnet already
    /// in use, and the picker gives up only when every candidate overlaps one.
    #[test]
    fn b25_prop_auto_subnet_never_overlaps_a_used_subnet(
        used in proptest::collection::vec(pool_neighbour(), 0..8),
        overlay in any::<bool>(),
    ) {
        let (driver, candidates) = if overlay { ("overlay", overlay_candidates()) } else { ("bridge", bridge_candidates()) };
        let free: Vec<&String> = candidates.iter().filter(|c| !used.iter().any(|u| model_overlap(u, c))).collect();
        match auto_subnet(driver, &used, &[]) {
            Some(s) => {
                prop_assert!(candidates.contains(&s), "{} is not a {} candidate", s, driver);
                for u in &used {
                    prop_assert!(!model_overlap(u, &s), "picked {} overlaps used {}", s, u);
                }
            }
            None => prop_assert!(free.is_empty(), "gave up although {:?} are free", free),
        }
    }

    /// C-30: an auto-allocated bridge subnet overlaps neither an existing network
    /// nor a host route; it is absent only when every 10.x.0.0/16 candidate is
    /// taken. Overlay networks keep using only the existing networks.
    #[test]
    fn c30_prop_auto_bridge_subnet_avoids_networks_and_host_routes(
        used in proptest::collection::vec(pool_neighbour(), 0..5),
        routes in proptest::collection::vec(pool_neighbour(), 0..5),
        overlay in any::<bool>(),
    ) {
        let (driver, candidates) = if overlay { ("overlay", overlay_candidates()) } else { ("bridge", bridge_candidates()) };
        let blocked: Vec<&String> = if overlay { used.iter().collect() } else { used.iter().chain(&routes).collect() };
        let free: Vec<&String> = candidates.iter().filter(|c| !blocked.iter().any(|u| model_overlap(u, c))).collect();
        match auto_subnet(driver, &used, &routes) {
            Some(s) => {
                prop_assert!(candidates.contains(&s));
                for u in &blocked {
                    prop_assert!(!model_overlap(u, &s), "picked {} overlaps {}", s, u);
                }
            }
            None => prop_assert!(free.is_empty(), "gave up although {:?} are free", free),
        }
    }
}

#[test]
fn c30_example_route_10_89_skipped() {
    assert_eq!(auto_subnet("bridge", &["10.88.0.0/16".into()], &["10.89.0.0/16".into()]).as_deref(), Some("10.90.0.0/16"));
}

#[test]
fn b25_example_user_24_inside_auto_16() {
    assert!(subnets_overlap("10.89.0.0/16", "10.89.5.0/24"));
    assert_eq!(auto_subnet("bridge", &["10.88.0.0/16".into(), "10.89.5.0/24".into()], &[]).as_deref(), Some("10.90.0.0/16"));
}

// ---------------------------------------------------------------------------
// C-29: the default bridge subnet vs host routes.

/// One `/proc/net/route` line: destination and mask in the kernel's
/// little-endian hex.
fn route_line(iface: &str, cidr: &str) -> String {
    let (s, e) = model_range(cidr).unwrap();
    let mask: u32 = !((e - s) as u32);
    format!("{}\t{:08X}\t00000000\t0001\t0\t0\t0\t{:08X}\t0\t0\t0", iface, (s as u32).swap_bytes(), mask.swap_bytes())
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 1024, failure_persistence: None, ..ProptestConfig::default() })]

    /// C-29: the default bridge takes a 10.x.0.0/16 that overlaps no host route
    /// (the default route and fast-docker0's own route excepted); only when every
    /// candidate is routed does it fall back to 10.88.0.0/16.
    #[test]
    fn c29_prop_default_bridge_subnet_avoids_host_routes(
        routes in proptest::collection::vec((prop_oneof![Just("eth0"), Just("eth1"), Just("fast-docker0"), Just("wg0")], pool_neighbour()), 0..6),
        default_route in any::<bool>(),
        garbage in any::<bool>(),
    ) {
        let mut text = String::from("Iface\tDestination\tGateway \tFlags\tRefCnt\tUse\tMetric\tMask\t\tMTU\tWindow\tIRTT\n");
        if default_route {
            text.push_str("eth0\t00000000\t010200C0\t0003\t0\t0\t0\t00000000\t0\t0\t0\n");
        }
        for (iface, c) in &routes {
            text.push_str(&route_line(iface, c));
            text.push('\n');
        }
        if garbage {
            text.push_str("garbage line\n");
        }
        let host: Vec<&String> = routes.iter().filter(|(i, c)| *i != "fast-docker0" && !c.ends_with("/0")).map(|(_, c)| c).collect();
        let free: Vec<String> = bridge_candidates().into_iter().filter(|c| !host.iter().any(|r| model_overlap(r, c))).collect();
        let s = pick_default_bridge_subnet(&text);
        if free.is_empty() {
            prop_assert_eq!(s, "10.88.0.0/16");
        } else {
            prop_assert!(free.contains(&s), "{} overlaps a host route in {:?}", s, host);
        }
    }
}

#[test]
fn c29_example_nested_fast_docker_on_10_88() {
    let routes = "Iface\tDestination\tGateway\tFlags\tRefCnt\tUse\tMetric\tMask\neth0\t0000580A\t00000000\t0001\t0\t0\t0\t0000FFFF\n";
    assert_eq!(pick_default_bridge_subnet(routes), "10.89.0.0/16");
}

// ---------------------------------------------------------------------------
// A-60: resolv.conf layout (Docker 29: nameserver lines, then search, then options).

fn word() -> impl Strategy<Value = String> {
    "[a-z][a-z0-9.-]{0,8}"
}

fn dns_server() -> impl Strategy<Value = String> {
    prop_oneof![
        (any::<u8>(), any::<u8>()).prop_map(|(a, b)| format!("192.0.{}.{}", a, b)),
        Just("8.8.8.8".to_string()),
        Just("2001:db8::53".to_string()),
    ]
}

fn kind_of(line: &str) -> u8 {
    match line.split_whitespace().next() {
        Some("nameserver") => 0,
        Some("search") => 1,
        Some("options") => 2,
        _ => 3,
    }
}

/// Lines are grouped as nameserver*, search?, options? (Docker's generated order).
fn assert_layout(out: &str) -> Result<(), TestCaseError> {
    let kinds: Vec<u8> = out.lines().map(kind_of).collect();
    prop_assert!(kinds.windows(2).all(|w| w[0] <= w[1]), "out of order:\n{}", out);
    prop_assert!(kinds.iter().filter(|k| **k == 1).count() <= 1, "several search lines:\n{}", out);
    prop_assert!(kinds.iter().filter(|k| **k == 2).count() <= 1, "several options lines:\n{}", out);
    Ok(())
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 512, failure_persistence: None, ..ProptestConfig::default() })]

    /// A-60: with --dns, resolv.conf is exactly the given nameservers in order, then
    /// the search line, then the options line.
    #[test]
    fn a60_prop_resolv_lists_nameservers_then_search_then_options(
        dns in proptest::collection::vec(dns_server(), 1..4),
        search in proptest::collection::vec(word(), 0..4),
        options in proptest::collection::vec(prop_oneof![Just("ndots:2".to_string()), Just("rotate".to_string()), Just("timeout:1".to_string())], 0..3),
        upstream_search in proptest::option::of(proptest::collection::vec(word(), 1..3)),
    ) {
        let mut expect: Vec<String> = dns.iter().map(|d| format!("nameserver {}", d)).collect();
        if !search.is_empty() {
            expect.push(format!("search {}", search.join(" ")));
        }
        if !options.is_empty() {
            expect.push(format!("options {}", options.join(" ")));
        }
        let out = host_resolv(&dns, &search, &options);
        assert_layout(&out)?;
        prop_assert_eq!(out.lines().map(String::from).collect::<Vec<_>>(), expect);

        // Embedded DNS: one nameserver (127.0.0.11), the user's search list or else
        // the upstream's first one, then the options (ndots:0 by default).
        let upstream = match &upstream_search {
            Some(s) => format!("nameserver 192.0.2.1\nsearch {}\noptions ndots:5\n", s.join(" ")),
            None => "nameserver 192.0.2.1\n".to_string(),
        };
        let mut expect = vec!["nameserver 127.0.0.11".to_string()];
        if !search.is_empty() {
            expect.push(format!("search {}", search.join(" ")));
        } else if let Some(s) = &upstream_search {
            expect.push(format!("search {}", s.join(" ")));
        }
        expect.push(format!("options {}", if options.is_empty() { "ndots:0".to_string() } else { options.join(" ") }));
        let out = embedded_resolv(&upstream, &search, &options);
        assert_layout(&out)?;
        prop_assert_eq!(out.lines().map(String::from).collect::<Vec<_>>(), expect);
    }

    /// A-60 (same contract, the path without --dns): the host's resolv.conf with
    /// --dns-search/--dns-option applied still lists nameservers before search
    /// before options.
    ///
    /// Counterexample at HEAD: host "nameserver 192.0.2.1\n", search ["a"] gives
    /// "search a\nnameserver 192.0.2.1\n" (`resolv_from_host` writes the user's
    /// search line before copying the host's nameserver lines).
    #[test]
    #[ignore = "fails at HEAD: --dns-search without --dns writes search before the host's nameservers"]
    fn a60_prop_host_derived_resolv_keeps_the_same_layout(
        host_ns in proptest::collection::vec(dns_server(), 0..3),
        host_search in proptest::option::of(word()),
        host_options in proptest::option::of(Just("ndots:1".to_string())),
        search in proptest::collection::vec(word(), 0..3),
        options in proptest::collection::vec(Just("rotate".to_string()), 0..2),
    ) {
        let mut host = String::new();
        for n in &host_ns {
            host.push_str(&format!("nameserver {}\n", n));
        }
        if let Some(s) = &host_search {
            host.push_str(&format!("search {}\n", s));
        }
        if let Some(o) = &host_options {
            host.push_str(&format!("options {}\n", o));
        }
        assert_layout(&resolv_from_host(&host, &search, &options))?;
    }
}

#[test]
fn a60_example_dns_and_search() {
    assert_eq!(host_resolv(&["1.1.1.1".into()], &["example.com".into()], &[]), "nameserver 1.1.1.1\nsearch example.com\n");
    assert_eq!(embedded_resolv("search corp\n", &[], &[]), "nameserver 127.0.0.11\nsearch corp\noptions ndots:0\n");
}

// ---------------------------------------------------------------------------
// B-04: the fixed /etc/hosts preamble.

/// Docker 29's /etc/hosts preamble, byte for byte.
const DOCKER_HOSTS_PREAMBLE: [&str; 6] = [
    "127.0.0.1\tlocalhost",
    "::1\tlocalhost ip6-localhost ip6-loopback",
    "fe00::\tip6-localnet",
    "ff00::\tip6-mcastprefix",
    "ff02::1\tip6-allnodes",
    "ff02::2\tip6-allrouters",
];

proptest! {
    #![proptest_config(ProptestConfig { cases: 256, failure_persistence: None, ..ProptestConfig::default() })]

    /// B-04: whatever the container's names, extra hosts, links and endpoints, the
    /// hosts file starts with Docker's six fixed lines.
    #[test]
    fn b04_prop_hosts_file_starts_with_docker_preamble(
        hostname in "[a-z][a-z0-9-]{0,10}",
        domainname in prop_oneof![Just(String::new()), "[a-z]{1,6}\\.[a-z]{2,3}"],
        extra in proptest::collection::vec(("[a-z]{1,6}", prop_oneof![Just("host-gateway".to_string()), Just("192.0.2.9".to_string())]), 0..3),
        own in proptest::collection::vec((any::<u8>(), any::<bool>()), 0..3),
        links in prop_oneof![Just(String::new()), Just("10.88.0.5\tdb 0123456789ab web\n".to_string())],
    ) {
        let mut c = Container::default();
        c.spec.hostname = hostname;
        c.spec.domainname = domainname;
        c.spec.extra_hosts = extra.iter().map(|(n, a)| format!("{}:{}", n, a)).collect();
        let eps: Vec<EndpointState> = own.iter().map(|(o, v6)| EndpointState {
            ip: format!("10.89.0.{}", o),
            gateway: "10.89.0.1".into(),
            ipv6: if *v6 { format!("fd00::{:x}", o) } else { String::new() },
            ..Default::default()
        }).collect();
        let out = hosts_file(&c, &eps, &links);
        let lines: Vec<&str> = out.lines().collect();
        prop_assert!(lines.len() >= 6);
        prop_assert_eq!(&lines[..6], &DOCKER_HOSTS_PREAMBLE[..]);
    }
}

#[test]
fn b04_example_default_container() {
    let out = hosts_file(&Container::default(), &[], "");
    assert!(out.contains("fe00::\tip6-localnet\nff00::\tip6-mcastprefix\n"), "{}", out);
}

// ---------------------------------------------------------------------------
// A-53 / F-24: lease retention in `allocate` (real store in a child process).

/// What the store holds for a lease owner.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Owner {
    /// Container record with this status; `alive` = its pid is this process.
    Stored { status: &'static str, alive: bool },
    /// No container record at all.
    Missing,
    /// state.json unreadable (corrupt).
    CorruptState,
    /// config.json unreadable (corrupt).
    CorruptConfig,
}

fn owner() -> impl Strategy<Value = Owner> {
    prop_oneof![
        3 => (prop_oneof![Just("created"), Just("running"), Just("exited"), Just("restarting"), Just("paused"), Just("dead")], any::<bool>())
            .prop_map(|(status, alive)| Owner::Stored { status, alive }),
        1 => Just(Owner::Missing),
    ]
}

fn faulty_owner() -> impl Strategy<Value = Owner> {
    prop_oneof![3 => owner(), 1 => Just(Owner::CorruptState), 1 => Just(Owner::CorruptConfig)]
}

/// Model: a lease is protected when its owner is alive or still "created"
/// (between create and start); `None` = the owner cannot be read.
fn protected(o: Owner) -> Option<bool> {
    match o {
        Owner::Stored { status, alive } => Some(alive || status == "created"),
        Owner::Missing => Some(false),
        Owner::CorruptState | Owner::CorruptConfig => None,
    }
}

fn owner_id(i: usize) -> String {
    format!("{:064x}", 0xa000 + i)
}

fn store_owner(i: usize, o: Owner) {
    let id = owner_id(i);
    if o == Owner::Missing {
        return;
    }
    let mut c = Container { id: id.clone(), name: format!("o{}", i), created: 1, ..Default::default() };
    c.create().unwrap();
    let (status, alive) = match o {
        Owner::Stored { status, alive } => (status, alive),
        _ => ("created", false),
    };
    let pid = std::process::id() as i32;
    c.update_state(|s| {
        s.status = status.into();
        if alive {
            s.pid = pid;
            s.pid_start = util::process_start_time(pid).unwrap();
        } else {
            s.pid = pid;
            s.pid_start = 1; // a pid reused by another process: not this container
        }
    })
    .unwrap();
    match o {
        Owner::CorruptState => fs::write(c.dir().join("state.json"), b"{corrupt").unwrap(),
        Owner::CorruptConfig => fs::write(c.dir().join("config.json"), b"{corrupt").unwrap(),
        _ => {}
    }
}

/// A /28 network: hosts .1-.14, gateway .1, so 13 allocatable addresses.
fn small_net() -> Network {
    Network { id: format!("{:064x}", 0xbeef), name: "pbtnet".into(), driver: "bridge".into(), bridge: "fdk-pbt".into(), subnet: "10.123.0.0/28".into(), gateway: "10.123.0.1".into(), ..Default::default() }
}

/// Runs one allocation scenario; returns the outcome and the lease file after it.
type Leases = BTreeMap<String, String>;

fn allocate_scenario(owners: &[Owner], leases: &[(u8, usize)], cid: &str) -> (Result<(Ipv4Addr, Option<Ipv6Addr>)>, Leases, Leases) {
    fresh_store();
    for (i, o) in owners.iter().enumerate() {
        store_owner(i, *o);
    }
    let n = small_net();
    let before: BTreeMap<String, String> = leases.iter().map(|(h, o)| (format!("10.123.0.{}", h), owner_id(*o % owners.len()))).collect();
    fs::create_dir_all(util::root().join("networks")).unwrap();
    util::write_json(&util::root().join("networks/pbtnet.leases.json"), &before).unwrap();
    let r = allocate(&n, cid, None, None);
    let after: BTreeMap<String, String> = util::read_json(&util::root().join("networks/pbtnet.leases.json")).unwrap_or_default();
    (r, before, after)
}

fn hosts_of_small_net() -> BTreeSet<String> {
    (2..=14).map(|h| format!("10.123.0.{}", h)).collect()
}

/// A-53: leases of containers that are alive or still "created" survive an
/// allocation for another container, and the new address is none of them;
/// allocation fails only when every host address is protected.
#[test]
fn a53_prop_created_and_live_leases_survive_allocation() {
    isolated_store_case("network::bug_pbt::a53_prop_created_and_live_leases_survive_allocation", || {
        let strat = (proptest::collection::vec(owner(), 1..6), proptest::collection::vec((2u8..=14, any::<usize>()), 0..14));
        runner(64)
            .run(&strat, |(owners, leases)| {
                let cid = format!("{:064x}", 0xcafe);
                let (r, before, after) = allocate_scenario(&owners, &leases, &cid);
                let kept: BTreeMap<&String, &String> = before.iter().filter(|(_, o)| {
                    let i = owners.iter().enumerate().position(|(i, _)| &&owner_id(i) == o).unwrap();
                    protected(owners[i]) == Some(true)
                }).collect();
                let free: BTreeSet<String> = hosts_of_small_net().into_iter().filter(|h| !kept.contains_key(h)).collect();
                match r {
                    Ok((ip, _)) => {
                        prop_assert!(free.contains(&ip.to_string()), "{} handed out; protected leases {:?}", ip, kept);
                        for (ip, o) in &kept {
                            prop_assert_eq!(after.get(*ip), Some(*o), "lease {} of {} dropped", ip, o);
                        }
                        prop_assert_eq!(after.get(&ip.to_string()), Some(&cid));
                    }
                    Err(e) => prop_assert!(free.is_empty(), "allocation failed with free addresses {:?}: {:#}", free, e),
                }
                Ok(())
            })
            .unwrap();
    });
}

/// A-53 (sequential model of concurrent starts): N containers created one after
/// another, each allocating before any of them starts, get N distinct addresses.
#[test]
fn a53_prop_created_containers_get_distinct_addresses() {
    isolated_store_case("network::bug_pbt::a53_prop_created_containers_get_distinct_addresses", || {
        runner(24)
            .run(&(2usize..10), |n| {
                fresh_store();
                let net = small_net();
                let mut seen = BTreeSet::new();
                for i in 0..n {
                    store_owner(i, Owner::Stored { status: "created", alive: false });
                    let (ip, _) = allocate(&net, &owner_id(i), None, None).unwrap();
                    prop_assert!(seen.insert(ip), "{} handed out twice", ip);
                }
                Ok(())
            })
            .unwrap();
    });
}

#[test]
fn a53_example_two_created_containers() {
    isolated_store_case("network::bug_pbt::a53_example_two_created_containers", || {
        store_owner(0, Owner::Stored { status: "created", alive: false });
        store_owner(1, Owner::Stored { status: "created", alive: false });
        let n = small_net();
        let a = allocate(&n, &owner_id(0), None, None).unwrap().0;
        let b = allocate(&n, &owner_id(1), None, None).unwrap().0;
        assert_ne!(a, b);
    });
}

/// F-24: an owner whose record cannot be read is not known to be gone, so its
/// leases are never released: allocation either fails, or keeps every lease of
/// an unreadable or protected owner and hands out none of their addresses.
#[test]
fn f24_prop_unreadable_owner_never_loses_its_lease() {
    isolated_store_case("network::bug_pbt::f24_prop_unreadable_owner_never_loses_its_lease", || {
        let strat = (proptest::collection::vec(faulty_owner(), 1..6), proptest::collection::vec((2u8..=14, any::<usize>()), 1..10));
        runner(64)
            .run(&strat, |(owners, leases)| {
                let cid = format!("{:064x}", 0xcafe);
                let (r, before, after) = allocate_scenario(&owners, &leases, &cid);
                let keep: BTreeMap<&String, &String> = before.iter().filter(|(_, o)| {
                    let i = owners.iter().enumerate().position(|(i, _)| &&owner_id(i) == o).unwrap();
                    protected(owners[i]) != Some(false)
                }).collect();
                if let Ok((ip, _)) = r {
                    prop_assert!(!keep.contains_key(&ip.to_string()), "{} handed out although its owner is unknown or live", ip);
                    for (ip, o) in &keep {
                        prop_assert_eq!(after.get(*ip), Some(*o), "lease {} of {} dropped", ip, o);
                    }
                } else {
                    prop_assert_eq!(&after, &before, "a failed allocation changed the leases");
                }
                Ok(())
            })
            .unwrap();
    });
}

#[test]
fn f24_example_corrupt_owner_state() {
    isolated_store_case("network::bug_pbt::f24_example_corrupt_owner_state", || {
        let (r, before, after) = allocate_scenario(&[Owner::CorruptState], &[(2, 0)], &format!("{:064x}", 0xcafe));
        assert!(r.is_err() || after.get("10.123.0.2") == before.get("10.123.0.2"));
    });
}

// ---------------------------------------------------------------------------
// B-25 (explicit subnets), A-55, B-27: `network create` against a real store.

fn create_bridge(name: &str, subnet: Option<&str>) -> Result<Network> {
    create_local(name, CreateNet { subnets: subnet.into_iter().map(String::from).collect(), ..Default::default() })
}

/// B-25: through any sequence of `network create` calls with explicit or automatic
/// subnets, the IPv4 subnets of the bridge networks never overlap; an explicit
/// subnet is refused with Docker's error exactly when it overlaps one in use.
#[test]
fn b25_prop_explicit_bridge_subnets_never_overlap() {
    isolated_store_case("network::bug_pbt::b25_prop_explicit_bridge_subnets_never_overlap", || {
        let op = proptest::option::of(prop_oneof![
            3 => (86u8..=92, prop_oneof![Just(15u8), Just(16), Just(17), Just(24)], 0u8..3).prop_map(|(b, l, c)| {
                let (s, e) = model_range(&format!("10.{}.{}.0/{}", b, c, l)).unwrap();
                format!("{}/{}", Ipv4Addr::from(s as u32), 32 - (e - s + 1).trailing_zeros())
            }),
            1 => Just("10.0.0.0/8".to_string()),
            1 => Just("172.18.0.0/16".to_string()),
            1 => Just("172.18.5.0/24".to_string()),
        ]);
        runner(48)
            .run(&proptest::collection::vec(op, 1..7), |ops| {
                fresh_store();
                for (i, subnet) in ops.iter().enumerate() {
                    let in_use: Vec<String> = list().unwrap().into_iter().filter(|n| n.driver == "bridge" && !n.subnet.is_empty()).map(|n| n.subnet).collect();
                    let r = create_bridge(&format!("n{}", i), subnet.as_deref());
                    match subnet {
                        Some(s) if in_use.iter().any(|u| model_overlap(u, s)) => {
                            let e = r.expect_err("overlapping subnet accepted");
                            prop_assert_eq!(e.to_string(), "invalid pool request: Pool overlaps with other one on this address space");
                        }
                        _ => {
                            r.unwrap();
                        }
                    }
                    let nets: Vec<String> = list().unwrap().into_iter().filter(|n| n.driver == "bridge").map(|n| n.subnet).collect();
                    for (a, x) in nets.iter().enumerate() {
                        for y in &nets[a + 1..] {
                            prop_assert!(!model_overlap(x, y), "{} and {} overlap", x, y);
                        }
                    }
                }
                Ok(())
            })
            .unwrap();
    });
}

/// B-25 (IPv6): Docker's default IPAM refuses an explicit IPv6 subnet that overlaps
/// one in use, as for IPv4.
///
/// Counterexample at HEAD: `create --ipv6 --subnet fd00::/64 a` then
/// `create --ipv6 --subnet fd00::/48 b` succeeds; create_local checks only IPv4.
#[test]
#[ignore = "fails at HEAD: overlapping explicit IPv6 subnets are accepted"]
fn b25_prop_explicit_ipv6_subnets_never_overlap() {
    isolated_store_case("network::bug_pbt::b25_prop_explicit_ipv6_subnets_never_overlap", || {
        let v6 = (0u16..3, prop_oneof![Just(48u8), Just(56), Just(64)]).prop_map(|(x, l)| (x, l));
        runner(32)
            .run(&proptest::collection::vec(v6, 2..5), |subnets| {
                fresh_store();
                let mut made: Vec<(u128, u128)> = Vec::new();
                for (i, (x, l)) in subnets.iter().enumerate() {
                    let base: u128 = (0xfd00u128 << 112) | ((*x as u128) << 64);
                    let size = 1u128 << (128 - *l as u32);
                    let start = base - base % size;
                    let range = (start, start + (size - 1));
                    let overlaps = made.iter().any(|(a, b)| !(range.1 < *a || *b < range.0));
                    let r = create_local(&format!("v{}", i), CreateNet { subnets: vec![format!("{}/{}", Ipv6Addr::from(start), l)], ipv6: true, ..Default::default() });
                    prop_assert_eq!(r.is_err(), overlaps, "{}/{} overlapping {:?}", Ipv6Addr::from(start), l, made);
                    if r.is_ok() {
                        made.push(range);
                    }
                }
                Ok(())
            })
            .unwrap();
    });
}

#[test]
fn b25_example_24_inside_used_16() {
    isolated_store_case("network::bug_pbt::b25_example_24_inside_used_16", || {
        create_bridge("a", Some("10.89.0.0/16")).unwrap();
        assert!(create_bridge("b", Some("10.89.0.0/24")).is_err());
    });
}

/// A-55: every network ID (the three built-ins and any user networks) is 64 hex
/// characters, IDs are distinct even in their 12-character short form, each short
/// ID finds its own network, and built-in IDs are stable.
#[test]
fn a55_prop_network_short_ids_are_distinct_and_resolve() {
    isolated_store_case("network::bug_pbt::a55_prop_network_short_ids_are_distinct_and_resolve", || {
        runner(16)
            .run(&(0usize..4), |k| {
                fresh_store();
                for i in 0..k {
                    create_bridge(&format!("u{}", i), None).unwrap();
                }
                let all = list().unwrap();
                let again = list().unwrap();
                let shorts: BTreeSet<&str> = all.iter().map(|n| &n.id[..12]).collect();
                prop_assert_eq!(shorts.len(), all.len(), "short IDs collide: {:?}", all.iter().map(|n| (&n.name, &n.id)).collect::<Vec<_>>());
                for (n, m) in all.iter().zip(&again) {
                    prop_assert_eq!(&n.id, &m.id, "ID of {} not stable", n.name);
                    prop_assert!(n.id.len() == 64 && n.id.bytes().all(|b| b.is_ascii_hexdigit()), "{}", n.id);
                    prop_assert_eq!(find(&n.id[..12]).unwrap().name, n.name.clone());
                }
                Ok(())
            })
            .unwrap();
    });
}

#[test]
fn a55_example_builtin_short_ids() {
    isolated_store_case("network::bug_pbt::a55_example_builtin_short_ids", || {
        let ids: BTreeSet<String> = ["bridge", "host", "none"].iter().map(|n| find(n).unwrap().id[..12].to_string()).collect();
        assert_eq!(ids.len(), 3);
    });
}

/// B-27: `network create -d <driver>` for a driver that is not installed fails with
/// Docker's text `plugin "<driver>" not found`, whatever the driver name.
#[test]
fn b27_prop_unknown_driver_error_text() {
    isolated_store_case("network::bug_pbt::b27_prop_unknown_driver_error_text", || {
        let driver = ("[a-z0-9][a-z0-9_.-]{0,12}", proptest::option::of("[a-z0-9]{1,6}"), proptest::option::of("[a-z]{1,5}"))
            .prop_map(|(n, tag, ns)| format!("{}{}{}", ns.map(|s| s + "/").unwrap_or_default(), n, tag.map(|t| format!(":{}", t)).unwrap_or_default()))
            .prop_filter("built-in drivers", |d| !matches!(d.as_str(), "bridge" | "overlay" | "host" | "null"));
        runner(64)
            .run(&driver, |d| {
                fresh_store();
                let e = create_local("x", CreateNet { driver: d.clone(), ..Default::default() }).expect_err("unknown driver accepted");
                prop_assert_eq!(e.to_string(), format!("plugin \"{}\" not found", d));
                prop_assert!(find("x").is_err(), "network stored despite the error");
                Ok(())
            })
            .unwrap();
    });
}

#[test]
fn b27_example_foo_driver() {
    isolated_store_case("network::bug_pbt::b27_example_foo_driver", || {
        let e = create_local("x", CreateNet { driver: "foo".into(), ..Default::default() }).unwrap_err();
        assert_eq!(e.to_string(), "plugin \"foo\" not found");
    });
}
