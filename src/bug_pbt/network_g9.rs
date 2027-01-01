//! Past-bug properties of the files a container gets for name resolution
//! (tests/bug_pbt/bugs: G-26, G-60, G-61). The expected servers come from how
//! each generated address was made, not from parsing it.

use super::*;
use proptest::prelude::*;

#[derive(Debug, Clone, Copy, PartialEq)]
enum Kind {
    V4,
    V6,
    Unusable,
}

fn server() -> impl Strategy<Value = (String, Kind)> {
    let v6_tail = prop_oneof![Just("::1".to_string()), Just("::1111".to_string()), Just("::1:2".to_string()), "[1-9a-f]{1,4}".prop_map(|h| format!("::{h}"))];
    prop_oneof![
        3 => (1u8..224, any::<u8>(), any::<u8>(), 1u8..255).prop_filter("not loopback", |a| a.0 != 127).prop_map(|(a, b, c, d)| (format!("{a}.{b}.{c}.{d}"), Kind::V4)),
        4 => (prop_oneof![Just("2001:db8"), Just("2606:4700:4700"), Just("fd00:1"), Just("fe80")], v6_tail).prop_map(|(p, t)| (format!("{p}{t}"), Kind::V6)),
        1 => Just(("fe80::1%eth0".to_string(), Kind::V6)),
        1 => (any::<u8>(), any::<u8>()).prop_map(|(b, d)| (format!("127.0.{b}.{d}"), Kind::Unusable)),
        1 => Just(("::1".to_string(), Kind::Unusable)),
        1 => Just(("::ffff:127.0.0.1".to_string(), Kind::Unusable)),
        1 => Just(("not-an-address".to_string(), Kind::Unusable)),
    ]
}

proptest! {
    #![proptest_config(ProptestConfig { failure_persistence: None, ..ProptestConfig::default() })]

    /// G-26: moby's `TransformForLegacyNw` keeps each host nameserver that is not
    /// loopback, IPv6 ones only for a network with IPv6, in the host's order, and
    /// falls back to Google's servers when none is left.
    #[test]
    fn g26_prop_only_unreachable_host_nameservers_are_dropped(
        servers in proptest::collection::vec((server(), prop_oneof![Just(" "), Just("\t"), Just("  ")]), 0..5),
        ipv6 in any::<bool>(),
    ) {
        let host: String = servers.iter().map(|((a, _), gap)| format!("nameserver{gap}{a}\n")).collect();
        let mut want: Vec<String> = servers.iter().filter(|((_, k), _)| *k == Kind::V4 || (*k == Kind::V6 && ipv6)).map(|((a, _), _)| a.clone()).collect();
        if want.is_empty() {
            want = ["8.8.8.8", "8.8.4.4"].map(String::from).to_vec();
            if ipv6 {
                want.extend(["2001:4860:4860::8888", "2001:4860:4860::8844"].map(String::from));
            }
        }
        let out = resolv_from_host(&host, &[], &[], ipv6);
        let got: Vec<String> = out.lines().filter_map(|l| l.strip_prefix("nameserver")).map(|a| a.trim().to_string()).collect();
        prop_assert_eq!(got, want, "from {:?}", host);
    }

    /// G-60: with `--network host` the container keeps the host's entries and gets
    /// one line per `--add-host`, whatever the host's file ends with.
    #[test]
    fn g60_prop_host_network_adds_every_extra_host(
        host in proptest::collection::vec("[0-9a-f.:]{3,9}\t[a-z]{1,8}", 0..4),
        newline in any::<bool>(),
        extra in proptest::collection::vec(("[a-z][a-z0-9.-]{0,12}", prop_oneof!["[1-9]\\.[0-9]\\.[0-9]\\.[1-9]", "2001:db8::[1-9a-f]{1,4}"]), 0..4),
    ) {
        let text = host.join("\n") + if newline && !host.is_empty() { "\n" } else { "" };
        let args: Vec<String> = extra.iter().map(|(n, a)| format!("{n}:{a}")).collect();
        let got = host_network_hosts(&text, &args).unwrap();
        let want: Vec<String> = host.iter().cloned().chain(extra.iter().map(|(n, a)| format!("{a}\t{n}"))).collect();
        prop_assert_eq!(got.lines().map(String::from).collect::<Vec<_>>(), want);
    }
}

/// G-26: a public resolver whose address contains `::1`.
#[test]
fn g26_example_cloudflare_ipv6_resolver_is_kept() {
    assert_eq!(resolv_from_host("nameserver 2606:4700:4700::1111\n", &[], &[], true), "nameserver 2606:4700:4700::1111\n");
}

/// G-61: inside the macOS machine `host-gateway` is the address whose
/// connections reach the Mac, on bridge and host networks alike; elsewhere it is
/// the gateway of the container's network.
#[test]
fn g61_prop_host_gateway_reaches_the_client_machine() {
    crate::ops::bug_pbt_g8::isolated("network::bug_pbt_g9::g61_prop_host_gateway_reaches_the_client_machine", || {
        let names = proptest::collection::vec("[a-z][a-z0-9.-]{0,12}", 1..4);
        proptest!(ProptestConfig { cases: 64, failure_persistence: None, ..ProptestConfig::default() }, |(names in names, octet in 1u8..255, machine in any::<bool>())| {
            let gateway = format!("10.9.{octet}.1");
            let mut c = Container::default();
            c.spec.extra_hosts = names.iter().map(|n| format!("{n}:{HOST_GATEWAY}")).collect();
            let own = [EndpointState { ip: format!("10.9.{octet}.2"), gateway: gateway.clone(), ..Default::default() }];
            let mapped = |text: &str| -> Vec<String> { text.lines().filter_map(|l| l.split_once('\t')).filter(|(_, n)| names.iter().any(|x| x == n)).map(|(a, _)| a.to_string()).collect() };
            if machine {
                std::env::set_var("FAST_DOCKER_VM_SHARED_PATHS", "/Users/me");
                let on_host = host_network_hosts("", &c.spec.extra_hosts);
                let on_bridge = hosts_file(&c, &own, "");
                std::env::remove_var("FAST_DOCKER_VM_SHARED_PATHS");
                let want = vec!["192.168.65.254".to_string(); names.len()];
                prop_assert_eq!(mapped(&on_host.unwrap()), want.clone());
                prop_assert_eq!(mapped(&on_bridge), want);
            } else {
                prop_assert_eq!(mapped(&hosts_file(&c, &own, "")), vec![gateway; names.len()]);
            }
        });
    });
}
