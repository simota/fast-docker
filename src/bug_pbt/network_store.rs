//! Property tests for past bugs in network connect/disconnect metadata
//! updates (tests/bug_pbt/bugs/F-03.json, F-04.json). Runs in a child
//! process with its own FAST_DOCKER_ROOT. Expected values come from a reference
//! model of Docker's endpoint rules: one endpoint per (container, network);
//! connecting an attached network fails ("endpoint ... already exists"),
//! disconnecting a network the container is not on fails ("is not
//! connected"), and no concurrent request loses another's change.

use super::*;
use crate::container::bug_pbt_store::sched;
use proptest::prelude::*;
use proptest::test_runner::{Config, TestCaseError, TestRunner};

fn isolated_store_case(test: &str, body: impl FnOnce()) {
    if std::env::var("FAST_DOCKER_BUGPBT_NET_CASE").as_deref() == Ok(test) {
        body();
        return;
    }
    let root = std::env::temp_dir().join(format!("fast-docker-bugpbt-net-{}", util::random_id()));
    fs::create_dir_all(&root).unwrap();
    let result = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", test, "--nocapture", "--test-threads=1"])
        .env("FAST_DOCKER_BUGPBT_NET_CASE", test)
        .env("FAST_DOCKER_ROOT", &root)
        .output()
        .unwrap();
    let _ = fs::remove_dir_all(&root);
    assert!(result.status.success(), "child case failed: {}\n{}", String::from_utf8_lossy(&result.stdout), String::from_utf8_lossy(&result.stderr));
}

const NETS: usize = 4;

fn net(i: usize) -> Network {
    Network { id: format!("{:064x}", 0x7000 + i), name: format!("n{i}"), driver: "bridge".into(), ..Default::default() }
}

#[derive(Debug, Clone)]
enum NOp {
    Connect(usize),
    Disconnect(usize),
    Memory(i64),
}

#[derive(Debug, Clone)]
enum NStep {
    One(NOp),
    /// Both requests resolved the container before either ran; `a` pauses
    /// between its store steps while `b` runs.
    Pair(NOp, u32, NOp),
}

fn nop() -> impl Strategy<Value = NOp> {
    prop_oneof![
        3 => (0..NETS).prop_map(NOp::Connect),
        2 => (0..NETS).prop_map(NOp::Disconnect),
        1 => (1i64..1000).prop_map(NOp::Memory),
    ]
}

fn nstep() -> impl Strategy<Value = NStep> {
    prop_oneof![
        1 => nop().prop_map(NStep::One),
        3 => (nop(), 1..3u32, nop()).prop_map(|(a, p, b)| NStep::Pair(a, p, b)),
    ]
}

#[derive(Debug, Clone, PartialEq)]
struct NRec {
    primary: String,
    extras: Vec<String>,
    memory: i64,
}

impl NRec {
    fn on(&self, n: &str) -> bool {
        (self.primary != "none" && self.primary == n) || self.extras.iter().any(|e| e == n)
    }

    fn apply(&mut self, op: &NOp) -> bool {
        match op {
            NOp::Connect(i) => {
                let n = format!("n{i}");
                if self.on(&n) || self.primary == "none" {
                    return false;
                }
                self.extras.push(n);
            }
            NOp::Disconnect(i) => {
                let n = format!("n{i}");
                if !self.on(&n) {
                    return false;
                }
                if self.primary == n {
                    self.primary = if self.extras.is_empty() { "none".into() } else { self.extras.remove(0) };
                } else {
                    self.extras.retain(|e| *e != n);
                }
            }
            NOp::Memory(v) => self.memory = *v,
        }
        true
    }

    fn observe(id: &str) -> NRec {
        let c: Container = util::read_json(&container::containers_root().join(id).join("config.json")).unwrap();
        NRec { primary: c.spec.network, extras: c.spec.extra_networks.into_iter().map(|e| e.name).collect(), memory: c.spec.memory }
    }
}

fn run(c: &Container, op: &NOp) -> bool {
    match op {
        NOp::Connect(i) => connect(c, &net(*i), NetAttach { name: format!("n{i}"), ..Default::default() }).is_ok(),
        NOp::Disconnect(i) => disconnect(c, &net(*i)).is_ok(),
        NOp::Memory(v) => c.update_config(|cur| {
            cur.spec.memory = *v;
            Ok(())
        }).is_ok(),
    }
}

fn case(steps: &[NStep]) -> std::result::Result<(), TestCaseError> {
    let root = util::root();
    for e in fs::read_dir(&root).unwrap() {
        let p = e.unwrap().path();
        if p.is_dir() { fs::remove_dir_all(&p).unwrap() } else { fs::remove_file(&p).unwrap() }
    }
    let mut c = Container { id: format!("{:064x}", 0x3), name: "web".into(), created: 1, ..Default::default() };
    c.spec.network = "n0".into();
    c.create().unwrap();
    let mut model = NRec::observe(&c.id);
    for s in steps {
        match s {
            NStep::One(op) => {
                let h = Container::load(&c.id).unwrap();
                let ok = run(&h, op);
                let want = model.apply(op);
                let got = NRec::observe(&c.id);
                if ok != want || got != model {
                    return Err(TestCaseError::fail(format!("{op:?}: ok={ok} (expected {want}), stored {got:?}, expected {model:?}")));
                }
            }
            NStep::Pair(a, pause, b) => {
                let h = Container::load(&c.id).unwrap();
                let (ok_a, ok_b, order) = sched::pair(*pause, || run(&h, a), || run(&h, b));
                let got = NRec::observe(&c.id);
                // Both requests checked their preconditions at request time
                // too, so either serial order is a valid linearization.
                let explained = [true, false].into_iter().find_map(|a_first| {
                    let mut m = model.clone();
                    let res = if a_first {
                        let x = m.apply(a);
                        (x, m.apply(b))
                    } else {
                        let y = m.apply(b);
                        (m.apply(a), y)
                    };
                    (res == (ok_a, ok_b) && m == got).then_some(m)
                });
                match explained {
                    Some(m) => model = m,
                    None => return Err(TestCaseError::fail(format!("not linearizable ({order:?}): {a:?} -> {ok_a}, {b:?} -> {ok_b} (paused at {pause})\nbefore {model:?}\nstored {got:?}"))),
                }
            }
        }
        let mut names = model.extras.clone();
        names.sort();
        names.dedup();
        if names.len() != model.extras.len() {
            return Err(TestCaseError::fail(format!("duplicate attachment {:?}", model.extras)));
        }
    }
    Ok(())
}

/// F-03 / F-04: for any sequence of network connect / disconnect requests and
/// unrelated config updates, including pairs that resolved the container
/// before either ran and are interleaved between store steps, the stored
/// attachments equal a serial execution of the model: at most one of two
/// identical connects (or disconnects) succeeds, no attachment is
/// duplicated, and no request loses another's change.
#[test]
fn f03_prop_connect_disconnect_are_linearizable() {
    isolated_store_case("network::bug_pbt_store::f03_prop_connect_disconnect_are_linearizable", || {
        TestRunner::new(Config { cases: 64, failure_persistence: None, ..Config::default() })
            .run(&proptest::collection::vec(nstep(), 1..10), |steps| case(&steps))
            .unwrap();
    });
}

/// F-03: two connects of one network resolved before either ran: one succeeds.
#[test]
fn f03_example_duplicate_connect() {
    isolated_store_case("network::bug_pbt_store::f03_example_duplicate_connect", || {
        let mut c = Container { id: format!("{:064x}", 0x3), name: "web".into(), created: 1, ..Default::default() };
        c.spec.network = "n0".into();
        c.create().unwrap();
        let first = connect(&c, &net(1), NetAttach { name: "n1".into(), ..Default::default() }).is_ok();
        let second = connect(&c, &net(1), NetAttach { name: "n1".into(), ..Default::default() }).is_ok();
        assert!(first && !second);
        assert_eq!(Container::load(&c.id).unwrap().spec.extra_networks.len(), 1);
    });
}

/// F-04: a second disconnect of the same network through an older handle fails.
#[test]
fn f04_example_duplicate_disconnect() {
    isolated_store_case("network::bug_pbt_store::f04_example_duplicate_disconnect", || {
        let mut c = Container { id: format!("{:064x}", 0x3), name: "web".into(), created: 1, ..Default::default() };
        c.spec.network = "n0".into();
        c.spec.extra_networks.push(NetAttach { name: "n1".into(), ..Default::default() });
        c.create().unwrap();
        assert!(disconnect(&c, &net(0)).is_ok());
        assert!(disconnect(&c, &net(0)).is_err());
        assert_eq!(Container::load(&c.id).unwrap().spec.network, "n1");
    });
}
