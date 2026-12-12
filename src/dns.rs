use crate::container;
use crate::util::{self, cstr};
use anyhow::Result;
use std::io::{Read, Write};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpListener, UdpSocket};
use std::path::Path;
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

fn own_networks(root: &Path, self_id: &str, initial: &[String]) -> Result<Vec<String>> {
    let c = container::Container::load_in(root, self_id)?;
    let current: Vec<String> = c.state.endpoints.iter().map(|e| e.network.clone()).collect();
    let list = if current.is_empty() { initial.to_vec() } else { current };
    Ok(list.into_iter().filter(|n| n != crate::network::DEFAULT_NETWORK).collect())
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
fn peers(root: &Path, networks: &[String]) -> Result<Vec<Peer>> {
    let generation = container::store_generation();
    let mut cache = PEERS.lock().unwrap_or_else(|e| e.into_inner());
    peers_with_cache(root, networks, generation, &mut cache)
}

fn peers_with_cache(root: &Path, networks: &[String], generation: String, cache: &mut Option<PeerCache>) -> Result<Vec<Peer>> {
    let fresh = cache.as_ref().is_some_and(|c| c.generation == generation && c.loaded.elapsed() < PEERS_MAX_AGE);
    if !fresh {
        // Failed refreshes must not publish an empty, apparently valid cache.
        // Its old generation/age remains stale, so the next query retries.
        let running = container::list_live_in(root)?.into_iter().filter(|c| c.running() && !c.state.endpoints.is_empty()).collect();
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
    Ok(out)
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

type Answers = Vec<(u16, Vec<u8>)>;

fn local_answer(q: &Question, me: &Me, search: &[String]) -> Result<Option<Answers>> {
    let root = container::containers_root();
    let networks = own_networks(&root, &me.id, &me.initial)?;
    let all = peers(&root, &networks)?;
    if q.qtype == 12 {
        let Some(ip) = ptr_target(&q.name) else { return Ok(None) };
        let Some(p) = all.iter().find(|p| p.v4.map(IpAddr::V4) == Some(ip)) else { return Ok(None) };
        return Ok(Some(vec![(12, encode_name(&p.primary))]));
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
        return Ok(Some(if matches!(q.qtype, 1 | 255) { vec![(1, vip.octets().to_vec())] } else { vec![] }));
    }
    if let Some(ips) = candidates.iter().find_map(|c| crate::swarm::task_lookup(c, &networks)) {
        return Ok(Some(if matches!(q.qtype, 1 | 255) { ips.iter().map(|ip| (1, ip.octets().to_vec())).collect() } else { vec![] }));
    }
    let hits: Vec<&Peer> = all.iter().filter(|p| candidates.iter().any(|c| p.names.contains(c))).collect();
    if hits.is_empty() {
        return Ok(None);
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
    Ok(Some(answers))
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
    answer_with(query, |q| local_answer(q, me, search), || forward_udp(query, upstreams))
}

/// Shared by UDP and TCP: inability to read local records is SERVFAIL, not
/// evidence that a name is absent and may be sent to an upstream resolver.
fn answer_with(query: &[u8], local: impl FnOnce(&Question) -> Result<Option<Answers>>, forward: impl FnOnce() -> Option<Vec<u8>>) -> Option<Vec<u8>> {
    let q = parse_question(query)?;
    Some(match local(&q) {
        Ok(Some(ans)) => reply(query, &q, 0, &ans),
        Ok(None) => forward().unwrap_or_else(|| reply(query, &q, 2, &[])),
        Err(_) => reply(query, &q, 2, &[]),
    })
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
                        let Some(resp) = answer_with(&q, |qq| local_answer(qq, &n3, &s3), || forward_tcp(&q, &u3)) else { break };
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

    struct DnsStore(std::path::PathBuf);

    impl DnsStore {
        fn new() -> Self {
            let root = std::env::temp_dir().join(format!("fast-docker-dns-store-{}", util::random_id()));
            std::fs::create_dir(&root).unwrap();
            Self(root)
        }

        fn container(&self, id: char, name: &str, running: bool) -> container::Container {
            let mut c = container::Container {
                id: id.to_string().repeat(64), name: name.into(), created: 1,
                spec: container::Spec { network: "private".into(), ..Default::default() },
                ..Default::default()
            };
            c.create_in(&self.0).unwrap();
            if running {
                c.update_state_in(&self.0, |state| {
                    state.status = "running".into();
                    state.pid = std::process::id() as i32;
                    state.pid_start = util::process_start_time(state.pid).unwrap();
                    state.endpoints = vec![container::EndpointState {
                        network: "private".into(), ip: "10.0.0.7".into(), aliases: vec!["service".into()],
                        ..Default::default()
                    }];
                }).unwrap();
            }
            c
        }
    }

    impl Drop for DnsStore {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn question(name: &str, qtype: u16) -> Vec<u8> {
        let mut query = vec![0x12, 0x34, 0x01, 0x00, 0, 1, 0, 0, 0, 0, 0, 0];
        query.extend_from_slice(&encode_name(name));
        query.extend_from_slice(&qtype.to_be_bytes());
        query.extend_from_slice(&1u16.to_be_bytes());
        query
    }

    #[test]
    fn initial_networks_require_readable_committed_container() {
        let store = DnsStore::new();
        let c = store.container('a', "caller", false);
        let initial = vec![crate::network::DEFAULT_NETWORK.into(), "private".into()];
        assert_eq!(own_networks(&store.0, &c.id, &initial).unwrap(), vec!["private"]);
        c.update_state_in(&store.0, |state| {
            state.endpoints = vec![container::EndpointState { network: "connected".into(), ..Default::default() }];
        }).unwrap();
        assert_eq!(own_networks(&store.0, &c.id, &initial).unwrap(), vec!["connected"]);
        std::fs::write(store.0.join(&c.id).join("state.json"), b"{corrupt state").unwrap();
        assert!(own_networks(&store.0, &c.id, &initial).is_err());
        assert!(own_networks(&store.0, &"b".repeat(64), &initial).is_err());
    }

    #[test]
    fn failed_peer_refresh_is_not_cached_as_empty_and_retries_after_repair() {
        for expired in [false, true] {
            let store = DnsStore::new();
            let peer = store.container('b', "web", true);
            let networks = vec!["private".into()];
            let mut cache = None;
            let found = peers_with_cache(&store.0, &networks, "before".into(), &mut cache).unwrap();
            assert_eq!(found.len(), 1);
            assert!(found[0].names.contains(&"web".into()));
            assert!(found[0].names.contains(&"service".into()));
            assert_eq!(found[0].v4, Some(Ipv4Addr::new(10, 0, 0, 7)));
            if expired {
                cache.as_mut().unwrap().loaded = std::time::Instant::now() - PEERS_MAX_AGE;
            }
            let loaded = cache.as_ref().unwrap().loaded;
            let generation = if expired { "before" } else { "after" };
            let path = store.0.join(&peer.id).join("state.json");
            let state = std::fs::read(&path).unwrap();
            std::fs::write(&path, b"{corrupt peer state").unwrap();
            for _ in 0..2 {
                assert!(peers_with_cache(&store.0, &networks, generation.into(), &mut cache).is_err());
                let old = cache.as_ref().unwrap();
                assert_eq!(old.generation, "before");
                assert_eq!(old.loaded, loaded);
                assert_eq!(old.running.len(), 1);
            }
            let mut empty = None;
            assert!(peers_with_cache(&store.0, &networks, generation.into(), &mut empty).is_err());
            assert!(empty.is_none());
            std::fs::write(&path, state).unwrap();
            let found = peers_with_cache(&store.0, &networks, generation.into(), &mut cache).unwrap();
            assert_eq!(found.len(), 1);
            assert_eq!(cache.as_ref().unwrap().generation, generation);
        }
    }

    #[test]
    fn own_and_peer_store_failures_return_servfail_without_forwarding() {
        let store = DnsStore::new();
        let own = store.container('a', "caller", false);
        let peer = store.container('b', "web", true);
        let networks = vec!["private".into()];
        let query = question("web", 1);
        let own_state = store.0.join(&own.id).join("state.json");
        std::fs::write(&own_state, b"{corrupt own state").unwrap();
        let own_response = answer_with(&query,
            |_| own_networks(&store.0, &own.id, &networks).map(|_| None),
            || panic!("own-store failure was forwarded upstream")).unwrap();
        std::fs::remove_file(own_state).unwrap();
        std::fs::write(store.0.join(&peer.id).join("state.json"), b"{corrupt peer state").unwrap();
        let mut cache = None;
        let peer_response = answer_with(&query,
            |_| peers_with_cache(&store.0, &networks, "generation".into(), &mut cache).map(|_| None),
            || panic!("peer-store failure was forwarded upstream")).unwrap();
        for response in [own_response, peer_response] {
            assert_eq!(&response[..2], &query[..2]);
            assert_eq!(response[3] & 0x0f, 2);
            assert_eq!(&response[6..8], &[0, 0]);
            assert_eq!(&response[12..], &query[12..]);
        }
        assert!(cache.is_none());
    }

    #[test]
    fn successful_local_absent_and_forwarded_answers_keep_their_meaning() {
        let query = question("web", 1);
        let local = answer_with(&query, |_| Ok(Some(vec![(1, vec![10, 0, 0, 7])])),
            || panic!("local answer was forwarded")).unwrap();
        assert_eq!(local[3] & 0x0f, 0);
        assert_eq!(&local[local.len() - 4..], &[10, 0, 0, 7]);
        let empty = answer_with(&question("web", 28), |_| Ok(Some(vec![])),
            || panic!("local NOERROR with no AAAA answer was forwarded")).unwrap();
        assert_eq!(empty[3] & 0x0f, 0);
        assert_eq!(&empty[6..8], &[0, 0]);
        let forwarded = vec![1, 2, 3, 4];
        assert_eq!(answer_with(&query, |_| Ok(None), || Some(forwarded.clone())), Some(forwarded));
        assert_eq!(answer_with(&query, |_| Ok(None), || None).unwrap()[3] & 0x0f, 2);
        assert!(answer_with(&[], |_| panic!("malformed question was resolved"),
            || panic!("malformed question was forwarded")).is_none());
    }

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

#[cfg(test)]
#[path = "bug_pbt/dns.rs"]
mod bug_pbt;
