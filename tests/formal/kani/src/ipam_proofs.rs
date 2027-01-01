use crate::ipam::Block;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

fn v4() -> IpAddr {
    Ipv4Addr::from(kani::any::<u32>()).into()
}

fn v6() -> IpAddr {
    Ipv6Addr::from(kani::any::<u128>()).into()
}

fn bits(ip: IpAddr) -> u128 {
    match ip {
        IpAddr::V4(ip) => u32::from(ip) as u128,
        IpAddr::V6(ip) => ip.into(),
    }
}

/// Same network part, written without `Block`: the bits above the host part agree.
fn same_network(a: IpAddr, b: IpAddr, host_bits: u32) -> bool {
    (bits(a) ^ bits(b)).checked_shr(host_bits).unwrap_or(0) == 0
}

fn host_part(ip: IpAddr, host_bits: u32) -> u128 {
    bits(ip) - bits(ip).checked_shr(host_bits).unwrap_or(0).checked_shl(host_bits).unwrap_or(0)
}

fn is_host_matches_the_reservation_rule(base: IpAddr, ip: IpAddr, width: u32) {
    let len: u32 = kani::any();
    let block = Block::new(base, len);
    assert_eq!(block.is_some(), len <= width);
    let Some(block) = block else { return };
    let host_bits = width - len;
    let inside = same_network(base, ip, host_bits);
    let host = host_part(ip, host_bits);
    let ones = if host_bits == 128 { u128::MAX } else { (1u128 << host_bits) - 1 };
    let reserved = if width == 32 { host_bits > 1 && (host == 0 || host == ones) } else { host == 0 };
    assert_eq!(block.contains(ip), inside);
    assert_eq!(block.is_host(ip), inside && !reserved);
    kani::cover!(block.is_host(ip), "a host address");
    kani::cover!(inside && reserved, "a reserved address");
    kani::cover!(!inside, "an address outside");
}

#[kani::proof]
fn ipam_v4_host_rule() {
    is_host_matches_the_reservation_rule(v4(), v4(), 32);
}

#[kani::proof]
fn ipam_v6_host_rule() {
    is_host_matches_the_reservation_rule(v6(), v6(), 128);
}

fn candidates_are_hosts(base: IpAddr) -> Block {
    let block = Block::new(base, kani::any());
    kani::assume(block.is_some());
    let block = block.unwrap();
    let offset: u128 = kani::any();
    match block.candidates() {
        Some([(a, b), (c, d)]) => {
            let tried = (a <= offset && offset <= b) || (c <= offset && offset <= d);
            kani::cover!(tried);
            if tried {
                assert!(block.is_host(block.address(offset)));
            }
        }
        None => {
            kani::cover!(true);
            assert!(block.host_offsets().is_none());
        }
    }
    if let Some(ip) = block.lowest_host() {
        assert!(block.is_host(ip));
    }
    block
}

#[kani::proof]
fn ipam_v4_candidates_are_exactly_the_hosts() {
    let block = Block::new(v4(), kani::any());
    kani::assume(block.is_some());
    let block = block.unwrap();
    let ip = v4();
    if block.is_host(ip) {
        let offset = bits(ip) - block.first;
        let [(a, b), (c, d)] = block.candidates().unwrap();
        assert!((a <= offset && offset <= b) || (c <= offset && offset <= d));
        assert_eq!(block.address(offset), ip);
        kani::cover!(offset < 2);
        kani::cover!(offset > 70_000);
    }
    let base = v4();
    let other = candidates_only_v4(base);
    assert!(other.host_offsets().is_some());
}

fn candidates_only_v4(base: IpAddr) -> Block {
    let block = Block::new(base, kani::any());
    kani::assume(block.is_some());
    let block = block.unwrap();
    let offset: u128 = kani::any();
    let [(a, b), (c, d)] = block.candidates().unwrap();
    if (a <= offset && offset <= b) || (c <= offset && offset <= d) {
        assert!(block.is_host(block.address(offset)));
    }
    block
}

#[kani::proof]
fn ipam_v6_candidates_are_hosts() {
    candidates_are_hosts(v6());
}

fn overlap_is_a_common_address(a: Block, b: Block, x: IpAddr) {
    if a.contains(x) && b.contains(x) {
        assert!(a.overlaps(&b));
    }
    if a.overlaps(&b) {
        let common = a.address(a.first.max(b.first) - a.first);
        assert!(a.contains(common) && b.contains(common));
    }
    assert_eq!(a.overlaps(&b), b.overlaps(&a));
    kani::cover!(a.overlaps(&b));
    kani::cover!(!a.overlaps(&b));
}

fn block(base: IpAddr) -> Block {
    let block = Block::new(base, kani::any());
    kani::assume(block.is_some());
    block.unwrap()
}

#[kani::proof]
fn ipam_v4_overlap() {
    overlap_is_a_common_address(block(v4()), block(v4()), v4());
}

#[kani::proof]
fn ipam_v6_overlap() {
    overlap_is_a_common_address(block(v6()), block(v6()), v6());
}

/// The search itself, for every IPv4 block of at most eight addresses and every set
/// of taken addresses in it: the result is free, and there is one unless all are taken.
#[kani::proof]
#[kani::unwind(10)]
fn ipam_v4_free_host_small_blocks() {
    let len: u32 = kani::any();
    kani::assume(len >= 29);
    let block = Block::new(v4(), len);
    kani::assume(block.is_some());
    let block = block.unwrap();
    let taken: u8 = kani::any();
    let is_taken = |ip: IpAddr| taken >> (bits(ip) - block.first) & 1 == 1;
    match block.free_host(is_taken) {
        Some(ip) => assert!(block.is_host(ip) && !is_taken(ip)),
        None => {
            let ip = v4();
            kani::cover!(block.is_host(ip));
            assert!(!block.is_host(ip) || is_taken(ip));
        }
    }
}
