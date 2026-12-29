//! Property tests for past bugs in Engine API response shapes, `system df`,
//! container sizes, stats, changes and build-cache prune (tests/bug_pbt/bugs/*.json).
//!
//! Store-backed properties run in a child test process (`store_prop`) whose
//! FAST_DOCKER_ROOT is a fresh temp dir per generated case, and drive the real
//! routes through `connect_in_process`. Expected values come from a model of
//! the generated world (layer sizes, image layer sets, container trees) and
//! from tables of Docker's Engine API shapes; disk usage comes from `du`.

use super::*;
use crate::container::Spec;
use crate::network::Network;
use crate::image::{History, ImageConfig, RootFs};
use proptest::prelude::*;
use proptest::test_runner::{Config, TestCaseError, TestRunner};
use std::collections::{BTreeMap, BTreeSet};
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};

// ---------------------------------------------------------------------------
// Harness

const CHILD_ENV: &str = "FAST_DOCKER_BUG_PBT_G3_CASE";
const BASE_ENV: &str = "FAST_DOCKER_BUG_PBT_G3_BASE";

fn in_child(test: &str) -> bool {
    std::env::var(CHILD_ENV).as_deref() == Ok(test)
}

fn spawn_child(test: &str) {
    let base = std::env::temp_dir().join(format!("fast-docker-bug-pbt-g3-{}", util::random_id()));
    std::fs::create_dir_all(&base).unwrap();
    let out = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", test, "--nocapture", "--test-threads=1"])
        .env(CHILD_ENV, test)
        .env(BASE_ENV, &base)
        .env("FAST_DOCKER_ROOT", base.join("unused"))
        .output()
        .unwrap();
    let _ = std::fs::remove_dir_all(&base);
    let text = format!("{}\n{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    assert!(out.status.success() && text.contains("1 passed"), "child case failed:\n{}", text);
}

fn fresh_root(tag: &str) -> PathBuf {
    let root = PathBuf::from(std::env::var(BASE_ENV).unwrap()).join(format!("{}-{}", tag, util::random_id()));
    std::fs::create_dir_all(&root).unwrap();
    // Only this child process (one test, one thread) uses the variable.
    std::env::set_var("FAST_DOCKER_ROOT", &root);
    image::init_dirs().unwrap();
    root
}

/// Runs a proptest property in a child process; each case gets an empty store.
fn store_prop<S: Strategy>(test: &str, cases: u32, strategy: S, body: impl Fn(S::Value) -> Result<(), TestCaseError>) {
    if !in_child(test) {
        return spawn_child(test);
    }
    let mut runner = TestRunner::new(Config { cases, failure_persistence: None, ..Config::default() });
    let r = runner.run(&strategy, |v| {
        let root = fresh_root("case");
        let out = body(v);
        let _ = std::fs::remove_dir_all(&root);
        out
    });
    if let Err(e) = r {
        panic!("{}", e);
    }
}

/// One fixed case in a child process with an empty store.
fn store_case(test: &str, body: impl FnOnce()) {
    if !in_child(test) {
        return spawn_child(test);
    }
    fresh_root("example");
    body();
}

/// A request through the real connection handler; returns status and body.
fn http(method: &str, path: &str, body: Option<&Value>) -> (u16, String) {
    let mut s = connect_in_process().unwrap();
    let b = body.map(|b| b.to_string()).unwrap_or_default();
    write!(s, "{} {} HTTP/1.1\r\nHost: docker\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}", method, path, b.len(), b).unwrap();
    let mut r = BufReader::new(s);
    let mut line = String::new();
    r.read_line(&mut line).unwrap();
    let code: u16 = line.split_whitespace().nth(1).unwrap().parse().unwrap();
    let (mut len, mut chunked) = (0usize, false);
    loop {
        let mut h = String::new();
        r.read_line(&mut h).unwrap();
        let h = h.trim_end();
        if h.is_empty() {
            break;
        }
        let (k, v) = h.split_once(':').unwrap();
        match k.to_ascii_lowercase().as_str() {
            "content-length" => len = v.trim().parse().unwrap(),
            "transfer-encoding" => chunked = v.trim() == "chunked",
            _ => {}
        }
    }
    let mut out = Vec::new();
    if chunked {
        loop {
            let mut sz = String::new();
            r.read_line(&mut sz).unwrap();
            let n = usize::from_str_radix(sz.trim(), 16).unwrap();
            if n == 0 {
                break;
            }
            let mut buf = vec![0; n + 2];
            r.read_exact(&mut buf).unwrap();
            out.extend_from_slice(&buf[..n]);
        }
    } else {
        out.resize(len, 0);
        r.read_exact(&mut out).unwrap();
    }
    (code, String::from_utf8(out).unwrap())
}

fn get(path: &str) -> Value {
    let (code, body) = http("GET", path, None);
    assert_eq!(code, 200, "GET {}: {}", path, body);
    serde_json::from_str(&body).unwrap()
}

/// A layer of `size` bytes as the store records it (`<layers>/<id>.size`).
fn put_layer(size: u64) -> String {
    let hex = util::random_id();
    let dir = image::layer_dir(&hex);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.with_extension("size"), size.to_string()).unwrap();
    format!("sha256:{}", hex)
}

fn put_image(tag: &str, diff_ids: &[String], f: impl FnOnce(&mut ImageConfig)) -> String {
    let mut cfg = ImageConfig { created: Some("2024-01-02T03:04:05Z".into()), architecture: "amd64".into(), os: "linux".into(), ..Default::default() };
    cfg.config.cmd = Some(vec!["sh".into()]);
    cfg.config.labels = Some(BTreeMap::from([("tag".to_string(), tag.to_string())]));
    cfg.rootfs = RootFs { kind: "layers".into(), diff_ids: diff_ids.to_vec() };
    f(&mut cfg);
    let id = image::register(&serde_json::to_vec(&cfg).unwrap(), None, None).unwrap();
    image::tag(&id, tag).unwrap();
    id
}

fn put_container(i: usize, image: Option<(&str, &str)>, status: &str, f: impl FnOnce(&mut Spec)) -> Container {
    let mut c = Container { id: format!("{:064x}", i + 1), name: format!("c{}", i), created: 1_700_000_000_000_000_000 + i as i128, ..Default::default() };
    if let Some((name, id)) = image {
        c.spec.image = name.into();
        c.spec.image_id = id.into();
    }
    c.spec.network = "none".into();
    c.spec.cmd = vec!["sh".into()];
    f(&mut c.spec);
    c.create().unwrap();
    let st = c.update_state(|s| s.status = status.into()).unwrap();
    c.state = st;
    std::fs::create_dir_all(c.upper()).unwrap();
    c
}

/// Disk usage of a tree as coreutils `du -s -B1` counts it: allocated
/// blocks, each inode once, the root directory included. Computed in process:
/// the in-process API server runs a `waitpid(-1)` reaper thread
/// (`api::server_state`) that can reap a spawned `du` before
/// `Command::output` waits for it (ECHILD).
fn du(p: &Path) -> u64 {
    use std::os::unix::fs::MetadataExt;
    fn walk(p: &Path, seen: &mut BTreeSet<(u64, u64)>, total: &mut u64) {
        let m = std::fs::symlink_metadata(p).unwrap();
        if seen.insert((m.dev(), m.ino())) {
            *total += m.blocks() * 512;
        }
        if m.is_dir() {
            for e in std::fs::read_dir(p).unwrap() {
                walk(&e.unwrap().path(), seen, total);
            }
        }
    }
    let mut total = 0;
    walk(p, &mut BTreeSet::new(), &mut total);
    total
}

/// Expected SizeRw of a writable layer holding no init files yet: its `du`,
/// less an empty top-level `etc` (the directory the init layer provides; in
/// fast-docker it holds only init files, which do not count).
fn rw_usage(upper: &Path) -> u64 {
    use std::os::unix::fs::MetadataExt;
    let etc = upper.join("etc");
    let empty_etc = std::fs::symlink_metadata(&etc).is_ok_and(|m| m.is_dir()) && std::fs::read_dir(&etc).unwrap().next().is_none();
    du(upper) - if empty_etc { std::fs::symlink_metadata(&etc).unwrap().blocks() * 512 } else { 0 }
}

fn keys(v: &Value) -> BTreeSet<String> {
    v.as_object().map(|o| o.keys().cloned().collect()).unwrap_or_default()
}

fn api_minor() -> impl Strategy<Value = u32> {
    prop_oneof![Just(40u32), Just(43), Just(44), Just(47), Just(48), Just(49), Just(50), Just(51), Just(52), Just(53), Just(57), 40u32..=57]
}

// ---------------------------------------------------------------------------
// File trees for writable layers

const NAMES: [&str; 7] = ["a", "b", "a-b", "a.b", "é", "Z", "etc"];
/// Files fast-docker's init layer writes into the upper dir (never part of SizeRw or changes).
const INIT_FILES: [&str; 5] = ["etc/hosts", "etc/hostname", "etc/resolv.conf", ".dockerenv", "sbin/docker-init"];

#[derive(Debug, Clone)]
enum Op {
    File(String, usize, bool),
    Link(usize, String),
    Sym(String),
    Dir(String),
}

fn rel_path() -> impl Strategy<Value = String> {
    proptest::collection::vec(proptest::sample::select(NAMES.to_vec()), 1..4).prop_map(|v| v.join("/"))
}

fn op() -> impl Strategy<Value = Op> {
    prop_oneof![
        3 => (rel_path(), prop_oneof![Just(0usize), 1usize..9000, 40_000usize..200_000], any::<bool>()).prop_map(|(p, n, s)| Op::File(p, n, s)),
        2 => (0usize..8, rel_path()).prop_map(|(i, p)| Op::Link(i, p)),
        1 => rel_path().prop_map(Op::Sym),
        1 => rel_path().prop_map(Op::Dir),
    ]
}

fn tree() -> impl Strategy<Value = Vec<Op>> {
    proptest::collection::vec(op(), 0..8)
}

/// Applies the ops (conflicting ones are skipped); returns the files made.
fn apply(root: &Path, ops: &[Op]) -> Vec<PathBuf> {
    use std::io::{Seek, SeekFrom};
    let mut files = Vec::new();
    for o in ops {
        match o {
            Op::File(p, n, sparse) => {
                let p = root.join(p);
                let _ = std::fs::create_dir_all(p.parent().unwrap());
                if p.exists() {
                    continue;
                }
                if let Ok(mut f) = std::fs::File::create(&p) {
                    if *sparse {
                        // One byte at the start, the rest a hole.
                        let _ = f.write_all(b"x");
                        let _ = f.seek(SeekFrom::Start(*n as u64 * 8));
                        let _ = f.set_len(*n as u64 * 8 + 1);
                    } else {
                        let _ = f.write_all(&vec![7u8; *n]);
                    }
                    files.push(p);
                }
            }
            Op::Link(i, p) => {
                if files.is_empty() {
                    continue;
                }
                let src = files[i % files.len()].clone();
                let p = root.join(p);
                let _ = std::fs::create_dir_all(p.parent().unwrap());
                let _ = std::fs::hard_link(&src, &p);
            }
            Op::Sym(p) => {
                let p = root.join(p);
                let _ = std::fs::create_dir_all(p.parent().unwrap());
                let _ = std::os::unix::fs::symlink("../some/target", &p);
            }
            Op::Dir(p) => {
                let _ = std::fs::create_dir_all(root.join(p));
            }
        }
    }
    files
}

fn add_init_files(root: &Path, which: &[usize]) {
    for i in which {
        let p = root.join(INIT_FILES[i % INIT_FILES.len()]);
        let _ = std::fs::create_dir_all(p.parent().unwrap());
        let _ = std::fs::write(&p, vec![b'#'; 5000]);
    }
}

// ---------------------------------------------------------------------------
// A world of layers, images and containers for `system df`

#[derive(Debug, Clone)]
struct Store {
    layers: Vec<u64>,
    images: Vec<Vec<usize>>,
    /// (image index, status, writable-layer tree, init files)
    containers: Vec<(usize, &'static str, Vec<Op>, Vec<usize>)>,
    /// (layer size, empty_layer)
    cache: Vec<(u64, bool)>,
}

fn layer_size_s() -> impl Strategy<Value = u64> {
    prop_oneof![Just(0u64), 1u64..5000, 1_000_000u64..3_000_000_000]
}

fn store(max_containers: usize, with_trees: bool) -> impl Strategy<Value = Store> {
    proptest::collection::vec(layer_size_s(), 1..6).prop_flat_map(move |layers| {
        let n = layers.len();
        proptest::collection::vec(proptest::collection::vec(0..n, 0..5), 1..4).prop_flat_map(move |images| {
            let m = images.len();
            let trees = if with_trees { tree().boxed() } else { Just(vec![]).boxed() };
            (
                Just(layers.clone()),
                Just(images),
                proptest::collection::vec((0..m, proptest::sample::select(vec!["created", "running", "paused", "exited", "dead"]), trees, proptest::collection::vec(0usize..5, 0..3)), 0..=max_containers),
                proptest::collection::vec((layer_size_s(), any::<bool>()), 0..4),
            )
                .prop_map(|(layers, images, containers, cache)| Store { layers, images, containers, cache })
        })
    })
}

struct Built {
    image_ids: Vec<String>,
    containers: Vec<Container>,
    /// `du` of each container's writable layer before init files were added.
    rw: Vec<u64>,
    cache_ids: Vec<(String, u64)>,
}

fn build(w: &Store) -> Built {
    let diff_ids: Vec<String> = w.layers.iter().map(|s| put_layer(*s)).collect();
    let image_ids: Vec<String> = w.images.iter().enumerate().map(|(i, ls)| put_image(&format!("img{}:latest", i), &ls.iter().map(|l| diff_ids[*l].clone()).collect::<Vec<_>>(), |_| {})).collect();
    let mut containers = Vec::new();
    let mut rw = Vec::new();
    for (i, (img, status, ops, init)) in w.containers.iter().enumerate() {
        let c = put_container(i, Some((&format!("img{}:latest", img), &image_ids[*img])), status, |_| {});
        apply(&c.upper(), ops);
        rw.push(rw_usage(&c.upper()));
        add_init_files(&c.upper(), init);
        containers.push(c);
    }
    let dir = crate::build::cache_dir();
    std::fs::create_dir_all(&dir).unwrap();
    let mut cache_ids = Vec::new();
    for (size, empty) in &w.cache {
        let d = put_layer(*size);
        let cfg = ImageConfig { rootfs: RootFs { kind: "layers".into(), diff_ids: vec![d] }, history: vec![History { created_by: Some("RUN make".into()), empty_layer: *empty, ..Default::default() }], ..Default::default() };
        let name = util::random_id();
        std::fs::write(dir.join(&name), serde_json::to_vec(&cfg).unwrap()).unwrap();
        cache_ids.push((name[..25].to_string(), if *empty { 0 } else { *size }));
    }
    Built { image_ids, containers, rw, cache_ids }
}

impl Store {
    fn distinct(&self, i: usize) -> BTreeSet<usize> {
        self.images[i].iter().copied().collect()
    }
    fn users(&self, l: usize) -> usize {
        (0..self.images.len()).filter(|i| self.distinct(*i).contains(&l)).count()
    }
}

fn by_id<'a>(items: &'a Value, key: &str) -> BTreeMap<String, &'a Value> {
    items.as_array().unwrap().iter().map(|x| (x[key].as_str().unwrap().to_string(), x)).collect()
}

// ---------------------------------------------------------------------------
// A-09, A-51: container sizes

#[test]
fn a09_prop_size_query_adds_rw_and_rootfs_sizes() {
    let truthy = ["1", "true", "True"];
    store_prop("api::bug_pbt_g3::a09_prop_size_query_adds_rw_and_rootfs_sizes", 24, (store(3, true), proptest::sample::select(vec!["1", "true", "True", "0", "false", ""]), api_minor()), |(w, size, minor)| {
        let b = build(&w);
        let images = get(&format!("/v1.{}/images/json", minor));
        let img_size = |id: &str| by_id(&images, "Id")[id]["Size"].as_u64().unwrap();
        let q = if size.is_empty() { String::new() } else { format!("&size={}", size) };
        let list = get(&format!("/v1.{}/containers/json?all=1{}", minor, q));
        prop_assert_eq!(list.as_array().unwrap().len(), b.containers.len());
        for item in list.as_array().unwrap() {
            let i = b.containers.iter().position(|c| c.id == item["Id"]).unwrap();
            if truthy.contains(&size) {
                prop_assert_eq!(item["SizeRw"].as_u64(), Some(b.rw[i]), "SizeRw of {}", i);
                prop_assert_eq!(item["SizeRootFs"].as_u64(), Some(b.rw[i] + img_size(&b.image_ids[w.containers[i].0])));
            } else {
                prop_assert!(item.get("SizeRw").is_none() && item.get("SizeRootFs").is_none(), "size={:?} gave {}", size, item);
            }
        }
        // `system df` always reports both.
        let df = get(&format!("/v1.{}/system/df", minor));
        for item in df["Containers"].as_array().unwrap() {
            let i = b.containers.iter().position(|c| c.id == item["Id"]).unwrap();
            prop_assert_eq!(item["SizeRw"].as_u64(), Some(b.rw[i]));
            prop_assert_eq!(item["SizeRootFs"].as_u64(), Some(b.rw[i] + img_size(&b.image_ids[w.containers[i].0])));
        }
        Ok(())
    });
}

#[test]
fn a09_example_size_query() {
    store_case("api::bug_pbt_g3::a09_example_size_query", || {
        let id = put_image("img:latest", &[put_layer(1000)], |_| {});
        let c = put_container(0, Some(("img:latest", &id)), "exited", |_| {});
        std::fs::write(c.upper().join("f"), b"hello").unwrap();
        let with = get("/v1.47/containers/json?all=1&size=1");
        assert_eq!(with[0]["SizeRw"].as_u64(), Some(du(&c.upper())));
        assert_eq!(with[0]["SizeRootFs"].as_u64(), Some(du(&c.upper()) + 1000));
        assert!(get("/v1.47/containers/json?all=1")[0].get("SizeRw").is_none());
    });
}

/// A-51: SizeRw is the disk usage of the writable layer (allocated blocks,
/// hardlinks once, sparse holes free) without fast-docker's init files, and adding
/// a hardlink of a file already there does not change it.
#[test]
fn a51_prop_size_rw_is_disk_usage_without_init_files() {
    store_prop("api::bug_pbt_g3::a51_prop_size_rw_is_disk_usage_without_init_files", 48, (tree(), proptest::collection::vec(0usize..5, 0..5), 0usize..8), |(ops, init, link)| {
        let c = put_container(0, None, "exited", |_| {});
        let files = apply(&c.upper(), &ops);
        let want = rw_usage(&c.upper());
        add_init_files(&c.upper(), &init);
        let size = |c: &Container| {
            let mut v = json!({});
            inspect::add_size(c, &mut v);
            v["SizeRw"].as_u64()
        };
        prop_assert_eq!(size(&c), Some(want), "tree {:?} init {:?}", ops, init);
        if !files.is_empty() {
            let _ = std::fs::hard_link(&files[link % files.len()], c.upper().join(format!("hl{}", link)));
            prop_assert_eq!(size(&c), Some(want), "a hardlink changed SizeRw");
        }
        Ok(())
    });
}

#[test]
fn a51_example_hardlink_sparse_init() {
    store_case("api::bug_pbt_g3::a51_example_hardlink_sparse_init", || {
        let c = put_container(0, None, "exited", |_| {});
        let u = c.upper();
        std::fs::write(u.join("big"), vec![1u8; 10000]).unwrap();
        std::fs::hard_link(u.join("big"), u.join("big2")).unwrap();
        let f = std::fs::File::create(u.join("sparse")).unwrap();
        f.set_len(1 << 20).unwrap();
        let want = du(&u);
        add_init_files(&u, &[0, 1, 2, 3]);
        let mut v = json!({});
        inspect::add_size(&c, &mut v);
        assert_eq!(v["SizeRw"].as_u64(), Some(want));
    });
}

// ---------------------------------------------------------------------------
// A-10, C-27: system df

/// A-10: `system df` reports LayersSize (each layer once), per-image
/// SharedSize (distinct layers used by more than one image), per-image
/// container counts and the build cache records.
#[test]
fn a10_prop_df_reports_layers_shared_sizes_counts_and_cache() {
    store_prop("api::bug_pbt_g3::a10_prop_df_reports_layers_shared_sizes_counts_and_cache", 32, (store(5, false), api_minor()), |(w, minor)| {
        let b = build(&w);
        let df = get(&format!("/v1.{}/system/df", minor));
        let all: BTreeSet<usize> = (0..w.images.len()).flat_map(|i| w.distinct(i)).collect();
        prop_assert_eq!(df["LayersSize"].as_u64(), Some(all.iter().map(|l| w.layers[*l]).sum::<u64>()));
        let items = by_id(&df["Images"], "Id");
        prop_assert_eq!(items.len(), w.images.len());
        for (i, id) in b.image_ids.iter().enumerate() {
            let item = items[id.as_str()];
            let shared: u64 = w.distinct(i).iter().filter(|l| w.users(**l) > 1).map(|l| w.layers[*l]).sum();
            prop_assert_eq!(item["SharedSize"].as_i64(), Some(shared as i64), "image {} {:?}", i, w.images[i]);
            prop_assert!(item["SharedSize"].as_i64().unwrap() <= item["Size"].as_i64().unwrap());
            let users = w.containers.iter().filter(|c| c.0 == i).count();
            prop_assert_eq!(item["Containers"].as_i64(), Some(users as i64));
        }
        let cache: BTreeSet<(String, u64)> = df["BuildCache"].as_array().unwrap().iter().map(|r| (r["ID"].as_str().unwrap().to_string(), r["Size"].as_u64().unwrap())).collect();
        prop_assert_eq!(cache, b.cache_ids.iter().cloned().collect::<BTreeSet<_>>());
        Ok(())
    });
}

#[test]
fn a10_example_shared_layer() {
    store_case("api::bug_pbt_g3::a10_example_shared_layer", || {
        let (a, s) = (put_layer(100), put_layer(1000));
        let i1 = put_image("one:latest", &[s.clone(), a], |_| {});
        put_image("two:latest", &[s], |_| {});
        put_container(0, Some(("one:latest", &i1)), "exited", |_| {});
        let df = get("/v1.47/system/df");
        assert_eq!(df["LayersSize"], 1100);
        let one = by_id(&df["Images"], "Id")[i1.as_str()].clone();
        assert_eq!((one["SharedSize"].as_i64(), one["Containers"].as_i64()), (Some(1000), Some(1)));
    });
}

/// C-27: a `system df` container entry is the container list entry of the
/// same API version without ImageManifestDescriptor, plus SizeRw/SizeRootFs.
#[test]
fn c27_prop_df_container_entries_have_no_manifest_descriptor() {
    store_prop("api::bug_pbt_g3::c27_prop_df_container_entries_have_no_manifest_descriptor", 24, (store(4, false), api_minor()), |(w, minor)| {
        build(&w);
        let list = get(&format!("/v1.{}/containers/json?all=1", minor));
        let df = get(&format!("/v1.{}/system/df", minor));
        let listed = by_id(&list, "Id");
        let items = by_id(&df["Containers"], "Id");
        prop_assert_eq!(items.len(), w.containers.len());
        for (id, item) in items {
            let mut want = keys(listed[id.as_str()]);
            want.remove("ImageManifestDescriptor");
            want.insert("SizeRw".into());
            want.insert("SizeRootFs".into());
            prop_assert_eq!(keys(item), want, "v1.{}", minor);
        }
        Ok(())
    });
}

#[test]
fn c27_example_no_descriptor_at_1_48() {
    store_case("api::bug_pbt_g3::c27_example_no_descriptor_at_1_48", || {
        let id = put_image("img:latest", &[put_layer(10)], |_| {});
        put_container(0, Some(("img:latest", &id)), "exited", |_| {});
        assert!(get("/v1.48/containers/json?all=1")[0].get("ImageManifestDescriptor").is_some());
        assert!(get("/v1.48/system/df")["Containers"][0].get("ImageManifestDescriptor").is_none());
    });
}

// ---------------------------------------------------------------------------
// C-26, F-45, F-46: usage summaries (pure)

#[derive(Debug, Clone)]
struct Df {
    layers: Vec<u64>,
    images: Vec<(Vec<usize>, i64)>,
    containers: Vec<(&'static str, u64)>,
    volumes: Vec<(u64, i64)>,
    cache: Vec<u64>,
}

const STATES: [&str; 7] = ["created", "running", "paused", "restarting", "removing", "exited", "dead"];
const LIVE: [&str; 3] = ["running", "paused", "restarting"];

fn df_world() -> impl Strategy<Value = Df> {
    proptest::collection::vec(layer_size_s(), 1..6).prop_flat_map(|layers| {
        let n = layers.len();
        (
            Just(layers),
            proptest::collection::vec((proptest::collection::vec(0..n, 0..5), prop_oneof![Just(0i64), 1i64..3]), 0..5),
            proptest::collection::vec((proptest::sample::select(STATES.to_vec()), layer_size_s()), 0..6),
            proptest::collection::vec((layer_size_s(), prop_oneof![Just(0i64), 1i64..3]), 0..4),
            proptest::collection::vec(layer_size_s(), 0..4),
        )
            .prop_map(|(layers, images, containers, volumes, cache)| Df { layers, images, containers, volumes, cache })
    })
}

impl Df {
    fn distinct(&self, i: usize) -> BTreeSet<usize> {
        self.images[i].0.iter().copied().collect()
    }
    fn users(&self, l: usize) -> usize {
        (0..self.images.len()).filter(|i| self.distinct(*i).contains(&l)).count()
    }
    fn layers_size(&self) -> u64 {
        (0..self.images.len()).flat_map(|i| self.distinct(i)).collect::<BTreeSet<_>>().iter().map(|l| self.layers[*l]).sum()
    }
    /// A `system_df` body (API < 1.52 shape) for this world.
    fn body(&self) -> Value {
        let images: Vec<Value> = (0..self.images.len())
            .map(|i| {
                let s = self.distinct(i);
                json!({"Id": format!("sha256:{:064x}", i), "Size": s.iter().map(|l| self.layers[*l]).sum::<u64>(), "SharedSize": s.iter().filter(|l| self.users(**l) > 1).map(|l| self.layers[*l]).sum::<u64>(), "Containers": self.images[i].1})
            })
            .collect();
        json!({
            "LayersSize": self.layers_size(),
            "Images": images,
            "Containers": self.containers.iter().enumerate().map(|(i, (st, rw))| json!({"Id": format!("{:064x}", i), "State": st, "SizeRw": rw, "SizeRootFs": rw})).collect::<Vec<_>>(),
            "Volumes": self.volumes.iter().enumerate().map(|(i, (s, r))| json!({"Name": format!("v{}", i), "UsageData": {"Size": s, "RefCount": r}})).collect::<Vec<_>>(),
            "BuildCache": self.cache.iter().enumerate().map(|(i, s)| json!({"ID": format!("c{}", i), "Size": s, "InUse": false, "Shared": false})).collect::<Vec<_>>(),
        })
    }
    /// (items, active, reclaimable, total) per usage section.
    fn expected(&self) -> [(&'static str, usize, usize, u64, u64); 4] {
        let unused_unique: u64 = (0..self.images.len()).filter(|i| self.images[*i].1 == 0).flat_map(|i| self.distinct(i)).filter(|l| self.users(*l) == 1).map(|l| self.layers[l]).sum();
        let live = |s: &str| LIVE.contains(&s);
        [
            ("ImageUsage", self.images.len(), self.images.iter().filter(|i| i.1 > 0).count(), unused_unique, self.layers_size()),
            ("ContainerUsage", self.containers.len(), self.containers.iter().filter(|c| live(c.0)).count(), self.containers.iter().filter(|c| !live(c.0)).map(|c| c.1).sum(), self.containers.iter().map(|c| c.1).sum()),
            ("VolumeUsage", self.volumes.len(), self.volumes.iter().filter(|v| v.1 > 0).count(), self.volumes.iter().filter(|v| v.1 == 0).map(|v| v.0).sum(), self.volumes.iter().map(|v| v.0).sum()),
            ("BuildCacheUsage", self.cache.len(), 0, self.cache.iter().sum(), self.cache.iter().sum()),
        ]
    }
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 512, ..ProptestConfig::default() })]

    /// C-26: each usage summary is `{}` without items, else Items, TotalCount
    /// and TotalSize, with ActiveCount and Reclaimable present exactly when
    /// non-zero (omitempty), for images, containers, volumes and build cache.
    #[test]
    fn c26_prop_usage_counts_present_only_when_nonzero(w in df_world()) {
        let mut df = w.body();
        df_usage(&mut df);
        for (k, n, active, reclaim, total) in w.expected() {
            let u = &df[k];
            if n == 0 {
                prop_assert_eq!(u, &json!({}), "{}", k);
                continue;
            }
            prop_assert_eq!(u["TotalCount"].as_u64(), Some(n as u64), "{}", k);
            prop_assert_eq!(u["TotalSize"].as_u64(), Some(total), "{}", k);
            prop_assert_eq!(u.get("ActiveCount").map(|x| x.as_u64()), if active > 0 { Some(Some(active as u64)) } else { None }, "{} ActiveCount", k);
            prop_assert_eq!(u.get("Reclaimable").map(|x| x.as_u64()), if reclaim > 0 { Some(Some(reclaim)) } else { None }, "{} Reclaimable", k);
            prop_assert!(u["Items"].as_array().is_some_and(|a| a.len() == n));
        }
    }

    /// F-45: ImageUsage.TotalSize counts layers shared by several images once
    /// (== LayersSize <= the sum of image sizes) and Reclaimable stays within it.
    #[test]
    fn f45_prop_image_usage_total_counts_shared_layers_once(w in df_world()) {
        prop_assume!(!w.images.is_empty());
        let mut df = w.body();
        df_usage(&mut df);
        let u = &df["ImageUsage"];
        let sum: u64 = df["Images"].as_array().unwrap().iter().map(|i| i["Size"].as_u64().unwrap()).sum();
        prop_assert_eq!(u["TotalSize"].as_u64(), Some(w.layers_size()));
        prop_assert!(w.layers_size() <= sum);
        prop_assert!(u.get("Reclaimable").and_then(Value::as_u64).unwrap_or(0) <= w.layers_size());
    }

    /// F-46: running, paused and restarting containers are active and never
    /// reclaimable; active + inactive partition the containers.
    #[test]
    fn f46_prop_live_containers_are_active_not_reclaimable(w in df_world()) {
        prop_assume!(!w.containers.is_empty());
        let mut df = w.body();
        df_usage(&mut df);
        let u = &df["ContainerUsage"];
        let live: Vec<&(&str, u64)> = w.containers.iter().filter(|c| LIVE.contains(&c.0)).collect();
        prop_assert_eq!(u.get("ActiveCount").and_then(Value::as_u64).unwrap_or(0), live.len() as u64);
        let dead: u64 = w.containers.iter().filter(|c| !LIVE.contains(&c.0)).map(|c| c.1).sum();
        prop_assert_eq!(u.get("Reclaimable").and_then(Value::as_u64).unwrap_or(0), dead);
        prop_assert_eq!(dead + live.iter().map(|c| c.1).sum::<u64>(), u["TotalSize"].as_u64().unwrap());
    }
}

#[test]
fn c26_example_no_zero_reclaimable() {
    let mut df = json!({"Containers": [{"State": "running", "SizeRw": 10}], "Volumes": [{"UsageData": {"Size": 5, "RefCount": 1}}], "Images": [], "BuildCache": []});
    df_usage(&mut df);
    assert_eq!(df["ContainerUsage"], json!({"Items": df["Containers"], "TotalCount": 1, "TotalSize": 10, "ActiveCount": 1}));
    assert_eq!(df["VolumeUsage"]["ActiveCount"], 1);
    assert_eq!(df["ImageUsage"], json!({}));
}

#[test]
fn f45_example_shared_layer_once() {
    let mut df = json!({"LayersSize": 1000, "Images": [{"Size": 1000, "SharedSize": 1000, "Containers": 1}, {"Size": 1000, "SharedSize": 1000, "Containers": 1}]});
    df_usage(&mut df);
    assert_eq!(df["ImageUsage"]["TotalSize"], 1000);
}

#[test]
fn f46_example_paused_not_reclaimable() {
    let mut df = json!({"Containers": [{"State": "paused", "SizeRw": 10}]});
    df_usage(&mut df);
    assert_eq!(df["ContainerUsage"]["ActiveCount"], 1);
    assert!(df["ContainerUsage"].get("Reclaimable").is_none());
}

// ---------------------------------------------------------------------------
// A-11: build prune

#[test]
fn a11_prop_build_prune_reports_every_deleted_record() {
    store_prop("api::bug_pbt_g3::a11_prop_build_prune_reports_every_deleted_record", 24, (proptest::collection::vec((layer_size_s(), any::<bool>()), 0..5), api_minor()), |(cache, minor)| {
        let w = Store { layers: vec![], images: vec![], containers: vec![], cache };
        let b = build(&w);
        let before: BTreeSet<String> = crate::build::cache_records().iter().map(|r| r["ID"].as_str().unwrap().to_string()).collect();
        prop_assert_eq!(&before, &b.cache_ids.iter().map(|c| c.0.clone()).collect::<BTreeSet<_>>());
        let (code, body) = http("POST", &format!("/v1.{}/build/prune", minor), None);
        prop_assert_eq!(code, 200, "{}", body);
        let v: Value = serde_json::from_str(&body).unwrap();
        let deleted: Vec<String> = v["CachesDeleted"].as_array().map(|a| a.iter().map(|x| x.as_str().unwrap().to_string()).collect()).unwrap_or_default();
        prop_assert_eq!(deleted.len(), before.len(), "duplicates or missing: {:?}", deleted);
        prop_assert_eq!(deleted.into_iter().collect::<BTreeSet<_>>(), before);
        prop_assert!(crate::build::cache_records().is_empty());
        Ok(())
    });
}

#[test]
fn a11_example_prune_lists_record() {
    store_case("api::bug_pbt_g3::a11_example_prune_lists_record", || {
        let b = build(&Store { layers: vec![], images: vec![], containers: vec![], cache: vec![(100, false)] });
        let v: Value = serde_json::from_str(&http("POST", "/v1.47/build/prune", None).1).unwrap();
        assert_eq!(v["CachesDeleted"], json!([b.cache_ids[0].0]));
    });
}

// ---------------------------------------------------------------------------
// A-12, B-09, C-13: create through the API

const LINK_WARNING: &str = "Links on the default bridge network are deprecated and will be removed in a future release. Use a custom network instead.";

fn base_image() {
    put_image("base:latest", &[put_layer(10)], |_| {});
}

fn create(minor: u32, name: &str, body: Value) -> (u16, Value) {
    let (code, text) = http("POST", &format!("/v1.{}/containers/create?name={}", minor, name), Some(&body));
    (code, serde_json::from_str(&text).unwrap_or(Value::Null))
}

/// A-12: create warns about legacy links exactly when links are given on
/// the default bridge (NetworkMode "", "default" or "bridge").
#[test]
fn a12_prop_links_warning_iff_links_on_default_bridge() {
    let links = proptest::collection::vec((any::<bool>(), "[a-z]{1,5}"), 0..3);
    store_prop("api::bug_pbt_g3::a12_prop_links_warning_iff_links_on_default_bridge", 24, (links, proptest::sample::select(vec!["", "default", "bridge", "host", "none"]), api_minor()), |(links, nm, minor)| {
        base_image();
        prop_assert_eq!(create(minor, "t0", json!({"Image": "base:latest"})).0, 201);
        let links: Vec<String> = links.iter().map(|(slash, a)| if *slash { format!("/t0:/c1/{}", a) } else { format!("t0:{}", a) }).collect();
        let (code, v) = create(minor, "c1", json!({"Image": "base:latest", "HostConfig": {"Links": links, "NetworkMode": nm}}));
        let on_default = matches!(nm, "" | "default" | "bridge");
        if on_default || links.is_empty() {
            prop_assert_eq!(code, 201, "{}", v);
        }
        if code == 201 {
            let warned = v["Warnings"].as_array().unwrap().iter().any(|w| w == LINK_WARNING);
            prop_assert_eq!(warned, !links.is_empty() && on_default, "links {:?} mode {:?}: {}", links, nm, v);
        }
        Ok(())
    });
}

#[test]
fn a12_example_link_on_default_bridge() {
    store_case("api::bug_pbt_g3::a12_example_link_on_default_bridge", || {
        base_image();
        create(47, "db", json!({"Image": "base:latest"}));
        let (code, v) = create(47, "web", json!({"Image": "base:latest", "HostConfig": {"Links": ["db:db"]}}));
        assert_eq!(code, 201);
        assert_eq!(v["Warnings"], json!([LINK_WARNING]));
    });
}

/// B-09: HostConfig.OomScoreAdj given at create is what inspect reports.
#[test]
fn b09_prop_oom_score_adj_round_trips() {
    let adj = proptest::option::of(prop_oneof![Just(-1000i64), Just(-1), Just(0), Just(1), Just(1000), -1000i64..=1000]);
    store_prop("api::bug_pbt_g3::b09_prop_oom_score_adj_round_trips", 24, (adj, api_minor()), |(adj, minor)| {
        base_image();
        let hc = match adj { Some(a) => json!({"OomScoreAdj": a}), None => json!({}) };
        let (code, v) = create(minor, "c", json!({"Image": "base:latest", "HostConfig": hc}));
        prop_assert_eq!(code, 201, "{}", v);
        let insp = get(&format!("/v1.{}/containers/{}/json", minor, v["Id"].as_str().unwrap()));
        prop_assert_eq!(insp["HostConfig"]["OomScoreAdj"].as_i64(), Some(adj.unwrap_or(0)));
        Ok(())
    });
}

#[test]
fn b09_example_oom_score_adj_500() {
    store_case("api::bug_pbt_g3::b09_example_oom_score_adj_500", || {
        base_image();
        let (_, v) = create(47, "c", json!({"Image": "base:latest", "HostConfig": {"OomScoreAdj": 500}}));
        assert_eq!(get(&format!("/v1.47/containers/{}/json", v["Id"].as_str().unwrap()))["HostConfig"]["OomScoreAdj"], 500);
    });
}

fn health_variant() -> impl Strategy<Value = Option<Value>> {
    proptest::option::of(prop_oneof![
        Just(json!({"Test": ["NONE"]})),
        Just(json!({"Test": ["CMD", "true"], "Interval": 2_000_000_000i64, "Retries": 2})),
        Just(json!({"Test": ["CMD-SHELL", "exit 0"], "StartInterval": 5_000_000_000i64, "Timeout": 1_000_000_000i64})),
    ])
}

/// C-13: the merged Config.Healthcheck is absent only when neither the image
/// nor the request has one; an explicit NONE (image or request) is kept;
/// fields merge per Docker (request's test / positive values win).
#[test]
fn c13_prop_disabled_healthcheck_is_kept_in_config() {
    store_prop("api::bug_pbt_g3::c13_prop_disabled_healthcheck_is_kept_in_config", 24, (health_variant(), health_variant(), api_minor()), |(img, user, minor)| {
        put_image("hc:latest", &[put_layer(1)], |c| c.config.healthcheck = img.clone());
        let mut body = json!({"Image": "hc:latest"});
        if let Some(u) = &user {
            body["Healthcheck"] = u.clone();
        }
        let (code, v) = create(minor, "c", body);
        prop_assert_eq!(code, 201, "{}", v);
        let insp = get(&format!("/v1.{}/containers/{}/json", minor, v["Id"].as_str().unwrap()));
        let want = match (&user, &img) {
            (None, None) => None,
            (None, Some(i)) => Some(i.clone()),
            (Some(u), base) => {
                let mut m = json!({"Test": u["Test"]});
                for k in ["Interval", "Timeout", "StartPeriod", "StartInterval", "Retries"] {
                    let x = u[k].as_i64().filter(|x| *x > 0).or_else(|| base.as_ref().and_then(|b| b[k].as_i64()));
                    if let Some(x) = x.filter(|x| *x != 0) {
                        m[k] = json!(x);
                    }
                }
                Some(m)
            }
        };
        prop_assert_eq!(insp["Config"].get("Healthcheck").cloned(), want, "image {:?} user {:?}", img, user);
        Ok(())
    });
}

#[test]
fn c13_example_no_healthcheck_kept() {
    store_case("api::bug_pbt_g3::c13_example_no_healthcheck_kept", || {
        put_image("hc:latest", &[put_layer(1)], |c| c.config.healthcheck = Some(json!({"Test": ["CMD", "true"]})));
        let (_, v) = create(47, "c", json!({"Image": "hc:latest", "Healthcheck": {"Test": ["NONE"]}}));
        assert_eq!(get(&format!("/v1.47/containers/{}/json", v["Id"].as_str().unwrap()))["Config"]["Healthcheck"], json!({"Test": ["NONE"]}));
    });
}

// ---------------------------------------------------------------------------
// C-24: one-shot stats shape

/// C-24: a non-streamed stats response has Docker's shape: os_type,
/// num_procs and storage_stats, full cpu_usage/throttling_data in both cpu
/// blocks, and precpu system_cpu_usage/online_cpus only when a previous
/// sample was taken (not for one-shot).
#[test]
fn c24_prop_stats_shape_matches_docker() {
    let q = proptest::sample::select(vec![("stream=0&one-shot=1", true), ("stream=false&one-shot=true", true), ("stream=0", false), ("stream=false&one-shot=0", false)]);
    store_prop("api::bug_pbt_g3::c24_prop_stats_shape_matches_docker", 8, (q, api_minor()), |((q, one_shot), minor)| {
        base_image();
        let (_, v) = create(minor, "c", json!({"Image": "base:latest"}));
        let s = get(&format!("/v1.{}/containers/{}/stats?{}", minor, v["Id"].as_str().unwrap(), q));
        let set = |a: &[&str]| a.iter().map(|x| x.to_string()).collect::<BTreeSet<String>>();
        let top = keys(&s);
        let need = set(&["read", "preread", "id", "name", "os_type", "num_procs", "storage_stats", "pids_stats", "cpu_stats", "precpu_stats", "memory_stats", "blkio_stats"]);
        prop_assert!(need.is_subset(&top), "missing {:?}", need.difference(&top).collect::<Vec<_>>());
        let usage = set(&["total_usage", "usage_in_kernelmode", "usage_in_usermode"]);
        prop_assert_eq!(keys(&s["cpu_stats"]), set(&["cpu_usage", "system_cpu_usage", "online_cpus", "throttling_data"]));
        prop_assert_eq!(keys(&s["cpu_stats"]["cpu_usage"]), usage.clone());
        let pre = if one_shot { set(&["cpu_usage", "throttling_data"]) } else { set(&["cpu_usage", "throttling_data", "system_cpu_usage", "online_cpus"]) };
        prop_assert_eq!(keys(&s["precpu_stats"]), pre, "{}", q);
        prop_assert_eq!(keys(&s["precpu_stats"]["cpu_usage"]), usage);
        prop_assert_eq!(keys(&s["precpu_stats"]["throttling_data"]), set(&["periods", "throttled_periods", "throttled_time"]));
        Ok(())
    });
}

#[test]
fn c24_example_one_shot_precpu() {
    store_case("api::bug_pbt_g3::c24_example_one_shot_precpu", || {
        base_image();
        let (_, v) = create(47, "c", json!({"Image": "base:latest"}));
        let s = get(&format!("/v1.47/containers/{}/stats?stream=0&one-shot=1", v["Id"].as_str().unwrap()));
        assert!(s["precpu_stats"].get("system_cpu_usage").is_none());
        assert_eq!(s["os_type"], "linux");
    });
}

// ---------------------------------------------------------------------------
// C-28: container changes

/// C-28: `GET /containers/{id}/changes` lists every path of the writable
/// layer once, sorted by path (bytewise), as `{"Path":..,"Kind":..}` with
/// Path first; Kind 0 when a lower layer has the path, else 1.
#[test]
fn c28_prop_changes_sorted_by_path_with_path_first() {
    store_prop("api::bug_pbt_g3::c28_prop_changes_sorted_by_path_with_path_first", 32, (proptest::collection::vec(tree(), 1..3), tree()), |(lowers, upper)| {
        let diff_ids: Vec<String> = lowers.iter().map(|_| put_layer(0)).collect();
        for (d, ops) in diff_ids.iter().zip(&lowers) {
            apply(&image::layer_dir(d), ops);
        }
        let id = put_image("img:latest", &diff_ids, |_| {});
        let c = put_container(0, Some(("img:latest", &id)), "exited", |_| {});
        apply(&c.upper(), &upper);
        // Model: an independent walk of the upper tree.
        let mut paths = Vec::new();
        let mut stack = vec![PathBuf::new()];
        while let Some(rel) = stack.pop() {
            for e in std::fs::read_dir(c.upper().join(&rel)).unwrap().flatten() {
                let r = rel.join(e.file_name());
                let md = std::fs::symlink_metadata(e.path()).unwrap();
                // An empty top-level etc is the init layer's directory, not a change.
                if r == Path::new("etc") && md.is_dir() && std::fs::read_dir(e.path()).unwrap().next().is_none() {
                    continue;
                }
                let kind = if diff_ids.iter().any(|d| std::fs::symlink_metadata(image::layer_dir(d).join(&r)).is_ok()) { 0 } else { 1 };
                paths.push((format!("/{}", r.display()), kind));
                if md.is_dir() {
                    stack.push(r);
                }
            }
        }
        paths.sort_by(|a, b| a.0.as_bytes().cmp(b.0.as_bytes()));
        let want = format!("[{}]\n", paths.iter().map(|(p, k)| format!("{{\"Path\":{},\"Kind\":{}}}", serde_json::to_string(p).unwrap(), k)).collect::<Vec<_>>().join(","));
        let (code, body) = http("GET", &format!("/v1.47/containers/{}/changes", c.id), None);
        prop_assert_eq!(code, 200);
        prop_assert_eq!(body, want);
        Ok(())
    });
}

#[test]
fn c28_example_sorted_path_first() {
    store_case("api::bug_pbt_g3::c28_example_sorted_path_first", || {
        let id = put_image("img:latest", &[put_layer(0)], |_| {});
        let c = put_container(0, Some(("img:latest", &id)), "exited", |_| {});
        for p in ["b", "a/x", "a-b"] {
            let p = c.upper().join(p);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, b"1").unwrap();
        }
        let (_, body) = http("GET", &format!("/v1.47/containers/{}/changes", c.id), None);
        assert_eq!(body, "[{\"Path\":\"/a\",\"Kind\":1},{\"Path\":\"/a-b\",\"Kind\":1},{\"Path\":\"/a/x\",\"Kind\":1},{\"Path\":\"/b\",\"Kind\":1}]\n");
    });
}

// ---------------------------------------------------------------------------
// A-26, A-27, A-28, A-32, A-34: inspect and info shapes

const REMOVED_IN_1_44_NETWORK_SETTINGS: [&str; 5] = ["HairpinMode", "LinkLocalIPv6Address", "LinkLocalIPv6PrefixLen", "SecondaryIPAddresses", "SecondaryIPv6Addresses"];

/// A-26: from API 1.44 no response carries the fields Docker removed in 1.44
/// (image `VirtualSize`, the five legacy NetworkSettings keys, info `Arch`).
#[test]
fn a26_prop_fields_removed_in_1_44_are_absent() {
    store_prop("api::bug_pbt_g3::a26_prop_fields_removed_in_1_44_are_absent", 24, (api_minor(), layer_size_s(), any::<bool>()), |(minor, size, running)| {
        let id = put_image("img:latest", &[put_layer(size)], |_| {});
        let c = put_container(0, Some(("img:latest", &id)), if running { "running" } else { "exited" }, |s| s.network = "bridge".into());
        if minor < 44 {
            return Ok(());
        }
        let images = get(&format!("/v1.{}/images/json", minor));
        let df = get(&format!("/v1.{}/system/df", minor));
        for item in images.as_array().unwrap().iter().chain(df["Images"].as_array().unwrap()).chain(std::iter::once(&get(&format!("/v1.{}/images/{}/json", minor, id)))) {
            prop_assert!(item.get("VirtualSize").is_none(), "v1.{}: {}", minor, item);
        }
        let insp = get(&format!("/v1.{}/containers/{}/json", minor, c.id));
        for k in REMOVED_IN_1_44_NETWORK_SETTINGS {
            prop_assert!(insp["NetworkSettings"].get(k).is_none(), "v1.{} NetworkSettings.{}", minor, k);
        }
        let info = get(&format!("/v1.{}/info", minor));
        prop_assert!(info.get("Arch").is_none(), "v1.{} info has Arch", minor);
        Ok(())
    });
}

#[test]
fn a26_example_no_virtual_size() {
    store_case("api::bug_pbt_g3::a26_example_no_virtual_size", || {
        put_image("img:latest", &[put_layer(5)], |_| {});
        assert!(get("/v1.47/images/json")[0].get("VirtualSize").is_none());
    });
}

/// (exposed ports, stop signal, stop timeout, init, sysctls, tmpfs destinations)
type SpecFields = (Vec<String>, String, Option<i64>, bool, BTreeMap<String, String>, Vec<String>);

fn spec_fields() -> impl Strategy<Value = SpecFields> {
    (
        proptest::sample::subsequence(vec!["53/udp".to_string(), "80/tcp".to_string()], 0..=2),
        proptest::sample::select(vec![String::new(), "SIGTERM".into(), "SIGKILL".into()]),
        proptest::option::of(prop_oneof![Just(0i64), Just(-1), Just(10)]),
        any::<bool>(),
        proptest::collection::btree_map(proptest::sample::select(vec!["net.core.somaxconn".to_string(), "kernel.msgmax".to_string()]), "[0-9]{1,3}", 0..=2),
        proptest::sample::subsequence(vec!["/run".to_string(), "/tmp".to_string()], 0..=2),
    )
}

fn put_spec_container(fields: &SpecFields) -> Container {
    let (ports, stop, timeout, init, sysctls, tmpfs) = fields.clone();
    put_container(0, None, "exited", move |s| {
        s.exposed_ports = ports;
        s.stop_signal = stop;
        s.stop_timeout = timeout;
        s.init = init;
        s.sysctls = sysctls;
        s.mounts = tmpfs.into_iter().map(|d| crate::container::Mount { kind: "tmpfs".into(), destination: d, options: vec!["size=1m".into()], ..Default::default() }).collect();
    })
}

/// A-27: Config.ExposedPorts/StopSignal/StopTimeout and HostConfig.Init/
/// Sysctls/Tmpfs are omitempty (present exactly when set), and the
/// container Config has no OnBuild.
#[test]
fn a27_prop_omitempty_fields_present_iff_set() {
    store_prop("api::bug_pbt_g3::a27_prop_omitempty_fields_present_iff_set", 32, (spec_fields(), api_minor()), |(f, minor)| {
        let c = put_spec_container(&f);
        let v = get(&format!("/v1.{}/containers/{}/json", minor, c.id));
        let (ports, stop, timeout, init, sysctls, tmpfs) = f;
        let (cfg, hc) = (&v["Config"], &v["HostConfig"]);
        prop_assert_eq!(cfg.get("ExposedPorts").cloned(), (!ports.is_empty()).then(|| Value::Object(ports.iter().map(|p| (p.clone(), json!({}))).collect())));
        prop_assert_eq!(cfg.get("StopSignal").cloned(), (!stop.is_empty()).then(|| json!(stop)));
        prop_assert_eq!(cfg.get("StopTimeout").cloned(), timeout.map(|t| json!(t)));
        prop_assert!(cfg.get("OnBuild").is_none());
        prop_assert_eq!(hc.get("Init").cloned(), init.then_some(json!(true)));
        prop_assert_eq!(hc.get("Sysctls").cloned(), (!sysctls.is_empty()).then(|| json!(sysctls)));
        prop_assert_eq!(hc.get("Tmpfs").cloned(), (!tmpfs.is_empty()).then(|| Value::Object(tmpfs.iter().map(|d| (d.clone(), json!("size=1m"))).collect())));
        Ok(())
    });
}

#[test]
fn a27_example_unset_fields_absent() {
    store_case("api::bug_pbt_g3::a27_example_unset_fields_absent", || {
        let c = put_container(0, None, "exited", |_| {});
        let v = get(&format!("/v1.47/containers/{}/json", c.id));
        for k in ["ExposedPorts", "StopSignal", "StopTimeout", "OnBuild"] {
            assert!(v["Config"].get(k).is_none(), "{}", k);
        }
        for k in ["Init", "Sysctls", "Tmpfs"] {
            assert!(v["HostConfig"].get(k).is_none(), "{}", k);
        }
    });
}

/// Docker's `container.HostConfig` (with `Resources`) keys that have no
/// omitempty: dockerd always serialises them.
const HOST_CONFIG_ALWAYS: [&str; 60] = [
    "Binds", "ContainerIDFile", "LogConfig", "NetworkMode", "PortBindings", "RestartPolicy", "AutoRemove", "VolumeDriver", "VolumesFrom", "ConsoleSize",
    "CapAdd", "CapDrop", "CgroupnsMode", "Dns", "DnsOptions", "DnsSearch", "ExtraHosts", "GroupAdd", "IpcMode", "Cgroup",
    "Links", "OomScoreAdj", "PidMode", "Privileged", "PublishAllPorts", "ReadonlyRootfs", "SecurityOpt", "UTSMode", "UsernsMode", "ShmSize",
    "Isolation", "CpuShares", "Memory", "NanoCpus", "CgroupParent", "BlkioWeight", "BlkioWeightDevice", "BlkioDeviceReadBps", "BlkioDeviceWriteBps", "BlkioDeviceReadIOps",
    "BlkioDeviceWriteIOps", "CpuPeriod", "CpuQuota", "CpuRealtimePeriod", "CpuRealtimeRuntime", "CpusetCpus", "CpusetMems", "Devices", "DeviceCgroupRules", "DeviceRequests",
    "MemoryReservation", "MemorySwap", "MemorySwappiness", "OomKillDisable", "PidsLimit", "Ulimits", "CpuCount", "CpuPercent", "IOMaximumIOps", "IOMaximumBandwidth",
];

/// A-28: container inspect HostConfig always has every key dockerd always
/// serialises, whatever the spec and API version.
#[test]
fn a28_prop_host_config_has_docker_always_present_keys() {
    store_prop("api::bug_pbt_g3::a28_prop_host_config_has_docker_always_present_keys", 24, (spec_fields(), api_minor(), any::<[u32; 2]>()), |(f, minor, size)| {
        let c = put_spec_container(&f);
        let v = get(&format!("/v1.{}/containers/{}/json", minor, c.id));
        let hc = keys(&v["HostConfig"]);
        let missing: Vec<&str> = HOST_CONFIG_ALWAYS.iter().copied().filter(|k| !hc.contains(*k)).collect();
        prop_assert!(missing.is_empty(), "v1.{} HostConfig lacks {:?}", minor, missing);
        prop_assert_eq!(v["HostConfig"]["CpuCount"].as_i64(), Some(0));
        prop_assert_eq!(&v["HostConfig"]["ConsoleSize"], &json!([0, 0]));
        let create = json!({"Image": "alpine", "HostConfig": {"ConsoleSize": size}});
        let received = create_opts_from_api(None, &create, None).unwrap().spec.console_size;
        let sized = put_container(1, None, "exited", |s| s.console_size = received);
        let v = get(&format!("/v1.{}/containers/{}/json", minor, sized.id));
        prop_assert_eq!(&v["HostConfig"]["ConsoleSize"], &json!(size));
        Ok(())
    });
}

#[test]
fn a28_example_cpu_count_zero() {
    store_case("api::bug_pbt_g3::a28_example_cpu_count_zero", || {
        let c = put_container(0, None, "exited", |_| {});
        let v = get(&format!("/v1.47/containers/{}/json", c.id));
        let out = crate::format::Template::new("{{.HostConfig.CpuCount}}").unwrap().missing_key_error().render(&v).unwrap();
        assert_eq!(out, "0");
    });
}

/// A-32: network inspect Options are the options the network was created
/// with (plus the bridge name only for the default bridge), and IPAM.Options is `{}`.
#[test]
fn a32_prop_network_options_round_trip() {
    let opts = proptest::collection::btree_map(proptest::sample::select(vec![crate::network::BRIDGE_NAME_OPTION.to_string(), crate::network::ICC_OPTION.to_string(), "com.example.x".to_string(), "mtu".to_string()]), "[a-z0-9]{0,6}", 0..3);
    store_prop("api::bug_pbt_g3::a32_prop_network_options_round_trip", 32, (prop_oneof![Just("bridge".to_string()), "[a-z]{1,6}"], opts, "[0-9a-f]{8}", any::<bool>()), |(name, options, br, subnet)| {
        let n = Network { id: format!("{:064x}", 5), name: name.clone(), driver: "bridge".into(), bridge: format!("fdk-{}", br), subnet: if subnet { "10.9.0.0/24".into() } else { String::new() }, options: options.clone(), ..Default::default() };
        let v = inspect::network(&n).unwrap();
        let mut want = options.clone();
        if name == "bridge" {
            want.insert(crate::network::BRIDGE_NAME_OPTION.into(), n.bridge.clone());
        }
        prop_assert_eq!(&v["Options"], &json!(want));
        prop_assert_eq!(&v["IPAM"]["Options"], &json!({}));
        Ok(())
    });
}

#[test]
fn a32_example_user_network_has_no_bridge_name() {
    store_case("api::bug_pbt_g3::a32_example_user_network_has_no_bridge_name", || {
        let n = Network { id: format!("{:064x}", 5), name: "net1".into(), driver: "bridge".into(), bridge: "fdk-1234".into(), ..Default::default() };
        let v = inspect::network(&n).unwrap();
        assert_eq!(v["Options"], json!({}));
        assert_eq!(v["IPAM"]["Options"], json!({}));
    });
}

/// Docker's `system.Info` keys without omitempty that fast-docker's old info lacked
/// (plus a sample of the long-present ones).
const INFO_ALWAYS: [&str; 14] = ["CDISpecDirs", "GenericResources", "HttpProxy", "HttpsProxy", "NoProxy", "ContainerdCommit", "RuncCommit", "InitCommit", "ID", "Driver", "Architecture", "Swarm", "Warnings", "DockerRootDir"];

/// A-34: `GET /info` has Docker's always-present keys at every API version.
#[test]
fn a34_prop_info_has_docker_always_present_keys() {
    store_prop("api::bug_pbt_g3::a34_prop_info_has_docker_always_present_keys", 16, (api_minor(), 0usize..3), |(minor, n)| {
        for i in 0..n {
            put_container(i, None, "exited", |_| {});
        }
        let v = get(&format!("/v1.{}/info", minor));
        let k = keys(&v);
        let missing: Vec<&str> = INFO_ALWAYS.iter().copied().filter(|x| !k.contains(*x)).collect();
        prop_assert!(missing.is_empty(), "v1.{} info lacks {:?}", minor, missing);
        prop_assert_eq!(v["Containers"].as_u64(), Some(n as u64));
        for c in ["ContainerdCommit", "RuncCommit", "InitCommit"] {
            prop_assert!(v[c].get("ID").is_some());
        }
        Ok(())
    });
}

#[test]
fn a34_example_info_keys() {
    store_case("api::bug_pbt_g3::a34_example_info_keys", || {
        let v = get("/v1.47/info");
        assert_eq!(v["CDISpecDirs"], json!([]));
        assert_eq!(v["HttpProxy"], "");
    });
}
