//! Past-bug property of uploading layers (tests/bug_pbt/bugs/G-53.json).

use super::*;
use proptest::prelude::*;
use std::io::{BufRead, BufReader, Write};

/// Accepts uploads, refusing the first `refusals` ones with a challenge; returns
/// the digest of each body received.
fn registry(refusals: usize) -> (String, std::thread::JoinHandle<Vec<String>>) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let host = listener.local_addr().unwrap().to_string();
    let server = std::thread::spawn(move || {
        let mut bodies = Vec::new();
        while bodies.len() <= refusals {
            let (mut s, _) = listener.accept().unwrap();
            s.set_read_timeout(Some(std::time::Duration::from_secs(5))).unwrap();
            let mut r = BufReader::new(s.try_clone().unwrap());
            let (mut put, mut len) = (false, 0u64);
            loop {
                let mut line = String::new();
                r.read_line(&mut line).unwrap();
                let line = line.trim_end().to_ascii_lowercase();
                if line.is_empty() {
                    break;
                }
                put |= line.starts_with("put ");
                len = line.strip_prefix("content-length: ").map(|v| v.parse().unwrap()).unwrap_or(len);
            }
            let body = crate::util::bug_pbt_g9::digest(&mut r.take(len));
            let head = match (put, bodies.len() < refusals) {
                (false, _) => "202 Accepted\r\nLocation: /v2/up?s=1",
                (_, true) => "401 Unauthorized\r\nWWW-Authenticate: Basic realm=\"r\"",
                _ => "201 Created",
            };
            if put {
                bodies.push(body);
            }
            write!(s, "HTTP/1.1 {head}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").unwrap();
        }
        bodies
    });
    (host, server)
}

/// G-53: a layer of any size is uploaded whole, again after an authentication
/// challenge, without being held in memory.
#[test]
fn g53_prop_layer_uploads_are_whole_and_not_held_in_memory() {
    crate::ops::bug_pbt_g8::isolated("registry::bug_pbt_g9::g53_prop_layer_uploads_are_whole_and_not_held_in_memory", || {
        proptest!(ProptestConfig { cases: 4, max_shrink_iters: 8, failure_persistence: None, ..ProptestConfig::default() }, |(len in prop_oneof![1 => 1u64..200_000, 2 => (64u64 << 20)..(72 << 20)], seed in any::<u8>(), refusals in 0usize..2)| {
            let path = crate::util::root().join("layer");
            let want = crate::util::bug_pbt_g9::sparse_file(&path, len, seed);
            let (host, server) = registry(refusals);
            let mut reg = Registry::new(&Reference::parse(&format!("{host}/library/probe")).unwrap());
            reg.set_basic(Some("dTpw".into()));
            let grown = crate::util::bug_pbt_g9::peak_growth(|| reg.upload_blob_file(&want, &path).unwrap());
            prop_assert_eq!(server.join().unwrap(), vec![want; refusals + 1]);
            prop_assert!(grown < 32 << 20, "{} bytes held for a layer of {}", grown, len);
        });
    });
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 24, failure_persistence: None, ..ProptestConfig::default() })]

    /// G-54: a registry that refuses the credentials of a push is reported as
    /// docker does, whichever challenge it sends and with or without credentials.
    #[test]
    fn g54_prop_refused_credentials_are_reported_as_unauthorized(basic in proptest::option::of("[a-zA-Z0-9]{4}"), realm in "[a-z]{1,8}", digest in "[0-9a-f]{64}") {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let host = listener.local_addr().unwrap().to_string();
        std::thread::spawn(move || {
            for s in listener.incoming() {
                let mut s = s.unwrap();
                let mut r = BufReader::new(s.try_clone().unwrap());
                let mut line = String::new();
                while r.read_line(&mut line).unwrap() > 2 {
                    line.clear();
                }
                write!(s, "HTTP/1.1 401 Unauthorized\r\nWWW-Authenticate: Basic realm=\"{realm}\"\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").unwrap();
            }
        });
        let mut reg = Registry::new(&Reference::parse(&format!("{host}/library/probe")).unwrap());
        reg.set_basic(basic);
        prop_assert_eq!(reg.blob_exists(&format!("sha256:{digest}")).unwrap_err().to_string(), "unauthorized: authentication required");
    }
}
