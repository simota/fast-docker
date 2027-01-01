//! Fail-closed properties for past bugs where a failed store read authorized a
//! destructive decision or was reported as an empty result
//! (tests/bug_pbt/bugs/{F-25,F-26,F-27}.json; the harness is shared with the
//! image, cli, api and managed modules' `bug_pbt_g8` tests).
//!
//! Property shape: build a generated store (volumes, containers mounting them,
//! running or not, images they use), inject one generated fault (a corrupt or
//! directory-instead-of-file container config/state, a record whose ID does not
//! match its directory, a damaged index marker or bucket, the containers
//! directory replaced by a file), and run the operation. Then either it fails and
//! the store snapshot is byte-identical, or it behaves exactly as on the same
//! store without the fault (same result, same changed paths). The fault-free run
//! is itself checked against a model written from Docker's semantics (a volume
//! is in use iff some container mounts it).
//!
//! Code that reads `util::root()` runs in a child test process
//! (`isolated`, the `ops::tests::isolated_store_case` pattern): the parent test
//! only spawns the child, and the child is the only test in its process, so it
//! may point FAST_DOCKER_ROOT at a fresh store per generated case.

use super::*;
use proptest::prelude::*;
use std::collections::BTreeSet;

/// Runs `body` in a child test process (the only test there) whose
/// FAST_DOCKER_ROOT is a fresh base directory; the parent only checks the child.
pub(crate) fn isolated(test: &str, body: impl FnOnce()) {
    if std::env::var("FAST_DOCKER_G8_STORE_TEST").as_deref() == Ok(test) {
        body();
        return;
    }
    let base = std::env::temp_dir().join(format!("fast-docker-g8-store-{}", util::random_id()));
    fs::create_dir_all(&base).unwrap();
    let result = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", test, "--nocapture", "--test-threads=1", "--include-ignored"])
        .env("FAST_DOCKER_G8_STORE_TEST", test)
        .env("FAST_DOCKER_ROOT", &base)
        .env("DOCKER_CONFIG", &base)
        .output()
        .unwrap();
    let _ = fs::remove_dir_all(&base);
    assert!(result.status.success(), "child case failed: {}\n{}", String::from_utf8_lossy(&result.stdout), String::from_utf8_lossy(&result.stderr));
    assert!(String::from_utf8_lossy(&result.stdout).contains("1 passed"), "the child ran no test: {}", String::from_utf8_lossy(&result.stdout));
}

/// In the child: points FAST_DOCKER_ROOT at a new empty store below the base.
pub(crate) fn fresh_root(base: &Path, tag: &str) -> PathBuf {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let r = base.join(format!("{}-{}", tag, NEXT.fetch_add(1, Ordering::Relaxed)));
    let _ = fs::remove_dir_all(&r);
    fs::create_dir_all(&r).unwrap();
    std::env::set_var("FAST_DOCKER_ROOT", &r);
    r
}

pub(crate) fn proptest_config(cases: u32) -> ProptestConfig {
    ProptestConfig { cases, failure_persistence: None, ..ProptestConfig::default() }
}

#[derive(Debug, Clone)]
pub(crate) struct CtrSpec {
    /// Indices of the volumes it mounts.
    pub mounts: Vec<usize>,
    /// Index of the image it uses.
    pub image: usize,
    pub running: bool,
    pub paused: bool,
    /// Index of the network it has an endpoint on (running containers).
    pub network: usize,
}

#[derive(Debug, Clone)]
pub(crate) struct StoreSpec {
    /// Per volume: anonymous?
    pub volumes: Vec<bool>,
    pub containers: Vec<CtrSpec>,
    /// Whether the container indexes were built before the fault.
    pub warm: bool,
}

pub(crate) const IMAGES: usize = 4;
pub(crate) const NETWORKS: usize = 2;

pub(crate) fn vol_name(i: usize) -> String {
    format!("vol{}", i)
}
pub(crate) fn ctr_id(i: usize) -> String {
    format!("{:064x}", i + 1)
}
pub(crate) fn image_id(i: usize) -> String {
    format!("sha256:{:064x}", 0xa000 + i)
}
pub(crate) fn net_name(i: usize) -> String {
    format!("net{}", i)
}

pub(crate) fn store_spec() -> impl Strategy<Value = StoreSpec> {
    (1usize..5, any::<bool>()).prop_flat_map(|(nv, warm)| {
        let ctr = (proptest::sample::subsequence((0..nv).collect::<Vec<_>>(), 0..=nv.min(2)), 0..IMAGES, any::<bool>(), any::<bool>(), 0..NETWORKS)
            .prop_map(|(mounts, image, running, paused, network)| CtrSpec { mounts, image, running, paused: running && paused, network });
        (proptest::collection::vec(any::<bool>(), nv), proptest::collection::vec(ctr, 0..5))
            .prop_map(move |(volumes, containers)| StoreSpec { volumes, containers, warm })
    })
}

impl StoreSpec {
    /// Model: the volumes some container (running or not) mounts.
    pub fn used_volumes(&self) -> BTreeSet<String> {
        self.containers.iter().flat_map(|c| c.mounts.iter().map(|v| vol_name(*v))).collect()
    }
}

#[derive(Debug, Clone, Copy)]
pub(crate) enum Damage {
    Corrupt,
    Directory,
}

#[derive(Debug, Clone)]
pub(crate) enum Fault {
    Config(usize, Damage),
    State(usize, Damage),
    IdMismatch(usize),
    AttrMarker,
    VolumeBucket(usize),
    LiveMarker,
    LiveIndex,
    ContainersRoot,
    Repositories(Damage),
    /// No store fault (a test injects its own).
    Nothing,
}

pub(crate) fn fault() -> impl Strategy<Value = Fault> {
    let damage = prop_oneof![Just(Damage::Corrupt), Just(Damage::Directory)];
    prop_oneof![
        3 => (0usize..8, damage.clone()).prop_map(|(i, d)| Fault::Config(i, d)),
        3 => (0usize..8, damage).prop_map(|(i, d)| Fault::State(i, d)),
        1 => (0usize..8).prop_map(Fault::IdMismatch),
        1 => Just(Fault::AttrMarker),
        1 => (0usize..8).prop_map(Fault::VolumeBucket),
        1 => Just(Fault::LiveMarker),
        1 => Just(Fault::LiveIndex),
        1 => Just(Fault::ContainersRoot),
    ]
}

fn damage(path: &Path, d: Damage) {
    match d {
        Damage::Corrupt => fs::write(path, b"{\"broken").unwrap(),
        Damage::Directory => {
            let _ = fs::remove_file(path);
            let _ = fs::remove_dir_all(path);
            fs::create_dir_all(path.join("x")).unwrap();
        }
    }
}

/// Writes the store of `spec` below the current FAST_DOCKER_ROOT; returns the
/// containers' handles (as created).
pub(crate) fn build_store(spec: &StoreSpec) -> Vec<Container> {
    let root = util::root();
    for (i, anon) in spec.volumes.iter().enumerate() {
        let dir = volumes_root().join(vol_name(i));
        fs::create_dir_all(dir.join("_data")).unwrap();
        fs::write(dir.join("_data/payload"), format!("data of volume {}", i)).unwrap();
        let meta = VolumeMeta { name: vol_name(i), driver: "local".into(), created: 1000 + i as i128, labels: BTreeMap::new(), anonymous: *anon, opts: BTreeMap::new() };
        util::write_json(&dir.join("meta.json"), &meta).unwrap();
    }
    fs::create_dir_all(root.join("image")).unwrap();
    fs::write(root.join("image/.lock"), b"").unwrap();
    let pid = unsafe { libc::getpid() };
    let pid_start = util::process_start_time(pid).unwrap();
    let mut out = Vec::new();
    for (i, cs) in spec.containers.iter().enumerate() {
        let mut c = Container { id: ctr_id(i), name: format!("c{}", i), created: 100 + i as i128, ..Default::default() };
        c.spec.image = format!("img{}:latest", cs.image);
        c.spec.image_id = image_id(cs.image);
        c.spec.network = net_name(cs.network);
        for v in &cs.mounts {
            c.spec.mounts.push(Mount { kind: "volume".into(), name: vol_name(*v), destination: format!("/data{}", v), ..Default::default() });
        }
        c.create().unwrap();
        let (running, paused, network) = (cs.running, cs.paused, net_name(cs.network));
        c.update_state(|s| {
            if running {
                s.status = "running".into();
                s.pid = pid;
                s.pid_start = pid_start;
                s.paused = paused;
                s.endpoints = vec![crate::container::EndpointState { network: network.clone(), ip: format!("10.0.0.{}", i + 2), prefix_len: 24, ..Default::default() }];
            } else {
                s.status = "exited".into();
            }
        })
        .unwrap();
        out.push(c);
    }
    if spec.warm {
        let croot = container::containers_root();
        container::index::ensure(&croot).unwrap();
        container::index::ensure_attrs(&croot).unwrap();
        container::index::ensure_live(&croot).unwrap();
    }
    out
}

/// Injects `f` into the current store (container indices wrap around).
pub(crate) fn inject(spec: &StoreSpec, f: &Fault) {
    let croot = container::containers_root();
    let n = spec.containers.len();
    let ctr = |i: usize| croot.join(ctr_id(i % n.max(1)));
    let replace_with_dir = |p: PathBuf| {
        let _ = fs::remove_file(&p);
        fs::create_dir_all(p.join("x")).unwrap();
    };
    match f {
        _ if n == 0 && matches!(f, Fault::Config(..) | Fault::State(..) | Fault::IdMismatch(_)) => {
            let _ = fs::remove_dir_all(&croot);
            fs::write(&croot, b"not a directory").unwrap();
        }
        Fault::Config(i, d) => damage(&ctr(*i).join("config.json"), *d),
        Fault::State(i, d) => damage(&ctr(*i).join("state.json"), *d),
        Fault::IdMismatch(i) => {
            let p = ctr(*i).join("config.json");
            let mut v: serde_json::Value = serde_json::from_slice(&fs::read(&p).unwrap()).unwrap();
            v["id"] = serde_json::json!(format!("{:064x}", 999));
            fs::write(&p, serde_json::to_vec(&v).unwrap()).unwrap();
        }
        Fault::AttrMarker => replace_with_dir(container::index::dir(&croot).join("a1")),
        Fault::VolumeBucket(v) => {
            let p = container::index::attr_dir(&croot, container::index::VOLUME, &vol_name(v % spec.volumes.len()), "");
            let _ = fs::remove_dir_all(&p);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(&p, b"not a bucket").unwrap();
        }
        Fault::LiveMarker => replace_with_dir(container::index::dir(&croot).join("r1")),
        Fault::LiveIndex => {
            let p = container::index::live_dir(&croot);
            let _ = fs::remove_dir_all(&p);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(&p, b"not an index").unwrap();
        }
        Fault::ContainersRoot => {
            let _ = fs::remove_dir_all(&croot);
            fs::write(&croot, b"not a directory").unwrap();
        }
        Fault::Repositories(d) => damage(&util::root().join("image/repositories.json"), *d),
        Fault::Nothing => {}
    }
}

pub(crate) type Snapshot = BTreeMap<PathBuf, Option<Vec<u8>>>;

/// Every path below `root` (None for directories) except the event log.
pub(crate) fn snapshot(root: &Path) -> Snapshot {
    fn walk(root: &Path, dir: &Path, out: &mut Snapshot) {
        let Ok(rd) = fs::read_dir(dir) else { return };
        for e in rd.flatten() {
            let p = e.path();
            let rel = p.strip_prefix(root).unwrap().to_path_buf();
            if rel.to_string_lossy().starts_with("events.log") {
                continue;
            }
            if e.file_type().unwrap().is_dir() {
                out.insert(rel, None);
                walk(root, &p, out);
            } else {
                out.insert(rel, Some(fs::read(&p).unwrap_or_default()));
            }
        }
    }
    let mut out = Snapshot::new();
    walk(root, root, &mut out);
    out
}

/// Which paths an operation removed, added or modified (with the new
/// content, except for container configs, which hold a random incarnation).
pub(crate) fn delta(before: &Snapshot, after: &Snapshot) -> BTreeMap<PathBuf, String> {
    let shown = |k: &Path, v: &Option<Vec<u8>>| {
        if (k.starts_with("containers") && k.ends_with("config.json")) || k == Path::new("containers/.gen") {
            String::new()
        } else {
            format!("{:?}", v.as_ref().map(|b| String::from_utf8_lossy(b).to_string()))
        }
    };
    let mut out = BTreeMap::new();
    for (k, v) in before {
        match after.get(k) {
            None => {
                out.insert(k.clone(), "removed".to_string());
            }
            Some(a) if a != v => {
                out.insert(k.clone(), format!("modified {}", shown(k, a)));
            }
            _ => {}
        }
    }
    // Reads build the container indexes lazily (markers, entries) and take
    // lock files: adding those derived files is not a change of the store's
    // data; removing or modifying them still is.
    let derived = |k: &Path| k == Path::new("containers") || k.starts_with("containers/.idx") || k.starts_with("containers/.locks");
    for (k, v) in after.iter().filter(|(k, _)| !before.contains_key(*k) && !derived(k)) {
        out.insert(k.clone(), format!("added {}", shown(k, v)));
    }
    out
}

/// The outcome of an operation on the store without the fault.
pub(crate) struct Clean<T> {
    pub result: std::result::Result<T, String>,
    pub delta: BTreeMap<PathBuf, String>,
}

/// Runs `op` on `spec` with fault `f` injected and on `spec` without it, and
/// checks the fail-closed property; returns the fault-free outcome for the
/// caller's model check. `setup` runs on both stores after `build` (before
/// the fault), `op` gets the container handles.
pub(crate) fn fail_closed<T: PartialEq + std::fmt::Debug>(
    base: &Path,
    spec: &StoreSpec,
    f: &Fault,
    setup: &dyn Fn(&StoreSpec),
    op: &dyn Fn(&[Container]) -> Result<T>,
) -> std::result::Result<Clean<T>, TestCaseError> {
    fail_closed_as(base, spec, f, setup, op, true)
}

/// [`fail_closed`]; with `atomic` false, an operation over many objects
/// (prune) may fail after part of its work, as long as everything it changed
/// is also changed the same way by the fault-free run (a read failure never
/// authorizes removing what the fault-free store keeps).
pub(crate) fn fail_closed_as<T: PartialEq + std::fmt::Debug>(
    base: &Path,
    spec: &StoreSpec,
    f: &Fault,
    setup: &dyn Fn(&StoreSpec),
    op: &dyn Fn(&[Container]) -> Result<T>,
    atomic: bool,
) -> std::result::Result<Clean<T>, TestCaseError> {
    let a = fresh_root(base, "faulted");
    let handles = build_store(spec);
    setup(spec);
    inject(spec, f);
    let a0 = snapshot(&a);
    let ra = op(&handles).map_err(|e| format!("{:#}", e));
    let a1 = snapshot(&a);

    let b = fresh_root(base, "clean");
    let handles = build_store(spec);
    setup(spec);
    let b0 = snapshot(&b);
    let rb = op(&handles).map_err(|e| format!("{:#}", e));
    let b1 = snapshot(&b);
    let (da, db) = (delta(&a0, &a1), delta(&b0, &b1));
    let _ = fs::remove_dir_all(&a);
    let _ = fs::remove_dir_all(&b);
    match &ra {
        Err(e) if atomic => prop_assert!(da.is_empty(), "failed ({}) but changed the store: {:?}", e, da),
        Err(e) => {
            for (k, v) in &da {
                prop_assert_eq!(db.get(k), Some(v), "failed ({}) after changing {:?}, which the fault-free store keeps", e, k);
            }
        }
        Ok(v) => {
            prop_assert_eq!(rb.as_ref().ok(), Some(v), "succeeded under {:?} where the fault-free store gives {:?}", f, rb);
            prop_assert_eq!(&da, &db, "changed other paths than the fault-free store under {:?}", f);
        }
    }
    Ok(Clean { result: rb, delta: db })
}

// ------------------------------------------------------------ F-25 F-26 F-27

#[derive(Debug, Clone)]
enum VolOp {
    Remove(usize),
    Prune(bool),
}

fn vol_op() -> impl Strategy<Value = VolOp> {
    prop_oneof![(0usize..8).prop_map(VolOp::Remove), any::<bool>().prop_map(VolOp::Prune)]
}

fn f25_case(spec: StoreSpec, f: Fault, op: VolOp, atomic_prune: bool) -> std::result::Result<(), TestCaseError> {
    let base = PathBuf::from(std::env::var_os("FAST_DOCKER_G8_BASE").unwrap());
    let used = spec.used_volumes();
    match op {
        VolOp::Remove(v) => {
            let name = vol_name(v % spec.volumes.len());
            let clean = fail_closed(&base, &spec, &f, &|_| {}, &|_| remove_volume(&name, false))?;
            prop_assert_eq!(clean.result.is_ok(), !used.contains(&name), "fault-free remove of {} (used: {:?})", name, used);
            prop_assert_eq!(clean.delta.contains_key(&PathBuf::from("volumes").join(&name)), clean.result.is_ok());
        }
        VolOp::Prune(all) => {
            let clean = fail_closed_as(&base, &spec, &f, &|_| {}, &|_| prune_volumes(all, &crate::filters::PruneFilter::default()).map(|(names, _)| names), atomic_prune)?;
            let want: Vec<String> = spec.volumes.iter().enumerate().filter(|(i, anon)| (all || **anon) && !used.contains(&vol_name(*i))).map(|(i, _)| vol_name(i)).collect();
            prop_assert_eq!(clean.result, Ok(want));
        }
    }
    Ok(())
}

/// Runs a proptest body in the isolated child; FAST_DOCKER_G8_BASE keeps the base.
pub(crate) fn in_child(test: &str, body: impl FnOnce()) {
    isolated(test, || {
        std::env::set_var("FAST_DOCKER_G8_BASE", util::root());
        body()
    });
}

/// F-25: under any store fault, `volume rm` (without force) fails with the
/// store unchanged or behaves as without the fault, and `volume prune` never
/// removes a volume the fault-free store keeps (that it is all-or-nothing is
/// the property below); the fault-free runs follow the model (a
/// volume is in use iff a container mounts it).
#[test]
fn f25_prop_volume_removal_and_prune_fail_closed() {
    in_child("ops::bug_pbt_g8::f25_prop_volume_removal_and_prune_fail_closed", || {
        proptest!(proptest_config(96), |(spec in store_spec(), f in fault(), op in vol_op())| {
            f25_case(spec, f, op, false)?;
        });
    });
}

/// F-25 with prune all-or-nothing (63dd5bc: "prune_volumes computes `used`
/// once and fails before any deletion").
#[test]
fn f25_prop_volume_prune_is_all_or_nothing() {
    in_child("ops::bug_pbt_g8::f25_prop_volume_prune_is_all_or_nothing", || {
        proptest!(proptest_config(96), |(spec in store_spec(), f in fault(), all in any::<bool>())| {
            f25_case(spec, f, VolOp::Prune(all), true)?;
        });
    });
}

/// G-13: the same with the fault where the loss needs it: the in-use index
/// bucket of any one of several unused volumes, which only the check of that
/// volume reads.
#[test]
fn g13_prop_damaged_bucket_of_one_candidate_keeps_the_others() {
    in_child("ops::bug_pbt_g8::g13_prop_damaged_bucket_of_one_candidate_keeps_the_others", || {
        proptest!(proptest_config(48), |(spec in store_spec().prop_filter("two volumes", |s| s.volumes.len() > 1), bucket in 0usize..8)| {
            f25_case(spec, Fault::VolumeBucket(bucket), VolOp::Prune(true), true)?;
        });
    });
}

/// F-25: the reproduction: a volume used by a container whose state cannot
/// be read is neither removed nor pruned.
#[test]
fn f25_example_unreadable_user_keeps_its_volume() {
    in_child("ops::bug_pbt_g8::f25_example_unreadable_user_keeps_its_volume", || {
        let spec = StoreSpec { volumes: vec![true], containers: vec![CtrSpec { mounts: vec![0], image: 0, running: false, paused: false, network: 0 }], warm: true };
        let base = util::root();
        fresh_root(&base, "ex");
        build_store(&spec);
        inject(&spec, &Fault::State(0, Damage::Corrupt));
        assert!(remove_volume("vol0", false).is_err());
        assert!(prune_volumes(true, &crate::filters::PruneFilter::default()).is_err());
        assert!(volumes_root().join("vol0/_data/payload").exists());
    });
}

fn volume_filter(dangling: Option<bool>) -> crate::filters::VolumeFilter {
    let mut f = crate::filters::Filters::default();
    if let Some(d) = dangling {
        f.add("dangling", if d { "true" } else { "false" });
    }
    crate::filters::VolumeFilter::compile(f).unwrap()
}

#[test]
fn f26_prop_volume_queries_fail_closed() {
    in_child("ops::bug_pbt_g8::f26_prop_volume_queries_fail_closed", || {
        proptest!(proptest_config(96), |(spec in store_spec(), f in fault(), dangling in proptest::option::of(any::<bool>()))| {
            let base = PathBuf::from(std::env::var_os("FAST_DOCKER_G8_BASE").unwrap());
            let used = spec.used_volumes();
            // `volume ls --filter dangling=..` (CLI and API).
            let clean = fail_closed(&base, &spec, &f, &|_| {}, &|_| Ok(filtered_volumes(&volume_filter(dangling))?.into_iter().map(|v| v.name).collect::<Vec<_>>()))?;
            let want: Vec<String> = (0..spec.volumes.len()).map(vol_name).filter(|n| dangling.is_none_or(|d| d != used.contains(n))).collect();
            prop_assert_eq!(clean.result, Ok(want));
            // `system df`: RefCount of each volume.
            let clean = fail_closed(&base, &spec, &f, &|_| {}, &|_| {
                let df = crate::api::system_df(&["volume"])?;
                Ok(df["Volumes"].as_array().unwrap().iter().map(|v| (v["Name"].as_str().unwrap().to_string(), v["UsageData"]["RefCount"].as_i64().unwrap())).collect::<Vec<_>>())
            })?;
            let want: Vec<(String, i64)> = (0..spec.volumes.len()).map(vol_name).map(|n| { let r = used.contains(&n) as i64; (n, r) }).collect();
            prop_assert_eq!(clean.result, Ok(want));
        });
    });
}

/// F-26: the reproduction: `volume ls -f dangling=true` must not list a
/// volume whose user cannot be read.
#[test]
fn f26_example_dangling_listing_with_unreadable_user() {
    in_child("ops::bug_pbt_g8::f26_example_dangling_listing_with_unreadable_user", || {
        let spec = StoreSpec { volumes: vec![false], containers: vec![CtrSpec { mounts: vec![0], image: 0, running: false, paused: false, network: 0 }], warm: true };
        fresh_root(&util::root(), "ex");
        build_store(&spec);
        inject(&spec, &Fault::Config(0, Damage::Directory));
        assert!(filtered_volumes(&volume_filter(Some(true))).is_err());
        assert!(crate::api::system_df(&["volume"]).is_err());
    });
}

#[test]
fn f27_prop_local_volume_unmount_fails_closed() {
    in_child("ops::bug_pbt_g8::f27_prop_local_volume_unmount_fails_closed", || {
        proptest!(proptest_config(128), |(spec in store_spec(), f in fault())| {
            let base = PathBuf::from(std::env::var_os("FAST_DOCKER_G8_BASE").unwrap());
            // For every container and volume it mounts: may its exit unmount it?
            let decide = |hs: &[Container]| -> Result<Vec<bool>> {
                Ok(hs.iter().flat_map(|c| c.spec.mounts.iter().map(move |m| may_unmount_local(container::list_live(), c, &m.name))).collect())
            };
            let a = fresh_root(&base, "faulted");
            let ha = build_store(&spec);
            inject(&spec, &f);
            let a0 = snapshot(&a);
            let got = decide(&ha).unwrap();
            prop_assert_eq!(delta(&a0, &snapshot(&a)), BTreeMap::new());
            fresh_root(&base, "clean");
            let hb = build_store(&spec);
            let clean = decide(&hb).unwrap();
            // Model: no other running container mounts the volume.
            let model: Vec<bool> = spec.containers.iter().enumerate().flat_map(|(i, c)| c.mounts.iter().map(move |v| (i, *v))).map(|(i, v)| {
                !spec.containers.iter().enumerate().any(|(j, o)| j != i && o.running && o.mounts.contains(&v))
            }).collect();
            prop_assert_eq!(&clean, &model);
            for (k, (g, c)) in got.iter().zip(&clean).enumerate() {
                prop_assert!(!*g || *c, "decision {} unmounts under {:?} although the fault-free store keeps it mounted", k, f);
            }
        });
    });
}

/// F-27: the reproduction: another running user whose state cannot be read
/// keeps the volume mounted.
#[test]
fn f27_example_unreadable_running_user_keeps_mount() {
    in_child("ops::bug_pbt_g8::f27_example_unreadable_running_user_keeps_mount", || {
        let user = CtrSpec { mounts: vec![0], image: 0, running: true, paused: false, network: 0 };
        let spec = StoreSpec { volumes: vec![false], containers: vec![user.clone(), user], warm: true };
        fresh_root(&util::root(), "ex");
        let hs = build_store(&spec);
        inject(&spec, &Fault::State(1, Damage::Corrupt));
        assert!(!may_unmount_local(container::list_live(), &hs[0], "vol0"));
    });
}

// ------------------------------------------------------------ image fixture

/// Tags `img{k}:latest` and their platform variants (indices of images).
#[derive(Debug, Clone)]
pub(crate) struct ReposSpec {
    pub tags: Vec<Option<usize>>,
    pub variants: Vec<Vec<usize>>,
}

pub(crate) fn tag_key(k: usize) -> String {
    format!("img{}:latest", k)
}

pub(crate) fn repos_spec() -> impl Strategy<Value = ReposSpec> {
    (proptest::collection::vec(proptest::option::of(0..IMAGES), 1..4), proptest::collection::vec(proptest::collection::vec(0..IMAGES, 0..3), 4))
        .prop_map(|(tags, variants)| ReposSpec { variants: variants.into_iter().take(tags.len()).collect(), tags })
}

impl ReposSpec {
    pub fn json(&self) -> serde_json::Value {
        let mut tags = serde_json::Map::new();
        let mut variants = serde_json::Map::new();
        for (k, t) in self.tags.iter().enumerate() {
            let Some(t) = t else { continue };
            tags.insert(tag_key(k), serde_json::json!(image_id(*t)));
            if !self.variants[k].is_empty() {
                let mut m = serde_json::Map::new();
                m.insert("linux/amd64".into(), serde_json::json!(image_id(*t)));
                for (n, v) in self.variants[k].iter().enumerate() {
                    m.insert(format!("linux/arm{}", n), serde_json::json!(image_id(*v)));
                }
                variants.insert(tag_key(k), serde_json::Value::Object(m));
            }
        }
        serde_json::json!({"tags": tags, "variants": variants})
    }
}

fn hex_of(id: &str) -> &str {
    id.trim_start_matches("sha256:")
}

pub(crate) fn layer_id(i: usize) -> String {
    format!("sha256:{:064x}", 0xb000 + i)
}

/// Writes every image (config blob, meta, a manifest blob that points at the
/// config, an unpacked layer) and repositories.json below the current root.
pub(crate) fn image_setup(r: &ReposSpec) {
    let img = util::root().join("image");
    for d in ["meta", "blobs/sha256", "layers"] {
        fs::create_dir_all(img.join(d)).unwrap();
    }
    for i in 0..IMAGES {
        let id = image_id(i);
        let config = serde_json::json!({"architecture": "amd64", "os": "linux", "created": "2024-01-01T00:00:00Z", "config": {}, "rootfs": {"type": "layers", "diff_ids": [layer_id(i)]}});
        fs::write(img.join("blobs/sha256").join(hex_of(&id)), serde_json::to_vec(&config).unwrap()).unwrap();
        let manifest = serde_json::json!({"schemaVersion": 2, "mediaType": crate::registry::MT_OCI_MANIFEST, "config": {"digest": id}, "layers": [{"digest": layer_id(i)}]});
        let mbytes = serde_json::to_vec(&manifest).unwrap();
        let mdigest = format!("sha256:{:064x}", 0xc000 + i);
        fs::write(img.join("blobs/sha256").join(hex_of(&mdigest)), &mbytes).unwrap();
        fs::write(img.join("blobs/sha256").join(hex_of(&layer_id(i))), format!("layer {}", i)).unwrap();
        fs::create_dir_all(img.join("layers").join(hex_of(&layer_id(i)))).unwrap();
        fs::write(img.join("layers").join(hex_of(&layer_id(i))).join("file"), format!("layer {}", i)).unwrap();
        let desc = serde_json::json!({"mediaType": crate::registry::MT_OCI_MANIFEST, "digest": mdigest, "size": mbytes.len()});
        let meta = image::ImageMeta { id: id.clone(), descriptor: Some(desc.clone()), manifest_descriptor: Some(desc), ..Default::default() };
        util::write_json(&img.join("meta").join(hex_of(&id)), &meta).unwrap();
    }
    fs::write(img.join("repositories.json"), serde_json::to_vec(&r.json()).unwrap()).unwrap();
}

/// Store faults for image operations: the container faults plus a corrupt
/// or directory repositories.json.
pub(crate) fn image_fault() -> impl Strategy<Value = Fault> {
    prop_oneof![
        3 => fault(),
        1 => prop_oneof![Just(Damage::Corrupt), Just(Damage::Directory)].prop_map(Fault::Repositories),
    ]
}
