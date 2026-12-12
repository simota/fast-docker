//! Property test for the shim's dynamic port publication (tests/bug_pbt/bugs/F-05.json).
//! Runs in a child process with its own FAST_DOCKER_ROOT. Contract
//! (S1 in src/container.rs): the shim's port
//! write, made from the snapshot it loaded at startup, must not revert any
//! rename or update committed in the meantime.

use super::*;
use crate::container::bug_pbt_store::sched;
use crate::container::PortBinding;
use proptest::prelude::*;
use proptest::test_runner::{Config, TestCaseError, TestRunner};

fn isolated_store_case(test: &str, body: impl FnOnce()) {
    if std::env::var("FAST_DOCKER_BUGPBT_SHIM_CASE").as_deref() == Ok(test) {
        body();
        return;
    }
    let root = std::env::temp_dir().join(format!("fast-docker-bugpbt-shim-{}", util::random_id()));
    std::fs::create_dir_all(&root).unwrap();
    let result = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", test, "--nocapture", "--test-threads=1"])
        .env("FAST_DOCKER_BUGPBT_SHIM_CASE", test)
        .env("FAST_DOCKER_ROOT", &root)
        .output()
        .unwrap();
    let _ = std::fs::remove_dir_all(&root);
    assert!(result.status.success(), "child case failed: {}\n{}", String::from_utf8_lossy(&result.stdout), String::from_utf8_lossy(&result.stderr));
}

const SNAMES: &[&str] = &["web", "db", "api"];

#[derive(Debug, Clone)]
enum SOp {
    /// The shim publishes ports it allocated, from its startup snapshot.
    Publish(u16),
    Rename(usize),
    Memory(i64),
}

#[derive(Debug, Clone)]
enum SStep {
    One(SOp),
    Pair(SOp, u32, SOp),
}

fn sop() -> impl Strategy<Value = SOp> {
    prop_oneof![(1024u16..65000).prop_map(SOp::Publish), (0..SNAMES.len()).prop_map(SOp::Rename), (1i64..1000).prop_map(SOp::Memory)]
}

fn sstep() -> impl Strategy<Value = SStep> {
    prop_oneof![1 => sop().prop_map(SStep::One), 2 => (sop(), 1..3u32, sop()).prop_map(|(a, p, b)| SStep::Pair(a, p, b))]
}

fn ports(p: u16) -> Vec<PortBinding> {
    vec![PortBinding { host_ip: String::new(), host_port: p, container_port: 80, proto: "tcp".into(), ipv6: false }]
}

#[derive(Debug, Clone, PartialEq)]
struct SRec {
    name: String,
    memory: i64,
    port: Option<u16>,
}

impl SRec {
    fn apply(&mut self, op: &SOp) {
        match op {
            SOp::Publish(p) => self.port = Some(*p),
            SOp::Rename(i) => self.name = SNAMES[*i].into(),
            SOp::Memory(v) => self.memory = *v,
        }
    }

    fn observe(id: &str) -> SRec {
        let c: Container = util::read_json(&crate::container::containers_root().join(id).join("config.json")).unwrap();
        SRec { name: c.name, memory: c.spec.memory, port: c.spec.ports.first().map(|p| p.host_port) }
    }
}

fn run(snapshot: &Container, op: &SOp) -> bool {
    match op {
        SOp::Publish(p) => publish_allocated_ports(snapshot.clone(), ports(*p)).is_ok(),
        SOp::Rename(i) => Container::load(&snapshot.id).unwrap().update_config(|c| {
            c.name = SNAMES[*i].into();
            Ok(())
        }).is_ok(),
        SOp::Memory(v) => Container::load(&snapshot.id).unwrap().update_config(|c| {
            c.spec.memory = *v;
            Ok(())
        }).is_ok(),
    }
}

fn case(steps: &[SStep]) -> std::result::Result<(), TestCaseError> {
    let root = util::root();
    for e in std::fs::read_dir(&root).unwrap() {
        let p = e.unwrap().path();
        if p.is_dir() { std::fs::remove_dir_all(&p).unwrap() } else { std::fs::remove_file(&p).unwrap() }
    }
    let mut c = Container { id: format!("{:064x}", 0x5), name: "web".into(), created: 1, ..Default::default() };
    c.create().unwrap();
    // The shim's snapshot, loaded when it started.
    let snapshot = Container::load(&c.id).unwrap();
    let mut model = SRec::observe(&c.id);
    for s in steps {
        match s {
            SStep::One(op) => {
                if !run(&snapshot, op) {
                    return Err(TestCaseError::fail(format!("{op:?} failed")));
                }
                model.apply(op);
                let got = SRec::observe(&c.id);
                if got != model {
                    return Err(TestCaseError::fail(format!("after {op:?}: stored {got:?}, expected {model:?}")));
                }
            }
            SStep::Pair(a, pause, b) => {
                let (ok_a, ok_b, order) = sched::pair(*pause, || run(&snapshot, a), || run(&snapshot, b));
                let got = SRec::observe(&c.id);
                let mut orders = vec![true];
                if order == sched::Order::Either {
                    orders.push(false);
                }
                let explained = orders.into_iter().find_map(|a_first| {
                    let mut m = model.clone();
                    if a_first {
                        m.apply(a);
                        m.apply(b);
                    } else {
                        m.apply(b);
                        m.apply(a);
                    }
                    (ok_a && ok_b && m == got).then_some(m)
                });
                match explained {
                    Some(m) => model = m,
                    None => return Err(TestCaseError::fail(format!("not serializable ({order:?}): {a:?} -> {ok_a}, {b:?} -> {ok_b} (paused at {pause})\nbefore {model:?}\nstored {got:?}"))),
                }
            }
        }
    }
    Ok(())
}

/// F-05: for any sequence of renames and memory updates made after the shim
/// loaded its snapshot, interleaved with the shim's publication of its
/// allocated ports (also paused between store steps), every change persists:
/// the result equals a serial execution of the model.
#[test]
fn f05_prop_port_publication_keeps_concurrent_changes() {
    isolated_store_case("shim::bug_pbt_store::f05_prop_port_publication_keeps_concurrent_changes", || {
        TestRunner::new(Config { cases: 64, failure_persistence: None, ..Config::default() })
            .run(&proptest::collection::vec(sstep(), 1..8), |steps| case(&steps))
            .unwrap();
    });
}

/// F-05: a rename made after the shim started survives its port write.
#[test]
fn f05_example_rename_survives_port_write() {
    isolated_store_case("shim::bug_pbt_store::f05_example_rename_survives_port_write", || {
        let mut c = Container { id: format!("{:064x}", 0x5), name: "web".into(), created: 1, ..Default::default() };
        c.create().unwrap();
        let snapshot = Container::load(&c.id).unwrap();
        snapshot.update_config(|cur| {
            cur.name = "renamed".into();
            Ok(())
        }).unwrap();
        publish_allocated_ports(snapshot, ports(32768)).unwrap();
        let cur = Container::load(&c.id).unwrap();
        assert_eq!((cur.name.as_str(), cur.spec.ports[0].host_port), ("renamed", 32768));
    });
}
