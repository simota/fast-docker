use crate::container::{self, Container, Mount, Spec};
use crate::image;
use crate::plugins::{Addr, Client};
use crate::reference::Reference;
use crate::registry::Registry;
use crate::util;
use anyhow::{anyhow, bail, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Duration;

pub const MT_PLUGIN_CONFIG: &str = "application/vnd.docker.plugin.v1+json";
pub const INTERNAL_LABEL: &str = "io.fast-docker.plugin";

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
#[serde(default)]
pub struct Settings {
    #[serde(rename = "Mounts")]
    pub mounts: Vec<Value>,
    #[serde(rename = "Env")]
    pub env: Vec<String>,
    #[serde(rename = "Args")]
    pub args: Vec<String>,
    #[serde(rename = "Devices")]
    pub devices: Vec<Value>,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
#[serde(default)]
pub struct Plugin {
    #[serde(rename = "Id")]
    pub id: String,
    #[serde(rename = "Name")]
    pub name: String,
    #[serde(rename = "Enabled")]
    pub enabled: bool,
    #[serde(rename = "Settings")]
    pub settings: Settings,
    #[serde(rename = "PluginReference")]
    pub reference: String,
    #[serde(rename = "Config")]
    pub config: Value,
}

fn root() -> PathBuf {
    util::root().join("plugins")
}

fn dir(id: &str) -> PathBuf {
    root().join(id)
}

pub fn run_dir(id: &str) -> PathBuf {
    if crate::rootless::active() {
        crate::rootless::runtime_dir().join("plugins").join(id)
    } else {
        PathBuf::from("/run/fast-docker/plugins").join(id)
    }
}

fn propagated_dir(id: &str) -> PathBuf {
    dir(id).join("propagated-mount")
}

fn cap_type(capability: &str) -> &'static str {
    match capability {
        "VolumeDriver" => "docker.volumedriver/1.0",
        "NetworkDriver" => "docker.networkdriver/1.0",
        "IpamDriver" => "docker.ipamdriver/1.0",
        "authz" => "docker.authz/1.0",
        "LogDriver" => "docker.logdriver/1.0",
        _ => "",
    }
}

impl Plugin {
    pub fn implements(&self, capability: &str) -> bool {
        let t = cap_type(capability);
        self.config["Interface"]["Types"].as_array().map(|a| a.iter().any(|x| x.as_str() == Some(t))).unwrap_or(false)
    }

    pub fn socket(&self) -> PathBuf {
        run_dir(&self.id).join(self.config["Interface"]["Socket"].as_str().unwrap_or("plugin.sock"))
    }

    pub fn client(&self) -> Client {
        Client { name: self.name.clone(), addr: Addr::Unix(self.socket()) }
    }

    fn save(&self) -> Result<()> {
        fs::create_dir_all(dir(&self.id))?;
        util::write_json(&dir(&self.id).join("plugin.json"), self)
    }

    fn container_id(&self) -> String {
        util::random_id_stable("plugin", &self.id)
    }

    pub fn short_name(&self) -> String {
        self.name.strip_suffix(":latest").unwrap_or(&self.name).to_string()
    }
}

pub fn list() -> Vec<Plugin> {
    let mut out = Vec::new();
    if let Ok(rd) = fs::read_dir(root()) {
        for e in rd.flatten() {
            if let Ok(p) = util::read_json::<Plugin>(&e.path().join("plugin.json")) {
                out.push(p);
            }
        }
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    out
}

fn normalize(name: &str) -> String {
    match Reference::parse(name) {
        Ok(r) => r.familiar_string(),
        Err(_) => name.to_string(),
    }
}

pub fn find(name: &str) -> Result<Plugin> {
    let want = normalize(name);
    let all = list();
    if let Some(p) = all.iter().find(|p| p.name == want || p.name == name || p.id == name) {
        return Ok(p.clone());
    }
    let m: Vec<&Plugin> = all.iter().filter(|p| p.id.starts_with(name)).collect();
    if m.len() == 1 {
        return Ok(m[0].clone());
    }
    bail!("plugin \"{}\" not found", name)
}

pub fn find_enabled(name: &str) -> Result<Option<Plugin>> {
    match find(name) {
        Ok(p) if p.enabled => Ok(Some(p)),
        Ok(p) => bail!("plugin {} found but disabled", p.name),
        Err(_) => Ok(None),
    }
}

pub fn host_path(driver: &str, mountpoint: &str) -> PathBuf {
    let p = match find(driver) {
        Ok(p) => p,
        Err(_) => return PathBuf::from(mountpoint),
    };
    if let Some(pm) = p.config["PropagatedMount"].as_str().filter(|s| !s.is_empty()) {
        if let Some(rest) = mountpoint.strip_prefix(pm) {
            return propagated_dir(&p.id).join(rest.trim_start_matches('/'));
        }
    }
    match Container::load(&p.container_id()) {
        Ok(c) if c.running() => PathBuf::from(format!("/proc/{}/root{}", c.state.pid, mountpoint)),
        _ => PathBuf::from(mountpoint),
    }
}

pub fn privileges(config: &Value) -> Vec<Value> {
    let mut out = Vec::new();
    let net = config["Network"]["Type"].as_str().unwrap_or("");
    if !net.is_empty() {
        out.push(json!({"Name": "network", "Description": "permissions to access a network", "Value": [net]}));
    }
    let mounts: Vec<String> = config["Mounts"].as_array().map(|a| a.iter().filter_map(|m| m["Source"].as_str().filter(|s| !s.is_empty()).map(String::from)).collect()).unwrap_or_default();
    if !mounts.is_empty() {
        out.push(json!({"Name": "mount", "Description": "host path to mount", "Value": mounts}));
    }
    let devices: Vec<String> = config["Linux"]["Devices"].as_array().map(|a| a.iter().filter_map(|d| d["Path"].as_str().map(String::from)).collect()).unwrap_or_default();
    if !devices.is_empty() {
        out.push(json!({"Name": "device", "Description": "host device to access", "Value": devices}));
    }
    if config["Linux"]["AllowAllDevices"].as_bool().unwrap_or(false) {
        out.push(json!({"Name": "allow-all-devices", "Description": "allow 'rwm' access to all devices", "Value": ["true"]}));
    }
    let caps: Vec<String> = config["Linux"]["Capabilities"].as_array().map(|a| a.iter().filter_map(|c| c.as_str().map(String::from)).collect()).unwrap_or_default();
    if !caps.is_empty() {
        out.push(json!({"Name": "capabilities", "Description": "list of additional capabilities required", "Value": caps}));
    }
    if config["IpcHost"].as_bool().unwrap_or(false) {
        out.push(json!({"Name": "host ipc namespace", "Description": "allow access to host ipc namespace", "Value": ["true"]}));
    }
    if config["PidHost"].as_bool().unwrap_or(false) {
        out.push(json!({"Name": "host pid namespace", "Description": "allow access to host pid namespace", "Value": ["true"]}));
    }
    out
}

fn normalize_config(mut v: Value) -> Value {
    fn titlecase(v: &mut Value) {
        if let Value::Object(m) = v {
            let entries: Vec<(String, Value)> = std::mem::take(m).into_iter().collect();
            for (k, mut val) in entries {
                titlecase(&mut val);
                let mut c = k.chars();
                let nk = match c.next() {
                    Some(f) => f.to_uppercase().collect::<String>() + c.as_str(),
                    None => k,
                };
                m.insert(nk, val);
            }
        } else if let Value::Array(a) = v {
            for x in a.iter_mut() {
                titlecase(x);
            }
        }
    }
    titlecase(&mut v);
    for (from, to) in [("Ipchost", "IpcHost"), ("Pidhost", "PidHost"), ("Propagatedmount", "PropagatedMount"), ("Workdir", "WorkDir")] {
        if let Some(x) = v.as_object_mut().and_then(|o| o.remove(from)) {
            v[to] = x;
        }
    }
    if let Some(l) = v.get_mut("Linux").and_then(|l| l.as_object_mut()) {
        if let Some(x) = l.remove("AllowAllDevices").or_else(|| l.remove("Allowalldevices")) {
            l.insert("AllowAllDevices".into(), x);
        }
    }
    if let Some(r) = v.get_mut("Rootfs").and_then(|r| r.as_object_mut()) {
        if let Some(x) = r.remove("Diff_ids") {
            r.insert("Diff_ids".into(), x);
        }
    }
    v
}

fn default_settings(config: &Value) -> Settings {
    Settings {
        mounts: config["Mounts"].as_array().cloned().unwrap_or_default(),
        env: config["Env"].as_array().map(|a| a.iter().filter_map(|e| {
            let n = e["Name"].as_str()?;
            e["Value"].as_str().map(|v| format!("{}={}", n, v))
        }).collect()).unwrap_or_default(),
        args: config["Args"]["Value"].as_array().map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect()).unwrap_or_default(),
        devices: config["Linux"]["Devices"].as_array().cloned().unwrap_or_default(),
    }
}

fn diff_ids(config: &Value) -> Vec<String> {
    config["Rootfs"]["Diff_ids"].as_array().or_else(|| config["Rootfs"]["DiffIds"].as_array()).map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect()).unwrap_or_default()
}

fn register_rootfs(config: &Value) -> Result<String> {
    let (arch, variant) = image::host_platform();
    let cfg = image::ImageConfig {
        architecture: arch,
        os: "linux".into(),
        variant,
        rootfs: image::RootFs { kind: "layers".into(), diff_ids: diff_ids(config) },
        ..Default::default()
    };
    image::store_blob(&serde_json::to_vec(&cfg)?)
}

fn apply_set(p: &mut Plugin, kvs: &[String]) -> Result<()> {
    for kv in kvs {
        let (k, v) = kv.split_once('=').ok_or_else(|| anyhow!("invalid setting {}", kv))?;
        let (k, field) = k.split_once('.').map(|(a, b)| (a, Some(b))).unwrap_or((k, None));
        if let Some(e) = p.settings.env.iter_mut().find(|e| e.split('=').next() == Some(k)) {
            *e = format!("{}={}", k, v);
            continue;
        }
        if p.config["Env"].as_array().map(|a| a.iter().any(|e| e["Name"] == k)).unwrap_or(false) {
            p.settings.env.push(format!("{}={}", k, v));
            continue;
        }
        if let Some(m) = p.settings.mounts.iter_mut().find(|m| m["Name"] == k) {
            if field.unwrap_or("source") == "source" {
                m["Source"] = json!(v);
                continue;
            }
        }
        if p.config["Args"]["Name"] == k {
            p.settings.args = v.split_whitespace().map(String::from).collect();
            continue;
        }
        bail!("setting {} is not settable", k);
    }
    Ok(())
}

fn finish_install(name: &str, config: Value, reference: &str, settings: &[String]) -> Result<Plugin> {
    let name = normalize(name);
    if list().iter().any(|p| p.name == name) {
        bail!("plugin \"{}\" already exists", name);
    }
    let config_bytes = serde_json::to_vec(&config)?;
    let id = hex::encode(<sha2::Sha256 as sha2::Digest>::digest(&config_bytes));
    let mut p = Plugin { id: id.clone(), name, enabled: false, settings: default_settings(&config), reference: reference.into(), config };
    apply_set(&mut p, settings)?;
    fs::create_dir_all(propagated_dir(&id))?;
    p.save()?;
    crate::events::emit("plugin", "install", &p.id, &[("name", &p.name)]);
    Ok(p)
}

pub fn install(remote: &str, alias: Option<&str>, settings: &[String], out: &mut dyn Write) -> Result<Plugin> {
    let r = Reference::parse(remote)?;
    let mut reg = Registry::new(&r);
    writeln!(out, "{}: Pulling from {}", r.tag.clone().unwrap_or_else(|| "latest".into()), r.repository)?;
    let (body, _, digest) = reg.get_manifest(&r.manifest_ref())?;
    let manifest: Value = serde_json::from_slice(&body)?;
    if manifest["config"]["mediaType"].as_str() != Some(MT_PLUGIN_CONFIG) {
        bail!("{} is not a plugin", remote);
    }
    let cfg_digest = manifest["config"]["digest"].as_str().ok_or_else(|| anyhow!("plugin manifest without config"))?;
    let config = normalize_config(serde_json::from_slice(&reg.get_blob_bytes(cfg_digest)?)?);
    let layers = manifest["layers"].as_array().cloned().unwrap_or_default();
    let ids = diff_ids(&config);
    if layers.len() != ids.len() {
        bail!("plugin layer count does not match rootfs diff_ids");
    }
    for (l, d) in layers.iter().zip(ids.iter()) {
        let ld = l["digest"].as_str().unwrap_or_default();
        let lmt = l["mediaType"].as_str().unwrap_or("application/vnd.docker.image.rootfs.diff.tar.gzip");
        image::unpack_layer(reg.get_blob(ld)?, lmt, Some(ld), d)?;
        writeln!(out, "{}: Pull complete", &ld.trim_start_matches("sha256:")[..12])?;
    }
    writeln!(out, "Digest: {}", digest)?;
    let p = finish_install(alias.unwrap_or(remote), config, &r.full_string(), settings)?;
    writeln!(out, "Status: Downloaded newer image for {}", r.familiar_string())?;
    Ok(p)
}

pub fn fetch_privileges(remote: &str) -> Result<Vec<Value>> {
    let r = Reference::parse(remote)?;
    let mut reg = Registry::new(&r);
    let (body, _, _) = reg.get_manifest(&r.manifest_ref())?;
    let manifest: Value = serde_json::from_slice(&body)?;
    if manifest["config"]["mediaType"].as_str() != Some(MT_PLUGIN_CONFIG) {
        bail!("{} is not a plugin", remote);
    }
    let cfg_digest = manifest["config"]["digest"].as_str().ok_or_else(|| anyhow!("plugin manifest without config"))?;
    let config = normalize_config(serde_json::from_slice(&reg.get_blob_bytes(cfg_digest)?)?);
    Ok(privileges(&config))
}

pub fn create(name: &str, ctx: &Path) -> Result<Plugin> {
    let raw: Value = util::read_json(&ctx.join("config.json")).context("plugin context needs config.json")?;
    let rootfs = ctx.join("rootfs");
    if !rootfs.is_dir() {
        bail!("plugin context needs a rootfs directory");
    }
    let tmp = crate::transfer::tempfile_path::TempPath::new()?;
    crate::transfer::write_tree_tar(&rootfs, fs::File::create(tmp.path())?, false)?;
    let (diff_id, _) = crate::transfer::store_layer_from_tar_file(tmp.path())?;
    let mut config = normalize_config(raw);
    config["Rootfs"] = json!({"Type": "layers", "Diff_ids": [diff_id]});
    finish_install(name, config, "", &[])
}

fn plugin_spec(p: &Plugin) -> Result<Spec> {
    let c = &p.config;
    let strs = |v: &Value| -> Vec<String> { v.as_array().map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect()).unwrap_or_default() };
    let mut mounts = vec![Mount {
        kind: "bind".into(),
        source: run_dir(&p.id).to_string_lossy().to_string(),
        destination: "/run/docker/plugins".into(),
        ..Default::default()
    }];
    for m in &p.settings.mounts {
        let src = m["Source"].as_str().unwrap_or_default();
        let dst = m["Destination"].as_str().unwrap_or_default();
        if src.is_empty() || dst.is_empty() {
            continue;
        }
        let ro = strs(&m["Options"]).iter().any(|o| o == "ro");
        let kind = m["Type"].as_str().unwrap_or("bind");
        mounts.push(Mount { kind: if kind == "tmpfs" { "tmpfs".into() } else { "bind".into() }, source: src.into(), destination: dst.into(), readonly: ro, ..Default::default() });
    }
    let mut rootfs_propagation = String::new();
    if let Some(pm) = c["PropagatedMount"].as_str().filter(|s| !s.is_empty()) {
        mounts.push(Mount { kind: "bind".into(), source: propagated_dir(&p.id).to_string_lossy().to_string(), destination: pm.into(), options: vec!["rshared".into()], ..Default::default() });
        rootfs_propagation = "rshared".into();
    }
    let mut env = p.settings.env.clone();
    if !env.iter().any(|e| e.starts_with("PATH=")) {
        env.insert(0, format!("PATH={}", crate::runtime::DEFAULT_PATH));
    }
    let mut cmd = strs(&c["Entrypoint"]);
    cmd.extend(p.settings.args.iter().cloned());
    let net = match c["Network"]["Type"].as_str().unwrap_or("") {
        "host" => "host",
        _ => "none",
    };
    let mut labels = BTreeMap::new();
    labels.insert(INTERNAL_LABEL.to_string(), p.id.clone());
    let uid = c["User"]["UID"].as_u64();
    let gid = c["User"]["GID"].as_u64();
    let user = match (uid, gid) {
        (Some(u), Some(g)) => format!("{}:{}", u, g),
        (Some(u), None) => u.to_string(),
        _ => String::new(),
    };
    Ok(Spec {
        image: format!("plugin:{}", p.name),
        entrypoint: vec![],
        cmd,
        env,
        working_dir: c["WorkDir"].as_str().unwrap_or("/").to_string(),
        user,
        hostname: p.id[..12].to_string(),
        labels,
        mounts,
        network: net.into(),
        privileged: c["Linux"]["AllowAllDevices"].as_bool().unwrap_or(false),
        cap_add: strs(&c["Linux"]["Capabilities"]).iter().map(|s| s.trim_start_matches("CAP_").to_string()).collect(),
        devices: p.settings.devices.iter().filter_map(|d| d["Path"].as_str().map(String::from)).collect(),
        ipc_mode: if c["IpcHost"].as_bool().unwrap_or(false) { "host".into() } else { String::new() },
        pid_mode: if c["PidHost"].as_bool().unwrap_or(false) { "host".into() } else { String::new() },
        restart_policy: "always".into(),
        log_driver: "json-file".into(),
        rootfs_propagation,
        ..Default::default()
    })
}

fn make_shared(dir: &Path) -> Result<()> {
    let info = fs::read_to_string("/proc/self/mountinfo").unwrap_or_default();
    let d = dir.to_string_lossy().to_string();
    if !info.lines().any(|l| l.split_whitespace().nth(4) == Some(d.as_str())) {
        crate::mounts::bind(dir, dir, false, false)?;
    }
    crate::mounts::mount(None, dir, None, libc::MS_SHARED, None)
}

pub fn enable(name: &str, timeout: Duration) -> Result<Plugin> {
    let mut p = find(name)?;
    if p.enabled {
        bail!("plugin {} is already enabled", p.name);
    }
    let image_id = register_rootfs(&p.config)?;
    let mut spec = plugin_spec(&p)?;
    spec.image_id = image_id;
    fs::create_dir_all(run_dir(&p.id))?;
    let _ = fs::remove_file(p.socket());
    if !spec.rootfs_propagation.is_empty() {
        fs::create_dir_all(propagated_dir(&p.id))?;
        make_shared(&propagated_dir(&p.id))?;
    }
    let cid = p.container_id();
    if let Ok(old) = Container::load(&cid) {
        let _ = crate::ops::remove(&old, true, false);
    }
    let mut c = Container { id: cid, name: format!("fast-docker-plugin-{}", &p.id[..12]), created: util::now_nanos(), spec, ..Default::default() };
    c.create()?;
    c.update_state(|s| s.status = "created".into())?;
    let pid = crate::ops::start_detached(&c)?;
    let deadline = std::time::Instant::now() + timeout;
    loop {
        if p.socket().exists() && p.client().implements().is_ok() {
            break;
        }
        if std::time::Instant::now() > deadline {
            match c.current() {
                Ok(started) => {
                    let _ = crate::ops::remove(&started, true, false);
                }
                Err(_) => unsafe {
                    libc::kill(pid, libc::SIGKILL);
                },
            }
            bail!("plugin {} did not create its socket {} within {:?}", p.name, p.socket().display(), timeout);
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    p.enabled = true;
    p.save()?;
    crate::events::emit("plugin", "enable", &p.id, &[("name", &p.name)]);
    Ok(p)
}

fn volumes_using(p: &Plugin) -> Vec<String> {
    crate::ops::list_volumes().into_iter().filter(|v| v.driver == p.name || v.driver == p.short_name()).map(|v| v.name).collect()
}

pub fn disable(name: &str, force: bool) -> Result<Plugin> {
    let mut p = find(name)?;
    if !p.enabled {
        bail!("plugin {} is already disabled", p.name);
    }
    let used = volumes_using(&p);
    if !used.is_empty() && !force {
        bail!("plugin {} is in use by volumes: {}", p.name, used.join(", "));
    }
    match Container::load(&p.container_id()) {
        Ok(c) => crate::ops::remove(&c, true, false)?,
        Err(e) if e.downcast_ref::<std::io::Error>().is_some_and(|io| io.kind() == std::io::ErrorKind::NotFound) => {}
        Err(e) => return Err(e),
    }
    p.enabled = false;
    p.save()?;
    crate::events::emit("plugin", "disable", &p.id, &[("name", &p.name)]);
    Ok(p)
}

pub fn remove(name: &str, force: bool) -> Result<()> {
    let p = find(name)?;
    if p.enabled {
        if !force {
            bail!("plugin {} is enabled; disable it first or use --force", p.name);
        }
        disable(&p.name, true)?;
    }
    let pd = propagated_dir(&p.id);
    let pdc = util::cpath(&pd);
    unsafe { libc::umount2(pdc.as_ptr(), libc::MNT_DETACH) };
    image::remove_tree(&dir(&p.id))?;
    let _ = image::remove_tree(&run_dir(&p.id));
    image::gc_layers()?;
    crate::events::emit("plugin", "remove", &p.id, &[("name", &p.name)]);
    Ok(())
}

pub fn set(name: &str, kvs: &[String]) -> Result<()> {
    let mut p = find(name)?;
    if p.enabled {
        bail!("cannot set on an active plugin, disable plugin before setting");
    }
    apply_set(&mut p, kvs)?;
    p.save()
}

pub fn inspect(p: &Plugin) -> Value {
    json!({
        "Id": p.id,
        "Name": p.name,
        "Enabled": p.enabled,
        "Settings": serde_json::to_value(&p.settings).unwrap_or(Value::Null),
        "PluginReference": p.reference,
        "Config": p.config,
    })
}

pub fn in_use_layers() -> Vec<String> {
    list().iter().flat_map(|p| diff_ids(&p.config)).collect()
}

pub fn is_internal(c: &container::Container) -> bool {
    c.spec.labels.contains_key(INTERNAL_LABEL)
}

pub fn push(name: &str, out: &mut dyn Write) -> Result<()> {
    let p = find(name)?;
    let r = Reference::parse(&p.name)?;
    let mut reg = Registry::new(&r);
    writeln!(out, "The push refers to repository [{}]", r.full_name())?;
    let mut descs = Vec::new();
    for d in diff_ids(&p.config) {
        let lf = crate::transfer::layer_to_file(&d, true)?;
        if !reg.blob_exists(&lf.digest)? {
            reg.upload_blob_file(&lf.digest, &lf.path)?;
        }
        writeln!(out, "{}: Pushed", &d.trim_start_matches("sha256:")[..12])?;
        descs.push(json!({"mediaType": "application/vnd.docker.image.rootfs.diff.tar.gzip", "digest": lf.digest, "size": lf.size}));
    }
    let cfg = serde_json::to_vec(&p.config)?;
    let cfg_digest = format!("sha256:{}", hex::encode(<sha2::Sha256 as sha2::Digest>::digest(&cfg)));
    if !reg.blob_exists(&cfg_digest)? {
        reg.upload_blob(&cfg_digest, &cfg)?;
    }
    let manifest = serde_json::to_vec(&json!({
        "schemaVersion": 2,
        "mediaType": crate::registry::MT_DOCKER_MANIFEST,
        "config": {"mediaType": MT_PLUGIN_CONFIG, "size": cfg.len(), "digest": cfg_digest},
        "layers": descs,
    }))?;
    let tag = r.tag.clone().unwrap_or_else(|| "latest".into());
    reg.put_manifest(&tag, crate::registry::MT_DOCKER_MANIFEST, &manifest)?;
    writeln!(out, "{}: digest: sha256:{} size: {}", tag, hex::encode(<sha2::Sha256 as sha2::Digest>::digest(&manifest)), manifest.len())?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    // Keep FAST_DOCKER_ROOT fixed for the lifetime of each process, including the
    // other tests that may run concurrently in the parent test binary.
    fn isolated_store(test: &str, body: impl FnOnce()) {
        if std::env::var("FAST_DOCKER_MANAGED_STORE_TEST").as_deref() == Ok(test) {
            body();
            return;
        }
        let root = std::env::temp_dir().join(format!("fast-docker-managed-store-{}", util::random_id()));
        fs::create_dir_all(&root).unwrap();
        let result = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", test, "--nocapture"])
            .env("FAST_DOCKER_MANAGED_STORE_TEST", test)
            .env("FAST_DOCKER_ROOT", &root)
            .output().unwrap();
        fs::remove_dir_all(&root).unwrap();
        assert!(result.status.success(), "child case failed: {}\n{}", String::from_utf8_lossy(&result.stdout), String::from_utf8_lossy(&result.stderr));
    }

    fn fixture() -> (Plugin, Container) {
        let p = Plugin { id: format!("{:064x}", 7), name: "store-plugin:latest".into(), enabled: true, ..Default::default() };
        p.save().unwrap();
        let mut c = Container { id: p.container_id(), name: "fast-docker-plugin-store".into(), created: 1, ..Default::default() };
        c.create().unwrap();
        c.update_state(|s| s.status = "created".into()).unwrap();
        for (base, payload) in [(dir(&p.id), b"plugin data".as_slice()), (c.dir(), b"container data".as_slice())] {
            fs::create_dir_all(base.join("payload")).unwrap();
            fs::write(base.join("payload/keep"), payload).unwrap();
        }
        (p, c)
    }

    fn snapshot(root: &Path) -> BTreeMap<PathBuf, Option<Vec<u8>>> {
        fn collect(root: &Path, path: &Path, out: &mut BTreeMap<PathBuf, Option<Vec<u8>>>) {
            for entry in fs::read_dir(path).unwrap() {
                let entry = entry.unwrap();
                let path = entry.path();
                let key = path.strip_prefix(root).unwrap().to_owned();
                if entry.file_type().unwrap().is_dir() {
                    out.insert(key, None);
                    collect(root, &path, out);
                } else {
                    out.insert(key, Some(fs::read(path).unwrap()));
                }
            }
        }
        let mut out = BTreeMap::new();
        collect(root, root, &mut out);
        out
    }

    #[test]
    fn container_read_failures_prevent_plugin_disable_and_removal() {
        isolated_store("managed::tests::container_read_failures_prevent_plugin_disable_and_removal", || {
            let (p, c) = fixture();
            for file in ["config.json", "state.json"] {
                let path = c.dir().join(file);
                let original = fs::read(&path).unwrap();
                for directory_fault in [false, true] {
                    fs::remove_file(&path).unwrap();
                    if directory_fault {
                        fs::create_dir(&path).unwrap();
                    } else {
                        fs::write(&path, b"{\"invalid\":").unwrap();
                    }
                    let before = snapshot(&util::root());
                    for force_remove in [false, true] {
                        let result = if force_remove { remove(&p.name, true) } else { disable(&p.name, false).map(|_| ()) };
                        let error = result.unwrap_err();
                        assert!(error.downcast_ref::<crate::errdefs::StoreReadError>().is_some(), "unexpected error: {error:#}");
                        assert_eq!(snapshot(&util::root()), before, "{file}, directory={directory_fault}, force_remove={force_remove}");
                        assert!(find(&p.name).unwrap().enabled);
                    }
                    if directory_fault {
                        fs::remove_dir(&path).unwrap();
                    } else {
                        fs::remove_file(&path).unwrap();
                    }
                    fs::write(&path, &original).unwrap();
                }
            }
        });
    }

    #[test]
    fn missing_container_still_allows_plugin_disable() {
        isolated_store("managed::tests::missing_container_still_allows_plugin_disable", || {
            let (p, c) = fixture();
            container::remove_dir(&c).unwrap();
            let disabled = disable(&p.name, false).unwrap();
            assert!(!disabled.enabled);
            assert!(!find(&p.name).unwrap().enabled);
            assert_eq!(fs::read(dir(&p.id).join("payload/keep")).unwrap(), b"plugin data");
            assert!(!c.dir().exists());
        });
    }
}

#[cfg(test)]
#[path = "bug_pbt/managed_g8.rs"]
mod bug_pbt_g8;
