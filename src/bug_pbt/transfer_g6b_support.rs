//! Test support for the image-transfer past-bug properties (worker G6b): an
//! isolated store per test (child process with its own FAST_DOCKER_ROOT), generated
//! images / indexes / Docker 29 style archives, a tiny in-memory registry
//! speaking the distribution API over HTTP on 127.0.0.1, and a tar reader.
//! Everything here builds inputs or reads outputs independently of fast-docker's
//! own transfer code.
#![allow(dead_code)]

use proptest::prelude::*;
use proptest::test_runner::{Config, TestRunner};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

pub const MT_OCI_MANIFEST: &str = "application/vnd.oci.image.manifest.v1+json";
pub const MT_OCI_INDEX: &str = "application/vnd.oci.image.index.v1+json";
pub const MT_DOCKER_MANIFEST: &str = "application/vnd.docker.distribution.manifest.v2+json";
pub const MT_DOCKER_LIST: &str = "application/vnd.docker.distribution.manifest.list.v2+json";

// ---------------------------------------------------------------- isolation

/// Runs `body` in a child test process whose FAST_DOCKER_ROOT is a fresh temp dir
/// (code under test reads `util::root()` from the environment, and tests run
/// in parallel, so the root is never changed in-process).
pub fn isolated(test: &str, body: impl FnOnce()) {
    if std::env::var("FAST_DOCKER_G6B_STORE_TEST").as_deref() == Ok(test) {
        body();
        return;
    }
    let root = std::env::temp_dir().join(format!("fast-docker-g6b-store-{}", crate::util::random_id()));
    std::fs::create_dir_all(&root).unwrap();
    let result = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", test, "--nocapture", "--test-threads=1", "--include-ignored"])
        .env("FAST_DOCKER_G6B_STORE_TEST", test)
        .env("FAST_DOCKER_ROOT", &root)
        .output()
        .unwrap();
    let _ = std::fs::remove_dir_all(&root);
    let out = String::from_utf8_lossy(&result.stdout);
    assert!(result.status.success(), "child case failed: {}\n{}", out, String::from_utf8_lossy(&result.stderr));
    assert!(out.contains("1 passed"), "child ran no test: {}", out);
}

/// Empties the (isolated) store between proptest cases.
pub fn reset_store() {
    let root = crate::util::root();
    assert!(root.starts_with(std::env::temp_dir()), "refusing to reset a non-test root {}", root.display());
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    // An installed store has its directories; a fresh root does not.
    crate::image::init_dirs().unwrap();
}

pub fn runner(cases: u32) -> TestRunner {
    TestRunner::new(Config { cases, failure_persistence: None, ..Config::default() })
}

pub fn scratch(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("fast-docker-g6b-{}-{}", tag, crate::util::random_id()));
    std::fs::create_dir_all(&d).unwrap();
    d
}

pub fn sha(b: &[u8]) -> String {
    format!("sha256:{}", hex::encode(Sha256::digest(b)))
}

// ---------------------------------------------------------------- generated images

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Comp {
    Gzip,
    Zstd,
    Plain,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Style {
    Docker,
    Oci,
}

/// (architecture, variant). The first one is this host's platform.
pub const PLATFORMS: [(&str, Option<&str>); 6] =
    [("amd64", None), ("arm64", Some("v8")), ("arm", Some("v7")), ("386", None), ("s390x", None), ("ppc64le", None)];

/// The platform string `docker image ls --tree` / fast-docker variants use, written
/// from the OCI platform rules (arm64's default variant v8 is implied).
pub fn platform_key(i: usize) -> String {
    match PLATFORMS[i] {
        ("arm64", Some("v8")) => "linux/arm64".into(),
        (a, Some(v)) => format!("linux/{}/{}", a, v),
        (a, None) => format!("linux/{}", a),
    }
}

#[derive(Clone, Debug)]
pub struct ImageSpec {
    pub layers: Vec<(u64, Comp)>,
    pub platform: usize,
    pub style: Style,
    pub nonce: u64,
}

pub struct GenLayer {
    pub tar: Vec<u8>,
    pub diff_id: String,
    pub blob: Vec<u8>,
    pub digest: String,
    pub media_type: String,
}

pub struct GenImage {
    pub platform: usize,
    pub config: Vec<u8>,
    pub config_digest: String,
    pub layers: Vec<GenLayer>,
    pub manifest: Vec<u8>,
    pub manifest_mt: &'static str,
    pub manifest_digest: String,
}

impl std::fmt::Debug for GenImage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Image({} cfg {} manifest {} {} {:?})", platform_key(self.platform), self.config_digest, self.manifest_mt, self.manifest_digest, self.layers)
    }
}

impl std::fmt::Debug for GenIndex {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Index({} {} {:?} {:?})", self.mt, self.digest, self.images, self.attestations)
    }
}

impl std::fmt::Debug for Attestation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Attestation(of {} {})", self.subject, self.digest)
    }
}

impl GenImage {
    pub fn platform_json(&self) -> Value {
        let (a, v) = PLATFORMS[self.platform];
        let mut p = json!({"architecture": a, "os": "linux"});
        if let Some(v) = v {
            p["variant"] = json!(v);
        }
        p
    }
    pub fn descriptor(&self) -> Value {
        json!({"mediaType": self.manifest_mt, "digest": self.manifest_digest, "size": self.manifest.len(), "platform": self.platform_json()})
    }
    pub fn blobs(&self) -> Vec<(String, Vec<u8>)> {
        let mut v = vec![(self.config_digest.clone(), self.config.clone()), (self.manifest_digest.clone(), self.manifest.clone())];
        v.extend(self.layers.iter().map(|l| (l.digest.clone(), l.blob.clone())));
        v
    }
}

impl std::fmt::Debug for GenLayer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Layer({} {} {}B)", self.media_type, self.digest, self.blob.len())
    }
}

pub fn layer_tar(seed: u64) -> Vec<u8> {
    let mut b = tar::Builder::new(Vec::new());
    let mut h = tar::Header::new_gnu();
    h.set_entry_type(tar::EntryType::Directory);
    h.set_mode(0o755);
    h.set_size(0);
    h.set_mtime(0);
    h.set_uid(0);
    h.set_gid(0);
    b.append_data(&mut h, format!("d{}/", seed), std::io::empty()).unwrap();
    for i in 0..(seed % 3 + 1) {
        let data = format!("layer {} file {} {}", seed, i, "x".repeat((seed % 97) as usize));
        let mut h = tar::Header::new_gnu();
        h.set_entry_type(tar::EntryType::Regular);
        h.set_mode(0o644);
        h.set_size(data.len() as u64);
        h.set_mtime(0);
        h.set_uid(0);
        h.set_gid(0);
        b.append_data(&mut h, format!("d{}/f{}", seed, i), data.as_bytes()).unwrap();
    }
    b.into_inner().unwrap()
}

pub fn gen_layer(seed: u64, comp: Comp, style: Style) -> GenLayer {
    let tar = layer_tar(seed);
    let (blob, mt) = match comp {
        Comp::Gzip => {
            let mut e = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
            e.write_all(&tar).unwrap();
            (e.finish().unwrap(), if style == Style::Docker { "application/vnd.docker.image.rootfs.diff.tar.gzip" } else { "application/vnd.oci.image.layer.v1.tar+gzip" })
        }
        Comp::Zstd => (zstd::encode_all(&tar[..], 3).unwrap(), "application/vnd.oci.image.layer.v1.tar+zstd"),
        Comp::Plain => (tar.clone(), if style == Style::Docker { "application/vnd.docker.image.rootfs.diff.tar" } else { "application/vnd.oci.image.layer.v1.tar" }),
    };
    GenLayer { diff_id: sha(&tar), digest: sha(&blob), tar, blob, media_type: mt.into() }
}

/// An image as a registry or `docker save` would carry it. The manifest is
/// pretty-printed with an annotation, so it is never byte-equal to a manifest
/// fast-docker would generate itself.
pub fn gen_image(s: &ImageSpec) -> GenImage {
    // zstd layers only exist in OCI manifests.
    let style = if s.layers.iter().any(|(_, c)| *c == Comp::Zstd) { Style::Oci } else { s.style };
    let layers: Vec<GenLayer> = s.layers.iter().map(|(seed, c)| gen_layer(*seed, *c, style)).collect();
    let (arch, variant) = PLATFORMS[s.platform];
    let mut cfg = json!({
        "architecture": arch,
        "os": "linux",
        "created": "2024-01-02T03:04:05Z",
        "config": {"Env": ["PATH=/usr/bin:/bin"], "Labels": {"nonce": s.nonce.to_string()}},
        "rootfs": {"type": "layers", "diff_ids": layers.iter().map(|l| l.diff_id.clone()).collect::<Vec<_>>()},
        "history": layers.iter().map(|_| json!({"created": "2024-01-02T03:04:05Z", "created_by": "gen"})).collect::<Vec<_>>(),
    });
    if let Some(v) = variant {
        cfg["variant"] = json!(v);
    }
    let config = serde_json::to_vec(&cfg).unwrap();
    let (mt, cmt) = match style {
        Style::Docker => (MT_DOCKER_MANIFEST, "application/vnd.docker.container.image.v1+json"),
        Style::Oci => (MT_OCI_MANIFEST, "application/vnd.oci.image.config.v1+json"),
    };
    let manifest = serde_json::to_vec_pretty(&json!({
        "schemaVersion": 2,
        "mediaType": mt,
        "config": {"mediaType": cmt, "digest": sha(&config), "size": config.len()},
        "layers": layers.iter().map(|l| json!({"mediaType": l.media_type, "digest": l.digest, "size": l.blob.len()})).collect::<Vec<_>>(),
        "annotations": {"org.example.nonce": s.nonce.to_string()},
    }))
    .unwrap();
    GenImage { platform: s.platform, config_digest: sha(&config), config, layers, manifest_digest: sha(&manifest), manifest, manifest_mt: mt }
}

pub fn comp() -> impl Strategy<Value = Comp> {
    prop_oneof![Just(Comp::Gzip), Just(Comp::Zstd), Just(Comp::Plain)]
}

/// Registry-side layers are compressed (gzip or zstd).
pub fn registry_comp() -> impl Strategy<Value = Comp> {
    prop_oneof![Just(Comp::Gzip), Just(Comp::Zstd)]
}

pub fn image_spec(c: BoxedStrategy<Comp>, platform: usize) -> impl Strategy<Value = ImageSpec> {
    (proptest::collection::vec((0u64..1_000_000, c), 0..3), prop_oneof![Just(Style::Docker), Just(Style::Oci)], any::<u64>())
        .prop_map(move |(layers, style, nonce)| ImageSpec { layers, platform, style, nonce })
}

pub struct Attestation {
    pub subject: usize,
    pub manifest: Vec<u8>,
    pub digest: String,
    pub blobs: Vec<(String, Vec<u8>)>,
}

pub struct GenIndex {
    pub images: Vec<GenImage>,
    pub attestations: Vec<Attestation>,
    pub bytes: Vec<u8>,
    pub mt: &'static str,
    pub digest: String,
}

/// An in-toto attestation manifest as BuildKit attaches it.
pub fn gen_attestation(subject: &GenImage, subject_idx: usize, nonce: u64) -> Attestation {
    let statement = serde_json::to_vec(&json!({"_type": "https://in-toto.io/Statement/v0.1", "predicateType": "https://slsa.dev/provenance/v0.2", "subject": [{"digest": {"sha256": subject.manifest_digest.trim_start_matches("sha256:")}}], "nonce": nonce})).unwrap();
    let cfg = serde_json::to_vec(&json!({"architecture": "unknown", "os": "unknown", "config": {}, "rootfs": {"type": "layers", "diff_ids": [sha(&statement)]}})).unwrap();
    let manifest = serde_json::to_vec_pretty(&json!({
        "schemaVersion": 2,
        "mediaType": MT_OCI_MANIFEST,
        "config": {"mediaType": "application/vnd.oci.image.config.v1+json", "digest": sha(&cfg), "size": cfg.len()},
        "layers": [{"mediaType": "application/vnd.in-toto+json", "digest": sha(&statement), "size": statement.len(), "annotations": {"in-toto.io/predicate-type": "https://slsa.dev/provenance/v0.2"}}],
    }))
    .unwrap();
    Attestation { subject: subject_idx, digest: sha(&manifest), blobs: vec![(sha(&cfg), cfg), (sha(&statement), statement)], manifest }
}

/// `order`: a permutation seed for the index entries (attestations may come first).
pub fn gen_index(images: Vec<GenImage>, attest: &[bool], docker_list: bool, order: u64) -> GenIndex {
    let attestations: Vec<Attestation> = if docker_list {
        Vec::new()
    } else {
        images.iter().enumerate().filter(|(i, _)| attest.get(*i).copied().unwrap_or(false)).map(|(i, im)| gen_attestation(im, i, order)).collect()
    };
    let mut entries: Vec<Value> = images.iter().map(|im| im.descriptor()).collect();
    for a in &attestations {
        entries.push(json!({
            "mediaType": MT_OCI_MANIFEST, "digest": a.digest, "size": a.manifest.len(),
            "annotations": {"vnd.docker.reference.digest": images[a.subject].manifest_digest, "vnd.docker.reference.type": "attestation-manifest"},
            "platform": {"architecture": "unknown", "os": "unknown"},
        }));
    }
    let n = entries.len();
    if n > 1 {
        entries.rotate_left((order as usize) % n);
    }
    let mt = if docker_list { MT_DOCKER_LIST } else { MT_OCI_INDEX };
    let bytes = serde_json::to_vec_pretty(&json!({"schemaVersion": 2, "mediaType": mt, "manifests": entries})).unwrap();
    GenIndex { images, attestations, digest: sha(&bytes), bytes, mt }
}

#[derive(Debug)]
pub enum Top {
    Single(GenImage),
    Index(GenIndex),
}

impl Top {
    pub fn digest(&self) -> &str {
        match self {
            Top::Single(i) => &i.manifest_digest,
            Top::Index(x) => &x.digest,
        }
    }
    pub fn bytes(&self) -> &[u8] {
        match self {
            Top::Single(i) => &i.manifest,
            Top::Index(x) => &x.bytes,
        }
    }
    pub fn mt(&self) -> &'static str {
        match self {
            Top::Single(i) => i.manifest_mt,
            Top::Index(x) => x.mt,
        }
    }
    pub fn images(&self) -> Vec<&GenImage> {
        match self {
            Top::Single(i) => vec![i],
            Top::Index(x) => x.images.iter().collect(),
        }
    }
}

// ---------------------------------------------------------------- Docker 29 style archives

#[derive(Debug)]
pub struct ArchiveItem {
    /// Familiar `repo:tag` names (each gets its own index.json entry).
    pub names: Vec<String>,
    pub top: Top,
    /// Per platform image of the top: whether its blobs are in the archive.
    pub present: Vec<bool>,
    /// Whether attestation blobs are in the archive.
    pub attest_present: bool,
    /// `containerd.io/distribution.source.<registry>` = `<repository>` annotations.
    pub sources: Vec<(String, String)>,
}

impl ArchiveItem {
    /// The image `docker load` registers the names to: the first present
    /// platform in PLATFORMS order (the host first).
    pub fn default_image(&self) -> &GenImage {
        let imgs = self.top.images();
        let mut idx: Vec<usize> = (0..imgs.len()).filter(|i| self.present[*i]).collect();
        idx.sort_by_key(|i| imgs[*i].platform);
        imgs[idx[0]]
    }
    pub fn present_images(&self) -> Vec<&GenImage> {
        self.top.images().into_iter().enumerate().filter(|(i, _)| self.present[*i]).map(|(_, im)| im).collect()
    }
}

pub fn full_name(familiar: &str) -> String {
    let (repo, tag) = familiar.rsplit_once(':').unwrap();
    let first = repo.split('/').next().unwrap();
    let full = if repo.contains('/') && (first.contains('.') || first.contains(':') || first == "localhost") {
        repo.to_string()
    } else if repo.contains('/') {
        format!("docker.io/{}", repo)
    } else {
        format!("docker.io/library/{}", repo)
    };
    format!("{}:{}", full, tag)
}

/// The index.json entry Docker 29 writes for one name.
pub fn name_entry(item: &ArchiveItem, name: &str) -> Value {
    let mut ann = json!({"io.containerd.image.name": full_name(name), "org.opencontainers.image.ref.name": name.rsplit_once(':').unwrap().1});
    for (reg, repo) in &item.sources {
        ann[format!("containerd.io/distribution.source.{}", reg)] = json!(repo);
    }
    json!({"mediaType": item.top.mt(), "digest": item.top.digest(), "size": item.top.bytes().len(), "annotations": ann})
}

pub fn build_archive(items: &[ArchiveItem]) -> Vec<u8> {
    let mut blobs: BTreeMap<String, Vec<u8>> = BTreeMap::new();
    let mut index = Vec::new();
    let mut manifest = Vec::new();
    for it in items {
        if let Top::Index(x) = &it.top {
            blobs.insert(x.digest.clone(), x.bytes.clone());
            if it.attest_present {
                for a in &x.attestations {
                    blobs.insert(a.digest.clone(), a.manifest.clone());
                    for (d, b) in &a.blobs {
                        blobs.insert(d.clone(), b.clone());
                    }
                }
            }
        }
        for im in it.present_images() {
            for (d, b) in im.blobs() {
                blobs.insert(d, b);
            }
        }
        for n in &it.names {
            index.push(name_entry(it, n));
        }
        let d = it.default_image();
        manifest.push(json!({
            "Config": format!("blobs/sha256/{}", d.config_digest.trim_start_matches("sha256:")),
            "RepoTags": it.names,
            "Layers": d.layers.iter().map(|l| format!("blobs/sha256/{}", l.digest.trim_start_matches("sha256:"))).collect::<Vec<_>>(),
        }));
    }
    let mut b = tar::Builder::new(Vec::new());
    let add = |b: &mut tar::Builder<Vec<u8>>, path: &str, data: &[u8]| {
        let mut h = tar::Header::new_gnu();
        h.set_entry_type(tar::EntryType::Regular);
        h.set_mode(0o644);
        h.set_size(data.len() as u64);
        h.set_mtime(0);
        h.set_uid(0);
        h.set_gid(0);
        b.append_data(&mut h, path, data).unwrap();
    };
    for (d, data) in &blobs {
        add(&mut b, &format!("blobs/sha256/{}", d.trim_start_matches("sha256:")), data);
    }
    add(&mut b, "index.json", &serde_json::to_vec(&json!({"schemaVersion": 2, "mediaType": MT_OCI_INDEX, "manifests": index})).unwrap());
    add(&mut b, "manifest.json", &serde_json::to_vec(&manifest).unwrap());
    add(&mut b, "oci-layout", br#"{"imageLayoutVersion":"1.0.0"}"#);
    b.into_inner().unwrap()
}

/// Strategy for one archive item: 1..=4 platforms (at least one present),
/// optional attestations, single manifest or index, 1..=2 names, sources.
/// Which tops an archive generator may produce.
#[derive(Clone, Copy, Debug)]
pub struct Kinds {
    /// Flat single-manifest tops.
    pub single: bool,
    /// Docker manifest lists (otherwise OCI indexes only).
    pub docker_list: bool,
    /// At least this many present platforms (indexes only when > 1).
    pub min_present: usize,
}

pub const ANY: Kinds = Kinds { single: true, docker_list: true, min_present: 1 };

pub fn archive_item(idx: usize, layer_comp: BoxedStrategy<Comp>, kinds: Kinds) -> impl Strategy<Value = ArchiveItem> {
    let min = kinds.min_present.max(1);
    let platforms = proptest::sample::subsequence((0..PLATFORMS.len()).collect::<Vec<_>>(), min..=4);
    (platforms, any::<bool>(), any::<bool>(), any::<u64>(), proptest::collection::vec(any::<bool>(), 4), proptest::collection::vec(any::<bool>(), 4), any::<bool>(), 1usize..=2, proptest::collection::vec(0usize..4, 0..3))
        .prop_flat_map(move |(plats, single, docker_list, order, present, attest, attest_present, n_names, sources)| {
            let specs: Vec<BoxedStrategy<ImageSpec>> = plats.iter().map(|p| image_spec(layer_comp.clone(), *p).boxed()).collect();
            (specs, Just((plats, single, docker_list, order, present, attest, attest_present, n_names, sources)))
        })
        .prop_map(move |(specs, (plats, single, docker_list, order, mut present, attest, attest_present, n_names, sources))| {
            let images: Vec<GenImage> = specs.iter().map(gen_image).collect();
            present.truncate(plats.len());
            let mut k = order as usize;
            while present.iter().filter(|p| **p).count() < min {
                let i = k % plats.len();
                present[i] = true;
                k += 1;
            }
            let top = if kinds.single && single && images.len() == 1 {
                Top::Single(images.into_iter().next().unwrap())
            } else {
                Top::Index(gen_index(images, &attest, kinds.docker_list && docker_list, order))
            };
            let reg = ["docker.io", "ghcr.io", "127.0.0.1:5000", "registry.example.com"];
            let sources = sources.into_iter().collect::<BTreeSet<_>>().into_iter().map(|r| {
                let repo = if r == 0 { format!("library/img{}", idx) } else { format!("team/img{}", idx) };
                (reg[r].to_string(), repo)
            }).collect();
            let repos = [format!("img{}", idx), format!("team/img{}", idx), format!("ghcr.io/o/img{}", idx)];
            let names = (0..n_names).map(|k| format!("{}:t{}", repos[(order as usize + k) % 3], k)).collect();
            ArchiveItem { names, top, present, attest_present, sources }
        })
}

// ---------------------------------------------------------------- tar reading

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Entry {
    File(Vec<u8>),
    Dir,
    Symlink(String),
    Hardlink(String),
    Other,
}

/// Every entry in archive order (duplicates kept).
pub fn read_tar(bytes: &[u8]) -> Vec<(String, Entry, u32)> {
    let mut ar = tar::Archive::new(bytes);
    let mut out = Vec::new();
    for e in ar.entries().unwrap() {
        let mut e = e.unwrap();
        let path = e.path().unwrap().to_string_lossy().trim_end_matches('/').trim_start_matches("./").to_string();
        let mode = e.header().mode().unwrap_or(0);
        let kind = match e.header().entry_type() {
            tar::EntryType::Regular => {
                let mut v = Vec::new();
                e.read_to_end(&mut v).unwrap();
                Entry::File(v)
            }
            tar::EntryType::Directory => Entry::Dir,
            tar::EntryType::Symlink => Entry::Symlink(e.link_name().unwrap().unwrap().to_string_lossy().into()),
            tar::EntryType::Link => Entry::Hardlink(e.link_name().unwrap().unwrap().to_string_lossy().into()),
            _ => Entry::Other,
        };
        out.push((path, kind, mode));
    }
    out
}

pub fn tar_files(bytes: &[u8]) -> BTreeMap<String, Vec<u8>> {
    read_tar(bytes).into_iter().filter_map(|(p, e, _)| match e {
        Entry::File(b) => Some((p, b)),
        _ => None,
    }).collect()
}

// ---------------------------------------------------------------- mini registry

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fault {
    /// 401 with a Bearer challenge; the token endpoint issues a token, and the
    /// retried request is refused again (a private or missing repository).
    Unauthorized,
    Status(u16),
}

#[derive(Default)]
pub struct RegState {
    pub blobs: HashMap<String, Vec<u8>>,
    /// (repository, tag or digest) -> (media type, bytes)
    pub manifests: HashMap<(String, String), (String, Vec<u8>)>,
    /// Fault answered to manifest GET/HEAD requests.
    pub manifest_fault: Option<Fault>,
    /// Manifest PUTs in order: (repository, reference, media type, bytes).
    pub puts: Vec<(String, String, String, Vec<u8>)>,
    pub requests: Vec<String>,
    uploads: u64,
}

pub struct MiniRegistry {
    pub host: String,
    pub state: Arc<Mutex<RegState>>,
    stop: Arc<std::sync::atomic::AtomicBool>,
}

impl MiniRegistry {
    pub fn start() -> MiniRegistry {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let host = l.local_addr().unwrap().to_string();
        let state: Arc<Mutex<RegState>> = Arc::default();
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (st, sp, h) = (state.clone(), stop.clone(), host.clone());
        std::thread::spawn(move || {
            for c in l.incoming() {
                if sp.load(std::sync::atomic::Ordering::SeqCst) {
                    break;
                }
                let Ok(c) = c else { continue };
                let (st, h) = (st.clone(), h.clone());
                std::thread::spawn(move || {
                    let _ = serve(c, &st, &h);
                });
            }
        });
        MiniRegistry { host, state, stop }
    }

    pub fn put_blob(&self, b: &[u8]) {
        self.state.lock().unwrap().blobs.insert(sha(b), b.to_vec());
    }

    pub fn put_manifest(&self, repo: &str, reference: &str, mt: &str, bytes: &[u8]) {
        let mut s = self.state.lock().unwrap();
        s.manifests.insert((repo.into(), reference.into()), (mt.into(), bytes.to_vec()));
        s.manifests.insert((repo.into(), sha(bytes)), (mt.into(), bytes.to_vec()));
    }

    pub fn put_image(&self, repo: &str, im: &GenImage) {
        for (_, b) in im.blobs() {
            self.put_blob(&b);
        }
        self.put_manifest(repo, &im.manifest_digest, im.manifest_mt, &im.manifest);
    }

    /// Publishes `top` (and every blob below it) as `repo:tag`.
    pub fn publish(&self, repo: &str, tag: &str, top: &Top) {
        match top {
            Top::Single(im) => self.put_image(repo, im),
            Top::Index(x) => {
                for im in &x.images {
                    self.put_image(repo, im);
                }
                for a in &x.attestations {
                    for (_, b) in &a.blobs {
                        self.put_blob(b);
                    }
                    self.put_manifest(repo, &a.digest, MT_OCI_MANIFEST, &a.manifest);
                }
            }
        }
        self.put_manifest(repo, tag, top.mt(), top.bytes());
    }

    pub fn manifest(&self, repo: &str, reference: &str) -> Option<(String, Vec<u8>)> {
        self.state.lock().unwrap().manifests.get(&(repo.to_string(), reference.to_string())).cloned()
    }

    pub fn tags(&self, repo: &str) -> BTreeSet<String> {
        self.state.lock().unwrap().manifests.keys().filter(|(r, t)| r == repo && !t.starts_with("sha256:")).map(|(_, t)| t.clone()).collect()
    }
}

impl Drop for MiniRegistry {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::SeqCst);
        let _ = TcpStream::connect(&self.host);
    }
}

fn respond(c: &mut TcpStream, code: u16, headers: &[(&str, String)], body: &[u8], head: bool) -> std::io::Result<()> {
    let mut s = format!("HTTP/1.1 {} X\r\nContent-Length: {}\r\nConnection: close\r\n", code, body.len());
    for (k, v) in headers {
        s.push_str(&format!("{}: {}\r\n", k, v));
    }
    s.push_str("\r\n");
    c.write_all(s.as_bytes())?;
    if !head {
        c.write_all(body)?;
    }
    c.flush()
}

fn error_body(code: &str, msg: &str) -> Vec<u8> {
    serde_json::to_vec(&json!({"errors": [{"code": code, "message": msg}]})).unwrap()
}

fn serve(c: TcpStream, st: &Mutex<RegState>, host: &str) -> std::io::Result<()> {
    let mut r = BufReader::new(c.try_clone()?);
    let mut c = c;
    let mut line = String::new();
    r.read_line(&mut line)?;
    let mut parts = line.split_whitespace();
    let (method, target) = (parts.next().unwrap_or("").to_string(), parts.next().unwrap_or("").to_string());
    let mut len = 0usize;
    let mut auth = String::new();
    loop {
        let mut h = String::new();
        r.read_line(&mut h)?;
        let h = h.trim_end();
        if h.is_empty() {
            break;
        }
        if let Some((k, v)) = h.split_once(':') {
            match k.to_ascii_lowercase().as_str() {
                "content-length" => len = v.trim().parse().unwrap_or(0),
                "authorization" => auth = v.trim().to_string(),
                _ => {}
            }
        }
    }
    let mut body = vec![0u8; len];
    r.read_exact(&mut body)?;
    let head = method == "HEAD";
    let (path, query) = target.split_once('?').unwrap_or((&target, ""));
    st.lock().unwrap().requests.push(format!("{} {}", method, target));
    if path == "/token" {
        return respond(&mut c, 200, &[], br#"{"token":"t0k"}"#, head);
    }
    let Some(rest) = path.strip_prefix("/v2/") else { return respond(&mut c, 404, &[], b"", head) };
    if rest.is_empty() {
        return respond(&mut c, 200, &[], b"{}", head);
    }
    let mut s = st.lock().unwrap();
    if let Some((repo, reference)) = rest.rsplit_once("/manifests/") {
        if method == "PUT" {
            let mt = String::new();
            let d = sha(&body);
            let mt = serde_json::from_slice::<Value>(&body).ok().and_then(|v| v["mediaType"].as_str().map(String::from)).unwrap_or(mt);
            s.puts.push((repo.into(), reference.into(), mt.clone(), body.clone()));
            s.manifests.insert((repo.into(), reference.into()), (mt.clone(), body.clone()));
            s.manifests.insert((repo.into(), d.clone()), (mt, body));
            drop(s);
            return respond(&mut c, 201, &[("Docker-Content-Digest", d)], b"", false);
        }
        match s.manifest_fault {
            Some(Fault::Unauthorized) => {
                let challenge = format!("Bearer realm=\"http://{}/token\",service=\"mini\"", host);
                drop(s);
                let _ = auth;
                return respond(&mut c, 401, &[("WWW-Authenticate", challenge)], &error_body("UNAUTHORIZED", "authentication required"), head);
            }
            Some(Fault::Status(code)) => {
                drop(s);
                return respond(&mut c, code, &[], &error_body("FAULT", &format!("injected fault {}", code)), head);
            }
            None => {}
        }
        return match s.manifests.get(&(repo.to_string(), reference.to_string())).cloned() {
            Some((mt, b)) => {
                drop(s);
                respond(&mut c, 200, &[("Content-Type", mt), ("Docker-Content-Digest", sha(&b))], &b, head)
            }
            None => {
                drop(s);
                respond(&mut c, 404, &[], &error_body("MANIFEST_UNKNOWN", "manifest unknown"), head)
            }
        };
    }
    if let Some(repo) = rest.strip_suffix("/tags/list") {
        let mut tags: Vec<String> = s.manifests.keys().filter(|(r, t)| r == repo && !t.starts_with("sha256:")).map(|(_, t)| t.clone()).collect();
        tags.sort();
        drop(s);
        if tags.is_empty() {
            return respond(&mut c, 404, &[], &error_body("NAME_UNKNOWN", "repository name not known to registry"), head);
        }
        return respond(&mut c, 200, &[("Content-Type", "application/json".into())], &serde_json::to_vec(&json!({"name": repo, "tags": tags})).unwrap(), head);
    }
    if let Some((repo, _)) = rest.split_once("/blobs/uploads/") {
        if method == "POST" {
            s.uploads += 1;
            let loc = format!("/v2/{}/blobs/uploads/u{}", repo, s.uploads);
            drop(s);
            return respond(&mut c, 202, &[("Location", loc)], b"", false);
        }
        let digest = query.split('&').find_map(|kv| kv.strip_prefix("digest=")).unwrap_or("").replace("%3A", ":");
        if sha(&body) != digest {
            drop(s);
            return respond(&mut c, 400, &[], &error_body("DIGEST_INVALID", "digest mismatch"), false);
        }
        s.blobs.insert(digest.clone(), body);
        drop(s);
        return respond(&mut c, 201, &[("Docker-Content-Digest", digest)], b"", false);
    }
    if let Some((_, digest)) = rest.rsplit_once("/blobs/") {
        return match s.blobs.get(digest).cloned() {
            Some(b) => {
                drop(s);
                respond(&mut c, 200, &[("Content-Type", "application/octet-stream".into())], &b, head)
            }
            None => {
                drop(s);
                respond(&mut c, 404, &[], &error_body("BLOB_UNKNOWN", "blob unknown"), head)
            }
        };
    }
    drop(s);
    respond(&mut c, 404, &[], b"", head)
}

/// Reads the persisted store state independently of fast-docker's accessors.
pub fn store_json(rel: &str) -> Value {
    let p = crate::util::root().join("image").join(rel);
    std::fs::read(&p).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or(Value::Null)
}

pub fn store_has_blob(digest: &str) -> bool {
    let p = crate::util::root().join("image/blobs/sha256").join(digest.trim_start_matches("sha256:"));
    std::fs::read(&p).map(|b| sha(&b) == digest).unwrap_or(false)
}

pub fn meta_files() -> Vec<(String, Value)> {
    let dir = crate::util::root().join("image/meta");
    let mut out = Vec::new();
    for e in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
        let v: Value = serde_json::from_slice(&std::fs::read(e.path()).unwrap()).unwrap();
        out.push((format!("sha256:{}", e.file_name().to_string_lossy()), v));
    }
    out
}

pub fn path_str(p: &Path) -> String {
    p.to_string_lossy().into_owned()
}
