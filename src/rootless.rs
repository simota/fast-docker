use crate::util::{self, check, close, cstr};
use anyhow::{anyhow, bail, Context, Result};
use std::fs;
use std::path::PathBuf;
use std::process::Command;

pub const ENV: &str = "FAST_DOCKER_ROOTLESS";

pub fn active() -> bool {
    std::env::var_os(ENV).is_some()
}

pub fn opaque_xattr() -> &'static str {
    if active() {
        "user.overlay.opaque"
    } else {
        "trusted.overlay.opaque"
    }
}

pub fn overlay_extra_opts() -> &'static str {
    if active() {
        ",userxattr"
    } else {
        ""
    }
}

pub fn runtime_dir() -> PathBuf {
    let base = std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(format!("/tmp/fast-docker-run-{}", unsafe { libc::getuid() })));
    base.join("fast-docker")
}

pub fn data_root() -> PathBuf {
    if let Some(d) = std::env::var_os("XDG_DATA_HOME") {
        return PathBuf::from(d).join("fast-docker");
    }
    PathBuf::from(std::env::var("HOME").unwrap_or_else(|_| "/tmp".into())).join(".local/share/fast-docker")
}

fn pidfile() -> PathBuf {
    runtime_dir().join("pause.pid")
}

fn pause_alive(pid: i32) -> bool {
    fs::read(format!("/proc/{}/cmdline", pid))
        .map(|b| String::from_utf8_lossy(&b).contains("__pause"))
        .unwrap_or(false)
}

pub fn pause_pid() -> Option<i32> {
    let pid: i32 = fs::read_to_string(pidfile()).ok()?.trim().parse().ok()?;
    if pause_alive(pid) {
        Some(pid)
    } else {
        None
    }
}

struct Range {
    start: u64,
    count: u64,
}

fn subid_range(file: &str, name: &str, id: u32) -> Option<Range> {
    let s = fs::read_to_string(file).ok()?;
    s.lines().find_map(|l| {
        let p: Vec<&str> = l.trim().split(':').collect();
        if p.len() == 3 && (p[0] == name || p[0] == id.to_string()) {
            Some(Range { start: p[1].parse().ok()?, count: p[2].parse().ok()? })
        } else {
            None
        }
    })
}

fn user_name(uid: u32) -> String {
    fs::read_to_string("/etc/passwd")
        .unwrap_or_default()
        .lines()
        .find_map(|l| {
            let p: Vec<&str> = l.split(':').collect();
            if p.len() > 2 && p[2] == uid.to_string() {
                Some(p[0].to_string())
            } else {
                None
            }
        })
        .unwrap_or_else(|| uid.to_string())
}

fn map_ids(pid: i32) -> Result<()> {
    let uid = unsafe { libc::getuid() };
    let gid = unsafe { libc::getgid() };
    let name = user_name(uid);
    let su = subid_range("/etc/subuid", &name, uid)
        .ok_or_else(|| anyhow!("rootless mode needs a subordinate UID range for {} in /etc/subuid", name))?;
    let sg = subid_range("/etc/subgid", &name, uid)
        .ok_or_else(|| anyhow!("rootless mode needs a subordinate GID range for {} in /etc/subgid", name))?;
    for (bin, id, r) in [("newuidmap", uid, &su), ("newgidmap", gid, &sg)] {
        let st = Command::new(bin)
            .args([pid.to_string(), "0".into(), id.to_string(), "1".into(), "1".into(), r.start.to_string(), r.count.to_string()])
            .status()
            .with_context(|| format!("rootless mode needs {} (package uidmap)", bin))?;
        if !st.success() {
            bail!("{} failed for pid {}", bin, pid);
        }
    }
    Ok(())
}

fn start_slirp(pid: i32) -> Result<()> {
    let child = unsafe { libc::fork() };
    if child < 0 {
        bail!("fork: {}", util::errno());
    }
    if child == 0 {
        unsafe {
            libc::setsid();
            let null = libc::open(cstr("/dev/null").as_ptr(), libc::O_RDWR);
            libc::dup2(null, 0);
            libc::dup2(null, 1);
            libc::dup2(null, 2);
            libc::prctl(libc::PR_SET_PDEATHSIG, 0);
        }
        let err = std::os::unix::process::CommandExt::exec(
            Command::new("slirp4netns")
                .arg("--configure")
                .arg("--mtu=65520")
                .arg("--disable-host-loopback")
                .arg(format!("--userns-path=/proc/{}/ns/user", pid))
                .arg(pid.to_string())
                .arg("tap0"),
        );
        let _ = err;
        unsafe { libc::_exit(127) };
    }
    for _ in 0..200 {
        if fs::read_to_string(format!("/proc/{}/net/dev", pid)).map(|s| s.contains("tap0")).unwrap_or(false) {
            return Ok(());
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    bail!("rootless networking: slirp4netns did not configure tap0 (package slirp4netns)")
}

fn spawn_pause() -> Result<i32> {
    fs::create_dir_all(runtime_dir())?;
    let _l = util::lock_file(&runtime_dir().join("pause.lock"))?;
    if let Some(p) = pause_pid() {
        return Ok(p);
    }
    let exe = fs::read_link("/proc/self/exe")?;
    let (r1, w1) = util::pipe_cloexec()?;
    let (r2, w2) = util::pipe_cloexec()?;
    let child = unsafe { libc::fork() };
    if child < 0 {
        bail!("fork: {}", util::errno());
    }
    if child == 0 {
        close(r1);
        close(w2);
        let ok = unsafe { libc::unshare(libc::CLONE_NEWUSER | libc::CLONE_NEWNET) } == 0;
        let _ = util::write_all_fd(w1, if ok { b"u" } else { b"e" });
        let mut b = [0u8; 1];
        if !ok || util::read_fd(r2, &mut b).unwrap_or(0) == 0 {
            unsafe { libc::_exit(1) };
        }
        unsafe {
            libc::setsid();
            let null = libc::open(cstr("/dev/null").as_ptr(), libc::O_RDWR);
            libc::dup2(null, 0);
            libc::dup2(null, 1);
            libc::dup2(null, 2);
        }
        let cexe = util::cpath(&exe);
        let args = [cstr("fast-docker-rootless"), cstr("__pause")];
        let argv = [args[0].as_ptr(), args[1].as_ptr(), std::ptr::null()];
        unsafe {
            libc::execv(cexe.as_ptr(), argv.as_ptr());
            libc::_exit(127);
        }
    }
    close(w1);
    close(r2);
    let mut b = [0u8; 1];
    let n = util::read_fd(r1, &mut b).unwrap_or(0);
    close(r1);
    if n != 1 || b[0] != b'u' {
        close(w2);
        bail!("rootless mode: creating a user namespace failed (check kernel.unprivileged_userns_clone)");
    }
    let mapped = map_ids(child);
    if let Err(e) = mapped {
        unsafe { libc::kill(child, libc::SIGKILL) };
        close(w2);
        return Err(e);
    }
    util::write_all_fd(w2, b"m")?;
    close(w2);
    for _ in 0..200 {
        if pause_alive(child) {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    start_slirp(child)?;
    util::write_atomic(&pidfile(), child.to_string().as_bytes())?;
    Ok(child)
}

pub fn pause_main() -> i32 {
    if let (Ok(mut nl), Some(lo)) = (crate::netlink::Netlink::open(), crate::netlink::if_index("lo")) {
        let _ = nl.set_up(lo);
    }
    loop {
        unsafe { libc::pause() };
    }
}

pub fn enter() -> Result<()> {
    if unsafe { libc::geteuid() } == 0 {
        return Ok(());
    }
    std::env::set_var(ENV, "1");
    if std::env::var_os("FAST_DOCKER_ROOT").is_none() {
        std::env::set_var("FAST_DOCKER_ROOT", data_root());
    }
    let pid = spawn_pause()?;
    let p = cstr(&format!("/proc/{}/ns/user", pid));
    let fd = check(unsafe { libc::open(p.as_ptr(), libc::O_RDONLY | libc::O_CLOEXEC) }, "open pause user namespace")?;
    check(unsafe { libc::setns(fd, libc::CLONE_NEWUSER) }, "join rootless user namespace")?;
    close(fd);
    unsafe {
        libc::setresgid(0, 0, 0);
        libc::setresuid(0, 0, 0);
    }
    fs::create_dir_all(util::root())?;
    Ok(())
}

pub fn netns_fd() -> Option<i32> {
    if !active() {
        return None;
    }
    let pid = pause_pid()?;
    let p = cstr(&format!("/proc/{}/ns/net", pid));
    let fd = unsafe { libc::open(p.as_ptr(), libc::O_RDONLY | libc::O_CLOEXEC) };
    if fd < 0 {
        None
    } else {
        Some(fd)
    }
}

pub fn in_bridge_netns<F: FnOnce() -> Result<()>>(f: F) -> Result<()> {
    match pause_pid() {
        Some(pid) if active() => crate::network::in_netns(pid, f),
        _ => f(),
    }
}
