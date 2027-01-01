use std::io::{Read, Write};
#[cfg(any(target_os = "macos", test))]
use std::net::ToSocketAddrs;
use std::net::{SocketAddr, UdpSocket};
use std::time::Duration;

pub fn forward_udp(query: &[u8], upstreams: &[SocketAddr]) -> Option<Vec<u8>> {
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

pub fn forward_tcp(query: &[u8], upstreams: &[SocketAddr]) -> Option<Vec<u8>> {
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

#[cfg(any(target_os = "macos", test))]
pub fn host_nameservers(resolv_conf: &str) -> Vec<SocketAddr> {
    let mut servers = Vec::new();
    for ns in resolv_conf.lines().filter_map(|l| l.strip_prefix("nameserver")).map(str::trim) {
        for server in (ns, 53).to_socket_addrs().into_iter().flatten() {
            let server = match server.ip().to_canonical() {
                ip if ip.is_ipv4() => SocketAddr::new(ip, 53),
                _ => server,
            };
            if !servers.contains(&server) {
                servers.push(server);
            }
        }
    }
    servers
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_nameservers_include_loopback_resolvers_once() {
        let conf = "# generated\nnameserver 127.0.2.2\nnameserver ::ffff:7f00:202\nnameserver 1.1.1.1\nnameserver 2606:4700:4700::1111\nnameserver bad host\nsearch lan\n";
        assert_eq!(host_nameservers(conf), ["127.0.2.2:53", "1.1.1.1:53", "[2606:4700:4700::1111]:53"].map(|s| s.parse().unwrap()));
    }
}

#[cfg(test)]
#[path = "bug_pbt/dns_forward_g9.rs"]
mod bug_pbt_g9;
