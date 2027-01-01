//! Past-bug property of the resolvers the macOS machine forwards DNS queries to
//! (tests/bug_pbt/bugs/G-62.json).

use super::*;
use proptest::prelude::*;

proptest! {
    #![proptest_config(ProptestConfig { failure_persistence: None, ..ProptestConfig::default() })]

    /// G-62: every resolver of the host is used once and in order, loopback ones
    /// included; an address and its IPv4-mapped form are one resolver.
    #[test]
    fn g62_prop_every_host_resolver_is_used_once(
        servers in proptest::collection::vec((prop_oneof![Just((127u8, 0u8)), Just((10, 1)), Just((8, 8))], 1u8..4, any::<bool>(), any::<bool>()), 0..8),
        noise in proptest::collection::vec(prop_oneof![Just("search lan"), Just("# nameserver 9.9.9.9"), Just("options ndots:1"), Just("nameserver")], 0..3),
    ) {
        let mut text: Vec<String> = noise.iter().map(|s| s.to_string()).collect();
        let mut want: Vec<SocketAddr> = Vec::new();
        for ((a, b), d, v6, mapped) in servers {
            let (written, address) = match (v6, mapped) {
                (true, _) => (format!("fd00::{d}"), format!("[fd00::{d}]:53")),
                (_, true) => (format!("::ffff:{a}.{b}.0.{d}"), format!("{a}.{b}.0.{d}:53")),
                _ => (format!("{a}.{b}.0.{d}"), format!("{a}.{b}.0.{d}:53")),
            };
            text.push(format!("nameserver {written}"));
            let address = address.parse().unwrap();
            if !want.contains(&address) {
                want.push(address);
            }
        }
        prop_assert_eq!(host_nameservers(&text.join("\n")), want);
    }
}
