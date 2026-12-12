use crate::container::{Container, EndpointState};
use crate::util;
use anyhow::{anyhow, bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::Command;

#[derive(Serialize, Deserialize, Clone, Default)]
pub struct Meta {
    pub name: String,
    pub created: i128,
    pub stdio: Vec<String>,
    pub mounts: Vec<(String, String)>,
    pub external_net: bool,
    pub endpoints: Vec<EndpointState>,
}

pub fn base_dir(c: &Container, dir: Option<&str>) -> PathBuf {
    match dir {
        Some(d) => PathBuf::from(d),
        None => c.dir().join("checkpoints"),
    }
}

pub fn path(c: &Container, name: &str, dir: Option<&str>) -> Result<PathBuf> {
    if name.is_empty() || name.contains('/') || name.starts_with('.') {
        bail!("invalid checkpoint name {:?}", name);
    }
    Ok(base_dir(c, dir).join(name))
}

pub fn criu_available() -> Result<()> {
    if !crate::network::which("criu") {
        bail!("checkpoint/restore requires criu (https://criu.org) in PATH");
    }
    if crate::rootless::active() {
        bail!("checkpoint/restore is not supported in rootless mode");
    }
    Ok(())
}

pub fn mount_sources(c: &Container) -> Vec<(String, PathBuf)> {
    let mut out: Vec<(String, PathBuf)> = Vec::new();
    for name in ["hostname", "hosts", "resolv.conf"] {
        let dest = format!("/etc/{}", name);
        if !c.spec.mounts.iter().any(|m| m.destination == dest) {
            out.push((dest, c.dir().join(name)));
        }
    }
    for m in &c.spec.mounts {
        match m.kind.as_str() {
            "tmpfs" => {}
            "volume" => out.push((m.destination.clone(), crate::runtime::volume_dir(&m.name))),
            _ => out.push((m.destination.clone(), PathBuf::from(&m.source))),
        }
    }
    if c.spec.init {
        if let Ok(exe) = crate::init::binary() {
            out.push(("/sbin/docker-init".into(), exe));
        }
    }
    for d in &c.spec.devices {
        let mut p = d.split(':');
        let src = p.next().unwrap_or_default().to_string();
        let dst = p.next().map(String::from).unwrap_or_else(|| src.clone());
        out.push((dst, PathBuf::from(src)));
    }
    out
}

fn external_mounts(c: &Container) -> Result<Vec<(String, String, String)>> {
    let pid = c.state.pid;
    let info = fs::read_to_string(format!("/proc/{}/mountinfo", pid))?;
    let internal = ["proc", "sysfs", "tmpfs", "devpts", "mqueue", "cgroup2", "cgroup"];
    let root = PathBuf::from(format!("/proc/{}/root", pid));
    let candidates: Vec<(String, PathBuf, Option<PathBuf>)> = mount_sources(c)
        .into_iter()
        .map(|(d, s)| {
            let resolved = fs::canonicalize(crate::mounts::secure_join(&root, &d)).ok();
            (d, s, resolved)
        })
        .collect();
    let mut out = Vec::new();
    for (i, line) in info.lines().enumerate() {
        let f: Vec<&str> = line.split_whitespace().collect();
        let sep = f.iter().position(|x| *x == "-").ok_or_else(|| anyhow!("bad mountinfo"))?;
        let mountpoint = f[4].to_string();
        let fstype = f[sep + 1];
        if mountpoint == "/" || internal.contains(&fstype) {
            continue;
        }
        let full = root.join(mountpoint.trim_start_matches('/'));
        let hit = candidates.iter().find(|(d, _, r)| *d == mountpoint || r.as_deref() == Some(full.as_path()));
        match hit {
            Some((_, src, _)) => out.push((format!("m{}", i), mountpoint, src.to_string_lossy().to_string())),
            None => bail!("cannot checkpoint container with unknown external mount {}", mountpoint),
        }
    }
    Ok(out)
}

fn log_tail(p: &Path) -> String {
    let s = fs::read_to_string(p).unwrap_or_default();
    s.lines().filter(|l| l.contains("Error")).take(5).collect::<Vec<_>>().join("; ")
}

pub fn create(c: &Container, name: &str, dir: Option<&str>, leave_running: bool) -> Result<()> {
    criu_available()?;
    if !c.running() {
        bail!("container {} is not running", c.id);
    }
    if c.spec.tty {
        bail!("checkpoint of a container with a TTY is not supported");
    }
    let target = path(c, name, dir)?;
    if target.exists() {
        bail!("checkpoint with name {} already exists for container {}", name, c.name);
    }
    fs::create_dir_all(&target)?;
    let pid = c.state.pid;
    let stdio: Vec<String> = (0..3)
        .map(|fd| fs::read_link(format!("/proc/{}/fd/{}", pid, fd)).map(|p| p.to_string_lossy().to_string()).unwrap_or_default())
        .collect();
    let mounts = external_mounts(c)?;
    let net_ino = fs::metadata(format!("/proc/{}/ns/net", pid))?.ino();
    let self_net = fs::metadata("/proc/self/ns/net")?.ino();
    let external_net = !c.state.endpoints.is_empty() && net_ino != self_net;
    let mut cmd = Command::new("criu");
    cmd.arg("dump")
        .arg("-t")
        .arg(pid.to_string())
        .arg("-D")
        .arg(&target)
        .arg("-o")
        .arg("dump.log")
        .args(["--manage-cgroups=ignore", "--tcp-established", "--file-locks", "--ext-unix-sk"]);
    for (key, mp, _) in &mounts {
        cmd.arg("--ext-mount-map").arg(format!("{}:{}", mp, key));
    }
    if external_net {
        cmd.arg("--external").arg(format!("net[{}]:extnet", net_ino));
    }
    if leave_running {
        cmd.arg("--leave-running");
    } else {
        c.update_state(|s| {
            s.stopping = true;
            s.checkpointed = true;
        })?;
    }
    let st = cmd.status().context("run criu")?;
    if !st.success() {
        if !leave_running {
            c.update_state(|s| {
                s.stopping = false;
                s.checkpointed = false;
            })?;
        }
        let msg = log_tail(&target.join("dump.log"));
        let _ = crate::image::remove_tree(&target);
        bail!("criu dump failed: {}", msg);
    }
    let meta = Meta {
        name: name.into(),
        created: util::now_nanos(),
        stdio,
        mounts: mounts.into_iter().map(|(k, mp, _)| (k, mp)).collect(),
        external_net,
        endpoints: c.state.endpoints.clone(),
    };
    util::write_json(&target.join("fast-docker-checkpoint.json"), &meta)?;
    if !leave_running {
        crate::ops::wait_stopped(&c.id, std::time::Duration::from_secs(10))?;
    }
    crate::events::container("checkpoint", c, &[("checkpoint", name)]);
    Ok(())
}

pub fn list(c: &Container, dir: Option<&str>) -> Vec<Meta> {
    let mut out = Vec::new();
    if let Ok(rd) = fs::read_dir(base_dir(c, dir)) {
        for e in rd.flatten() {
            if let Ok(m) = util::read_json::<Meta>(&e.path().join("fast-docker-checkpoint.json")) {
                out.push(m);
            }
        }
    }
    out.sort_by_key(|m| m.created);
    out
}

pub fn remove(c: &Container, name: &str, dir: Option<&str>) -> Result<()> {
    let p = path(c, name, dir)?;
    if !p.join("fast-docker-checkpoint.json").exists() {
        bail!("checkpoint {} does not exist for container {}", name, c.name);
    }
    crate::image::remove_tree(&p)
}

pub fn load(dir: &Path) -> Result<Meta> {
    util::read_json(&dir.join("fast-docker-checkpoint.json")).with_context(|| format!("checkpoint not found at {}", dir.display()))
}
