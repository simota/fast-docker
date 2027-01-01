//! Property tests for past bugs in generated /etc/hosts and /etc/resolv.conf
//! (tests/bug_pbt/bugs/{B-05,B-06,B-07}.json). Expected files are written out from
//! Docker 29's layout, not built with this module's helpers.

use super::*;
use proptest::prelude::*;

const PREAMBLE: &str = "127.0.0.1\tlocalhost\n::1\tlocalhost ip6-localhost ip6-loopback\nfe00::\tip6-localnet\nff00::\tip6-mcastprefix\nff02::1\tip6-allnodes\nff02::2\tip6-allrouters\n";

fn name() -> impl Strategy<Value = String> {
    "[a-z][a-z0-9-]{0,8}"
}

fn ip4() -> impl Strategy<Value = String> {
    (1u8..255, 0u8..255, 1u8..255).prop_map(|(a, b, c)| format!("10.{}.{}.{}", a, b, c))
}

#[derive(Debug, Clone)]
struct Link {
    ip: String,
    alias: String,
    id: String,
    name: String,
}

fn link() -> impl Strategy<Value = Link> {
    (ip4(), name(), "[0-9a-f]{64}", name()).prop_map(|(ip, alias, id, name)| Link { ip, alias, id, name })
}

fn endpoint() -> impl Strategy<Value = EndpointState> {
    (ip4(), ip4(), proptest::option::of((1u16..0xffff).prop_map(|x| format!("fd00::{:x}", x)))).prop_map(|(ip, gateway, v6)| EndpointState {
        ip,
        gateway,
        ipv6: v6.unwrap_or_default(),
        ..Default::default()
    })
}

fn extra_host() -> impl Strategy<Value = (String, Option<String>)> {
    (name(), proptest::option::of(ip4()))
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 512, ..ProptestConfig::default() })]

    /// B-05 / B-07: /etc/hosts is Docker's preamble, then the --add-host entries,
    /// then the link entries, then one line per own address (IPv4, then IPv6 when
    /// set) naming `host.domain host` when a domain name is set and `host` otherwise.
    #[test]
    fn b05_prop_hosts_file_layout(
        hostname in name(),
        domain in prop_oneof![Just(String::new()), "[a-z]{1,6}(\\.[a-z]{2,3})?"],
        extra in proptest::collection::vec(extra_host(), 0..3),
        links in proptest::collection::vec(link(), 0..3),
        own in proptest::collection::vec(endpoint(), 0..3),
    ) {
        let mut c = Container::default();
        c.spec.hostname = hostname.clone();
        c.spec.domainname = domain.clone();
        c.spec.extra_hosts = extra.iter().map(|(n, ip)| format!("{}:{}", n, ip.clone().unwrap_or_else(|| "host-gateway".into()))).collect();
        let link_lines: String = links.iter().map(|l| format!("{}\t{} {} {}\n", l.ip, l.alias, &l.id[..12], l.name)).collect();
        let got = hosts_file(&c, &own, &link_lines);

        let mut want = PREAMBLE.to_string();
        let gw = own.first().map(|e| e.gateway.clone()).unwrap_or_default();
        for (n, ip) in &extra {
            want.push_str(&format!("{}\t{}\n", ip.clone().unwrap_or_else(|| gw.clone()), n));
        }
        for l in &links {
            want.push_str(&format!("{}\t{} {} {}\n", l.ip, l.alias, &l.id[..12], l.name));
        }
        let names = if domain.is_empty() { hostname.clone() } else { format!("{}.{} {}", hostname, domain, hostname) };
        for e in &own {
            want.push_str(&format!("{}\t{}\n", e.ip, names));
            if !e.ipv6.is_empty() {
                want.push_str(&format!("{}\t{}\n", e.ipv6, names));
            }
        }
        prop_assert_eq!(got, want);
    }

    /// B-06: user DNS options reach resolv.conf as one `options` line holding all of
    /// them in order. With the embedded resolver the default is `options ndots:0`;
    /// with explicit --dns servers no options line is written when none are given.
    #[test]
    fn b06_prop_dns_options_reach_resolv_conf(
        dns in proptest::collection::vec(ip4(), 0..3),
        search in proptest::collection::vec("[a-z]{1,6}\\.[a-z]{2,3}", 0..3),
        options in proptest::collection::vec(prop_oneof![
            (0u8..16).prop_map(|n| format!("ndots:{}", n)),
            (1u8..30).prop_map(|n| format!("timeout:{}", n)),
            Just("rotate".to_string()),
            Just("edns0".to_string()),
        ], 0..4),
        upstream_search in proptest::option::of("[a-z]{1,6}\\.lan"),
    ) {
        let opts_line = |default: Option<&str>| -> Option<String> {
            if options.is_empty() { default.map(|d| format!("options {}", d)) } else { Some(format!("options {}", options.join(" "))) }
        };
        // Embedded DNS (user-defined networks).
        let upstream = match &upstream_search {
            Some(s) => format!("nameserver 10.0.0.2\nsearch {}\n", s),
            None => "nameserver 10.0.0.2\n".to_string(),
        };
        let got = embedded_resolv(&upstream, &search, &options);
        let mut want = "nameserver 127.0.0.11\n".to_string();
        if !search.is_empty() {
            want.push_str(&format!("search {}\n", search.join(" ")));
        } else if let Some(s) = &upstream_search {
            want.push_str(&format!("search {}\n", s));
        }
        want.push_str(&format!("{}\n", opts_line(Some("ndots:0")).unwrap()));
        prop_assert_eq!(got, want);
        // Explicit --dns servers (default bridge / none networks).
        if !dns.is_empty() {
            let got = host_resolv(&dns, &search, &options, false);
            let mut want: String = dns.iter().map(|d| format!("nameserver {}\n", d)).collect();
            if !search.is_empty() {
                want.push_str(&format!("search {}\n", search.join(" ")));
            }
            if let Some(l) = opts_line(None) {
                want.push_str(&format!("{}\n", l));
            }
            prop_assert_eq!(got, want);
        }
    }
}

#[test]
fn b05_example_link_before_own_line() {
    let mut c = Container::default();
    c.spec.hostname = "web".into();
    let own = [EndpointState { ip: "10.89.0.3".into(), ..Default::default() }];
    let got = hosts_file(&c, &own, "10.89.0.2\tdb 15a3dd68619c db\n");
    assert!(got.ends_with("10.89.0.2\tdb 15a3dd68619c db\n10.89.0.3\tweb\n"), "{}", got);
}

#[test]
fn b06_example_ndots() {
    assert_eq!(host_resolv(&["1.1.1.1".into()], &[], &["ndots:5".into()], false), "nameserver 1.1.1.1\noptions ndots:5\n");
}

#[test]
fn b07_example_domainname() {
    let mut c = Container::default();
    c.spec.hostname = "hh".into();
    c.spec.domainname = "example.org".into();
    let got = hosts_file(&c, &[EndpointState { ip: "10.0.0.2".into(), ..Default::default() }], "");
    assert!(got.ends_with("10.0.0.2\thh.example.org hh\n"), "{}", got);
}
