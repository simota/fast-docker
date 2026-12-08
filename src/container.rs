use crate::util;
use anyhow::{anyhow, bail, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;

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
        fs::create_dir_all(self.dir())?;
        util::write_json(&self.dir().join("config.json"), self)
    }

    pub fn load(id: &str) -> Result<Container> {
        let dir = containers_root().join(id);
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
    let mut out = Vec::new();
    if let Ok(rd) = fs::read_dir(containers_root()) {
        for e in rd.flatten() {
            if let Ok(c) = Container::load(&e.file_name().to_string_lossy()) {
                out.push(c);
            }
        }
    }
    out.sort_by_key(|c| std::cmp::Reverse(c.created));
    Ok(out)
}

pub fn find(name_or_id: &str) -> Result<Container> {
    let key = name_or_id.trim_start_matches('/');
    let all = list_all()?;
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

pub fn generate_name() -> String {
    let all = list_all().unwrap_or_default();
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
        if !all.iter().any(|c| c.name == name) {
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
