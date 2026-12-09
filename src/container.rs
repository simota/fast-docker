use crate::util;
use anyhow::{anyhow, bail, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
pub struct PortBinding {
    pub host_ip: String,
    pub host_port: u16,
    pub container_port: u16,
    pub proto: String,
    #[serde(default)]
    pub ipv6: bool,
}

impl PortBinding {
    pub fn host_ips(&self) -> Vec<&str> {
        match self.host_ip.as_str() {
            "" if self.ipv6 => vec!["0.0.0.0", "::"],
            "" => vec!["0.0.0.0"],
            ip => vec![ip],
        }
    }
}

pub fn bracket_ip(ip: &str) -> String {
    if ip.contains(':') {
        format!("[{}]", ip)
    } else {
        ip.to_string()
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
pub struct Mount {
    pub kind: String,
    pub source: String,
    pub destination: String,
    pub readonly: bool,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub options: Vec<String>,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default)]
pub struct NetAttach {
    pub name: String,
    pub aliases: Vec<String>,
    pub ipv4: String,
    pub ipv6: String,
    pub link_local: Vec<String>,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default)]
pub struct EndpointState {
    pub network: String,
    pub ifname: String,
    pub host_veth: String,
    pub ip: String,
    pub prefix_len: u8,
    pub gateway: String,
    pub ipv6: String,
    pub prefix6: u8,
    pub gateway6: String,
    pub mac: String,
    pub aliases: Vec<String>,
    pub link_local: Vec<String>,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
#[serde(default)]
pub struct Spec {
    pub image: String,
    pub image_id: String,
    pub entrypoint: Vec<String>,
    pub cmd: Vec<String>,
    pub env: Vec<String>,
    pub working_dir: String,
    pub user: String,
    pub hostname: String,
    pub domainname: String,
    pub tty: bool,
    pub open_stdin: bool,
    pub stdin_once: bool,
    pub labels: BTreeMap<String, String>,
    pub exposed_ports: Vec<String>,
    pub stop_signal: String,
    pub stop_timeout: Option<i64>,
    #[serde(default)]
    pub oom_score_adj: i64,
    pub mounts: Vec<Mount>,
    pub ports: Vec<PortBinding>,
    pub publish_all: bool,
    pub network: String,
    pub network_aliases: Vec<String>,
    pub ip: String,
    pub ip6: String,
    pub mac_address: String,
    pub extra_networks: Vec<NetAttach>,
    pub dns: Vec<String>,
    pub dns_search: Vec<String>,
    #[serde(default)]
    pub dns_options: Vec<String>,
    pub extra_hosts: Vec<String>,
    pub memory: i64,
    pub memory_swap: i64,
    pub memory_reservation: i64,
    pub nano_cpus: i64,
    pub cpu_shares: i64,
    pub cpu_quota: i64,
    pub cpu_period: i64,
    pub cpuset_cpus: String,
    #[serde(default)]
    pub cpuset_mems: String,
    #[serde(default)]
    pub link_local_ips: Vec<String>,
    #[serde(default)]
    pub cgroup_parent: String,
    #[serde(default)]
    pub cgroupns_mode: String,
    #[serde(default)]
    pub blkio_weight: u16,
    #[serde(default)]
    pub blkio_weight_device: Vec<serde_json::Value>,
    #[serde(default)]
    pub blkio_read_bps: Vec<serde_json::Value>,
    #[serde(default)]
    pub blkio_write_bps: Vec<serde_json::Value>,
    #[serde(default)]
    pub blkio_read_iops: Vec<serde_json::Value>,
    #[serde(default)]
    pub blkio_write_iops: Vec<serde_json::Value>,
    #[serde(default)]
    pub device_cgroup_rules: Vec<String>,
    #[serde(default)]
    pub device_requests: Vec<serde_json::Value>,
    #[serde(default)]
    pub annotations: BTreeMap<String, String>,
    #[serde(default)]
    pub oom_kill_disable: Option<bool>,
    pub pids_limit: i64,
    pub auto_remove: bool,
    pub privileged: bool,
    pub cap_add: Vec<String>,
    pub cap_drop: Vec<String>,
    pub security_opt: Vec<String>,
    pub read_only: bool,
    pub restart_policy: String,
    pub restart_max: i64,
    pub shm_size: i64,
    pub init: bool,
    pub ulimits: Vec<String>,
    pub sysctls: BTreeMap<String, String>,
    pub devices: Vec<String>,
    pub group_add: Vec<String>,
    pub ipc_mode: String,
    pub pid_mode: String,
    pub uts_mode: String,
    pub log_driver: String,
    pub log_opts: BTreeMap<String, String>,
    pub volumes_from: Vec<String>,
    pub links: Vec<String>,
    pub volume_driver: String,
    pub rootfs_propagation: String,
    pub healthcheck: Option<crate::health::HealthConfig>,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
#[serde(default)]
pub struct State {
    pub status: String,
    pub pid: i32,
    pub pid_start: u64,
    pub monitor_pid: i32,
    pub exit_code: i32,
    pub error: String,
    pub oom_killed: bool,
    pub started_at: i128,
    pub finished_at: i128,
    pub restart_count: i64,
    pub ip: String,
    pub gateway: String,
    pub mac: String,
    pub prefix_len: u8,
    pub endpoints: Vec<EndpointState>,
    pub stopping: bool,
    pub stop_requested: bool,
    pub checkpointed: bool,
    pub paused: bool,
    pub health: String,
    pub health_failing: i64,
    pub health_log: Vec<crate::health::HealthLog>,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct Container {
    pub id: String,
    pub name: String,
    pub created: i128,
    pub spec: Spec,
    #[serde(skip)]
    pub state: State,
}

pub fn containers_root() -> PathBuf {
    util::root().join("containers")
}

impl Container {
    pub fn dir(&self) -> PathBuf {
        containers_root().join(&self.id)
    }
    pub fn short_id(&self) -> &str {
        &self.id[..12]
    }
    pub fn log_path(&self) -> PathBuf {
        self.dir().join(format!("{}-json.log", self.id))
    }
    pub fn upper(&self) -> PathBuf {
        self.dir().join("diff")
    }
    pub fn work(&self) -> PathBuf {
        self.dir().join("work")
    }
    pub fn merged(&self) -> PathBuf {
        self.dir().join("merged")
    }
    pub fn path_and_args(&self) -> (String, Vec<String>) {
        let mut all: Vec<String> = self.spec.entrypoint.clone();
        all.extend(self.spec.cmd.iter().cloned());
        if all.is_empty() {
            return (String::new(), vec![]);
        }
        (all[0].clone(), all[1..].to_vec())
    }
    pub fn command_line(&self) -> String {
        let (p, a) = self.path_and_args();
        let mut parts = vec![p];
        parts.extend(a);
        parts.join(" ")
    }

    pub fn save(&self) -> Result<()> {
        self.save_in(&containers_root())
    }

    /// Writes config.json under `root`. The name index entry is created
    /// before the config, so a crash between the two leaves an extra (stale)
    /// entry, which lookups ignore, never an unindexed container.
    pub fn save_in(&self, root: &Path) -> Result<()> {
        let dir = root.join(&self.id);
        fs::create_dir_all(&dir)?;
        crash_point(1)?;
        index::add(root, &self.name, &self.id)?;
        crash_point(2)?;
        util::write_json(&dir.join("config.json"), self)?;
        bump_generation(root);
        Ok(())
    }

    pub fn load(id: &str) -> Result<Container> {
        Self::load_in(&containers_root(), id)
    }

    pub fn load_in(root: &Path, id: &str) -> Result<Container> {
        let dir = root.join(id);
        let mut c: Container = util::read_json(&dir.join("config.json"))?;
        c.state = util::read_json(&dir.join("state.json")).unwrap_or_default();
        if c.state.status.is_empty() {
            c.state.status = "created".into();
        }
        let monitor_recording = c.state.monitor_pid > 0 && util::process_live(c.state.monitor_pid);
        if (c.state.status == "running" || c.state.status == "restarting") && !c.is_alive() && !monitor_recording {
            c.state.status = "exited".into();
            if c.state.finished_at == 0 {
                c.state.finished_at = util::now_nanos();
                c.state.exit_code = 137;
            }
        }
        Ok(c)
    }

    pub fn uses_bridge_network(&self) -> bool {
        !matches!(self.spec.network.as_str(), "host" | "none" | "") && !self.spec.network.starts_with("container:")
    }

    pub fn attachments(&self) -> Vec<NetAttach> {
        let mut out = Vec::new();
        if self.uses_bridge_network() {
            out.push(NetAttach {
                name: self.spec.network.clone(),
                aliases: self.spec.network_aliases.clone(),
                ipv4: self.spec.ip.clone(),
                ipv6: self.spec.ip6.clone(),
                link_local: self.spec.link_local_ips.clone(),
            });
        }
        for e in &self.spec.extra_networks {
            if !out.iter().any(|o| o.name == e.name) {
                out.push(e.clone());
            }
        }
        out
    }

    pub fn network_names(&self) -> Vec<String> {
        let mut v: Vec<String> = self.attachments().into_iter().map(|a| a.name).collect();
        if v.is_empty() {
            v.push(self.spec.network.clone());
        }
        v
    }

    pub fn on_network(&self, name: &str) -> bool {
        self.network_names().iter().any(|n| n == name)
    }

    pub fn endpoints(&self) -> Vec<EndpointState> {
        if !self.running() {
            return vec![];
        }
        self.state.endpoints.clone()
    }

    pub fn is_alive(&self) -> bool {
        if self.state.pid <= 0 {
            return false;
        }
        match util::process_start_time(self.state.pid) {
            Some(t) => t == self.state.pid_start,
            None => false,
        }
    }

    pub fn running(&self) -> bool {
        self.state.status == "running" && self.is_alive()
    }

    pub fn lock(&self) -> Result<util::FileLock> {
        util::lock_file(&self.dir().join(".lock"))
    }

    pub fn update_state(&self, f: impl FnOnce(&mut State)) -> Result<State> {
        let _l = self.lock()?;
        let mut st: State = util::read_json(&self.dir().join("state.json")).unwrap_or_default();
        f(&mut st);
        util::write_json(&self.dir().join("state.json"), &st)?;
        bump_generation(&containers_root());
        Ok(st)
    }

    pub fn status_string(&self) -> String {
        match self.state.status.as_str() {
            "running" if self.state.paused => {
                format!("Up {} (Paused)", util::human_duration(self.uptime_secs()))
            }
            "running" => {
                let mut s = format!("Up {}", util::human_duration(self.uptime_secs()));
                if !self.state.health.is_empty() {
                    s.push_str(&format!(" ({})", self.state.health));
                }
                s
            }
            "restarting" => format!(
                "Restarting ({}) {}",
                self.state.exit_code,
                util::ago(self.state.finished_at)
            ),
            "exited" => format!(
                "Exited ({}) {}",
                self.state.exit_code,
                util::ago(self.state.finished_at)
            ),
            "created" => "Created".into(),
            other => other.to_string(),
        }
    }

    fn uptime_secs(&self) -> i64 {
        ((util::now_nanos() - self.state.started_at) / 1_000_000_000) as i64
    }

    pub fn ports_string(&self) -> String {
        let mut parts: Vec<String> = Vec::new();
        for p in &self.spec.ports {
            if self.running() {
                for ip in p.host_ips() {
                    parts.push(format!("{}:{}->{}/{}", bracket_ip(ip), p.host_port, p.container_port, p.proto));
                }
            }
        }
        for e in &self.spec.exposed_ports {
            let (port, proto) = e.split_once('/').unwrap_or((e, "tcp"));
            let port: u16 = port.parse().unwrap_or(0);
            if !self.spec.ports.iter().any(|p| p.container_port == port && p.proto == proto) {
                parts.push(format!("{}/{}", port, proto));
            }
        }
        parts.join(", ")
    }
}

pub fn list_all() -> Result<Vec<Container>> {
    list_all_in(&containers_root())
}

pub fn list_all_in(root: &Path) -> Result<Vec<Container>> {
    let mut out = load_many(&dir_entries(root), |n| Container::load_in(root, n).ok());
    out.sort_by_key(|c| std::cmp::Reverse(c.created));
    Ok(out)
}

/// The containers that may be running or restarting, ordered like
/// [`list_all`]: every container whose status after loading is "running" or
/// "restarting" is included (loading only ever downgrades those to
/// "exited"), and others may be. Reads only `state.json` of the rest, so it
/// costs one small file per stopped container instead of two.
pub fn list_active() -> Result<Vec<Container>> {
    list_active_in(&containers_root())
}

pub fn list_active_in(root: &Path) -> Result<Vec<Container>> {
    let mut out = load_many(&dir_entries(root), |n| {
        let st: State = util::read_json(&root.join(n).join("state.json")).ok()?;
        if st.status != "running" && st.status != "restarting" {
            return None;
        }
        Container::load_in(root, n).ok()
    });
    out.sort_by_key(|c| std::cmp::Reverse(c.created));
    Ok(out)
}

fn dir_entries(root: &Path) -> Vec<String> {
    match fs::read_dir(root) {
        Ok(rd) => rd.flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect(),
        Err(_) => Vec::new(),
    }
}

/// Applies `load` to every entry (dropping `None`s, keeping entry order),
/// on several threads for large stores. The threads are joined before
/// returning, so callers stay single-threaded.
fn load_many(names: &[String], load_one: impl Fn(&str) -> Option<Container> + Sync) -> Vec<Container> {
    const PER_THREAD: usize = 256;
    const MAX_THREADS: usize = 8;
    let load_one = &load_one;
    let load = move |part: &[String]| part.iter().filter_map(|n| load_one(n)).collect::<Vec<_>>();
    let cpus = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1);
    let threads = (names.len() / PER_THREAD).min(cpus).min(MAX_THREADS);
    if threads < 2 {
        return load(names);
    }
    let chunk = names.len().div_ceil(threads);
    std::thread::scope(|s| {
        let mut handles = Vec::new();
        let mut parts = names.chunks(chunk);
        let first = parts.next().unwrap_or_default();
        for part in parts {
            match std::thread::Builder::new().spawn_scoped(s, move || load(part)) {
                Ok(h) => handles.push(Ok(h)),
                // No thread available (e.g. a pids limit): load it here.
                Err(_) => handles.push(Err(part)),
            }
        }
        let mut out = load(first);
        for h in handles {
            match h {
                Ok(h) => match h.join() {
                    Ok(v) => out.extend(v),
                    Err(p) => std::panic::resume_unwind(p),
                },
                Err(part) => out.extend(load(part)),
            }
        }
        out
    })
}

/// Resolves a container reference the way Docker does: an exact ID or name
/// (the newest container wins if both match different containers), else a
/// unique ID prefix.
pub fn find(name_or_id: &str) -> Result<Container> {
    find_in(&containers_root(), name_or_id)
}

/// Same result as [`find_scan`] without loading every container: an exact ID
/// is a directory, an exact name comes from the name index, and an ID prefix
/// of at least [`index::SHARD`] characters from one shard of the ID index.
/// Shorter prefixes list the containers directory (names only).
pub fn find_in(root: &Path, name_or_id: &str) -> Result<Container> {
    let key = name_or_id.trim_start_matches('/');
    if !index::path_safe(key) || !index::ensure(root) {
        return find_scan(root, name_or_id);
    }
    let mut exact: Option<Container> = None;
    let mut consider = |c: Container| {
        if exact.as_ref().is_none_or(|e| c.created > e.created) {
            exact = Some(c);
        }
    };
    if let Ok(c) = Container::load_in(root, key) {
        if c.id == key {
            consider(c);
        }
    }
    for id in index::list(&index::name_dir(root, key)) {
        if let Ok(c) = Container::load_in(root, &id) {
            if c.name == key {
                consider(c);
            }
        }
    }
    if let Some(c) = exact {
        return Ok(c);
    }
    let candidates = match index::shard(key) {
        Some(sh) => index::list(&index::prefix_dir(root, sh)),
        None => index::list(root),
    };
    let mut matches: Vec<Container> = Vec::new();
    for id in candidates.iter().filter(|id| id.starts_with(key)) {
        if let Ok(c) = Container::load_in(root, id) {
            if c.id.starts_with(key) {
                matches.push(c);
            }
        }
    }
    match matches.len() {
        1 => Ok(matches.pop().unwrap()),
        0 => bail!("No such container: {}", name_or_id),
        _ => Err(anyhow!("multiple containers match prefix {}", name_or_id)),
    }
}

/// Reference lookup: loads every container.
pub fn find_scan(root: &Path, name_or_id: &str) -> Result<Container> {
    find_among(&list_all_in(root)?, name_or_id)
}

/// The lookup rule over all containers, newest first (as `list_all` sorts).
pub fn find_among(all: &[Container], name_or_id: &str) -> Result<Container> {
    let key = name_or_id.trim_start_matches('/');
    if let Some(c) = all.iter().find(|c| c.id == key || c.name == key) {
        return Ok(c.clone());
    }
    let matches: Vec<&Container> = all.iter().filter(|c| c.id.starts_with(key)).collect();
    match matches.len() {
        1 => Ok(matches[0].clone()),
        0 => bail!("No such container: {}", name_or_id),
        _ => Err(anyhow!("multiple containers match prefix {}", name_or_id)),
    }
}

/// Removes a container's directory, then its index entries.
pub fn remove_dir(c: &Container) -> Result<()> {
    remove_dir_in(&containers_root(), c)
}

pub fn remove_dir_in(root: &Path, c: &Container) -> Result<()> {
    crate::image::remove_tree(&root.join(&c.id))?;
    crash_point(1)?;
    index::remove(root, &c.name, &c.id);
    bump_generation(root);
    Ok(())
}

const GENERATION: &str = ".gen";

/// A token that changes after every write of any container's config.json or
/// state.json and after every container removal (by this version of fdock).
/// A reader that reads the token before reading containers and later sees
/// the same token knows that none of those writes completed in between.
/// Empty if no write happened yet.
pub fn store_generation() -> String {
    generation_in(&containers_root())
}

fn generation_in(root: &Path) -> String {
    fs::read_to_string(root.join(GENERATION)).unwrap_or_default()
}

/// Called after each such write: overwrites the token in place with a new
/// random one of the same length. (Replacing the file by rename costs a
/// directory update in the large containers directory, ~0.5 ms each.) A
/// reader racing with a write may see a mix of two tokens; that differs from
/// the token it had, so it only causes one extra reload. Best effort: if the
/// write fails, readers keep the previous token, so caches keyed on it rely
/// on their own age limit.
fn bump_generation(root: &Path) {
    use std::os::unix::fs::FileExt;
    let token = util::random_id();
    if let Ok(f) = fs::OpenOptions::new().write(true).create(true).truncate(false).open(root.join(GENERATION)) {
        let _ = f.write_all_at(&token.as_bytes()[..32], 0);
    }
}

#[cfg(test)]
thread_local! {
    /// Test-only fault injection: the next multi-step store write stops
    /// ("crashes") after this step.
    static CRASH_AFTER: std::cell::Cell<Option<u32>> = const { std::cell::Cell::new(None) };
}

#[cfg(test)]
fn crash_point(step: u32) -> Result<()> {
    if CRASH_AFTER.with(|c| c.get()) == Some(step) {
        CRASH_AFTER.with(|c| c.set(None));
        bail!("injected crash after step {}", step);
    }
    Ok(())
}

#[cfg(not(test))]
#[inline(always)]
fn crash_point(_: u32) -> Result<()> {
    Ok(())
}

/// Lookup index under `<containers root>/.idx` (empty files):
///   `n/<name>/<id>`       every container by name
///   `p/<id[..SHARD]>/<id>` every container by the start of its ID
///   `v1`                   marker: all containers present when it was
///                          written were indexed
///
/// Invariant (completeness): every container directory `<id>` whose
/// config.json holds a path-safe name `n` has `n/<n>/<id>`, and if `id` is
/// path-safe and at least SHARD bytes, `p/<id[..SHARD]>/<id>`. Entries may be
/// stale (renamed or removed containers): readers load config.json and
/// check. `save_in` adds entries before writing config.json, entries are
/// removed only after the container directory is gone, and the marker is
/// written only after every existing container was indexed. Only writers
/// that maintain the index (this version of fdock onwards) may change the
/// store once the marker exists; deleting `.idx` makes the next lookup
/// rebuild it.
pub mod index {
    use super::*;

    pub const SHARD: usize = 3;
    const MARKER: &str = "v1";

    pub fn dir(root: &Path) -> PathBuf {
        root.join(".idx")
    }

    pub fn name_dir(root: &Path, name: &str) -> PathBuf {
        dir(root).join("n").join(name)
    }

    pub fn prefix_dir(root: &Path, shard: &str) -> PathBuf {
        dir(root).join("p").join(shard)
    }

    /// Strings usable as one directory entry. Other names (only possible in
    /// hand-edited stores: `validate_name` forbids them) are never indexed,
    /// and lookups of them always scan.
    pub fn path_safe(s: &str) -> bool {
        !s.is_empty() && s != "." && s != ".." && s.len() <= 255 && !s.contains(['/', '\0'])
    }

    /// The ID-index shard for an ID or ID prefix, if it is long enough.
    pub fn shard(id: &str) -> Option<&str> {
        (path_safe(id) && id.len() >= SHARD && id.is_char_boundary(SHARD)).then(|| &id[..SHARD]).filter(|s| path_safe(s))
    }

    fn touch(d: &Path, entry: &str) -> Result<()> {
        for _ in 0..8 {
            fs::create_dir_all(d)?;
            match fs::OpenOptions::new().write(true).create(true).truncate(false).open(d.join(entry)) {
                Ok(_) => return Ok(()),
                // A concurrent remove() emptied and deleted the directory.
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(e) => return Err(e.into()),
            }
        }
        bail!("index {}: directory keeps disappearing", d.display())
    }

    fn untouch(d: &Path, entry: &str) {
        let _ = fs::remove_file(d.join(entry));
        let _ = fs::remove_dir(d);
    }

    pub fn add(root: &Path, name: &str, id: &str) -> Result<()> {
        if !path_safe(id) {
            return Ok(());
        }
        if path_safe(name) {
            touch(&name_dir(root, name), id)?;
        }
        if let Some(sh) = shard(id) {
            touch(&prefix_dir(root, sh), id)?;
        }
        Ok(())
    }

    pub fn remove(root: &Path, name: &str, id: &str) {
        if !path_safe(id) {
            return;
        }
        if path_safe(name) {
            untouch(&name_dir(root, name), id);
        }
        if let Some(sh) = shard(id) {
            untouch(&prefix_dir(root, sh), id);
        }
    }

    /// Entry names of a directory (unvalidated).
    pub fn list(d: &Path) -> Vec<String> {
        match fs::read_dir(d) {
            Ok(rd) => rd.flatten().filter_map(|e| e.file_name().into_string().ok()).collect(),
            Err(_) => Vec::new(),
        }
    }

    /// Indexes every existing container once per store. False if the index
    /// could not be completed (callers then scan).
    pub fn ensure(root: &Path) -> bool {
        if dir(root).join(MARKER).exists() {
            return true;
        }
        let Ok(all) = list_all_in(root) else { return false };
        for c in &all {
            if add(root, &c.name, &c.id).is_err() {
                return false;
            }
        }
        fs::create_dir_all(dir(root)).is_ok() && util::write_atomic(&dir(root).join(MARKER), b"").is_ok()
    }
}

const ADJECTIVES: &[&str] = &[
    "admiring", "brave", "clever", "dazzling", "eager", "focused", "gallant", "happy", "jolly",
    "keen", "lucid", "modest", "nifty", "optimistic", "practical", "quirky", "relaxed", "serene",
    "tender", "upbeat", "vibrant", "wizardly", "youthful", "zealous", "bold", "calm", "crisp",
];
const NOUNS: &[&str] = &[
    "turing", "lovelace", "hopper", "knuth", "ritchie", "thompson", "torvalds", "babbage",
    "dijkstra", "hamilton", "liskov", "lamport", "shannon", "noether", "curie", "euler", "gauss",
    "hypatia", "kepler", "newton", "pascal", "ramanujan", "tesla", "wozniak", "yalow", "bohr",
];

/// The newest container whose name is `name` (what `list_all().find(name)`
/// returns), loading only the containers the name index lists for it.
/// Scans every container when the index is unavailable or cannot hold the
/// name.
pub fn name_holder(name: &str) -> Result<Option<Container>> {
    name_holder_in(&containers_root(), name)
}

pub fn name_holder_in(root: &Path, name: &str) -> Result<Option<Container>> {
    if !index::path_safe(name) || !index::ensure(root) {
        return Ok(list_all_in(root)?.into_iter().find(|c| c.name == name));
    }
    let mut best: Option<Container> = None;
    for id in index::list(&index::name_dir(root, name)) {
        if let Ok(c) = Container::load_in(root, &id) {
            if c.name == name && best.as_ref().is_none_or(|b| c.created > b.created) {
                best = Some(c);
            }
        }
    }
    Ok(best)
}

/// Whether `id` is a stored container that counts as holding its network
/// leases: running, or created and not yet started. Loads only that
/// container (same answer as searching `list_all` for it, by I1: a
/// container's directory is named after its ID).
pub fn holds_leases(id: &str) -> bool {
    if !index::path_safe(id) {
        return false;
    }
    match Container::load(id) {
        Ok(c) => c.id == id && (c.is_alive() || c.state.status == "created"),
        Err(_) => false,
    }
}

pub fn generate_name() -> String {
    let root = containers_root();
    for attempt in 0..100 {
        let id = util::random_id();
        let b = hex::decode(&id[..8]).unwrap_or_default();
        let a = ADJECTIVES[b[0] as usize % ADJECTIVES.len()];
        let n = NOUNS[b[1] as usize % NOUNS.len()];
        let name = if attempt < 10 {
            format!("{}_{}", a, n)
        } else {
            format!("{}_{}{}", a, n, b[2] % 10)
        };
        if !matches!(name_holder_in(&root, &name), Ok(Some(_))) {
            return name;
        }
    }
    util::random_id()[..12].to_string()
}

pub fn validate_name(name: &str) -> Result<()> {
    let ok = !name.is_empty()
        && name.chars().next().map(|c| c.is_ascii_alphanumeric()).unwrap_or(false)
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '.' || c == '-');
    if !ok {
        bail!(
            "invalid container name ({}): only [a-zA-Z0-9][a-zA-Z0-9_.-] are allowed",
            name
        );
    }
    Ok(())
}

#[cfg(test)]
mod lookup_tests {
    //! `find_in` (indexed) must answer exactly like `find_scan` (loads every
    //! container, the pre-index algorithm) on every store reachable through
    //! the store's writers, including crashes between their steps.
    use super::*;
    use proptest::prelude::*;

    const NAMES: &[&str] = &["web", "db", "abc", "ab", "abcd", "abd", "a", "x1", "fdock-build-1", "web.1", "a-b_c"];
    const ID_PREFIXES: &[&str] = &["", "a", "ab", "abc", "abcd", "abd", "abc0", "f"];

    #[derive(Debug, Clone)]
    enum Op {
        /// Old fdock (no index) creates a container; only before the index exists.
        Legacy { name: usize, prefix: usize, seed: u64 },
        Create { name: usize, prefix: usize, seed: u64 },
        /// A container named after another container's full ID (or a prefix of it).
        NameAsId { target: usize, len: usize, seed: u64 },
        /// `ops::rename`: save with the new name; old entries stay (stale).
        Rename { target: usize, name: usize },
        /// A writer saving an older snapshot (`update`/`network connect` racing a rename).
        StaleSave { snapshot: usize },
        /// `remove_dir` with the given (possibly stale) copy.
        Remove { snapshot: usize },
        /// Crash inside `save_in` after step 1 or 2.
        CrashSave { name: usize, prefix: usize, seed: u64, existing: Option<usize>, step: u32 },
        /// Crash inside `remove_dir` after its first step.
        CrashRemove { snapshot: usize },
        /// Non-container entries in the containers directory.
        Junk { kind: usize },
        /// First lookup by an index-aware fdock (builds the index if missing).
        Lookup,
    }

    fn op() -> impl Strategy<Value = Op> {
        let n = 0..NAMES.len();
        let p = 0..ID_PREFIXES.len();
        prop_oneof![
            1 => (n.clone(), p.clone(), any::<u64>()).prop_map(|(name, prefix, seed)| Op::Legacy { name, prefix, seed }),
            3 => (n.clone(), p.clone(), any::<u64>()).prop_map(|(name, prefix, seed)| Op::Create { name, prefix, seed }),
            1 => (any::<usize>(), 0..66usize, any::<u64>()).prop_map(|(target, len, seed)| Op::NameAsId { target, len, seed }),
            2 => (any::<usize>(), n.clone()).prop_map(|(target, name)| Op::Rename { target, name }),
            1 => any::<usize>().prop_map(|snapshot| Op::StaleSave { snapshot }),
            2 => any::<usize>().prop_map(|snapshot| Op::Remove { snapshot }),
            1 => (n, p, any::<u64>(), proptest::option::of(any::<usize>()), 1..3u32).prop_map(|(name, prefix, seed, existing, step)| Op::CrashSave { name, prefix, seed, existing, step }),
            1 => any::<usize>().prop_map(|snapshot| Op::CrashRemove { snapshot }),
            1 => (0..4usize).prop_map(|kind| Op::Junk { kind }),
            1 => Just(Op::Lookup),
        ]
    }

    fn hex_id(prefix: &str, seed: u64) -> String {
        let mut s = prefix.to_string();
        let mut x = seed | 1;
        while s.len() < 64 {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            s.push(char::from_digit((x % 16) as u32, 16).unwrap());
        }
        s
    }

    struct World {
        root: PathBuf,
        clock: i128,
        ids: Vec<String>,
        snapshots: Vec<Container>,
        indexed: bool,
    }

    impl World {
        fn container(&mut self, id: String, name: String) -> Container {
            self.clock += 1;
            Container { id, name, created: self.clock, ..Default::default() }
        }
        fn pick(&self, i: usize) -> Option<String> {
            (!self.ids.is_empty()).then(|| self.ids[i % self.ids.len()].clone())
        }
        fn save(&mut self, c: Container) {
            c.save_in(&self.root).unwrap();
            self.ids.push(c.id.clone());
            self.snapshots.push(c);
        }
        fn apply(&mut self, op: &Op) {
            match op.clone() {
                Op::Legacy { name, prefix, seed } => {
                    if self.indexed {
                        return;
                    }
                    let c = self.container(hex_id(ID_PREFIXES[prefix], seed), NAMES[name].into());
                    fs::create_dir_all(self.root.join(&c.id)).unwrap();
                    util::write_json(&self.root.join(&c.id).join("config.json"), &c).unwrap();
                    self.ids.push(c.id.clone());
                    self.snapshots.push(c);
                }
                Op::Create { name, prefix, seed } => {
                    let c = self.container(hex_id(ID_PREFIXES[prefix], seed), NAMES[name].into());
                    self.save(c);
                }
                Op::NameAsId { target, len, seed } => {
                    if let Some(t) = self.pick(target) {
                        let name = t[..len.min(t.len())].to_string();
                        if index::path_safe(&name) {
                            let c = self.container(hex_id("", seed), name);
                            self.save(c);
                        }
                    }
                }
                Op::Rename { target, name } => {
                    if let Some(id) = self.pick(target) {
                        if let Ok(mut c) = Container::load_in(&self.root, &id) {
                            c.name = NAMES[name].into();
                            self.save(c);
                        }
                    }
                }
                Op::StaleSave { snapshot } => {
                    if !self.snapshots.is_empty() {
                        let c = self.snapshots[snapshot % self.snapshots.len()].clone();
                        self.save(c);
                    }
                }
                Op::Remove { snapshot } => {
                    if !self.snapshots.is_empty() {
                        let c = self.snapshots[snapshot % self.snapshots.len()].clone();
                        remove_dir_in(&self.root, &c).unwrap();
                    }
                }
                Op::CrashSave { name, prefix, seed, existing, step } => {
                    let c = match existing.and_then(|i| self.pick(i)).and_then(|id| Container::load_in(&self.root, &id).ok()) {
                        Some(mut c) => {
                            c.name = NAMES[name].into();
                            c
                        }
                        None => self.container(hex_id(ID_PREFIXES[prefix], seed), NAMES[name].into()),
                    };
                    CRASH_AFTER.with(|x| x.set(Some(step)));
                    assert!(c.save_in(&self.root).is_err());
                    self.ids.push(c.id);
                }
                Op::CrashRemove { snapshot } => {
                    if !self.snapshots.is_empty() {
                        let c = self.snapshots[snapshot % self.snapshots.len()].clone();
                        CRASH_AFTER.with(|x| x.set(Some(1)));
                        assert!(remove_dir_in(&self.root, &c).is_err());
                    }
                }
                Op::Junk { kind } => {
                    let _ = match kind {
                        0 => fs::write(self.root.join(".names.lock"), b""),
                        1 => fs::create_dir_all(self.root.join("abcjunk")),
                        2 => fs::create_dir_all(self.root.join("abc0bad")).and_then(|_| fs::write(self.root.join("abc0bad/config.json"), b"{not json")),
                        _ => fs::write(self.root.join("abfile"), b"x"),
                    };
                }
                Op::Lookup => {
                    self.indexed = true;
                    let _ = find_in(&self.root, "web");
                }
            }
        }
        fn keys(&self) -> Vec<String> {
            let mut keys: Vec<String> = vec![
                "", "/", "/web", ".", "..", "a/b", ".idx", ".idx/n", "n", "p", "v1", ".names.lock", "abcjunk", "abc0bad", "abfile", "zzz", "nonexistent",
            ]
            .into_iter()
            .map(String::from)
            .collect();
            keys.extend(NAMES.iter().map(|n| n.to_string()));
            keys.extend(ID_PREFIXES.iter().map(|n| n.to_string()));
            for id in &self.ids {
                for l in [1, 2, 3, 4, 5, 12, 63, 64] {
                    keys.push(id[..l].to_string());
                }
                keys.push(format!("/{}", id));
                keys.push(format!("{}0", id));
            }
            for c in &self.snapshots {
                keys.push(c.name.clone());
                keys.push(format!("/{}", c.name));
            }
            let mut seen = std::collections::HashSet::new();
            keys.retain(|k| seen.insert(k.clone()));
            keys
        }
    }

    fn outcome(r: Result<Container>) -> std::result::Result<(String, String), String> {
        r.map(|c| (c.id, c.name)).map_err(|e| e.to_string())
    }

    proptest! {
        #![proptest_config(ProptestConfig { cases: 400, ..ProptestConfig::default() })]
        #[test]
        fn indexed_lookup_matches_full_scan(ops in proptest::collection::vec(op(), 1..40)) {
            let dir = std::env::temp_dir().join(format!("fdock-lookup-{}-{}", std::process::id(), util::random_id()));
            let mut w = World { root: dir.join("containers"), clock: 1000, ids: Vec::new(), snapshots: Vec::new(), indexed: false };
            fs::create_dir_all(&w.root).unwrap();
            for op in &ops {
                w.apply(op);
                // Check after every step, not just at the end.
                if w.indexed || matches!(op, Op::Lookup) {
                    let all = list_all_in(&w.root).unwrap();
                    for k in w.keys() {
                        let fast = outcome(find_in(&w.root, &k));
                        prop_assert_eq!(&fast, &outcome(find_among(&all, &k)), "key {:?} after {:?}", k, op);
                        // Name conflict checks (create/rename) must see exactly what a scan sees.
                        let holder = name_holder_in(&w.root, &k).unwrap().map(|c| c.id);
                        prop_assert_eq!(holder, all.iter().find(|c| c.name == k).map(|c| c.id.clone()), "holder {:?} after {:?}", k, op);
                    }
                }
            }
            w.indexed = true;
            let all = list_all_in(&w.root).unwrap();
            for k in w.keys() {
                prop_assert_eq!(outcome(find_in(&w.root, &k)), outcome(find_among(&all, &k)), "key {:?} at end", k);
            }
            let _ = fs::remove_dir_all(&dir);
        }
    }

    #[test]
    fn list_active_keeps_every_running_or_restarting_container() {
        let dir = std::env::temp_dir().join(format!("fdock-active-{}", util::random_id()));
        let root = dir.join("containers");
        let me = std::process::id() as i32;
        let my_start = util::process_start_time(me).unwrap();
        // Enough containers for the threaded loader; every state kind repeats.
        for i in 0..1100u64 {
            let c = Container { id: hex_id("", 2 * i + 1), name: format!("c{}", i), created: (i as i128 * 7919) % 1000, ..Default::default() };
            c.save_in(&root).unwrap();
            let mut st = State::default();
            match i % 7 {
                0 => {
                    st.status = "running".into();
                    st.pid = me;
                    st.pid_start = my_start;
                }
                1 => st.status = "running".into(), // dead pid: loads as exited
                2 => {
                    // A live monitor keeps it "restarting"; the next one is downgraded.
                    st.status = "restarting".into();
                    st.monitor_pid = if i % 2 == 0 { me } else { 0 };
                }
                3 => st.status = "exited".into(),
                4 => st.status = "created".into(),
                5 => continue, // no state.json
                _ => {
                    st.status = "running".into();
                    st.pid = me;
                    st.pid_start = my_start;
                    st.paused = true;
                }
            }
            util::write_json(&root.join(&c.id).join("state.json"), &st).unwrap();
        }
        fs::create_dir_all(root.join("junkdir")).unwrap();
        let shown = |l: Vec<Container>| l.into_iter().filter(|c| c.running() || c.state.status == "restarting").map(|c| c.id).collect::<Vec<_>>();
        let want = shown(list_all_in(&root).unwrap());
        assert!(want.len() > 350, "{}", want.len());
        assert_eq!(shown(list_active_in(&root).unwrap()), want);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn every_store_write_changes_the_generation() {
        let dir = std::env::temp_dir().join(format!("fdock-gen-{}", util::random_id()));
        let root = dir.join("containers");
        let mut c = Container { id: hex_id("abc", 9), name: "web".into(), created: 1, ..Default::default() };
        let g0 = generation_in(&root);
        c.save_in(&root).unwrap();
        let g1 = generation_in(&root);
        assert!(!g1.is_empty() && g1 != g0);
        c.name = "web2".into();
        c.save_in(&root).unwrap();
        let g2 = generation_in(&root);
        assert_ne!(g2, g1);
        remove_dir_in(&root, &c).unwrap();
        assert_ne!(generation_in(&root), g2);
        // The token file is not a container.
        assert!(list_all_in(&root).unwrap().is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn index_entries_follow_the_layout() {
        let dir = std::env::temp_dir().join(format!("fdock-lookup-layout-{}", util::random_id()));
        let root = dir.join("containers");
        let c = Container { id: hex_id("abc", 7), name: "web".into(), created: 1, ..Default::default() };
        c.save_in(&root).unwrap();
        assert!(root.join(".idx/n/web").join(&c.id).exists());
        assert!(root.join(".idx/p/abc").join(&c.id).exists());
        remove_dir_in(&root, &c).unwrap();
        assert!(!root.join(".idx/n/web").exists());
        assert!(!root.join(".idx/p/abc").exists());
        let _ = fs::remove_dir_all(&dir);
    }
}
