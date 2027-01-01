use crate::container::Spec;
use anyhow::{bail, Context, Result};
use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;

const CG_ROOT: &str = "/sys/fs/cgroup";
const CONTROLLERS: [&str; 5] = ["cpu", "memory", "pids", "io", "cpuset"];

pub fn base() -> PathBuf {
    match std::env::var("FAST_DOCKER_CGROUP_PARENT") {
        Ok(p) => PathBuf::from(CG_ROOT).join(p.trim_start_matches('/')),
        Err(_) => PathBuf::from(CG_ROOT).join("fast-docker"),
    }
}

fn available(dir: &std::path::Path) -> Vec<String> {
    fs::read_to_string(dir.join("cgroup.controllers"))
        .unwrap_or_default()
        .split_whitespace()
        .map(String::from)
        .collect()
}

fn enable_controllers(dir: &std::path::Path) -> Result<()> {
    let avail = available(dir);
    let want: Vec<String> = CONTROLLERS
        .iter()
        .filter(|c| avail.iter().any(|a| a == *c))
        .map(|c| format!("+{}", c))
        .collect();
    if want.is_empty() {
        return Ok(());
    }
    let path = dir.join("cgroup.subtree_control");
    match fs::write(&path, want.join(" ")) {
        Ok(()) => Ok(()),
        Err(e) if e.raw_os_error() == Some(libc::EBUSY) => {
            evacuate(dir)?;
            fs::write(&path, want.join(" ")).with_context(|| format!("write {}", path.display()))
        }
        Err(e) => Err(e).with_context(|| format!("write {}", path.display())),
    }
}

fn evacuate(dir: &std::path::Path) -> Result<()> {
    let init = dir.join("init");
    fs::create_dir_all(&init)?;
    let procs = fs::read_to_string(dir.join("cgroup.procs")).unwrap_or_default();
    for pid in procs.lines() {
        let _ = fs::write(init.join("cgroup.procs"), pid);
    }
    Ok(())
}

pub fn ensure_base() -> Result<PathBuf> {
    let b = base();
    if !PathBuf::from(CG_ROOT).join("cgroup.controllers").exists() {
        bail!("cgroup v2 unified hierarchy is required at /sys/fs/cgroup");
    }
    let subtree = |d: &std::path::Path| fs::read_to_string(d.join("cgroup.subtree_control")).unwrap_or_default();
    if !b.exists() || !available(&b).iter().any(|c| c == "pids") {
        enable_controllers(b.parent().unwrap())?;
        fs::create_dir_all(&b)?;
    }
    if !subtree(&b).contains("pids") {
        enable_controllers(&b)?;
    }
    Ok(b)
}

pub fn path_for(id: &str) -> PathBuf {
    match crate::container::Container::load(id) {
        Ok(c) => path_for_spec(id, &c.spec),
        Err(_) => base().join(id),
    }
}

pub fn path_for_spec(id: &str, spec: &Spec) -> PathBuf {
    match spec.cgroup_parent.trim_start_matches('/') {
        "" => base().join(id),
        parent => PathBuf::from(CG_ROOT).join(parent).join(id),
    }
}

fn ensure_parent(dir: &std::path::Path) -> Result<()> {
    let root = PathBuf::from(CG_ROOT);
    let mut cur = root.clone();
    for part in dir.strip_prefix(&root).unwrap_or(dir).components() {
        if !fs::read_to_string(cur.join("cgroup.subtree_control")).unwrap_or_default().contains("pids") {
            enable_controllers(&cur)?;
        }
        cur = cur.join(part);
        fs::create_dir_all(&cur)?;
    }
    if !fs::read_to_string(cur.join("cgroup.subtree_control")).unwrap_or_default().contains("pids") {
        enable_controllers(&cur)?;
    }
    Ok(())
}

fn write(dir: &std::path::Path, file: &str, value: &str) -> Result<()> {
    fs::write(dir.join(file), value).with_context(|| format!("set {}={}", file, value))
}

pub fn available_mems() -> String {
    fs::read_to_string(PathBuf::from(CG_ROOT).join("cpuset.mems.effective")).map(|s| s.trim().to_string()).ok().filter(|s| !s.is_empty()).unwrap_or_else(|| "0".into())
}

fn write_io(dir: &std::path::Path, file: &str, value: &str) -> Result<()> {
    let path = dir.join(file);
    fs::write(&path, value).map_err(|e| {
        let reason = match e.kind() {
            std::io::ErrorKind::NotFound => "no such file or directory".to_string(),
            _ => e.to_string(),
        };
        anyhow::anyhow!(
            "failed to create task for container: failed to create shim task: OCI runtime create failed: runc create failed: unable to start container process: error during container init: error setting cgroup config for procHooks process: openat2 {}: {}",
            path.display(),
            reason
        )
    })
}

fn device_numbers(path: &str) -> Option<String> {
    use std::os::unix::fs::MetadataExt;
    let rdev = fs::metadata(path).ok()?.rdev();
    Some(format!("{}:{}", libc::major(rdev), libc::minor(rdev)))
}

fn io_weight(blkio: u64) -> u64 {
    1 + (blkio.saturating_sub(10)) * 9999 / 990
}

pub fn create(id: &str, spec: &Spec) -> Result<PathBuf> {
    ensure_base()?;
    let dir = path_for_spec(id, spec);
    if let Some(parent) = dir.parent().filter(|_| !spec.cgroup_parent.is_empty()) {
        ensure_parent(parent)?;
    }
    fs::create_dir_all(&dir)?;
    apply(&dir, spec)?;
    Ok(dir)
}

pub fn apply(dir: &std::path::Path, spec: &Spec) -> Result<()> {
    if spec.memory > 0 {
        write(dir, "memory.max", &spec.memory.to_string())?;
        if spec.memory_swap > 0 {
            let swap = (spec.memory_swap - spec.memory).max(0);
            let _ = write(dir, "memory.swap.max", &swap.to_string());
        } else if spec.memory_swap == 0 {
            let _ = write(dir, "memory.swap.max", &spec.memory.to_string());
        }
    }
    if spec.memory_reservation > 0 {
        write(dir, "memory.low", &spec.memory_reservation.to_string())?;
    }
    let period = if spec.cpu_period > 0 { spec.cpu_period } else { 100_000 };
    if spec.nano_cpus > 0 {
        let quota = spec.nano_cpus * period / 1_000_000_000;
        write(dir, "cpu.max", &format!("{} {}", quota, period))?;
    } else if spec.cpu_quota > 0 {
        write(dir, "cpu.max", &format!("{} {}", spec.cpu_quota, period))?;
    }
    if spec.cpu_shares > 0 {
        let weight = 1 + ((spec.cpu_shares.max(2) - 2) * 9999) / 262142;
        write(dir, "cpu.weight", &weight.to_string())?;
    }
    if spec.pids_limit > 0 {
        write(dir, "pids.max", &spec.pids_limit.to_string())?;
    } else if spec.pids_limit < 0 {
        write(dir, "pids.max", "max")?;
    }
    if !spec.cpuset_cpus.is_empty() {
        write(dir, "cpuset.cpus", &spec.cpuset_cpus)?;
    }
    if !spec.cpuset_mems.is_empty() {
        write(dir, "cpuset.mems", &spec.cpuset_mems)?;
    }
    if spec.blkio_weight > 0 {
        write_io(dir, "io.weight", &format!("default {}", io_weight(spec.blkio_weight as u64)))?;
    }
    for d in &spec.blkio_weight_device {
        if let (Some(dev), Some(w)) = (d["Path"].as_str().and_then(device_numbers), d["Weight"].as_u64()) {
            write_io(dir, "io.weight", &format!("{} {}", dev, io_weight(w)))?;
        }
    }
    let mut limits: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (key, list) in [("rbps", &spec.blkio_read_bps), ("wbps", &spec.blkio_write_bps), ("riops", &spec.blkio_read_iops), ("wiops", &spec.blkio_write_iops)] {
        for d in list {
            if let (Some(dev), Some(rate)) = (d["Path"].as_str().and_then(device_numbers), d["Rate"].as_u64()) {
                limits.entry(dev).or_default().push(format!("{}={}", key, rate));
            }
        }
    }
    for (dev, settings) in limits {
        write_io(dir, "io.max", &format!("{} {}", dev, settings.join(" ")))?;
    }
    Ok(())
}

pub fn add_pid(dir: &std::path::Path, pid: i32) -> Result<()> {
    write(dir, "cgroup.procs", &pid.to_string())
}

pub fn oom_killed(id: &str) -> bool {
    fs::read_to_string(path_for(id).join("memory.events"))
        .ok()
        .and_then(|s| {
            s.lines()
                .find_map(|l| l.strip_prefix("oom_kill ").and_then(|v| v.trim().parse::<u64>().ok()))
        })
        .map(|v| v > 0)
        .unwrap_or(false)
}

pub fn remove(id: &str) {
    let dir = path_for(id);
    if !dir.exists() {
        return;
    }
    let _ = fs::write(dir.join("cgroup.kill"), "1");
    for _ in 0..100 {
        if fs::remove_dir(&dir).is_ok() {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}

pub fn pids(id: &str) -> Vec<i32> {
    fs::read_to_string(path_for(id).join("cgroup.procs"))
        .unwrap_or_default()
        .lines()
        .filter_map(|l| l.trim().parse().ok())
        .collect()
}

pub fn freeze(id: &str, frozen: bool) -> Result<()> {
    freeze_dir(&path_for(id), frozen, FREEZE_TIMEOUT)
}

/// How long a freeze may take before it is abandoned (runc waits as long).
const FREEZE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// cgroup v2 freezing is asynchronous: writing `cgroup.freeze` starts it and
/// `cgroup.events` reports `frozen 1` once every task has stopped. Freezing
/// waits for that, so callers (`pause`, `commit`) never act on a cgroup
/// whose tasks still run; a cgroup that does not freeze in time is thawed
/// again and reported.
fn freeze_dir(dir: &std::path::Path, frozen: bool, timeout: std::time::Duration) -> Result<()> {
    write(dir, "cgroup.freeze", if frozen { "1" } else { "0" })?;
    if !frozen {
        return Ok(());
    }
    let deadline = std::time::Instant::now() + timeout;
    let mut nap = std::time::Duration::from_micros(200);
    loop {
        let events = fs::read_to_string(dir.join("cgroup.events")).unwrap_or_default();
        // No `cgroup.events` (not a cgroup v2 directory): nothing to wait on.
        if events.is_empty() || events.lines().any(|l| l.trim() == "frozen 1") {
            return Ok(());
        }
        if std::time::Instant::now() >= deadline {
            let _ = write(dir, "cgroup.freeze", "0");
            bail!("unable to freeze container: its processes did not stop within {}s", timeout.as_secs());
        }
        std::thread::sleep(nap);
        nap = (nap * 2).min(std::time::Duration::from_millis(10));
    }
}

pub struct Stats {
    pub mem_usage: u64,
    pub mem_limit: u64,
    pub cpu_usage_usec: u64,
    pub pids: u64,
    pub io_read: u64,
    pub io_write: u64,
}

pub fn stats(id: &str) -> Stats {
    let dir = path_for(id);
    let read_u64 = |f: &str| -> u64 {
        fs::read_to_string(dir.join(f))
            .ok()
            .and_then(|s| s.trim().parse().ok())
            .unwrap_or(0)
    };
    let stat_field = |f: &str, key: &str| -> u64 {
        fs::read_to_string(dir.join(f))
            .unwrap_or_default()
            .lines()
            .find_map(|l| {
                let (k, v) = l.split_once(' ')?;
                if k == key {
                    v.trim().parse().ok()
                } else {
                    None
                }
            })
            .unwrap_or(0)
    };
    let mem_limit = fs::read_to_string(dir.join("memory.max"))
        .ok()
        .and_then(|s| s.trim().parse().ok())
        .unwrap_or_else(host_memory);
    let inactive = stat_field("memory.stat", "inactive_file");
    let (mut rd, mut wr) = (0, 0);
    for line in fs::read_to_string(dir.join("io.stat")).unwrap_or_default().lines() {
        for kv in line.split_whitespace().skip(1) {
            if let Some(v) = kv.strip_prefix("rbytes=") {
                rd += v.parse::<u64>().unwrap_or(0);
            }
            if let Some(v) = kv.strip_prefix("wbytes=") {
                wr += v.parse::<u64>().unwrap_or(0);
            }
        }
    }
    Stats {
        mem_usage: read_u64("memory.current").saturating_sub(inactive),
        mem_limit,
        cpu_usage_usec: stat_field("cpu.stat", "usage_usec"),
        pids: read_u64("pids.current"),
        io_read: rd,
        io_write: wr,
    }
}

pub fn host_memory() -> u64 {
    fs::read_to_string("/proc/meminfo")
        .unwrap_or_default()
        .lines()
        .find_map(|l| {
            l.strip_prefix("MemTotal:")
                .and_then(|v| v.trim().trim_end_matches("kB").trim().parse::<u64>().ok())
        })
        .map(|kb| kb * 1024)
        .unwrap_or(0)
}

#[cfg(test)]
mod freeze_tests {
    use super::*;
    use std::time::Duration;

    fn dir(events: Option<&str>) -> PathBuf {
        let d = std::env::temp_dir().join(format!("fast-docker-freeze-{}-{}", std::process::id(), crate::util::random_id()));
        fs::create_dir_all(&d).unwrap();
        if let Some(e) = events {
            fs::write(d.join("cgroup.events"), e).unwrap();
        }
        d
    }

    #[test]
    fn freeze_returns_once_the_cgroup_reports_frozen() {
        let d = dir(Some("populated 1\nfrozen 1\n"));
        freeze_dir(&d, true, Duration::from_secs(1)).unwrap();
        assert_eq!(fs::read_to_string(d.join("cgroup.freeze")).unwrap(), "1");
        fs::remove_dir_all(d).unwrap();
    }

    #[test]
    fn freeze_that_never_completes_is_undone_and_reported() {
        let d = dir(Some("populated 1\nfrozen 0\n"));
        let e = freeze_dir(&d, true, Duration::from_millis(50)).unwrap_err();
        assert!(e.to_string().starts_with("unable to freeze container"), "{}", e);
        assert_eq!(fs::read_to_string(d.join("cgroup.freeze")).unwrap(), "0", "thawed again");
        fs::remove_dir_all(d).unwrap();
    }

    #[test]
    fn thaw_does_not_wait() {
        let d = dir(Some("frozen 1\n"));
        freeze_dir(&d, false, Duration::from_millis(1)).unwrap();
        assert_eq!(fs::read_to_string(d.join("cgroup.freeze")).unwrap(), "0");
        fs::remove_dir_all(d).unwrap();
    }
}

#[cfg(test)]
#[path = "bug_pbt/cgroup_g9.rs"]
mod bug_pbt_g9;
