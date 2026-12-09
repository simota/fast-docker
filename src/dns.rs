use crate::container;
use crate::util::{self, cstr};
use std::io::{Read, Write};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpListener, UdpSocket};
use std::time::Duration;

pub const RESOLVER: &str = "127.0.0.11";
const TTL: u32 = 600;

struct Question {
    name: String,
    qtype: u16,
    end: usize,
}

fn parse_question(msg: &[u8]) -> Option<Question> {
    if msg.len() < 12 || u16::from_be_bytes([msg[4], msg[5]]) != 1 {
        return None;
    }
    let mut i = 12;
    let mut labels = Vec::new();
    loop {
        let len = *msg.get(i)? as usize;
        i += 1;
        if len == 0 {
            break;
        }
        if len & 0xc0 != 0 {
            return None;
        }
        labels.push(String::from_utf8_lossy(msg.get(i..i + len)?).to_ascii_lowercase());
        i += len;
    }
    let qtype = u16::from_be_bytes([*msg.get(i)?, *msg.get(i + 1)?]);
    Some(Question { name: labels.join("."), qtype, end: i + 4 })
}

fn reply(query: &[u8], q: &Question, rcode: u8, answers: &[(u16, Vec<u8>)]) -> Vec<u8> {
    let mut out = Vec::with_capacity(q.end + answers.len() * 32);
    out.extend_from_slice(&query[0..2]);
    let rd = query[2] & 0x01;
    out.push(0x80 | (query[2] & 0x78) | 0x04 | rd);
    out.push(0x80 | rcode);
    out.extend_from_slice(&1u16.to_be_bytes());
    out.extend_from_slice(&(answers.len() as u16).to_be_bytes());
    out.extend_from_slice(&0u16.to_be_bytes());
    out.extend_from_slice(&0u16.to_be_bytes());
    out.extend_from_slice(&query[12..q.end]);
    for (ty, rdata) in answers {
        out.extend_from_slice(&[0xc0, 0x0c]);
        out.extend_from_slice(&ty.to_be_bytes());
        out.extend_from_slice(&1u16.to_be_bytes());
        out.extend_from_slice(&TTL.to_be_bytes());
        out.extend_from_slice(&(rdata.len() as u16).to_be_bytes());
        out.extend_from_slice(rdata);
    }
    out
}

fn encode_name(name: &str) -> Vec<u8> {
    let mut v = Vec::new();
    for l in name.split('.').filter(|l| !l.is_empty()) {
        v.push(l.len() as u8);
        v.extend_from_slice(l.as_bytes());
    }
    v.push(0);
    v
}

struct Peer {
    names: Vec<String>,
    v4: Option<Ipv4Addr>,
    v6: Option<Ipv6Addr>,
    primary: String,
}

fn own_networks(self_id: &str, initial: &[String]) -> Vec<String> {
    let current: Vec<String> = container::Container::load(self_id)
        .map(|c| c.state.endpoints.iter().map(|e| e.network.clone()).collect())
        .unwrap_or_default();
    let list = if current.is_empty() { initial.to_vec() } else { current };
    list.into_iter().filter(|n| n != crate::network::DEFAULT_NETWORK).collect()
}

/// Containers that were running with network endpoints when the store had
/// generation `generation`. Loaded once per generation (and at least every
/// [`PEERS_MAX_AGE`], for writers that do not bump the generation) instead
/// of loading every stored container for every query.
struct PeerCache {
    generation: String,
    loaded: std::time::Instant,
    running: Vec<container::Container>,
}

static PEERS: std::sync::Mutex<Option<PeerCache>> = std::sync::Mutex::new(None);
const PEERS_MAX_AGE: Duration = Duration::from_secs(1);

/// Same answer as checking `running()` on every stored container: a
/// container leaves "running" only through a state write (which changes the
/// generation) or by its process dying, which `is_alive` re-checks per query.
fn peers(networks: &[String]) -> Vec<Peer> {
    let generation = container::store_generation();
    let mut cache = PEERS.lock().unwrap_or_else(|e| e.into_inner());
    let fresh = cache.as_ref().is_some_and(|c| c.generation == generation && c.loaded.elapsed() < PEERS_MAX_AGE);
    if !fresh {
        let running = container::list_active().unwrap_or_default().into_iter().filter(|c| c.running() && !c.state.endpoints.is_empty()).collect();
        *cache = Some(PeerCache { generation, loaded: std::time::Instant::now(), running });
    }
    let mut out = Vec::new();
    for c in cache.as_ref().map(|c| &c.running[..]).unwrap_or_default() {
        if !c.state.endpoints.iter().any(|ep| networks.contains(&ep.network)) || !c.running() {
            continue;
        }
        for ep in c.endpoints() {
            if !networks.contains(&ep.network) {
                continue;
            }
            let mut names = vec![c.name.to_ascii_lowercase(), c.id[..12].to_string()];
            names.extend(ep.aliases.iter().map(|a| a.to_ascii_lowercase()));
            out.push(Peer {
                names,
                v4: ep.ip.parse().ok(),
                v6: ep.ipv6.parse().ok(),
                primary: format!("{}.{}", c.name, ep.network),
            });
        }
    }
    out
}

fn ptr_target(name: &str) -> Option<IpAddr> {
    if let Some(rest) = name.strip_suffix(".in-addr.arpa") {
        let mut p: Vec<u8> = rest.split('.').filter_map(|x| x.parse().ok()).collect();
        if p.len() == 4 {
            p.reverse();
            return Some(IpAddr::V4(Ipv4Addr::new(p[0], p[1], p[2], p[3])));
        }
    }
    None
}

fn local_answer(q: &Question, me: &Me, search: &[String]) -> Option<Vec<(u16, Vec<u8>)>> {
    let networks = own_networks(&me.id, &me.initial);
    let all = peers(&networks);
    if q.qtype == 12 {
        let ip = ptr_target(&q.name)?;
        let p = all.iter().find(|p| p.v4.map(IpAddr::V4) == Some(ip))?;
        return Some(vec![(12, encode_name(&p.primary))]);
    }
    let mut candidates = vec![q.name.clone()];
    for s in search {
        if let Some(short) = q.name.strip_suffix(&format!(".{}", s)) {
            candidates.push(short.to_string());
        }
    }
    for net in &networks {
        if let Some(short) = q.name.strip_suffix(&format!(".{}", net.to_ascii_lowercase())) {
            candidates.push(short.to_string());
        }
    }
    if let Some(vip) = candidates.iter().find_map(|c| crate::swarm::vip_lookup(c, &networks)) {
        return Some(if matches!(q.qtype, 1 | 255) { vec![(1, vip.octets().to_vec())] } else { vec![] });
    }
    if let Some(ips) = candidates.iter().find_map(|c| crate::swarm::task_lookup(c, &networks)) {
        return Some(if matches!(q.qtype, 1 | 255) { ips.iter().map(|ip| (1, ip.octets().to_vec())).collect() } else { vec![] });
    }
    let hits: Vec<&Peer> = all.iter().filter(|p| candidates.iter().any(|c| p.names.contains(c))).collect();
    if hits.is_empty() {
        return None;
    }
    let mut answers = Vec::new();
    for p in hits {
        match q.qtype {
            1 | 255 => {
                if let Some(ip) = p.v4 {
                    answers.push((1, ip.octets().to_vec()));
                }
            }
            28 => {
                if let Some(ip) = p.v6 {
                    answers.push((28, ip.octets().to_vec()));
                }
            }
            _ => {}
        }
    }
    Some(answers)
}

fn forward_udp(query: &[u8], upstreams: &[SocketAddr]) -> Option<Vec<u8>> {
    for up in upstreams {
        let bind = if up.is_ipv6() { "[::]:0" } else { "0.0.0.0:0" };
        let s = UdpSocket::bind(bind).ok()?;
        let _ = s.set_read_timeout(Some(Duration::from_secs(2)));
        if s.send_to(query, up).is_err() {
            continue;
        }
        let mut buf = vec![0u8; 4096];
        if let Ok((n, _)) = s.recv_from(&mut buf) {
            buf.truncate(n);
            return Some(buf);
        }
    }
    None
}

#[derive(Clone)]
pub struct Me {
    pub id: String,
    pub initial: Vec<String>,
}

fn answer(query: &[u8], me: &Me, search: &[String], upstreams: &[SocketAddr]) -> Option<Vec<u8>> {
    let q = parse_question(query)?;
    if let Some(ans) = local_answer(&q, me, search) {
        return Some(reply(query, &q, 0, &ans));
    }
    match forward_udp(query, upstreams) {
        Some(r) => Some(r),
        None => Some(reply(query, &q, 2, &[])),
    }
}

pub fn upstreams_from(resolv: &str) -> Vec<SocketAddr> {
    resolv
        .lines()
        .filter_map(|l| l.trim().strip_prefix("nameserver"))
        .filter_map(|ip| ip.trim().parse::<IpAddr>().ok())
        .filter(|ip| !ip.is_loopback())
        .map(|ip| SocketAddr::new(ip, 53))
        .collect()
}

pub fn spawn(pid: i32, me: Me, search: Vec<String>, upstreams: Vec<SocketAddr>) -> Option<i32> {
    let (ready_r, ready_w) = util::pipe_cloexec().ok()?;
    let child = unsafe { libc::fork() };
    if child != 0 {
        util::close(ready_w);
        let mut b = [0u8; 1];
        let ok = util::read_fd(ready_r, &mut b).map(|n| n == 1).unwrap_or(false);
        util::close(ready_r);
        return if child > 0 && ok { Some(child) } else { None };
    }
    util::close(ready_r);
    crate::runtime::reset_signals();
    unsafe { libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) };
    let ns = cstr(&format!("/proc/{}/ns/net", pid));
    let fd = unsafe { libc::open(ns.as_ptr(), libc::O_RDONLY | libc::O_CLOEXEC) };
    if fd < 0 || unsafe { libc::setns(fd, libc::CLONE_NEWNET) } != 0 {
        unsafe { libc::_exit(1) };
    }
    util::close(fd);
    if let (Ok(mut nl), Some(lo)) = (crate::netlink::Netlink::open(), crate::netlink::if_index("lo")) {
        let _ = nl.set_up(lo);
    }
    let addr: SocketAddr = format!("{}:53", RESOLVER).parse().expect("resolver address");
    let udp = match UdpSocket::bind(addr) {
        Ok(s) => s,
        Err(_) => unsafe { libc::_exit(1) },
    };
    if let Ok(tcp) = TcpListener::bind(addr) {
        let (n2, s2, u2) = (me.clone(), search.clone(), upstreams.clone());
        std::thread::spawn(move || {
            for conn in tcp.incoming().flatten() {
                let (n3, s3, u3) = (n2.clone(), s2.clone(), u2.clone());
                std::thread::spawn(move || {
                    let mut conn = conn;
                    let _ = conn.set_read_timeout(Some(Duration::from_secs(5)));
                    let mut len = [0u8; 2];
                    while conn.read_exact(&mut len).is_ok() {
                        let mut q = vec![0u8; u16::from_be_bytes(len) as usize];
                        if conn.read_exact(&mut q).is_err() {
                            break;
                        }
                        let resp = match parse_question(&q) {
                            Some(qq) => match local_answer(&qq, &n3, &s3) {
                                Some(a) => reply(&q, &qq, 0, &a),
                                None => forward_tcp(&q, &u3).unwrap_or_else(|| reply(&q, &qq, 2, &[])),
                            },
                            None => break,
                        };
                        let mut out = (resp.len() as u16).to_be_bytes().to_vec();
                        out.extend_from_slice(&resp);
                        if conn.write_all(&out).is_err() {
                            break;
                        }
                    }
                });
            }
        });
    }
    let _ = util::write_all_fd(ready_w, b"r");
    util::close(ready_w);
    let mut buf = vec![0u8; 4096];
    loop {
        let (n, from) = match udp.recv_from(&mut buf) {
            Ok(x) => x,
            Err(_) => continue,
        };
        let query = buf[..n].to_vec();
        let sock = match udp.try_clone() {
            Ok(s) => s,
            Err(_) => continue,
        };
        let (n2, s2, u2) = (me.clone(), search.clone(), upstreams.clone());
        std::thread::spawn(move || {
            if let Some(r) = answer(&query, &n2, &s2, &u2) {
                let _ = sock.send_to(&r, from);
            }
        });
    }
}

fn forward_tcp(query: &[u8], upstreams: &[SocketAddr]) -> Option<Vec<u8>> {
    for up in upstreams {
        let mut s = match std::net::TcpStream::connect_timeout(up, Duration::from_secs(2)) {
            Ok(s) => s,
            Err(_) => continue,
        };
        let _ = s.set_read_timeout(Some(Duration::from_secs(3)));
        let mut msg = (query.len() as u16).to_be_bytes().to_vec();
        msg.extend_from_slice(query);
        if s.write_all(&msg).is_err() {
            continue;
        }
        let mut len = [0u8; 2];
        if s.read_exact(&mut len).is_err() {
            continue;
        }
        let mut r = vec![0u8; u16::from_be_bytes(len) as usize];
        if s.read_exact(&mut r).is_ok() {
            return Some(r);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_and_reply() {
        let mut q = vec![0x12, 0x34, 0x01, 0x00, 0, 1, 0, 0, 0, 0, 0, 0];
        q.extend_from_slice(&encode_name("web.example"));
        q.extend_from_slice(&[0, 1, 0, 1]);
        let qq = parse_question(&q).unwrap();
        assert_eq!(qq.name, "web.example");
        assert_eq!(qq.qtype, 1);
        let r = reply(&q, &qq, 0, &[(1, vec![10, 0, 0, 5])]);
        assert_eq!(&r[0..2], &[0x12, 0x34]);
        assert_eq!(r[2] & 0x80, 0x80);
        assert_eq!(u16::from_be_bytes([r[6], r[7]]), 1);
        assert_eq!(&r[r.len() - 4..], &[10, 0, 0, 5]);
        assert_eq!(ptr_target("5.0.0.10.in-addr.arpa"), Some(IpAddr::V4(Ipv4Addr::new(10, 0, 0, 5))));
        assert_eq!(upstreams_from("nameserver 127.0.0.53\nnameserver 8.8.8.8\n").len(), 1);
    }
}
