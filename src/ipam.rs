//! Address arithmetic of one subnet, IPv4 and IPv6 alike as `u128`. Which addresses
//! are reserved follows moby v28.5.2, `libnetwork/ipams/defaultipam` `newPoolData`.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

const AUTO_ADDRESSES: u128 = 1 << 20;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Block {
    pub first: u128,
    host_mask: u128,
    v4: bool,
}

impl Block {
    pub fn new(ip: IpAddr, len: u32) -> Option<Block> {
        let (addr, width, v4) = match ip {
            IpAddr::V4(ip) => (u32::from(ip) as u128, 32, true),
            IpAddr::V6(ip) => (u128::from(ip), 128, false),
        };
        let host_mask = match width - Some(len).filter(|l| *l <= width)? {
            128 => u128::MAX,
            bits => (1 << bits) - 1,
        };
        Some(Block { first: addr & !host_mask, host_mask, v4 })
    }

    pub fn parse(cidr: &str) -> Option<Block> {
        let (ip, len) = cidr.split_once('/')?;
        Block::new(ip.parse().ok()?, len.parse().ok()?)
    }

    pub fn last(&self) -> u128 {
        self.first | self.host_mask
    }

    pub fn overlaps(&self, other: &Block) -> bool {
        self.v4 == other.v4 && self.first <= other.last() && other.first <= self.last()
    }

    pub fn contains(&self, ip: IpAddr) -> bool {
        match ip {
            IpAddr::V4(ip) => self.v4 && self.within(u32::from(ip).into()),
            IpAddr::V6(ip) => !self.v4 && self.within(ip.into()),
        }
    }

    fn within(&self, addr: u128) -> bool {
        self.first <= addr && addr <= self.last()
    }

    /// Lowest and highest offset of an address an endpoint may have, if there is one.
    pub fn host_offsets(&self) -> Option<(u128, u128)> {
        let (low, high) = match (self.v4, self.host_mask) {
            (true, 0 | 1) => (0, self.host_mask),
            (true, mask) => (1, mask - 1),
            (false, mask) => (1, mask),
        };
        (low <= high).then_some((low, high))
    }

    pub fn is_host(&self, ip: IpAddr) -> bool {
        let addr = match ip {
            IpAddr::V4(ip) if self.v4 => u32::from(ip) as u128,
            IpAddr::V6(ip) if !self.v4 => u128::from(ip),
            _ => return false,
        };
        let Some((low, high)) = self.host_offsets() else { return false };
        addr.checked_sub(self.first).is_some_and(|offset| low <= offset && offset <= high)
    }

    pub fn address(&self, offset: u128) -> IpAddr {
        match self.v4 {
            true => Ipv4Addr::from((self.first + offset) as u32).into(),
            false => Ipv6Addr::from(self.first + offset).into(),
        }
    }

    pub fn lowest_host(&self) -> Option<IpAddr> {
        self.host_offsets().map(|(low, _)| self.address(low))
    }

    /// Offsets tried for an automatic address, in order: from the third address of
    /// the block up, then the ones before it.
    pub fn candidates(&self) -> Option<[(u128, u128); 2]> {
        let (low, high) = self.host_offsets()?;
        let high = if self.v4 { high } else { high.min(AUTO_ADDRESSES) };
        Some([(2, high), (low, high.min(1))])
    }

    pub fn free_host(&self, taken: impl Fn(IpAddr) -> bool) -> Option<IpAddr> {
        self.candidates()?.into_iter().flat_map(|(a, b)| a..=b).map(|offset| self.address(offset)).find(|ip| !taken(*ip))
    }
}
