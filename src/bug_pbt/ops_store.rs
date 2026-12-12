//! Property tests for past bugs in container lifecycle operations that read
//! and write the global store (tests/bug_pbt/bugs/F-01, F-02, F-11, F-12,
//! F-13). Each property runs in a child process with its own FAST_DOCKER_ROOT
//! (the `isolated_store_case` pattern of `ops::tests`); proptest runs inside
//! the child. Expected values come from reference models of the store contract
//! (S1-S5 in src/container.rs), not from the operations under test.

use super::*;
use crate::container::bug_pbt_store::sched;
use proptest::prelude::*;
use proptest::test_runner::{Config, TestCaseError, TestRunner};
use std::collections::BTreeSet;

fn isolated_store_case(test: &str, body: impl FnOnce()) {
    if std::env::var("FAST_DOCKER_BUGPBT_OPS_CASE").as_deref() == Ok(test) {
        body();
        return;
    }
    let root = std::env::temp_dir().join(format!("fast-docker-bugpbt-ops-{}", util::random_id()));
    fs::create_dir_all(&root).unwrap();
    let result = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", test, "--nocapture", "--test-threads=1"])
        .env("FAST_DOCKER_BUGPBT_OPS_CASE", test)
        .env("FAST_DOCKER_ROOT", &root)
        .output()
        .unwrap();
    let _ = fs::remove_dir_all(&root);
    assert!(result.status.success(), "child case failed: {}\n{}", String::from_utf8_lossy(&result.stdout), String::from_utf8_lossy(&result.stderr));
}

fn runner(cases: u32) -> TestRunner {
    TestRunner::new(Config { cases, failure_persistence: None, ..Config::default() })
}

/// Every case starts from an empty store.
fn wipe() {
    let root = util::root();
    for e in fs::read_dir(&root).unwrap() {
        let p = e.unwrap().path();
        if p.is_dir() {
            fs::remove_dir_all(&p).unwrap();
        } else {
            fs::remove_file(&p).unwrap();
        }
    }
}

fn me() -> (i32, u64) {
    let pid = std::process::id() as i32;
    (pid, util::process_start_time(pid).unwrap())
}

fn fail(msg: String) -> TestCaseError {
    TestCaseError::fail(msg)
}

// ---------------------------------------------------------------------------
// F-01 / F-02: docker update and docker rename through old handles, interleaved
// ---------------------------------------------------------------------------

const RESTARTS: &[&str] = &["no", "always", "on-failure:3", "unless-stopped"];
const RNAMES: &[&str] = &["web", "db", "api", "taken"];

#[derive(Debug, Clone)]
enum UOp {
    Memory(i64),
    Pids(i64),
    Shares(i64),
    Restart(usize),
    Rename(usize),
}

#[derive(Debug, Clone)]
enum UStep {
    One(UOp),
    Pair(UOp, u32, UOp),
}

fn uop() -> impl Strategy<Value = UOp> {
    prop_oneof![
        1 => (1i64..1 << 30).prop_map(UOp::Memory),
        1 => (1i64..1000).prop_map(UOp::Pids),
        1 => (2i64..1024).prop_map(UOp::Shares),
        1 => (0..RESTARTS.len()).prop_map(UOp::Restart),
        2 => (0..RNAMES.len()).prop_map(UOp::Rename),
    ]
}

fn ustep() -> impl Strategy<Value = UStep> {
    prop_oneof![
        1 => uop().prop_map(UStep::One),
        3 => (uop(), 1..3u32, uop()).prop_map(|(a, p, b)| UStep::Pair(a, p, b)),
    ]
}

#[derive(Debug, Clone, PartialEq)]
struct URec {
    name: String,
    memory: i64,
    pids: i64,
    shares: i64,
    restart: (String, i64),
}

impl URec {
    /// Docker semantics: an update sets only the requested field; a rename
    /// fails for the current name or a name held by another container.
    fn apply(&mut self, op: &UOp) -> bool {
        match op {
            UOp::Memory(v) => self.memory = *v,
            UOp::Pids(v) => self.pids = *v,
            UOp::Shares(v) => self.shares = *v,
            UOp::Restart(i) => {
                let (n, m) = RESTARTS[*i].split_once(':').unwrap_or((RESTARTS[*i], "0"));
                self.restart = (n.to_string(), m.parse().unwrap());
            }
            UOp::Rename(i) => {
                if RNAMES[*i] == self.name || RNAMES[*i] == "taken" {
                    return false;
                }
                self.name = RNAMES[*i].to_string();
            }
        }
        true
    }

    fn observe(id: &str) -> URec {
        let c: Container = util::read_json(&container::containers_root().join(id).join("config.json")).unwrap();
        URec { name: c.name, memory: c.spec.memory, pids: c.spec.pids_limit, shares: c.spec.cpu_shares, restart: (c.spec.restart_policy, c.spec.restart_max) }
    }
}

fn run_u(c: &Container, op: &UOp) -> bool {
    match op {
        UOp::Memory(v) => update(c, &Update { memory: Some(*v), ..Default::default() }).is_ok(),
        UOp::Pids(v) => update(c, &Update { pids_limit: Some(*v), ..Default::default() }).is_ok(),
        UOp::Shares(v) => update(c, &Update { cpu_shares: Some(*v), ..Default::default() }).is_ok(),
        UOp::Restart(i) => update(c, &Update { restart: Some(RESTARTS[*i].into()), ..Default::default() }).is_ok(),
        UOp::Rename(i) => rename(c, RNAMES[*i]).is_ok(),
    }
}

fn f01_case(steps: &[UStep]) -> std::result::Result<(), TestCaseError> {
    wipe();
    let mut other = Container { id: format!("{:064x}", 0xbeef), name: "taken".into(), created: 1, ..Default::default() };
    other.create().unwrap();
    let mut c = Container { id: format!("{:064x}", 0xc0de), name: "web".into(), created: 2, ..Default::default() };
    c.spec.restart_policy = "no".into();
    c.create().unwrap();
    // Every request uses the handle loaded at creation, like concurrent
    // clients that resolved the container before the other changes.
    let mut model = URec::observe(&c.id);
    for s in steps {
        match s {
            UStep::One(op) => {
                let ok = run_u(&c, op);
                let want = model.apply(op);
                if ok != want {
                    return Err(fail(format!("{op:?} returned ok={ok}, expected {want}")));
                }
                let got = URec::observe(&c.id);
                if got != model {
                    return Err(fail(format!("after {op:?}: stored {got:?}, expected {model:?}")));
                }
            }
            UStep::Pair(a, pause, b) => {
                let (ok_a, ok_b, order) = sched::pair(*pause, || run_u(&c, a), || run_u(&c, b));
                let got = URec::observe(&c.id);
                let mut orders = vec![true];
                if order == sched::Order::Either {
                    orders.push(false);
                }
                let explained = orders.into_iter().find_map(|a_first| {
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
                    None => return Err(fail(format!("not serializable ({order:?}): {a:?} -> {ok_a}, {b:?} -> {ok_b} (paused at {pause})\nbefore {model:?}\nstored {got:?}"))),
                }
            }
        }
    }
    let _ = container::find("web");
    Ok(())
}

/// F-01 / F-02: for any interleaving of `docker update` (memory, pids,
/// cpu-shares, restart policy) and `docker rename` requests through a handle
/// loaded before all of them, with one request paused between its store
/// steps while the other runs, the stored record equals a serial execution:
/// every successful update and rename persists, none reverts another.
#[test]
fn f01_prop_update_and_rename_keep_every_successful_change() {
    isolated_store_case("ops::bug_pbt_store::f01_prop_update_and_rename_keep_every_successful_change", || {
        runner(48).run(&proptest::collection::vec(ustep(), 1..10), |steps| f01_case(&steps)).unwrap();
    });
}

/// F-02: a rename through an older handle must not revert a memory update.
#[test]
fn f02_example_rename_does_not_revert_update() {
    isolated_store_case("ops::bug_pbt_store::f02_example_rename_does_not_revert_update", || {
        let mut c = Container { id: format!("{:064x}", 0xc0de), name: "web".into(), created: 2, ..Default::default() };
        c.create().unwrap();
        update(&c, &Update { memory: Some(1 << 20), ..Default::default() }).unwrap();
        rename(&c, "db").unwrap();
        let cur = Container::load(&c.id).unwrap();
        assert_eq!((cur.name.as_str(), cur.spec.memory), ("db", 1 << 20));
    });
}

/// F-01: an update racing a rename keeps both.
#[test]
fn f01_example_update_racing_rename() {
    isolated_store_case("ops::bug_pbt_store::f01_example_update_racing_rename", || {
        let mut c = Container { id: format!("{:064x}", 0xc0de), name: "web".into(), created: 2, ..Default::default() };
        c.create().unwrap();
        let (renamed, updated, _) = sched::pair(1, || rename(&c, "db").is_ok(), || update(&c, &Update { memory: Some(7), ..Default::default() }).is_ok());
        assert!(renamed && updated);
        let cur = Container::load(&c.id).unwrap();
        assert_eq!((cur.name.as_str(), cur.spec.memory), ("db", 7));
    });
}

// ---------------------------------------------------------------------------
// F-11: a failed start through an old handle with auto-remove
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
enum IOp {
    Create { auto_remove: bool },
    Remove { h: usize },
    StartStale { h: usize },
}

fn iop() -> impl Strategy<Value = IOp> {
    prop_oneof![
        2 => any::<bool>().prop_map(|auto_remove| IOp::Create { auto_remove }),
        1 => any::<usize>().prop_map(|h| IOp::Remove { h }),
        2 => any::<usize>().prop_map(|h| IOp::StartStale { h }),
    ]
}

fn payload_volumes() -> BTreeSet<String> {
    match fs::read_dir(volumes_root()) {
        Ok(rd) => rd.map(|e| e.unwrap()).filter(|e| e.path().join("_data/keep").is_file()).map(|e| e.file_name().into_string().unwrap()).collect(),
        Err(_) => BTreeSet::new(),
    }
}

fn f11_case(ops: &[IOp]) -> std::result::Result<(), TestCaseError> {
    wipe();
    let id = format!("{:064x}", 0x11);
    let config = container::containers_root().join(&id).join("config.json");
    let mut handles: Vec<Container> = Vec::new();
    let mut current: Option<String> = None;
    let mut volumes: BTreeSet<String> = BTreeSet::new();
    for (n, op) in ops.iter().enumerate() {
        match op {
            IOp::Create { auto_remove } => {
                let vol = format!("vol{n}");
                let mut c = Container { id: id.clone(), name: format!("c{n}"), created: 1, ..Default::default() };
                c.spec.auto_remove = *auto_remove;
                c.spec.mounts.push(Mount { kind: "volume".into(), name: vol.clone(), options: vec!["anonymous".into()], ..Default::default() });
                let ok = c.create().is_ok();
                prop_assert_eq!(ok, current.is_none(), "create");
                if ok {
                    let keep = volumes_root().join(&vol).join("_data/keep");
                    fs::create_dir_all(keep.parent().unwrap()).unwrap();
                    fs::write(&keep, b"data").unwrap();
                    volumes.insert(vol);
                    current = Some(c.incarnation.clone());
                    handles.push(c);
                }
            }
            IOp::Remove { h } => {
                if handles.is_empty() {
                    continue;
                }
                let c = handles[h % handles.len()].clone();
                let ok = remove(&c, false, true).is_ok();
                let want = match &current {
                    None => true,
                    Some(t) if *t != c.incarnation => false,
                    Some(_) => {
                        current = None;
                        volumes.remove(&c.spec.mounts[0].name);
                        true
                    }
                };
                prop_assert_eq!(ok, want, "remove through handle {}", c.name);
            }
            IOp::StartStale { h } => {
                if handles.is_empty() {
                    continue;
                }
                let c = handles[h % handles.len()].clone();
                if current.as_ref() == Some(&c.incarnation) {
                    continue; // would start a real container
                }
                let before = fs::read(&config).ok();
                prop_assert!(start_with_clients(&c, 0).is_err(), "a stale handle started");
                prop_assert_eq!(fs::read(&config).ok(), before, "a failed stale start changed the current record");
            }
        }
        let stored: Option<Container> = util::read_json_optional(&config).unwrap();
        prop_assert_eq!(stored.map(|c| c.incarnation), current.clone(), "current incarnation after {:?}", op);
        prop_assert_eq!(payload_volumes(), volumes.clone(), "volume payloads after {:?}", op);
    }
    Ok(())
}

/// F-11: for any history of creations (re-using one ID and timestamp),
/// removals and failed starts through old handles of auto-remove
/// containers, an operation through one incarnation's handle never removes
/// or changes another incarnation, nor deletes its anonymous volume data.
#[test]
fn f11_prop_stale_failed_start_cleanup_keeps_other_incarnations() {
    isolated_store_case("ops::bug_pbt_store::f11_prop_stale_failed_start_cleanup_keeps_other_incarnations", || {
        runner(64).run(&proptest::collection::vec(iop(), 1..12), |ops| f11_case(&ops)).unwrap();
    });
}

// ---------------------------------------------------------------------------
// F-12: boot recovery commits its marker only after recovering every record
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy)]
enum BootFault {
    None,
    /// The legacy state lock path is a directory: this record's state cannot be updated.
    LockDir(usize),
    StateCorrupt(usize),
}

fn boot_fault() -> impl Strategy<Value = BootFault> {
    prop_oneof![Just(BootFault::None), any::<usize>().prop_map(BootFault::LockDir), any::<usize>().prop_map(BootFault::StateCorrupt)]
}

const BOOT_STATUSES: &[&str] = &["running", "restarting", "exited", "created", ""];

fn raw_status(id: &str) -> Option<String> {
    util::read_json::<container::State>(&container::containers_root().join(id).join("state.json")).ok().map(|s| s.status)
}

fn f12_case(statuses: &[usize], fault: BootFault) -> std::result::Result<(), TestCaseError> {
    wipe();
    let boot = fs::read_to_string("/proc/sys/kernel/random/boot_id").unwrap().trim().to_string();
    let marker = util::root().join("boot_id");
    let mut ids = Vec::new();
    for (i, s) in statuses.iter().enumerate() {
        let mut c = Container { id: format!("{:064x}", 0x100 + i), name: format!("b{i}"), created: 10 + i as i128, ..Default::default() };
        c.spec.restart_policy = "no".into();
        c.create().unwrap();
        if !BOOT_STATUSES[*s].is_empty() {
            // The previous boot's processes are gone: no live pid.
            c.update_state(|st| {
                st.status = BOOT_STATUSES[*s].into();
                st.pid = 0;
                st.started_at = 1;
            }).unwrap();
        }
        ids.push(c.id);
    }
    let dir = |k: usize| container::containers_root().join(&ids[k % ids.len()]);
    let (path, original) = match fault {
        BootFault::None => (None, None),
        BootFault::LockDir(k) => {
            let p = dir(k).join(".lock");
            let before = fs::read(&p).ok();
            let _ = fs::remove_file(&p);
            fs::create_dir(&p).unwrap();
            (Some(p), Some(before))
        }
        BootFault::StateCorrupt(k) => {
            let p = dir(k).join("state.json");
            let before = fs::read(&p).ok();
            fs::write(&p, b"{broken").unwrap();
            (Some(p), Some(before))
        }
    };
    let recovered = |ids: &[String]| -> std::result::Result<bool, TestCaseError> {
        if fs::read_to_string(&marker).map(|s| s.trim() == boot).unwrap_or(false) {
            for id in ids {
                match raw_status(id) {
                    Some(s) if s != "running" && s != "restarting" => {}
                    s => return Err(fail(format!("boot marker committed while container {id} is {s:?}"))),
                }
            }
            return Ok(true);
        }
        Ok(false)
    };
    restore_after_boot();
    let done = recovered(&ids)?;
    if matches!(fault, BootFault::None) && !done {
        return Err(fail("fault-free boot recovery did not commit its marker".into()));
    }
    if let (Some(p), Some(before)) = (path, original) {
        if p.is_dir() {
            fs::remove_dir_all(&p).unwrap();
        }
        match before {
            Some(b) => fs::write(&p, b).unwrap(),
            None => {
                let _ = fs::remove_file(&p);
            }
        }
        restore_after_boot();
        if !recovered(&ids)? {
            return Err(fail("boot recovery did not complete after the fault was repaired".into()));
        }
    }
    Ok(())
}

/// F-12: for any set of records left running, restarting, exited or created
/// by the previous boot and any failure reading or updating one of them, the
/// boot-recovery marker is committed only if every record's stored state is
/// no longer live; without a failure (or after it is repaired) recovery
/// completes and commits the marker.
#[test]
fn f12_prop_boot_marker_implies_recovered_records() {
    isolated_store_case("ops::bug_pbt_store::f12_prop_boot_marker_implies_recovered_records", || {
        runner(64).run(&(proptest::collection::vec(0..BOOT_STATUSES.len(), 1..5), boot_fault()), |(statuses, fault)| f12_case(&statuses, fault)).unwrap();
    });
}

/// F-12: an unreadable state does not let recovery commit its marker.
#[test]
fn f12_example_failed_recovery_is_not_committed() {
    isolated_store_case("ops::bug_pbt_store::f12_example_failed_recovery_is_not_committed", || {
        let mut c = Container { id: format!("{:064x}", 0x100), name: "b".into(), created: 1, ..Default::default() };
        c.create().unwrap();
        c.update_state(|s| s.status = "running".into()).unwrap();
        let lock = c.dir().join(".lock");
        let _ = fs::remove_file(&lock);
        fs::create_dir(&lock).unwrap();
        restore_after_boot();
        assert!(!util::root().join("boot_id").exists());
    });
}

// ---------------------------------------------------------------------------
// F-13: removal rechecks the latest running state under the lock
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy)]
enum Trans {
    Running,
    RunningDead,
    Restarting,
    RestartingOrphan,
    Exited,
    Created,
}

fn trans() -> impl Strategy<Value = Trans> {
    prop_oneof![Just(Trans::Running), Just(Trans::RunningDead), Just(Trans::Restarting), Just(Trans::RestartingOrphan), Just(Trans::Exited), Just(Trans::Created)]
}

fn f13_case(steps: &[Trans], anonymous: bool) -> std::result::Result<(), TestCaseError> {
    wipe();
    let (pid, start) = me();
    let mut c = Container { id: format!("{:064x}", 0x13), name: "r".into(), created: 1, ..Default::default() };
    let vol = "protected";
    c.spec.mounts.push(Mount { kind: "volume".into(), name: vol.into(), options: if anonymous { vec!["anonymous".into()] } else { vec![] }, ..Default::default() });
    c.create().unwrap();
    c.update_state(|s| s.status = "created".into()).unwrap();
    let keep = volumes_root().join(vol).join("_data/keep");
    fs::create_dir_all(keep.parent().unwrap()).unwrap();
    fs::write(&keep, b"data").unwrap();
    // `c` is the handle a `docker rm` resolved before the state changes.
    let mut live = false;
    for t in steps {
        let latest = Container::load(&c.id).unwrap();
        latest.update_state(|s| {
            *s = container::State::default();
            match t {
                Trans::Running => {
                    s.status = "running".into();
                    (s.pid, s.pid_start) = (pid, start);
                }
                Trans::RunningDead => s.status = "running".into(),
                Trans::Restarting => {
                    s.status = "restarting".into();
                    s.monitor_pid = pid;
                }
                Trans::RestartingOrphan => s.status = "restarting".into(),
                Trans::Exited => s.status = "exited".into(),
                Trans::Created => s.status = "created".into(),
            }
        }).unwrap();
        live = matches!(t, Trans::Running | Trans::Restarting);
    }
    let dir = c.dir();
    let before = (fs::read(dir.join("config.json")).unwrap(), fs::read(dir.join("state.json")).unwrap());
    let result = remove(&c, false, true);
    if live {
        prop_assert!(result.is_err(), "removed a live container");
        prop_assert_eq!((fs::read(dir.join("config.json")).unwrap(), fs::read(dir.join("state.json")).unwrap()), before);
        prop_assert!(keep.is_file(), "volume data of a live container was deleted");
    } else {
        prop_assert!(result.is_ok(), "{:?}", result.err().map(|e| format!("{e:#}")));
        prop_assert!(!dir.exists());
        prop_assert_eq!(keep.is_file(), !anonymous, "anonymous volume handling");
    }
    Ok(())
}

/// F-13: for any sequence of state changes made after `docker rm` resolved
/// its handle, a non-forced removal fails with every file and the volume
/// data intact exactly when the latest state is live (running with a live
/// process, or restarting with a live monitor); otherwise it removes the
/// container (and its anonymous volume).
#[test]
fn f13_prop_remove_rechecks_latest_state() {
    isolated_store_case("ops::bug_pbt_store::f13_prop_remove_rechecks_latest_state", || {
        runner(64).run(&(proptest::collection::vec(trans(), 0..4), any::<bool>()), |(steps, anonymous)| f13_case(&steps, anonymous)).unwrap();
    });
}

/// F-11: the original reproduction: a failed start through the old handle of
/// an auto-remove container must not remove its replacement.
#[test]
fn f11_example_stale_auto_remove_start() {
    isolated_store_case("ops::bug_pbt_store::f11_example_stale_auto_remove_start", || {
        f11_case(&[IOp::Create { auto_remove: true }, IOp::Remove { h: 0 }, IOp::Create { auto_remove: false }, IOp::StartStale { h: 0 }]).unwrap();
    });
}

/// F-13: the original reproduction: the handle was loaded while exited; the
/// container is running when `docker rm` executes.
#[test]
fn f13_example_became_running() {
    isolated_store_case("ops::bug_pbt_store::f13_example_became_running", || {
        f13_case(&[Trans::Running], true).unwrap();
    });
}
