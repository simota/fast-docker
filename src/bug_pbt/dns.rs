//! Property tests for past bugs in the embedded DNS server (tests/bug_pbt/bugs:
//! F-38, F-39). Stores are temp directories passed as `root` (no FAST_DOCKER_ROOT).
//! Expected answers come from a model of the documented contract: local records
//! answer, absence forwards, and inability to read local records is SERVFAIL.

use super::*;
use proptest::prelude::*;
use std::cell::Cell;
use std::collections::BTreeSet;
use std::path::PathBuf;

struct Store(PathBuf);

impl Store {
    fn new() -> Self {
        let root = std::env::temp_dir().join(format!("fast-docker-dns-pbt-{}", util::random_id()));
        std::fs::create_dir(&root).unwrap();
        Store(root)
    }

    fn id(i: usize) -> String {
        format!("{:064x}", 0xd000 + i)
    }

    /// A container record; `endpoints` are its networks; running = alive (this pid).
    fn put(&self, i: usize, name: &str, running: bool, endpoints: &[&str]) {
        let mut c = container::Container { id: Self::id(i), name: name.into(), created: 1 + i as i128, ..Default::default() };
        c.create_in(&self.0).unwrap();
        let eps: Vec<container::EndpointState> = endpoints
            .iter()
            .enumerate()
            .map(|(k, n)| container::EndpointState { network: n.to_string(), ip: format!("10.0.{}.{}", k, i + 2), ..Default::default() })
            .collect();
        c.update_state_in(&self.0, |s| {
            s.endpoints = eps;
            if running {
                s.status = "running".into();
                s.pid = std::process::id() as i32;
                s.pid_start = util::process_start_time(s.pid).unwrap();
            } else {
                s.status = "created".into();
            }
        })
        .unwrap();
    }

    fn state_path(&self, i: usize) -> PathBuf {
        self.0.join(Self::id(i)).join("state.json")
    }
}

impl Drop for Store {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn query(labels: &[String], qtype: u16, rd: bool) -> Vec<u8> {
    let mut q = vec![0x4a, 0x21, if rd { 0x01 } else { 0x00 }, 0x00, 0, 1, 0, 0, 0, 0, 0, 0];
    for l in labels {
        q.push(l.len() as u8);
        q.extend_from_slice(l.as_bytes());
    }
    q.push(0);
    q.extend_from_slice(&qtype.to_be_bytes());
    q.extend_from_slice(&1u16.to_be_bytes());
    q
}

#[derive(Clone, Debug)]
enum Local {
    Found(Vec<(u16, Vec<u8>)>),
    Absent,
    Failed,
}

fn local() -> impl Strategy<Value = Local> {
    prop_oneof![
        proptest::collection::vec((prop_oneof![Just(1u16), Just(28), Just(12)], proptest::collection::vec(any::<u8>(), 0..17)), 0..4).prop_map(Local::Found),
        Just(Local::Absent),
        Just(Local::Failed),
    ]
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 1024, failure_persistence: None, ..ProptestConfig::default() })]

    /// F-39: answer classification. Local records → NOERROR with those answers and
    /// no forwarding; local absence → the upstream's reply, or SERVFAIL without
    /// one; a local read failure → SERVFAIL and never forwarded; a malformed query
    /// (no single question) → no reply, nothing consulted.
    #[test]
    fn f39_prop_store_failure_is_servfail_and_never_forwarded(
        labels in proptest::collection::vec("[a-z0-9-]{1,12}", 1..4),
        qtype in prop_oneof![Just(1u16), Just(28), Just(12), Just(255), Just(33)],
        rd in any::<bool>(),
        outcome in local(),
        upstream in proptest::option::of(proptest::collection::vec(any::<u8>(), 12..40)),
        malformed in prop_oneof![4 => Just(0u8), 1 => Just(1u8), 1 => Just(2u8)],
    ) {
        let mut q = query(&labels, qtype, rd);
        match malformed {
            1 => q[5] = 2,          // two questions announced
            2 => q.truncate(11),    // shorter than a header
            _ => {}
        }
        let forwarded = Cell::new(false);
        let consulted = Cell::new(false);
        let out = answer_with(&q, |_| {
            consulted.set(true);
            match &outcome {
                Local::Found(a) => Ok(Some(a.clone())),
                Local::Absent => Ok(None),
                Local::Failed => Err(anyhow::anyhow!("store read failed")),
            }
        }, || {
            forwarded.set(true);
            upstream.clone()
        });
        if malformed != 0 {
            prop_assert!(out.is_none());
            prop_assert!(!consulted.get() && !forwarded.get());
            return Ok(());
        }
        let out = out.expect("well-formed query got no reply");
        let rcode = |r: &[u8]| r[3] & 0x0f;
        let question_len = q.len() - 12;
        match &outcome {
            Local::Found(a) => {
                prop_assert!(!forwarded.get(), "local answer forwarded");
                prop_assert_eq!(rcode(&out), 0);
                prop_assert_eq!(&out[..2], &q[..2]);
                prop_assert_eq!(u16::from_be_bytes([out[6], out[7]]) as usize, a.len());
                prop_assert_eq!(&out[12..12 + question_len], &q[12..]);
            }
            Local::Absent => {
                prop_assert!(forwarded.get());
                match &upstream {
                    Some(u) => prop_assert_eq!(&out, u),
                    None => prop_assert_eq!(rcode(&out), 2),
                }
            }
            Local::Failed => {
                prop_assert!(!forwarded.get(), "store failure forwarded upstream");
                prop_assert_eq!(rcode(&out), 2);
                prop_assert_eq!(&out[..2], &q[..2]);
                prop_assert_eq!(&out[6..8], &[0u8, 0][..]);
                prop_assert_eq!(&out[12..], &q[12..]);
            }
        }
    }
}

/// How the caller's own record looks in the store.
#[derive(Clone, Debug)]
enum Caller {
    /// Readable, with endpoints on these networks.
    Readable(Vec<&'static str>),
    Missing,
    CorruptState,
    CorruptConfig,
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 128, failure_persistence: None, ..ProptestConfig::default() })]

    /// F-39: the caller's networks are its current endpoints (its initial networks
    /// while it has none), never the default bridge; when its record cannot be read
    /// the answer is an error, not a fallback to the initial networks.
    #[test]
    fn f39_prop_own_networks_fail_closed(
        caller in prop_oneof![
            3 => proptest::collection::vec(prop_oneof![Just("bridge"), Just("front"), Just("back")], 0..3).prop_map(Caller::Readable),
            1 => Just(Caller::Missing),
            1 => Just(Caller::CorruptState),
            1 => Just(Caller::CorruptConfig),
        ],
        initial in proptest::collection::vec(prop_oneof![Just("bridge".to_string()), Just("front".to_string()), Just("init".to_string())], 0..3),
    ) {
        let store = Store::new();
        match &caller {
            Caller::Readable(eps) => store.put(0, "me", false, eps),
            Caller::Missing => {}
            Caller::CorruptState => {
                store.put(0, "me", false, &["front"]);
                std::fs::write(store.state_path(0), b"{corrupt").unwrap();
            }
            Caller::CorruptConfig => {
                store.put(0, "me", false, &["front"]);
                std::fs::write(store.0.join(Store::id(0)).join("config.json"), b"{corrupt").unwrap();
            }
        }
        let r = own_networks(&store.0, &Store::id(0), &initial);
        match &caller {
            Caller::Readable(eps) => {
                let base: Vec<String> = if eps.is_empty() { initial.clone() } else { eps.iter().map(|s| s.to_string()).collect() };
                let expect: Vec<String> = base.into_iter().filter(|n| n != "bridge").collect();
                prop_assert_eq!(r.unwrap(), expect);
            }
            _ => prop_assert!(r.is_err(), "unreadable caller answered {:?}", r.ok()),
        }
    }
}

#[derive(Clone, Debug)]
enum Op {
    /// Query with this store generation.
    Query(u8),
    /// Make peer i's record unreadable / readable again.
    Corrupt(usize),
    Repair(usize),
    /// Age the cache past PEERS_MAX_AGE.
    Expire,
}

fn op() -> impl Strategy<Value = Op> {
    prop_oneof![3 => (0u8..3).prop_map(Op::Query), 1 => (0usize..3).prop_map(Op::Corrupt), 1 => (0usize..3).prop_map(Op::Repair), 1 => Just(Op::Expire)]
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 128, failure_persistence: None, ..ProptestConfig::default() })]

    /// F-38: caches never memoize failures. A refresh that cannot read the store
    /// fails and leaves the previous cache untouched (same generation, age and
    /// peers), so the next query retries; a fresh cache answers from what it
    /// loaded; a successful refresh answers from the store as it is.
    #[test]
    fn f38_prop_failed_peer_refresh_keeps_the_old_cache(ops in proptest::collection::vec(op(), 1..12)) {
        let store = Store::new();
        let names = ["web", "db", "cache"];
        for (i, n) in names.iter().enumerate() {
            store.put(i, n, true, &["private"]);
        }
        store.put(3, "elsewhere", true, &["other"]);
        let good: Vec<Vec<u8>> = (0..3).map(|i| std::fs::read(store.state_path(i)).unwrap()).collect();
        let networks = vec!["private".to_string()];
        let mut corrupt = [false; 3];
        let mut cache: Option<PeerCache> = None;
        // Model of the cache: (generation, peer names it holds).
        let mut model: Option<(String, BTreeSet<String>)> = None;
        let mut expired = false;
        let all: BTreeSet<String> = names.iter().map(|n| format!("{}.private", n)).collect();
        for op in ops {
            match op {
                Op::Corrupt(i) => {
                    std::fs::write(store.state_path(i), b"{corrupt peer").unwrap();
                    corrupt[i] = true;
                }
                Op::Repair(i) => {
                    std::fs::write(store.state_path(i), &good[i]).unwrap();
                    corrupt[i] = false;
                }
                Op::Expire => {
                    if let Some(c) = cache.as_mut() {
                        c.loaded = std::time::Instant::now() - PEERS_MAX_AGE;
                        expired = true;
                    }
                }
                Op::Query(g) => {
                    let generation = format!("g{}", g);
                    let before = cache.as_ref().map(|c| (c.generation.clone(), c.loaded, c.running.len()));
                    let fresh = !expired && model.as_ref().is_some_and(|(mg, _)| *mg == generation);
                    let r = peers_with_cache(&store.0, &networks, generation.clone(), &mut cache);
                    if fresh {
                        let got: BTreeSet<String> = r.unwrap().into_iter().map(|p| p.primary).collect();
                        prop_assert_eq!(&got, &model.as_ref().unwrap().1);
                    } else if corrupt.iter().any(|c| *c) {
                        prop_assert!(r.is_err(), "refresh over an unreadable store succeeded");
                        let after = cache.as_ref().map(|c| (c.generation.clone(), c.loaded, c.running.len()));
                        prop_assert_eq!(after, before, "failed refresh replaced the cache");
                    } else {
                        let got: BTreeSet<String> = r.unwrap().into_iter().map(|p| p.primary).collect();
                        prop_assert_eq!(&got, &all);
                        model = Some((generation, all.clone()));
                        expired = false;
                    }
                }
            }
        }
    }
}

#[test]
fn f38_example_refresh_over_corrupt_peer() {
    let store = Store::new();
    store.put(0, "web", true, &["private"]);
    let networks = vec!["private".to_string()];
    let mut cache = None;
    assert_eq!(peers_with_cache(&store.0, &networks, "a".into(), &mut cache).unwrap().len(), 1);
    std::fs::write(store.state_path(0), b"{corrupt").unwrap();
    assert!(peers_with_cache(&store.0, &networks, "b".into(), &mut cache).is_err());
    assert_eq!(cache.as_ref().unwrap().generation, "a");
}

#[test]
fn f39_example_failure_not_forwarded() {
    let q = query(&["web".to_string()], 1, true);
    let r = answer_with(&q, |_| Err(anyhow::anyhow!("corrupt")), || panic!("forwarded")).unwrap();
    assert_eq!(r[3] & 0x0f, 2);
}
