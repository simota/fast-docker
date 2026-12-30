use crate::reference::Reference;
use crate::registry::{self, Registry};
use crate::util;
use anyhow::{anyhow, bail, Context, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct RunConfig {
    #[serde(rename = "User", default, skip_serializing_if = "String::is_empty")]
    pub user: String,
    #[serde(rename = "ExposedPorts", default, skip_serializing_if = "Option::is_none")]
    pub exposed_ports: Option<BTreeMap<String, serde_json::Value>>,
    #[serde(rename = "Env", default, skip_serializing_if = "Option::is_none")]
    pub env: Option<Vec<String>>,
    #[serde(rename = "Entrypoint", default, skip_serializing_if = "Option::is_none")]
    pub entrypoint: Option<Vec<String>>,
    #[serde(rename = "Cmd", default, skip_serializing_if = "Option::is_none")]
    pub cmd: Option<Vec<String>>,
    #[serde(rename = "Volumes", default, skip_serializing_if = "Option::is_none")]
    pub volumes: Option<BTreeMap<String, serde_json::Value>>,
    #[serde(rename = "WorkingDir", default, skip_serializing_if = "String::is_empty")]
    pub working_dir: String,
    #[serde(rename = "Labels", default, skip_serializing_if = "Option::is_none")]
    pub labels: Option<BTreeMap<String, String>>,
    #[serde(rename = "StopSignal", default, skip_serializing_if = "Option::is_none")]
    pub stop_signal: Option<String>,
    #[serde(rename = "Shell", default, skip_serializing_if = "Option::is_none")]
    pub shell: Option<Vec<String>>,
    #[serde(rename = "Healthcheck", default, skip_serializing_if = "Option::is_none")]
    pub healthcheck: Option<serde_json::Value>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, serde_json::Value>,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct RootFs {
    #[serde(rename = "type")]
    pub kind: String,
    pub diff_ids: Vec<String>,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct History {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_by: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub comment: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub empty_layer: bool,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct ImageConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub author: Option<String>,
    #[serde(default)]
    pub architecture: String,
    #[serde(default)]
    pub os: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub variant: Option<String>,
    #[serde(default)]
    pub config: RunConfig,
    #[serde(default)]
    pub rootfs: RootFs,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub history: Vec<History>,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct ImageMeta {
    pub id: String,
    #[serde(default)]
    pub repo_digests: Vec<String>,
    #[serde(default)]
    pub size: u64,
    #[serde(default)]
    pub parent: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub descriptor: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub manifest_descriptor: Option<serde_json::Value>,
}

#[derive(Serialize, Deserialize, Default)]
struct Repositories {
    tags: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    variants: BTreeMap<String, BTreeMap<String, String>>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    indexes: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    descriptors: BTreeMap<String, (serde_json::Value, serde_json::Value)>,
}

pub struct Image {
    pub id: String,
    pub config: ImageConfig,
    pub meta: ImageMeta,
    pub tags: Vec<String>,
    pub variant_of: Vec<String>,
    pub index_id: Option<String>,
    pub ref_key: Option<String>,
}

impl Image {
    pub fn display_id(&self) -> &str {
        self.index_id.as_deref().unwrap_or(&self.id)
    }
    pub fn dangling(&self) -> bool {
        self.tags.is_empty() && self.variant_of.is_empty()
    }
    pub fn listed(&self) -> bool {
        if !self.tags.is_empty() && self.tags.iter().all(|t| t.starts_with(crate::sbom::INTERNAL_PREFIX)) {
            return false;
        }
        !self.tags.is_empty() || self.variant_of.is_empty()
    }
    pub fn short_id(&self) -> &str {
        &self.display_id()[7..19]
    }
    pub fn layer_dirs(&self) -> Vec<PathBuf> {
        self.config
            .rootfs
            .diff_ids
            .iter()
            .map(|d| layer_dir(d))
            .collect()
    }
    pub fn overlay_lowers(&self) -> Vec<String> {
        let mut seen = std::collections::HashSet::new();
        self.config.rootfs.diff_ids.iter().rev().map(|d| d.trim_start_matches("sha256:").to_string()).filter(|d| seen.insert(d.clone())).collect()
    }
    pub fn created_nanos(&self) -> i128 {
        self.config
            .created
            .as_deref()
            .and_then(util::parse_rfc3339)
            .unwrap_or(0)
    }
}

fn image_root() -> PathBuf {
    util::root().join("image")
}

fn blob_path(digest: &str) -> PathBuf {
    image_root()
        .join("blobs/sha256")
        .join(digest.trim_start_matches("sha256:"))
}

pub fn layers_root() -> PathBuf {
    image_root().join("layers")
}

pub fn layer_dir(diff_id: &str) -> PathBuf {
    layers_root().join(diff_id.trim_start_matches("sha256:"))
}

fn meta_path(id: &str) -> PathBuf {
    image_root().join("meta").join(id.trim_start_matches("sha256:"))
}

fn repos_path() -> PathBuf {
    image_root().join("repositories.json")
}

fn lock() -> Result<util::FileLock> {
    util::lock_file(&image_root().join(".lock"))
}

pub fn init_dirs() -> Result<()> {
    for d in ["blobs/sha256", "layers", "meta", "tmp"] {
        fs::create_dir_all(image_root().join(d))?;
    }
    Ok(())
}

fn load_repos() -> Repositories {
    util::read_json(&repos_path()).unwrap_or_default()
}

fn save_repos(r: &Repositories) -> Result<()> {
    util::write_json(&repos_path(), r)
}

pub fn store_blob(data: &[u8]) -> Result<String> {
    let digest = format!("sha256:{}", hex::encode(Sha256::digest(data)));
    let p = blob_path(&digest);
    if !p.exists() {
        fs::create_dir_all(p.parent().unwrap())?;
        util::write_atomic(&p, data)?;
    }
    Ok(digest)
}

pub fn read_blob(digest: &str) -> Result<Vec<u8>> {
    fs::read(blob_path(digest)).with_context(|| format!("blob {} not found", digest))
}

pub fn load(id: &str) -> Result<Image> {
    let config: ImageConfig = serde_json::from_slice(&read_blob(id)?)?;
    let meta: ImageMeta = util::read_json(&meta_path(id)).unwrap_or_else(|_| ImageMeta {
        id: id.to_string(),
        ..Default::default()
    });
    let repos = load_repos();
    let tags: Vec<String> = repos
        .tags
        .iter()
        .filter(|(_, v)| v.as_str() == id)
        .map(|(k, _)| k.clone())
        .collect();
    let variant_of = repos.variants.iter().filter(|(_, m)| m.values().any(|v| v == id)).map(|(k, _)| k.clone()).collect();
    let index_id = tags
        .iter()
        .find_map(|t| repos.descriptors.get(t).and_then(|(d, _)| d["digest"].as_str().map(String::from)))
        .or_else(|| tags.iter().find_map(|t| repos.indexes.get(t).cloned()))
        .or_else(|| meta.descriptor.as_ref().and_then(|d| d["digest"].as_str().map(String::from)));
    Ok(Image { id: id.to_string(), config, meta, tags, variant_of, index_id, ref_key: None })
}

pub fn list() -> Result<Vec<Image>> {
    let mut out = Vec::new();
    if let Ok(rd) = fs::read_dir(image_root().join("meta")) {
        for e in rd.flatten() {
            let id = format!("sha256:{}", e.file_name().to_string_lossy());
            if let Ok(img) = load(&id) {
                out.push(img);
            }
        }
    }
    out.sort_by_key(|i| std::cmp::Reverse(i.created_nanos()));
    Ok(out)
}

pub fn resolve(name: &str) -> Result<Option<String>> {
    let repos = load_repos();
    if let Ok(r) = Reference::parse(name) {
        if let Some(key) = r.tagged_key() {
            if let Some(id) = repos.tags.get(&key) {
                return Ok(Some(id.clone()));
            }
        }
        if let Some(d) = &r.digest {
            let want = format!("{}@{}", r.familiar_name(), d);
            for img in list()? {
                if img.meta.repo_digests.iter().any(|x| x == &want) {
                    return Ok(Some(img.id));
                }
            }
        }
    }
    let hexpart = name.trim_start_matches("sha256:");
    if hexpart.len() >= 4 && hexpart.chars().all(|c| c.is_ascii_hexdigit()) {
        let hits: Vec<&String> = repos
            .indexes
            .iter()
            .filter(|(_, d)| d.trim_start_matches("sha256:").starts_with(hexpart))
            .map(|(k, _)| k)
            .chain(repos.descriptors.iter().filter(|(_, (d, _))| d["digest"].as_str().unwrap_or_default().trim_start_matches("sha256:").starts_with(hexpart)).map(|(k, _)| k))
            .collect();
        if let Some(key) = hits.first() {
            if let Some(id) = repos.tags.get(*key) {
                return Ok(Some(id.clone()));
            }
        }
        let mut found = Vec::new();
        if let Ok(rd) = fs::read_dir(image_root().join("meta")) {
            for e in rd.flatten() {
                let n = e.file_name().to_string_lossy().to_string();
                if n.starts_with(hexpart) {
                    found.push(n);
                }
            }
        }
        if found.len() == 1 {
            return Ok(Some(format!("sha256:{}", found[0])));
        }
        if found.len() > 1 {
            bail!("ambiguous image id prefix {}", name);
        }
    }
    Ok(None)
}

pub fn has_named_descriptor(name: &str) -> bool {
    Reference::parse(name).ok().and_then(|r| r.tagged_key()).is_some_and(|k| load_repos().descriptors.contains_key(&k))
}

pub fn copy_descriptors(source: &str, target: &str) -> Result<()> {
    let key = |n: &str| Reference::parse(n).ok().and_then(|r| r.tagged_key());
    let (Some(src), Some(dst)) = (key(source), key(target)) else { return Ok(()) };
    let _l = lock()?;
    let mut repos = load_repos();
    if let Some(d) = repos.descriptors.get(&src).cloned() {
        repos.descriptors.insert(dst, d);
        save_repos(&repos)?;
    }
    Ok(())
}

pub fn tag(id: &str, target: &str) -> Result<()> {
    let r = Reference::parse(target)?;
    let key = r
        .tagged_key()
        .ok_or_else(|| anyhow!("refusing to create a tag with a digest reference"))?;
    let _l = lock()?;
    let mut repos = load_repos();
    if repos.tags.insert(key.clone(), id.to_string()).as_deref() != Some(id) {
        repos.descriptors.remove(&key);
    }
    if repos.variants.get(&key).map(|m| !m.values().any(|v| v == id)).unwrap_or(false) {
        repos.variants.remove(&key);
        repos.indexes.remove(&key);
    }
    let source = repos.indexes.keys().find(|k| **k != key && repos.tags.get(*k).map(|v| v == id).unwrap_or(false)).cloned();
    if let Some(src) = source.filter(|_| !repos.variants.contains_key(&key)) {
        if let (Some(v), Some(ix)) = (repos.variants.get(&src).cloned(), repos.indexes.get(&src).cloned()) {
            repos.variants.insert(key.clone(), v);
            repos.indexes.insert(key.clone(), ix);
        }
    }
    save_repos(&repos)?;
    crate::events::emit("image", "tag", id, &[("name", &key)]);
    Ok(())
}

pub fn platform_string(cfg: &ImageConfig) -> String {
    let os = if cfg.os.is_empty() { "linux" } else { cfg.os.as_str() };
    match cfg.variant.as_deref() {
        Some(v) if !(cfg.architecture == "arm64" && v == "v8") => format!("{}/{}/{}", os, cfg.architecture, v),
        _ => format!("{}/{}", os, cfg.architecture),
    }
}

pub fn platform_matches(cfg: &ImageConfig, platform: &str) -> bool {
    let (arch, variant) = parse_platform(Some(platform));
    let norm = |a: &str, v: Option<&str>| match (a, v) {
        ("arm64", Some("v8")) => None,
        (_, v) => v.map(String::from),
    };
    cfg.architecture == arch && (variant.is_none() || norm(&arch, variant.as_deref()) == norm(&cfg.architecture, cfg.variant.as_deref()))
}

pub fn variants(name: &str) -> BTreeMap<String, String> {
    let Some(key) = Reference::parse(name).ok().and_then(|r| r.tagged_key()) else { return BTreeMap::new() };
    load_repos().variants.get(&key).cloned().unwrap_or_default()
}

pub fn set_variants(name: &str, default_id: &str, variants: BTreeMap<String, String>) -> Result<()> {
    let key = Reference::parse(name)?.tagged_key().ok_or_else(|| anyhow!("refusing to create a tag with a digest reference"))?;
    let ids: Vec<String> = variants.values().cloned().collect();
    let (_, index) = crate::transfer::index_for(&ids)?;
    let index_id = store_blob(&index)?;
    {
        let _l = lock()?;
        let mut repos = load_repos();
        repos.tags.insert(key.clone(), default_id.to_string());
        repos.variants.insert(key.clone(), variants);
        repos.indexes.insert(key.clone(), index_id);
        save_repos(&repos)?;
    }
    crate::events::emit("image", "tag", default_id, &[("name", &key)]);
    Ok(())
}

pub fn resolve_platform(name: &str, platform: Option<&str>) -> Result<Option<String>> {
    let id = resolve(name)?;
    let Some(p) = platform else { return Ok(id) };
    if let Some(id) = &id {
        if load(id).map(|i| platform_matches(&i.config, p)).unwrap_or(false) {
            return Ok(Some(id.clone()));
        }
    }
    for vid in variants(name).values() {
        if load(vid).map(|i| platform_matches(&i.config, p)).unwrap_or(false) {
            return Ok(Some(vid.clone()));
        }
    }
    Ok(None)
}

pub fn untag(key: &str) -> Result<bool> {
    untag_in(&util::root(), key, |action, id, attrs| crate::events::emit("image", action, id, attrs))
}

fn untag_in(root: &Path, key: &str, mut emit: impl FnMut(&str, &str, &[(&str, &str)])) -> Result<bool> {
    let image_dir = root.join("image");
    let _l = util::lock_file(&image_dir.join(".lock"))?;
    let repos_path = image_dir.join("repositories.json");
    let mut repos: Repositories = util::read_json_optional(&repos_path)?.unwrap_or_default();
    let removed = repos.tags.remove(key);
    let children: Vec<String> = repos.variants.remove(key).map(|m| m.into_values().collect()).unwrap_or_default();
    repos.indexes.remove(key);
    repos.descriptors.remove(key);
    let children = unreferenced_children(&repos, children, removed.as_deref(), &root.join("containers"))?;
    util::write_json(&repos_path, &repos)?;
    drop_unreferenced(&image_dir, children, &mut emit);
    if let Some(id) = &removed {
        emit("untag", id, &[("name", key)]);
    }
    let removed = removed.is_some();
    Ok(removed)
}

/// Decide which variant images can be removed before publishing repository
/// changes. A failed container read cannot turn an in-use image into garbage.
/// Ordinary tags and variants still referenced elsewhere need no store scan.
fn unreferenced_children(repos: &Repositories, children: Vec<String>, keep: Option<&str>, containers: &Path) -> Result<Vec<String>> {
    let candidates: Vec<_> = children.into_iter().filter(|child| {
        Some(child.as_str()) != keep
            && !repos.tags.values().any(|v| v == child)
            && !repos.variants.values().any(|m| m.values().any(|v| v == child))
    }).collect();
    if candidates.is_empty() {
        return Ok(candidates);
    }
    let in_use: std::collections::HashSet<_> = crate::container::list_all_in(containers)?.into_iter().map(|c| c.spec.image_id).collect();
    Ok(candidates.into_iter().filter(|child| !in_use.contains(child)).collect())
}

fn drop_unreferenced(image_dir: &Path, children: Vec<String>, emit: &mut impl FnMut(&str, &str, &[(&str, &str)])) {
    for child in children {
        let _ = fs::remove_file(image_dir.join("meta").join(child.trim_start_matches("sha256:")));
        let _ = fs::remove_file(image_dir.join("blobs/sha256").join(child.trim_start_matches("sha256:")));
        emit("delete", &child, &[]);
    }
}

pub fn delete(id: &str) -> Result<()> {
    delete_in(&util::root(), id, |action, id, attrs| crate::events::emit("image", action, id, attrs))
}

fn delete_in(root: &Path, id: &str, mut emit: impl FnMut(&str, &str, &[(&str, &str)])) -> Result<()> {
    let image_dir = root.join("image");
    let _l = util::lock_file(&image_dir.join(".lock"))?;
    let repos_path = image_dir.join("repositories.json");
    let mut repos: Repositories = util::read_json_optional(&repos_path)?.unwrap_or_default();
    let children: Vec<String> = repos.variants.iter().filter(|(k, _)| repos.tags.get(*k).map(|v| v == id).unwrap_or(false)).flat_map(|(_, m)| m.values().cloned()).filter(|c| c != id).collect();
    repos.tags.retain(|_, v| v != id);
    for m in repos.variants.values_mut() {
        m.retain(|_, v| v != id);
    }
    repos.variants.retain(|k, m| !m.is_empty() && repos.tags.contains_key(k));
    let keep: Vec<String> = repos.variants.keys().cloned().collect();
    repos.indexes.retain(|k, _| keep.contains(k));
    let tags = &repos.tags;
    repos.descriptors.retain(|k, _| tags.contains_key(k));
    let children = unreferenced_children(&repos, children, None, &root.join("containers"))?;
    util::write_json(&repos_path, &repos)?;
    drop_unreferenced(&image_dir, children, &mut emit);
    let _ = fs::remove_file(image_dir.join("meta").join(id.trim_start_matches("sha256:")));
    let _ = fs::remove_file(image_dir.join("blobs/sha256").join(id.trim_start_matches("sha256:")));
    emit("delete", id, &[]);
    Ok(())
}

pub fn gc_layers() -> Result<u64> {
    let mut used = std::collections::HashSet::new();
    used.insert("empty".to_string());
    for d in crate::managed::in_use_layers() {
        used.insert(d.trim_start_matches("sha256:").to_string());
    }
    for d in crate::build::cached_layers() {
        used.insert(d.trim_start_matches("sha256:").to_string());
    }
    for img in list()? {
        for d in img.config.rootfs.diff_ids {
            used.insert(d.trim_start_matches("sha256:").to_string());
        }
    }
    let mut freed = 0;
    if let Ok(rd) = fs::read_dir(layers_root()) {
        for e in rd.flatten() {
            let n = e.file_name().to_string_lossy().to_string();
            if let Some((stem, _)) = n.split_once('.') {
                if !used.contains(stem) {
                    let _ = fs::remove_file(e.path());
                }
                continue;
            }
            if !used.contains(&n) {
                freed += util::dir_size(&e.path());
                remove_tree(&e.path())?;
            }
        }
    }
    Ok(freed)
}

pub fn remove_tree(p: &Path) -> Result<()> {
    match fs::remove_dir_all(p) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(_) => {
            make_writable(p);
            fs::remove_dir_all(p).with_context(|| format!("remove {}", p.display()))
        }
    }
}

fn make_writable(p: &Path) {
    use std::os::unix::fs::PermissionsExt;
    if let Ok(md) = fs::symlink_metadata(p) {
        if md.is_dir() {
            let _ = fs::set_permissions(p, fs::Permissions::from_mode(0o755));
            if let Ok(rd) = fs::read_dir(p) {
                for e in rd.flatten() {
                    make_writable(&e.path());
                }
            }
        }
    }
}

pub fn register(config_bytes: &[u8], repo_digest: Option<String>, tag_name: Option<&str>) -> Result<String> {
    let id = store_blob(config_bytes)?;
    let config: ImageConfig = serde_json::from_slice(config_bytes)?;
    let size = config
        .rootfs
        .diff_ids
        .iter()
        .map(|d| layer_size(d))
        .sum();
    let _l = lock()?;
    let mut meta: ImageMeta = util::read_json(&meta_path(&id)).unwrap_or_default();
    meta.id = id.clone();
    meta.size = size;
    if let Some(d) = repo_digest {
        if !meta.repo_digests.contains(&d) {
            meta.repo_digests.push(d);
        }
    }
    util::write_json(&meta_path(&id), &meta)?;
    if let Some(t) = tag_name {
        let mut repos = load_repos();
        repos.tags.insert(t.to_string(), id.clone());
        save_repos(&repos)?;
    }
    Ok(id)
}

pub enum SameDigest {
    Keep,
    Replace,
}

pub fn set_descriptors(id: &str, key: Option<String>, descriptor: serde_json::Value, manifest_descriptor: serde_json::Value, same_digest: SameDigest) -> Result<()> {
    let _l = lock()?;
    let mut meta: ImageMeta = util::read_json(&meta_path(id))?;
    if meta.descriptor.is_none() || key.is_none() {
        meta.descriptor = Some(descriptor.clone());
        meta.manifest_descriptor = Some(manifest_descriptor.clone());
        util::write_json(&meta_path(id), &meta)?;
    }
    if let Some(k) = key {
        let mut repos = load_repos();
        if matches!(same_digest, SameDigest::Keep) && repos.descriptors.get(&k).is_some_and(|(d, _)| d["digest"] == descriptor["digest"]) {
            return Ok(());
        }
        repos.descriptors.insert(k, (descriptor, manifest_descriptor));
        save_repos(&repos)?;
    }
    Ok(())
}

fn platform_descriptor(cfg: &ImageConfig) -> serde_json::Value {
    let mut p = serde_json::json!({"architecture": cfg.architecture, "os": cfg.os});
    if let Some(v) = cfg.variant.as_deref().filter(|v| !v.is_empty()) {
        p["variant"] = serde_json::json!(v);
    }
    p
}

impl Image {
    fn local_manifest(&self) -> serde_json::Value {
        let config_size = fs::metadata(blob_path(&self.id)).map(|m| m.len()).unwrap_or(0);
        let layers: Vec<serde_json::Value> = self
            .config
            .rootfs
            .diff_ids
            .iter()
            .map(|d| match layer_blob_info(d) {
                Some(b) => serde_json::json!({"mediaType": b.media_type, "digest": b.digest, "size": b.size}),
                None => serde_json::json!({"mediaType": "application/vnd.oci.image.layer.v1.tar", "digest": d, "size": layer_size(d)}),
            })
            .collect();
        let manifest = serde_json::json!({
            "schemaVersion": 2,
            "mediaType": registry::MT_OCI_MANIFEST,
            "config": {"mediaType": "application/vnd.oci.image.config.v1+json", "digest": self.id, "size": config_size},
            "layers": layers,
        });
        let bytes = serde_json::to_vec(&manifest).unwrap_or_default();
        serde_json::json!({"mediaType": registry::MT_OCI_MANIFEST, "digest": format!("sha256:{}", hex::encode(Sha256::digest(&bytes))), "size": bytes.len()})
    }

    pub fn with_ref(mut self, name: &str) -> Image {
        self.ref_key = Reference::parse(name).ok().and_then(|r| r.tagged_key()).filter(|k| self.tags.contains(k));
        if let Some(k) = &self.ref_key {
            let repos = load_repos();
            if let Some(d) = repos.descriptors.get(k).and_then(|(d, _)| d["digest"].as_str()).or(repos.indexes.get(k).map(String::as_str)) {
                self.index_id = Some(d.to_string());
            }
        }
        self
    }

    fn named_descriptors(&self) -> Option<(serde_json::Value, serde_json::Value)> {
        self.ref_key.as_ref().or(self.tags.first()).and_then(|k| load_repos().descriptors.get(k).cloned())
    }

    pub fn original_manifest(&self) -> Option<(String, Vec<u8>)> {
        let d = self.manifest_descriptor();
        let bytes = read_blob(d["digest"].as_str()?).ok()?;
        let m: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
        if m["config"]["digest"] != self.id.as_str() {
            return None;
        }
        let layers = m["layers"].as_array()?;
        if layers.len() != self.config.rootfs.diff_ids.len() {
            return None;
        }
        for (l, diff_id) in layers.iter().zip(&self.config.rootfs.diff_ids) {
            let _ = recover_layer_blob(diff_id);
            if layer_blob_info(diff_id).map(|b| b.digest) != l["digest"].as_str().map(String::from) {
                return None;
            }
        }
        Some((d["mediaType"].as_str()?.to_string(), bytes))
    }

    pub fn original_index(&self) -> Option<(serde_json::Value, Vec<u8>)> {
        let d = self.descriptor();
        if ![registry::MT_OCI_INDEX, registry::MT_DOCKER_LIST].contains(&d["mediaType"].as_str()?) {
            return None;
        }
        let bytes = read_blob(d["digest"].as_str()?).ok()?;
        Some((d, bytes))
    }

    pub fn descriptor(&self) -> serde_json::Value {
        self.named_descriptors()
            .map(|(d, _)| d)
            .or_else(|| self.meta.descriptor.clone())
            .unwrap_or_else(|| self.local_manifest())
    }

    pub fn manifest_descriptor(&self) -> serde_json::Value {
        self.named_descriptors().map(|(_, m)| m).or_else(|| self.meta.manifest_descriptor.clone()).unwrap_or_else(|| {
            let mut d = self.local_manifest();
            d["platform"] = platform_descriptor(&self.config);
            d
        })
    }
}

pub fn set_parent(id: &str, parent: &str) -> Result<()> {
    let mut meta: ImageMeta = util::read_json(&meta_path(id))?;
    meta.parent = parent.to_string();
    util::write_json(&meta_path(id), &meta)
}

pub fn layer_size(diff_id: &str) -> u64 {
    let p = layer_dir(diff_id).with_extension("size");
    if let Ok(s) = fs::read_to_string(&p) {
        if let Ok(v) = s.trim().parse() {
            return v;
        }
    }
    let v = util::dir_size(&layer_dir(diff_id));
    let _ = fs::write(&p, v.to_string());
    v
}

struct HashReader<R> {
    inner: R,
    hasher: Sha256,
    count: u64,
}

impl<R: Read> Read for HashReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.hasher.update(&buf[..n]);
        self.count += n as u64;
        Ok(n)
    }
}

fn mknod_whiteout(path: &Path) -> Result<()> {
    let _ = fs::remove_file(path);
    let c = util::cpath(path);
    util::check(
        unsafe { libc::mknod(c.as_ptr(), libc::S_IFCHR, libc::makedev(0, 0)) },
        "mknod whiteout",
    )?;
    Ok(())
}

pub fn set_opaque(dir: &Path) -> Result<()> {
    let c = util::cpath(dir);
    let name = util::cstr(crate::rootless::opaque_xattr());
    util::check(
        unsafe { libc::setxattr(c.as_ptr(), name.as_ptr(), b"y".as_ptr() as *const _, 1, 0) },
        "setxattr opaque",
    )?;
    Ok(())
}

pub fn unpack_tar<R: Read>(reader: R, dest: &Path) -> Result<()> {
    unpack_tar_as(reader, dest, None)
}

pub fn unpack_tar_as<R: Read>(reader: R, dest: &Path, owner: Option<(u32, u32)>) -> Result<()> {
    let mut ar = tar::Archive::new(reader);
    ar.set_preserve_permissions(true);
    ar.set_preserve_ownerships(true);
    ar.set_unpack_xattrs(true);
    ar.set_overwrite(true);
    ar.set_preserve_mtime(true);
    for entry in ar.entries()? {
        let mut entry = entry?;
        let path = entry.path()?.into_owned();
        let fname = path.file_name().map(|f| f.to_string_lossy().to_string()).unwrap_or_default();
        let parent = path.parent().map(|p| p.to_path_buf()).unwrap_or_default();
        if parent.components().any(|c| matches!(c, std::path::Component::ParentDir)) {
            bail!("invalid path in layer: {}", path.display());
        }
        if fname == ".wh..wh..opq" {
            let d = dest.join(&parent);
            fs::create_dir_all(&d)?;
            set_opaque(&d)?;
            continue;
        }
        if let Some(name) = fname.strip_prefix(".wh.") {
            let d = dest.join(&parent);
            fs::create_dir_all(&d)?;
            let target = d.join(name);
            if target.is_dir() && !target.is_symlink() {
                remove_tree(&target)?;
            }
            mknod_whiteout(&target)?;
            continue;
        }
        let unpacked = entry
            .unpack_in(dest)
            .with_context(|| format!("unpack {}", path.display()))?;
        if let Some((uid, gid)) = owner.filter(|_| unpacked) {
            let inside: PathBuf = path.components().filter(|c| matches!(c, std::path::Component::Normal(_))).collect();
            change_owner(&dest.join(inside), uid, gid).with_context(|| format!("chown {}", path.display()))?;
        }
    }
    Ok(())
}

fn change_owner(path: &Path, uid: u32, gid: u32) -> Result<()> {
    let before = fs::symlink_metadata(path)?;
    if before.is_symlink() {
        std::os::unix::fs::lchown(path, Some(uid), Some(gid))?;
        return Ok(());
    }
    let capability = xattr::get(path, "security.capability")?;
    std::os::unix::fs::lchown(path, Some(uid), Some(gid))?;
    fs::set_permissions(path, before.permissions())?;
    if let Some(value) = capability {
        xattr::set(path, "security.capability", &value)?;
    }
    Ok(())
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct BlobInfo {
    pub media_type: String,
    pub digest: String,
    pub size: u64,
}

pub fn layer_blob(diff_id: &str) -> PathBuf {
    layer_dir(diff_id).with_extension("blob")
}

pub fn layer_blob_info(diff_id: &str) -> Option<BlobInfo> {
    let info: BlobInfo = util::read_json(&layer_dir(diff_id).with_extension("blobinfo")).ok()?;
    if layer_blob(diff_id).exists() {
        Some(info)
    } else {
        None
    }
}

struct Tee<R> {
    inner: R,
    out: Box<dyn Write>,
}

impl<R: Read> Read for Tee<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.out.write_all(&buf[..n])?;
        Ok(n)
    }
}

struct CountingHash<W: Write> {
    inner: W,
    hasher: Sha256,
    size: u64,
}

impl<W: Write> Write for CountingHash<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let n = self.inner.write(buf)?;
        self.hasher.update(&buf[..n]);
        self.size += n as u64;
        Ok(n)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

pub const GZ_CHUNK: usize = 4 << 20;

pub struct ParGz<W: Write> {
    inner: W,
    buf: Vec<u8>,
    pending: std::collections::VecDeque<std::thread::JoinHandle<io::Result<Vec<u8>>>>,
    width: usize,
}

impl<W: Write> ParGz<W> {
    pub fn new(inner: W) -> ParGz<W> {
        let width = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1);
        ParGz { inner, buf: Vec::with_capacity(GZ_CHUNK), pending: Default::default(), width }
    }

    fn drain(&mut self, keep: usize) -> io::Result<()> {
        while self.pending.len() > keep {
            let h = self.pending.pop_front().expect("pending job");
            let member = h.join().map_err(|_| io::Error::other("gzip worker panicked"))??;
            self.inner.write_all(&member)?;
        }
        Ok(())
    }

    fn dispatch(&mut self) -> io::Result<()> {
        let chunk = std::mem::replace(&mut self.buf, Vec::with_capacity(GZ_CHUNK));
        self.pending.push_back(std::thread::spawn(move || {
            let mut enc = flate2::write::GzEncoder::new(Vec::with_capacity(chunk.len() / 2), flate2::Compression::fast());
            enc.write_all(&chunk)?;
            enc.finish()
        }));
        self.drain(self.width)
    }

    pub fn finish(mut self) -> io::Result<W> {
        if !self.buf.is_empty() || self.pending.is_empty() {
            self.dispatch()?;
        }
        self.drain(0)?;
        Ok(self.inner)
    }
}

impl<W: Write> Write for ParGz<W> {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        let n = data.len().min(GZ_CHUNK - self.buf.len());
        self.buf.extend_from_slice(&data[..n]);
        if self.buf.len() == GZ_CHUNK {
            self.dispatch()?;
        }
        Ok(n)
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

type SharedGz = std::sync::Arc<std::sync::Mutex<Option<ParGz<CountingHash<fs::File>>>>>;

struct GzSink(SharedGz);

impl Write for GzSink {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self.0.lock().unwrap().as_mut() {
            Some(w) => w.write(buf),
            None => Ok(buf.len()),
        }
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

pub fn unpack_layer(
    reader: Box<dyn Read + Send>,
    media_type: &str,
    digest: Option<&str>,
    diff_id: &str,
) -> Result<()> {
    if layer_dir(diff_id).exists() {
        return Ok(());
    }
    unpack_layer_as(reader, media_type, digest, Some(diff_id)).map(|_| ())
}

pub fn unpack_new_layer(reader: Box<dyn Read + Send>) -> Result<(String, u64)> {
    unpack_layer_as(reader, "application/vnd.oci.image.layer.v1.tar", None, None)
}

fn unpack_layer_as(reader: Box<dyn Read + Send>, media_type: &str, digest: Option<&str>, expected: Option<&str>) -> Result<(String, u64)> {
    init_dirs()?;
    let tmp = image_root().join("tmp").join(util::random_id());
    fs::create_dir_all(&tmp)?;
    let blob_tmp = tmp.with_extension("blob");
    let is_plain = !media_type.contains("zstd") && !media_type.contains("gzip");
    let gz: SharedGz = std::sync::Arc::new(std::sync::Mutex::new(None));
    let mut stored: Option<BlobInfo> = None;
    let mut diff = (String::new(), 0u64);
    let result = (|| -> Result<()> {
        let blob_file = fs::File::create(&blob_tmp)?;
        let sink: Box<dyn Write> = if is_plain {
            *gz.lock().unwrap() = Some(ParGz::new(CountingHash { inner: blob_file, hasher: Sha256::new(), size: 0 }));
            Box::new(GzSink(gz.clone()))
        } else {
            Box::new(io::BufWriter::new(blob_file))
        };
        let reader: Box<dyn Read + Send> = reader;
        let tee = Tee { inner: reader, out: sink };
        let mut compressed = HashReader { inner: tee, hasher: Sha256::new(), count: 0 };
        {
            let decoded: Box<dyn Read> = if media_type.contains("zstd") {
                Box::new(zstd::stream::read::Decoder::new(&mut compressed)?)
            } else if media_type.contains("gzip") || media_type.ends_with("diff.tar.gzip") {
                Box::new(flate2::read::MultiGzDecoder::new(&mut compressed))
            } else {
                Box::new(&mut compressed)
            };
            let mut plain = HashReader { inner: decoded, hasher: Sha256::new(), count: 0 };
            unpack_tar(&mut plain, &tmp)?;
            io::copy(&mut plain, &mut io::sink())?;
            let got = format!("sha256:{}", hex::encode(plain.hasher.finalize_reset()));
            if let Some(want) = expected.filter(|w| **w != got) {
                bail!("layer diff_id mismatch: expected {} got {}", want, got);
            }
            diff = (got, plain.count);
        }
        io::copy(&mut compressed, &mut io::sink())?;
        let count = compressed.count;
        let got = format!("sha256:{}", hex::encode(compressed.hasher.finalize_reset()));
        if let Some(d) = digest {
            if got != d {
                bail!("layer digest mismatch: expected {} got {}", d, got);
            }
        }
        compressed.inner.out.flush()?;
        drop(compressed);
        stored = Some(if is_plain {
            let enc = gz.lock().unwrap().take().ok_or_else(|| anyhow!("blob encoder missing"))?;
            let w = enc.finish()?;
            BlobInfo {
                media_type: "application/vnd.oci.image.layer.v1.tar+gzip".into(),
                digest: format!("sha256:{}", hex::encode(w.hasher.finalize())),
                size: w.size,
            }
        } else {
            BlobInfo { media_type: media_type.to_string(), digest: got, size: count }
        });
        util::sync_filesystem(&tmp)
    })();
    if let Err(e) = result {
        let _ = remove_tree(&tmp);
        let _ = fs::remove_file(&blob_tmp);
        return Err(e);
    }
    let diff_id = diff.0.as_str();
    let final_dir = layer_dir(diff_id);
    if final_dir.exists() {
        remove_tree(&tmp)?;
        let _ = fs::remove_file(&blob_tmp);
        return Ok(diff);
    }
    if let Some(info) = &stored {
        let _ = fs::rename(&blob_tmp, layer_blob(diff_id));
        let _ = util::write_json(&layer_dir(diff_id).with_extension("blobinfo"), info);
    }
    match fs::rename(&tmp, &final_dir) {
        Ok(()) => {}
        Err(_) if final_dir.exists() => remove_tree(&tmp)?,
        Err(e) => return Err(e.into()),
    }
    let _ = util::write_atomic(&final_dir.with_extension("size"), util::dir_size(&final_dir).to_string().as_bytes());
    Ok(diff)
}

pub fn adopt_layer_blob(file: &Path, diff_id: &str, info: &BlobInfo) -> Result<()> {
    fs::File::open(file)?.sync_data()?;
    fs::rename(file, layer_blob(diff_id))?;
    util::write_json(&layer_dir(diff_id).with_extension("blobinfo"), info)
}

pub fn recover_layer_blob(diff_id: &str) -> Result<bool> {
    if layer_blob_info(diff_id).is_some() {
        return Ok(true);
    }
    for img in list()? {
        let Some(idx) = img.config.rootfs.diff_ids.iter().position(|d| d == diff_id) else { continue };
        for rd in &img.meta.repo_digests {
            let Some((name, mdigest)) = rd.split_once('@') else { continue };
            let Ok(r) = Reference::parse(&format!("{}@{}", name, mdigest)) else { continue };
            let mut reg = Registry::new(&r);
            let Ok((body, mt, _)) = reg.get_manifest(mdigest) else { continue };
            let manifest: serde_json::Value = if mt == registry::MT_OCI_INDEX || mt == registry::MT_DOCKER_LIST {
                let index: serde_json::Value = serde_json::from_slice(&body)?;
                let arch = if img.config.architecture.is_empty() { host_platform().0 } else { img.config.architecture.clone() };
                let Ok(d) = select_platform(&index, &arch, img.config.variant.as_deref()) else { continue };
                let Ok((b, _, _)) = reg.get_manifest(&d) else { continue };
                serde_json::from_slice(&b)?
            } else {
                serde_json::from_slice(&body)?
            };
            let Some(layer) = manifest["layers"].get(idx) else { continue };
            let ld = layer["digest"].as_str().unwrap_or_default().to_string();
            let lmt = layer["mediaType"].as_str().unwrap_or_default().to_string();
            let Ok(mut rdr) = reg.get_blob(&ld) else { continue };
            let tmp = image_root().join("tmp").join(util::random_id());
            fs::create_dir_all(tmp.parent().unwrap())?;
            let mut h = Sha256::new();
            let mut size = 0u64;
            {
                let mut f = fs::File::create(&tmp)?;
                let mut buf = vec![0u8; 1 << 16];
                loop {
                    let n = rdr.read(&mut buf)?;
                    if n == 0 {
                        break;
                    }
                    h.update(&buf[..n]);
                    size += n as u64;
                    f.write_all(&buf[..n])?;
                }
            }
            if format!("sha256:{}", hex::encode(h.finalize())) != ld {
                let _ = fs::remove_file(&tmp);
                continue;
            }
            adopt_layer_blob(&tmp, diff_id, &BlobInfo { media_type: lmt, digest: ld, size })?;
            return Ok(true);
        }
    }
    Ok(false)
}

pub fn host_platform() -> (String, Option<String>) {
    match std::env::consts::ARCH {
        "x86_64" => ("amd64".into(), None),
        "aarch64" => ("arm64".into(), Some("v8".into())),
        "arm" => ("arm".into(), Some("v7".into())),
        "x86" => ("386".into(), None),
        other => (other.into(), None),
    }
}

pub fn parse_platform(p: Option<&str>) -> (String, Option<String>) {
    match p {
        Some(p) => {
            let parts: Vec<&str> = p.split('/').collect();
            let arch = parts.get(1).copied().unwrap_or("amd64").to_string();
            (arch, parts.get(2).map(|s| s.to_string()))
        }
        None => host_platform(),
    }
}

fn select_platform(index: &serde_json::Value, arch: &str, variant: Option<&str>) -> Result<String> {
    let manifests = index
        .get("manifests")
        .and_then(|m| m.as_array())
        .ok_or_else(|| anyhow!("index without manifests"))?;
    let mut best: Option<(i32, String)> = None;
    for m in manifests {
        let p = match m.get("platform") {
            Some(p) => p,
            None => continue,
        };
        if p.get("os").and_then(|v| v.as_str()) != Some("linux") {
            continue;
        }
        if p.get("architecture").and_then(|v| v.as_str()) != Some(arch) {
            continue;
        }
        let v = p.get("variant").and_then(|v| v.as_str());
        let score = match (v, variant) {
            (Some(a), Some(b)) if a == b => 3,
            (None, _) => 2,
            _ => 1,
        };
        let digest = m.get("digest").and_then(|d| d.as_str()).unwrap_or_default().to_string();
        if best.as_ref().map(|(s, _)| score > *s).unwrap_or(true) {
            best = Some((score, digest));
        }
    }
    best.map(|(_, d)| d).ok_or_else(|| {
        anyhow!(
            "no matching manifest for linux/{} in the manifest list entries",
            arch
        )
    })
}

pub struct PullOutput<'a> {
    pub out: &'a mut dyn Write,
    pub quiet: bool,
}

impl PullOutput<'_> {
    fn line(&mut self, s: &str) {
        if !self.quiet {
            let _ = writeln!(self.out, "{}", s);
            let _ = self.out.flush();
        }
    }
}

#[derive(Debug)]
pub struct PullDenied(pub String);

impl std::fmt::Display for PullDenied {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "pull access denied for {}, repository does not exist or may require 'docker login'", self.0)
    }
}

impl std::error::Error for PullDenied {}

pub fn pull(name: &str, platform: Option<&str>, out: &mut PullOutput) -> Result<String> {
    init_dirs()?;
    let r = Reference::parse(name)?;
    let (arch, variant) = parse_platform(platform);
    let mut reg = Registry::new(&r);
    let tag_disp = r.tag.clone().or_else(|| r.digest.clone()).unwrap_or_default();
    let (mut body, mut mt, digest) = reg.get_manifest(&r.manifest_ref()).map_err(|e| {
        let text = e.to_string();
        if ["401", "403", "404"].iter().any(|c| text.starts_with(c)) {
            anyhow::Error::new(PullDenied(r.familiar_name()))
        } else {
            e
        }
    })?;
    out.line(&format!("{}: Pulling from {}", tag_disp, r.repository));
    let top_descriptor = serde_json::json!({"mediaType": mt, "digest": digest, "size": body.len()});
    let mut manifest_descriptor = top_descriptor.clone();
    if mt == registry::MT_OCI_INDEX || mt == registry::MT_DOCKER_LIST {
        store_blob(&body)?;
        let index: serde_json::Value = serde_json::from_slice(&body)?;
        let d = select_platform(&index, &arch, variant.as_deref())?;
        if let Some(entry) = index["manifests"].as_array().and_then(|ms| ms.iter().find(|m| m["digest"] == d.as_str())) {
            manifest_descriptor = entry.clone();
        }
        let (b, m, _) = reg.get_manifest(&d)?;
        body = b;
        mt = m;
    }
    if mt != registry::MT_OCI_MANIFEST && mt != registry::MT_DOCKER_MANIFEST {
        bail!("unsupported manifest media type {}", mt);
    }
    store_blob(&body)?;
    let manifest: serde_json::Value = serde_json::from_slice(&body)?;
    let config_digest = manifest["config"]["digest"]
        .as_str()
        .ok_or_else(|| anyhow!("manifest without config"))?
        .to_string();
    let config_bytes = match read_blob(&config_digest) {
        Ok(b) => b,
        Err(_) => reg.get_blob_bytes(&config_digest)?,
    };
    let config: ImageConfig = serde_json::from_slice(&config_bytes)?;
    let layers = manifest["layers"].as_array().cloned().unwrap_or_default();
    if layers.len() != config.rootfs.diff_ids.len() {
        bail!("manifest layer count does not match config diff_ids");
    }
    let token = reg.token_clone();
    let mut jobs = Vec::new();
    for (layer, diff_id) in layers.iter().zip(config.rootfs.diff_ids.iter()) {
        let ld = layer["digest"].as_str().unwrap_or_default().to_string();
        let lmt = layer["mediaType"].as_str().unwrap_or_default().to_string();
        let short = ld.trim_start_matches("sha256:")[..12].to_string();
        if layer_dir(diff_id).exists() {
            out.line(&format!("{}: Already exists", short));
            continue;
        }
        jobs.push((short, ld, lmt, diff_id.clone()));
    }
    let downloaded = !jobs.is_empty();
    let parallel = 6;
    let mut results: Vec<(String, Result<()>)> = Vec::new();
    for chunk in jobs.chunks(parallel) {
        let handles: Vec<_> = chunk
            .iter()
            .cloned()
            .map(|(short, ld, lmt, diff_id)| {
                let mut reg = Registry::new(&r);
                reg.set_token(token.clone());
                std::thread::spawn(move || {
                    let res = reg
                        .get_blob(&ld)
                        .and_then(|rd| unpack_layer(rd, &lmt, Some(&ld), &diff_id));
                    (short, res)
                })
            })
            .collect();
        for h in handles {
            results.push(h.join().map_err(|_| anyhow!("download thread panicked"))?);
        }
    }
    for (short, res) in results {
        match res {
            Ok(()) => out.line(&format!("{}: Pull complete", short)),
            Err(e) => return Err(e.context(format!("layer {}", short))),
        }
    }
    let manifest_digest = r.digest.clone().unwrap_or(digest);
    out.line(&format!("Digest: {}", manifest_digest));
    let existing = r.tagged_key().and_then(|k| load_repos().tags.get(&k).cloned());
    let repo_digest = format!("{}@{}", r.familiar_name(), manifest_digest);
    let id = register(&config_bytes, Some(repo_digest), r.tagged_key().as_deref())?;
    if manifest_descriptor.get("platform").is_none() {
        manifest_descriptor["platform"] = platform_descriptor(&config);
    }
    set_descriptors(&id, r.tagged_key(), top_descriptor, manifest_descriptor, SameDigest::Keep)?;
    let status = if existing.as_deref() == Some(id.as_str()) && !downloaded {
        format!("Status: Image is up to date for {}", r.familiar_string())
    } else {
        format!("Status: Downloaded newer image for {}", r.familiar_string())
    };
    out.line(&status);
    crate::events::emit("image", "pull", &r.familiar_string(), &[("name", &r.familiar_name())]);
    if !out.quiet {
        out.line(&r.full_string());
    }
    Ok(id)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct RemovalStore(PathBuf);

    fn fixture_id(name: &str) -> String {
        format!("sha256:{}", util::random_id_stable("image-removal-test", name))
    }

    impl RemovalStore {
        fn new() -> Self {
            let root = std::env::temp_dir().join(format!("fast-docker-image-removal-{}", util::random_id()));
            fs::create_dir_all(root.join("image/meta")).unwrap();
            fs::create_dir_all(root.join("image/blobs/sha256")).unwrap();
            for name in ["parent", "used", "free", "shared"] {
                let id = fixture_id(name);
                util::write_json(&root.join("image/meta").join(id.trim_start_matches("sha256:")),
                    &ImageMeta { id: id.clone(), ..Default::default() }).unwrap();
                util::write_json(&root.join("image/blobs/sha256").join(id.trim_start_matches("sha256:")),
                    &ImageConfig { os: "linux".into(), architecture: "amd64".into(), author: Some(name.into()), ..Default::default() }).unwrap();
            }
            let repos = Repositories {
                tags: BTreeMap::from([("demo:latest".into(), fixture_id("parent")), ("other:latest".into(), fixture_id("shared"))]),
                variants: BTreeMap::from([("demo:latest".into(), BTreeMap::from([
                    ("linux/amd64".into(), fixture_id("parent")),
                    ("linux/arm64".into(), fixture_id("used")),
                    ("linux/386".into(), fixture_id("free")),
                    ("linux/s390x".into(), fixture_id("shared")),
                ]))]),
                indexes: BTreeMap::from([("demo:latest".into(), fixture_id("index"))]),
                descriptors: BTreeMap::from([("demo:latest".into(), (serde_json::json!({"a": 1}), serde_json::json!({"b": 2})))]),
            };
            util::write_json(&root.join("image/repositories.json"), &repos).unwrap();
            Self(root)
        }

        fn add_container(&self) -> crate::container::Container {
            let mut c = crate::container::Container {
                id: "a".repeat(64), name: "consumer".into(), created: 1,
                spec: crate::container::Spec { image_id: fixture_id("used"), ..Default::default() },
                ..Default::default()
            };
            c.create_in(&self.0.join("containers")).unwrap();
            c
        }

        fn snapshot(&self) -> BTreeMap<PathBuf, Vec<u8>> {
            let mut paths = vec![self.0.join("image/repositories.json")];
            for name in ["parent", "used", "free", "shared"] {
                for dir in ["meta", "blobs/sha256"] {
                    paths.push(self.0.join("image").join(dir).join(fixture_id(name).trim_start_matches("sha256:")));
                }
            }
            paths.into_iter().map(|path| { let bytes = fs::read(&path).unwrap(); (path, bytes) }).collect()
        }

        fn exists(&self, name: &str) -> bool {
            ["meta", "blobs/sha256"].iter().all(|dir| self.0.join("image").join(dir)
                .join(fixture_id(name).trim_start_matches("sha256:")).is_file())
        }

        fn remove(&self, delete: bool, events: &mut Vec<(String, String)>) -> Result<()> {
            let emit = |action: &str, id: &str, _: &[(&str, &str)]| events.push((action.to_string(), id.to_string()));
            if delete {
                delete_in(&self.0, &fixture_id("parent"), emit)
            } else {
                untag_in(&self.0, "demo:latest", emit).map(|_| ())
            }
        }
    }

    impl Drop for RemovalStore {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn variant_removal_read_failure_preserves_repository_and_all_images() {
        for delete in [false, true] {
            for damaged in ["state", "directory"] {
                let store = RemovalStore::new();
                let c = store.add_container();
                let containers = store.0.join("containers");
                if damaged == "state" {
                    fs::write(containers.join(&c.id).join("state.json"), b"{broken state").unwrap();
                } else {
                    fs::remove_dir_all(&containers).unwrap();
                    fs::write(&containers, b"not a directory").unwrap();
                }
                let before = store.snapshot();
                let mut events = Vec::new();
                assert!(store.remove(delete, &mut events).is_err());
                assert_eq!(store.snapshot(), before);
                assert!(events.is_empty());
            }
        }
    }

    #[test]
    fn variant_removal_retains_container_and_repository_references() {
        for delete in [false, true] {
            let store = RemovalStore::new();
            store.add_container();
            let mut events = Vec::new();
            store.remove(delete, &mut events).unwrap();
            assert!(store.exists("used"));
            assert!(store.exists("shared"));
            assert!(!store.exists("free"));
            assert_eq!(store.exists("parent"), !delete);
            let repos: Repositories = util::read_json(&store.0.join("image/repositories.json")).unwrap();
            assert!(!repos.tags.contains_key("demo:latest"));
            assert!(!repos.variants.contains_key("demo:latest"));
            assert!(!repos.indexes.contains_key("demo:latest"));
            assert!(!repos.descriptors.contains_key("demo:latest"));
            assert_eq!(repos.tags.get("other:latest"), Some(&fixture_id("shared")));
            assert_eq!(events, vec![("delete".into(), fixture_id("free")),
                (if delete { "delete" } else { "untag" }.into(), fixture_id("parent"))]);
        }
    }

    #[test]
    fn removal_without_unreferenced_variants_does_not_read_containers() {
        for delete in [false, true] {
            for referenced in [false, true] {
                let store = RemovalStore::new();
                let path = store.0.join("image/repositories.json");
                let mut repos: Repositories = util::read_json(&path).unwrap();
                if referenced {
                    repos.tags.insert("used:latest".into(), fixture_id("used"));
                    repos.tags.insert("free:latest".into(), fixture_id("free"));
                } else {
                    repos.variants.clear();
                }
                util::write_json(&path, &repos).unwrap();
                fs::write(store.0.join("containers"), b"must not be read").unwrap();
                let mut events = Vec::new();
                store.remove(delete, &mut events).unwrap();
                assert!(store.exists("used"));
                assert!(store.exists("free"));
                assert!(store.exists("shared"));
                assert_eq!(events.len(), 1);
            }
        }
    }

    #[test]
    fn unreadable_repositories_cannot_authorize_image_removal() {
        for delete in [false, true] {
            let store = RemovalStore::new();
            fs::write(store.0.join("image/repositories.json"), b"{broken repository").unwrap();
            let before = store.snapshot();
            let mut events = Vec::new();
            let error = store.remove(delete, &mut events).unwrap_err();
            assert!(error.downcast_ref::<crate::errdefs::StoreReadError>().is_some());
            assert_eq!(store.snapshot(), before);
            assert!(events.is_empty());
        }
    }

    #[test]
    fn platform_selection() {
        let idx = serde_json::json!({"manifests":[
            {"digest":"sha256:a","platform":{"os":"linux","architecture":"amd64"}},
            {"digest":"sha256:b","platform":{"os":"linux","architecture":"arm","variant":"v6"}},
            {"digest":"sha256:c","platform":{"os":"linux","architecture":"arm64","variant":"v8"}},
            {"digest":"sha256:d","platform":{"os":"unknown","architecture":"unknown"}}
        ]});
        assert_eq!(select_platform(&idx, "arm64", Some("v8")).unwrap(), "sha256:c");
        assert_eq!(select_platform(&idx, "amd64", None).unwrap(), "sha256:a");
        assert!(select_platform(&idx, "s390x", None).is_err());
    }
}

#[cfg(test)]
#[path = "bug_pbt/image_g6b.rs"]
mod bug_pbt_g6b;

#[cfg(test)]
#[path = "bug_pbt/image_g8.rs"]
mod bug_pbt_g8;
