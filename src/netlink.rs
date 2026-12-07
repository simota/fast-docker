use crate::util;
use anyhow::{bail, Result};
use std::net::{Ipv4Addr, Ipv6Addr};
use std::os::unix::io::RawFd;

const NLMSG_ERROR: u16 = 2;
const RTM_NEWLINK: u16 = 16;
const RTM_DELLINK: u16 = 17;
const RTM_NEWADDR: u16 = 20;
const RTM_DELADDR: u16 = 21;
const RTM_NEWROUTE: u16 = 24;
const NLM_F_REQUEST: u16 = 1;
const NLM_F_ACK: u16 = 4;
const NLM_F_EXCL: u16 = 0x200;
const NLM_F_CREATE: u16 = 0x400;
const IFLA_ADDRESS: u16 = 1;
const IFLA_IFNAME: u16 = 3;
const IFLA_MTU: u16 = 4;
const IFLA_MASTER: u16 = 10;
const IFLA_LINKINFO: u16 = 18;
const IFLA_NET_NS_PID: u16 = 19;
const IFLA_INFO_KIND: u16 = 1;
const IFLA_INFO_DATA: u16 = 2;
const VETH_INFO_PEER: u16 = 1;
const IFA_ADDRESS: u16 = 1;
const IFA_LOCAL: u16 = 2;
const IFA_F_NODAD: u8 = 0x02;
const RTA_GATEWAY: u16 = 5;
const IFF_UP: u32 = 1;

pub struct Netlink {
    fd: RawFd,
    seq: u32,
}

struct Msg {
    buf: Vec<u8>,
    nests: Vec<usize>,
}

impl Msg {
    fn new(kind: u16, flags: u16) -> Msg {
        let mut buf = vec![0u8; 16];
        buf[4..6].copy_from_slice(&kind.to_ne_bytes());
        buf[6..8].copy_from_slice(&(flags | NLM_F_REQUEST | NLM_F_ACK).to_ne_bytes());
        Msg { buf, nests: vec![] }
    }
    fn pad(&mut self) {
        while !self.buf.len().is_multiple_of(4) {
            self.buf.push(0);
        }
    }
    fn raw(&mut self, data: &[u8]) {
        self.buf.extend_from_slice(data);
        self.pad();
    }
    fn attr(&mut self, kind: u16, data: &[u8]) {
        let len = (4 + data.len()) as u16;
        self.buf.extend_from_slice(&len.to_ne_bytes());
        self.buf.extend_from_slice(&kind.to_ne_bytes());
        self.buf.extend_from_slice(data);
        self.pad();
    }
    fn attr_str(&mut self, kind: u16, s: &str) {
        let mut d = s.as_bytes().to_vec();
        d.push(0);
        self.attr(kind, &d);
    }
    fn attr_u32(&mut self, kind: u16, v: u32) {
        self.attr(kind, &v.to_ne_bytes());
    }
    fn begin(&mut self, kind: u16) {
        self.nests.push(self.buf.len());
        self.buf.extend_from_slice(&[0, 0]);
        self.buf.extend_from_slice(&kind.to_ne_bytes());
    }
    fn end(&mut self) {
        let start = self.nests.pop().expect("unbalanced nest");
        let len = (self.buf.len() - start) as u16;
        self.buf[start..start + 2].copy_from_slice(&len.to_ne_bytes());
    }
}

fn ifinfomsg(index: i32, flags: u32, change: u32) -> Vec<u8> {
    let mut v = vec![0u8; 16];
    v[0] = libc::AF_UNSPEC as u8;
    v[4..8].copy_from_slice(&index.to_ne_bytes());
    v[8..12].copy_from_slice(&flags.to_ne_bytes());
    v[12..16].copy_from_slice(&change.to_ne_bytes());
    v
}

pub fn if_index(name: &str) -> Option<i32> {
    let c = util::cstr(name);
    let idx = unsafe { libc::if_nametoindex(c.as_ptr()) };
    if idx == 0 {
        None
    } else {
        Some(idx as i32)
    }
}

impl Netlink {
    pub fn open() -> Result<Netlink> {
        let fd = util::check(
            unsafe { libc::socket(libc::AF_NETLINK, libc::SOCK_RAW | libc::SOCK_CLOEXEC, libc::NETLINK_ROUTE) },
            "netlink socket",
        )?;
        let mut addr: libc::sockaddr_nl = unsafe { std::mem::zeroed() };
        addr.nl_family = libc::AF_NETLINK as u16;
        util::check(
            unsafe {
                libc::bind(
                    fd,
                    &addr as *const _ as *const libc::sockaddr,
                    std::mem::size_of::<libc::sockaddr_nl>() as u32,
                )
            },
            "netlink bind",
        )?;
        Ok(Netlink { fd, seq: 1 })
    }

    fn exec(&mut self, mut m: Msg) -> Result<()> {
        self.seq += 1;
        let len = m.buf.len() as u32;
        m.buf[0..4].copy_from_slice(&len.to_ne_bytes());
        m.buf[8..12].copy_from_slice(&self.seq.to_ne_bytes());
        let n = unsafe { libc::send(self.fd, m.buf.as_ptr() as *const _, m.buf.len(), 0) };
        if n < 0 {
            bail!("netlink send: {}", util::errno());
        }
        let mut buf = vec![0u8; 8192];
        loop {
            let n = unsafe { libc::recv(self.fd, buf.as_mut_ptr() as *mut _, buf.len(), 0) };
            if n < 0 {
                bail!("netlink recv: {}", util::errno());
            }
            let mut off = 0usize;
            while off + 16 <= n as usize {
                let mlen = u32::from_ne_bytes(buf[off..off + 4].try_into().unwrap()) as usize;
                let mtype = u16::from_ne_bytes(buf[off + 4..off + 6].try_into().unwrap());
                let mseq = u32::from_ne_bytes(buf[off + 8..off + 12].try_into().unwrap());
                if mtype == NLMSG_ERROR && mseq == self.seq {
                    let err = i32::from_ne_bytes(buf[off + 16..off + 20].try_into().unwrap());
                    if err == 0 {
                        return Ok(());
                    }
                    let e = std::io::Error::from_raw_os_error(-err);
                    bail!("netlink: {}", e);
                }
                if mlen == 0 {
                    break;
                }
                off += (mlen + 3) & !3;
            }
        }
    }

    pub fn create_bridge(&mut self, name: &str, mtu: u32) -> Result<()> {
        let mut m = Msg::new(RTM_NEWLINK, NLM_F_CREATE | NLM_F_EXCL);
        m.raw(&ifinfomsg(0, 0, 0));
        m.attr_str(IFLA_IFNAME, name);
        m.attr_u32(IFLA_MTU, mtu);
        m.begin(IFLA_LINKINFO);
        m.attr_str(IFLA_INFO_KIND, "bridge");
        m.end();
        self.exec(m)
    }

    pub fn create_veth_into(&mut self, host: &str, master: i32, peer: &str, peer_pid: i32, peer_mac: [u8; 6], mtu: u32) -> Result<()> {
        let mut m = Msg::new(RTM_NEWLINK, NLM_F_CREATE | NLM_F_EXCL);
        m.raw(&ifinfomsg(0, IFF_UP, IFF_UP));
        m.attr_str(IFLA_IFNAME, host);
        m.attr_u32(IFLA_MTU, mtu);
        m.attr_u32(IFLA_MASTER, master as u32);
        m.begin(IFLA_LINKINFO);
        m.attr_str(IFLA_INFO_KIND, "veth");
        m.begin(IFLA_INFO_DATA);
        m.begin(VETH_INFO_PEER);
        m.raw(&ifinfomsg(0, 0, 0));
        m.attr_str(IFLA_IFNAME, peer);
        m.attr_u32(IFLA_MTU, mtu);
        m.attr(IFLA_ADDRESS, &peer_mac);
        m.attr_u32(IFLA_NET_NS_PID, peer_pid as u32);
        m.end();
        m.end();
        m.end();
        self.exec(m)
    }

    pub fn create_vxlan(&mut self, name: &str, vni: u32, port: u16, master: i32, mtu: u32) -> Result<()> {
        const IFLA_VXLAN_ID: u16 = 1;
        const IFLA_VXLAN_LEARNING: u16 = 7;
        const IFLA_VXLAN_PROXY: u16 = 11;
        const IFLA_VXLAN_PORT: u16 = 15;
        let mut m = Msg::new(RTM_NEWLINK, NLM_F_CREATE | NLM_F_EXCL);
        m.raw(&ifinfomsg(0, 0, 0));
        m.attr_str(IFLA_IFNAME, name);
        m.attr_u32(IFLA_MTU, mtu);
        m.attr_u32(IFLA_MASTER, master as u32);
        m.begin(IFLA_LINKINFO);
        m.attr_str(IFLA_INFO_KIND, "vxlan");
        m.begin(IFLA_INFO_DATA);
        m.attr_u32(IFLA_VXLAN_ID, vni);
        m.attr(IFLA_VXLAN_LEARNING, &[0]);
        m.attr(IFLA_VXLAN_PROXY, &[1]);
        m.attr(IFLA_VXLAN_PORT, &port.to_be_bytes());
        m.end();
        m.end();
        self.exec(m)
    }

    pub fn set_mac(&mut self, index: i32, mac: [u8; 6]) -> Result<()> {
        let mut m = Msg::new(RTM_NEWLINK, 0);
        m.raw(&ifinfomsg(index, 0, 0));
        m.attr(IFLA_ADDRESS, &mac);
        self.exec(m)
    }

    fn neigh(&mut self, add: bool, family: u8, index: i32, flags: u8, dst: Ipv4Addr, mac: [u8; 6]) -> Result<()> {
        const RTM_NEWNEIGH: u16 = 28;
        const RTM_DELNEIGH: u16 = 29;
        const NLM_F_REPLACE: u16 = 0x100;
        const NDA_DST: u16 = 1;
        const NDA_LLADDR: u16 = 2;
        const NUD_PERMANENT: u16 = 0x80;
        let mut m = if add { Msg::new(RTM_NEWNEIGH, NLM_F_CREATE | NLM_F_REPLACE) } else { Msg::new(RTM_DELNEIGH, 0) };
        let mut hdr = vec![0u8; 12];
        hdr[0] = family;
        hdr[4..8].copy_from_slice(&index.to_ne_bytes());
        hdr[8..10].copy_from_slice(&NUD_PERMANENT.to_ne_bytes());
        hdr[10] = flags;
        m.raw(&hdr);
        m.attr(NDA_LLADDR, &mac);
        m.attr(NDA_DST, &dst.octets());
        self.exec(m)
    }

    pub fn set_neighbor(&mut self, add: bool, index: i32, ip: Ipv4Addr, mac: [u8; 6]) -> Result<()> {
        self.neigh(add, libc::AF_INET as u8, index, 0, ip, mac)
    }

    pub fn set_fdb(&mut self, add: bool, index: i32, mac: [u8; 6], remote: Ipv4Addr) -> Result<()> {
        const NTF_SELF: u8 = 0x02;
        self.neigh(add, libc::AF_BRIDGE as u8, index, NTF_SELF, remote, mac)
    }

    pub fn set_hairpin(&mut self, index: i32) -> Result<()> {
        const IFLA_PROTINFO: u16 = 12;
        const IFLA_BRPORT_MODE: u16 = 4;
        const RTM_SETLINK: u16 = 19;
        let mut m = Msg::new(RTM_SETLINK, 0);
        let mut hdr = ifinfomsg(index, 0, 0);
        hdr[0] = libc::AF_BRIDGE as u8;
        m.raw(&hdr);
        m.begin(IFLA_PROTINFO | 0x8000);
        m.attr(IFLA_BRPORT_MODE, &[1]);
        m.end();
        self.exec(m)
    }

    pub fn move_to_ns(&mut self, index: i32, pid: i32, new_name: &str) -> Result<()> {
        let mut m = Msg::new(RTM_NEWLINK, 0);
        m.raw(&ifinfomsg(index, 0, 0));
        m.attr_u32(IFLA_NET_NS_PID, pid as u32);
        m.attr_str(IFLA_IFNAME, new_name);
        self.exec(m)
    }

    pub fn delete_link(&mut self, index: i32) -> Result<()> {
        let mut m = Msg::new(RTM_DELLINK, 0);
        m.raw(&ifinfomsg(index, 0, 0));
        self.exec(m)
    }

    pub fn set_up(&mut self, index: i32) -> Result<()> {
        let mut m = Msg::new(RTM_NEWLINK, 0);
        m.raw(&ifinfomsg(index, IFF_UP, IFF_UP));
        self.exec(m)
    }

    pub fn add_addr(&mut self, index: i32, ip: Ipv4Addr, prefix: u8) -> Result<()> {
        let mut m = Msg::new(RTM_NEWADDR, NLM_F_CREATE | NLM_F_EXCL);
        let mut hdr = vec![0u8; 8];
        hdr[0] = libc::AF_INET as u8;
        hdr[1] = prefix;
        hdr[4..8].copy_from_slice(&(index as u32).to_ne_bytes());
        m.raw(&hdr);
        m.attr(IFA_LOCAL, &ip.octets());
        m.attr(IFA_ADDRESS, &ip.octets());
        self.exec(m)
    }

    pub fn del_addr(&mut self, index: i32, ip: Ipv4Addr, prefix: u8) -> Result<()> {
        let mut m = Msg::new(RTM_DELADDR, 0);
        let mut hdr = vec![0u8; 8];
        hdr[0] = libc::AF_INET as u8;
        hdr[1] = prefix;
        hdr[4..8].copy_from_slice(&(index as u32).to_ne_bytes());
        m.raw(&hdr);
        m.attr(IFA_LOCAL, &ip.octets());
        m.attr(IFA_ADDRESS, &ip.octets());
        self.exec(m)
    }

    pub fn add_addr6(&mut self, index: i32, ip: Ipv6Addr, prefix: u8) -> Result<()> {
        let mut m = Msg::new(RTM_NEWADDR, NLM_F_CREATE | NLM_F_EXCL);
        let mut hdr = vec![0u8; 8];
        hdr[0] = libc::AF_INET6 as u8;
        hdr[1] = prefix;
        hdr[2] = IFA_F_NODAD;
        hdr[4..8].copy_from_slice(&(index as u32).to_ne_bytes());
        m.raw(&hdr);
        m.attr(IFA_LOCAL, &ip.octets());
        m.attr(IFA_ADDRESS, &ip.octets());
        self.exec(m)
    }

    pub fn add_default_route6(&mut self, gw: Ipv6Addr) -> Result<()> {
        let mut m = Msg::new(RTM_NEWROUTE, NLM_F_CREATE | NLM_F_EXCL);
        let hdr = [libc::AF_INET6 as u8, 0, 0, 0, 254, 3, 0, 1, 0, 0, 0, 0];
        m.raw(&hdr);
        m.attr(RTA_GATEWAY, &gw.octets());
        self.exec(m)
    }

    pub fn add_default_route(&mut self, gw: Ipv4Addr) -> Result<()> {
        let mut m = Msg::new(RTM_NEWROUTE, NLM_F_CREATE | NLM_F_EXCL);
        let hdr = [libc::AF_INET as u8, 0, 0, 0, 254, 3, 0, 1, 0, 0, 0, 0];
        m.raw(&hdr);
        m.attr(RTA_GATEWAY, &gw.octets());
        self.exec(m)
    }
}

impl Drop for Netlink {
    fn drop(&mut self) {
        util::close(self.fd);
    }
}
