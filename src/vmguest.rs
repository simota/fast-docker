use crate::vmproto::{self, ExecRequest, Frame};
use anyhow::{bail, Context, Result};
use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Read, Write};
use std::net::{Shutdown, TcpStream};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::io::{AsRawFd, FromRawFd, RawFd};
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const FAST_DOCKER: &str = "/usr/bin/fast-docker";
const PATH: &str = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";
const DATA_DISK: &str = "/dev/vda";
const API_SOCKET: &str = "/var/run/docker.sock";
const DHCP_RESOLV_CONF: &str = "/run/udhcpc-resolv.conf";
const DHCP: &[&str] = &["-i", "eth0", "-f", "-t", "20", "-T", "1"];
const LEASE_TIMEOUT: Duration = Duration::from_secs(25);
const MODULES: &[&str] = &[
    "virtio_blk",
    "virtio_net",
    "af_packet",
    "virtio_rng",
    "vmw_vsock_virtio_transport",
    "virtiofs",
    "ext4",
    "overlay",
    "bridge",
    "veth",
    "nf_tables",
];

pub fn init_main() -> i32 {
    match boot() {
        Ok(dhcp) => supervise(dhcp),
        Err(e) => {
            eprintln!("fast-docker init: {:#}", e);
            power_off()
        }
    }
}

struct BootParams {
    home: Option<String>,
    time: Option<i64>,
    dns: Vec<String>,
}

fn boot_params(cmdline: &str) -> BootParams {
    let mut p = BootParams { home: None, time: None, dns: Vec::new() };
    for word in cmdline.split_whitespace() {
        if let Some(v) = word.strip_prefix("fast-docker.home=") {
            p.home = Some(v.to_string());
        } else if let Some(v) = word.strip_prefix("fast-docker.time=") {
            p.time = v.parse().ok();
        } else if let Some(v) = word.strip_prefix("fast-docker.dns=") {
            p.dns = v.split(',').filter(|s| !s.is_empty()).map(String::from).collect();
        }
    }
    p
}

fn mount(src: &str, target: &str, fstype: &str, flags: libc::c_ulong, data: &str) -> Result<()> {
    fs::create_dir_all(target).with_context(|| format!("mkdir {}", target))?;
    let c = |s: &str| std::ffi::CString::new(s).unwrap();
    let (s, t, f, d) = (c(src), c(target), c(fstype), c(data));
    let r = unsafe { libc::mount(s.as_ptr(), t.as_ptr(), f.as_ptr(), flags, if data.is_empty() { std::ptr::null() } else { d.as_ptr() as *const libc::c_void }) };
    if r != 0 {
        bail!("mount {} on {}: {}", fstype, target, io::Error::last_os_error());
    }
    Ok(())
}

fn run(cmd: &str, args: &[&str]) -> Result<()> {
    let st = Command::new(cmd).args(args).status().with_context(|| format!("run {}", cmd))?;
    if !st.success() {
        bail!("{} {} exited with {}", cmd, args.join(" "), st);
    }
    Ok(())
}

fn has_default_route() -> bool {
    fs::read_to_string("/proc/net/route").unwrap_or_default().lines().skip(1).any(|l| l.split_whitespace().nth(1) == Some("00000000"))
}

fn boot() -> Result<Child> {
    std::env::set_var("PATH", PATH);
    let nosuid = libc::MS_NOSUID | libc::MS_NODEV | libc::MS_NOEXEC;
    mount("proc", "/proc", "proc", nosuid, "")?;
    mount("sysfs", "/sys", "sysfs", nosuid, "")?;
    mount("devtmpfs", "/dev", "devtmpfs", libc::MS_NOSUID, "mode=0755")?;
    mount("devpts", "/dev/pts", "devpts", libc::MS_NOSUID | libc::MS_NOEXEC, "gid=5,mode=620,ptmxmode=666")?;
    mount("shm", "/dev/shm", "tmpfs", nosuid, "mode=1777")?;
    mount("tmpfs", "/run", "tmpfs", libc::MS_NOSUID | libc::MS_NODEV, "mode=0755")?;
    mount("tmpfs", "/tmp", "tmpfs", libc::MS_NOSUID | libc::MS_NODEV, "mode=1777")?;
    mount("cgroup2", "/sys/fs/cgroup", "cgroup2", nosuid, "")?;
    let params = boot_params(&fs::read_to_string("/proc/cmdline").unwrap_or_default());
    if let Some(t) = params.time {
        let tv = libc::timeval { tv_sec: t, tv_usec: 0 };
        unsafe { libc::settimeofday(&tv, std::ptr::null()) };
    }
    let name = b"fast-docker";
    unsafe { libc::sethostname(name.as_ptr() as *const libc::c_char, name.len()) };
    for m in MODULES {
        run("/sbin/modprobe", &[m])?;
    }
    run("/sbin/ip", &["link", "set", "lo", "up"])?;
    run("/sbin/ip", &["link", "set", "eth0", "up"])?;
    fs::create_dir_all("/etc/udhcpc")?;
    fs::write("/etc/udhcpc/udhcpc.conf", format!("RESOLV_CONF={}\n", DHCP_RESOLV_CONF))?;
    let dhcp = Command::new("/sbin/udhcpc").args(DHCP).spawn().context("start udhcpc")?;
    let deadline = Instant::now() + LEASE_TIMEOUT;
    while !has_default_route() {
        if Instant::now() > deadline {
            bail!("no DHCP lease on eth0 within {:?}", LEASE_TIMEOUT);
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let mut conf: String = params.dns.iter().map(|ns| format!("nameserver {}\n", ns)).collect();
    conf.push_str(&fs::read_to_string(DHCP_RESOLV_CONF).unwrap_or_default());
    fs::write("/etc/resolv.conf", conf).context("write /etc/resolv.conf")?;
    if !has_ext4(DATA_DISK)? {
        run("/sbin/mkfs.ext4", &["-q", "-F", DATA_DISK])?;
    }
    mount(DATA_DISK, "/var/lib/fast-docker", "ext4", 0, "")?;
    if let Some(home) = params.home {
        mount("home", &home, "virtiofs", 0, "")?;
    }
    Ok(dhcp)
}

fn has_ext4(dev: &str) -> Result<bool> {
    let mut f = fs::File::open(dev).with_context(|| format!("open {}", dev))?;
    let mut sb = [0u8; 1082];
    f.read_exact(&mut sb).with_context(|| format!("read {}", dev))?;
    Ok(sb[1080..1082] == [0x53, 0xef])
}

struct Service {
    program: &'static str,
    args: &'static [&'static str],
    child: Option<Child>,
}

fn spawn(program: &str, args: &[&str]) -> Option<Child> {
    let mut cmd = Command::new(program);
    cmd.args(args);
    unsafe {
        cmd.pre_exec(|| {
            let mut empty: libc::sigset_t = std::mem::zeroed();
            libc::sigemptyset(&mut empty);
            libc::pthread_sigmask(libc::SIG_SETMASK, &empty, std::ptr::null_mut());
            Ok(())
        });
    }
    match cmd.spawn() {
        Ok(c) => Some(c),
        Err(e) => {
            eprintln!("fast-docker init: start {} {}: {}", program, args.join(" "), e);
            None
        }
    }
}

fn supervise(dhcp: Child) -> i32 {
    let mut set: libc::sigset_t = unsafe { std::mem::zeroed() };
    unsafe {
        libc::sigemptyset(&mut set);
        libc::sigaddset(&mut set, libc::SIGTERM);
        libc::sigaddset(&mut set, libc::SIGCHLD);
        libc::pthread_sigmask(libc::SIG_BLOCK, &set, std::ptr::null_mut());
    }
    let mut services = [
        Service { program: "/sbin/udhcpc", args: DHCP, child: Some(dhcp) },
        Service { program: FAST_DOCKER, args: &["system", "service", "--socket", API_SOCKET], child: None },
        Service { program: FAST_DOCKER, args: &["__vmagent"], child: None },
    ];
    for s in services.iter_mut().filter(|s| s.child.is_none()) {
        s.child = spawn(s.program, s.args);
    }
    loop {
        let ts = libc::timespec { tv_sec: 1, tv_nsec: 0 };
        let sig = unsafe { libc::sigtimedwait(&set, std::ptr::null_mut(), &ts) };
        if sig == libc::SIGTERM {
            return power_off();
        }
        loop {
            let mut status = 0;
            let pid = unsafe { libc::waitpid(-1, &mut status, libc::WNOHANG) };
            if pid <= 0 {
                break;
            }
            for s in services.iter_mut() {
                if s.child.as_ref().map(|c| c.id() as i32) == Some(pid) {
                    eprintln!("fast-docker init: {} {} exited with status {}, restarting", s.program, s.args.join(" "), status);
                    s.child = spawn(s.program, s.args);
                }
            }
        }
    }
}

fn power_off() -> i32 {
    unsafe { libc::kill(-1, libc::SIGTERM) };
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        let pid = unsafe { libc::waitpid(-1, std::ptr::null_mut(), libc::WNOHANG) };
        if pid < 0 {
            break;
        }
        if pid == 0 {
            std::thread::sleep(Duration::from_millis(50));
        }
    }
    unsafe {
        libc::kill(-1, libc::SIGKILL);
        libc::sync();
        let target = std::ffi::CString::new("/var/lib/fast-docker").unwrap();
        libc::umount2(target.as_ptr(), libc::MNT_DETACH);
        libc::sync();
        libc::reboot(libc::RB_POWER_OFF);
    }
    1
}

type Handler = fn(UnixStream) -> Result<()>;

pub fn agent_main() -> i32 {
    let ports: [(u32, Handler); 3] = [
        (vmproto::EXEC_PORT, serve_exec),
        (vmproto::API_PORT, serve_api),
        (vmproto::FORWARD_PORT, serve_forward),
    ];
    let mut threads = Vec::new();
    for (port, handler) in ports {
        let fd = match vsock_listen(port) {
            Ok(fd) => fd,
            Err(e) => {
                eprintln!("fast-docker agent: {:#}", e);
                return 1;
            }
        };
        threads.push(std::thread::spawn(move || loop {
            let conn = unsafe { libc::accept4(fd, std::ptr::null_mut(), std::ptr::null_mut(), libc::SOCK_CLOEXEC) };
            if conn < 0 {
                continue;
            }
            let stream = unsafe { UnixStream::from_raw_fd(conn) };
            std::thread::spawn(move || {
                if let Err(e) = handler(stream) {
                    eprintln!("fast-docker agent: port {}: {:#}", port, e);
                }
            });
        }));
    }
    for t in threads {
        let _ = t.join();
    }
    0
}

fn vsock_listen(port: u32) -> Result<RawFd> {
    unsafe {
        let fd = libc::socket(libc::AF_VSOCK, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0);
        if fd < 0 {
            bail!("vsock socket: {}", io::Error::last_os_error());
        }
        let mut addr: libc::sockaddr_vm = std::mem::zeroed();
        addr.svm_family = libc::AF_VSOCK as libc::sa_family_t;
        addr.svm_port = port;
        addr.svm_cid = libc::VMADDR_CID_ANY;
        if libc::bind(fd, &addr as *const _ as *const libc::sockaddr, std::mem::size_of::<libc::sockaddr_vm>() as libc::socklen_t) < 0 || libc::listen(fd, 128) < 0 {
            bail!("vsock listen on port {}: {}", port, io::Error::last_os_error());
        }
        Ok(fd)
    }
}

fn splice<A, B>(a: A, b: B) -> Result<()>
where
    A: Read + Write + TryCloneShutdown + Send + 'static,
    B: Read + Write + TryCloneShutdown + Send + 'static,
{
    let mut a_read = a.try_clone_stream()?;
    let mut b_write = b.try_clone_stream()?;
    let up = std::thread::spawn(move || {
        let _ = io::copy(&mut a_read, &mut b_write);
        b_write.shutdown_write();
    });
    let (mut b_read, mut a_write) = (b, a);
    let _ = io::copy(&mut b_read, &mut a_write);
    a_write.shutdown_write();
    let _ = up.join();
    Ok(())
}

trait TryCloneShutdown: Sized {
    fn try_clone_stream(&self) -> io::Result<Self>;
    fn shutdown_write(&self);
}

impl TryCloneShutdown for UnixStream {
    fn try_clone_stream(&self) -> io::Result<Self> {
        self.try_clone()
    }
    fn shutdown_write(&self) {
        let _ = self.shutdown(Shutdown::Write);
    }
}

impl TryCloneShutdown for TcpStream {
    fn try_clone_stream(&self) -> io::Result<Self> {
        self.try_clone()
    }
    fn shutdown_write(&self) {
        let _ = self.shutdown(Shutdown::Write);
    }
}

fn serve_api(conn: UnixStream) -> Result<()> {
    let api = UnixStream::connect(API_SOCKET).with_context(|| format!("connect {}", API_SOCKET))?;
    splice(conn, api)
}

fn serve_forward(mut conn: UnixStream) -> Result<()> {
    let port: u16 = vmproto::read_line(&mut conn)?.trim().parse().context("forward port")?;
    let target = TcpStream::connect(("127.0.0.1", port)).with_context(|| format!("connect 127.0.0.1:{}", port))?;
    splice(conn, target)
}

fn serve_exec(mut conn: UnixStream) -> Result<()> {
    let req: ExecRequest = serde_json::from_str(&vmproto::read_line(&mut conn)?).context("exec request")?;
    if req.args.first().map(|a| a == vmproto::POWEROFF).unwrap_or(false) {
        unsafe { libc::kill(1, libc::SIGTERM) };
        return Ok(());
    }
    if let Some(tunnel) = req.tunnel {
        return serve_tunnel(conn, tunnel);
    }
    let mut cmd = Command::new(FAST_DOCKER);
    cmd.args(&req.args);
    for kv in &req.env {
        if let Some((k, v)) = kv.split_once('=') {
            cmd.env(k, v);
        }
    }
    cmd.current_dir(if fs::metadata(&req.cwd).map(|m| m.is_dir()).unwrap_or(false) { req.cwd.as_str() } else { "/" });
    let out = Arc::new(Mutex::new(conn.try_clone()?));
    let mut dialer = None;
    if let Some(mut endpoint) = req.endpoint.clone() {
        if let Some(remote) = &mut endpoint.remote {
            let d = Dialer::listen(out.clone())?;
            remote.tunnel = Some(d.path.clone());
            dialer = Some(d);
        }
        cmd.env(crate::engine::ENDPOINT_ENV, serde_json::to_string(&endpoint)?);
    }
    let code = if req.tty { exec_tty(cmd, &req, conn, out.clone())? } else { exec_pipes(cmd, conn, out.clone())? };
    drop(dialer);
    let mut w = out.lock().unwrap();
    vmproto::write_frame(&mut *w, &Frame::Exit(code))?;
    w.shutdown(Shutdown::Write)?;
    Ok(())
}

static WAITING: Mutex<BTreeMap<String, UnixStream>> = Mutex::new(BTreeMap::new());

struct Dialer {
    session: String,
    path: PathBuf,
    closed: Arc<AtomicBool>,
}

impl Dialer {
    fn listen(out: Arc<Mutex<UnixStream>>) -> Result<Dialer> {
        let session = crate::util::random_id();
        let path = PathBuf::from(format!("/run/fast-docker-engine-{}.sock", &session[..16]));
        let listener = UnixListener::bind(&path).with_context(|| format!("listen on {}", path.display()))?;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
        let closed = Arc::new(AtomicBool::new(false));
        std::thread::spawn({
            let (session, closed) = (session.clone(), closed.clone());
            move || {
                for (n, client) in listener.incoming().flatten().enumerate() {
                    if closed.load(Ordering::SeqCst) {
                        return;
                    }
                    let key = format!("{session}/{n}");
                    WAITING.lock().unwrap().insert(key.clone(), client);
                    if vmproto::write_frame(&mut *out.lock().unwrap(), &Frame::Dial(key)).is_err() {
                        return;
                    }
                }
            }
        });
        Ok(Dialer { session, path, closed })
    }
}

impl Drop for Dialer {
    fn drop(&mut self) {
        self.closed.store(true, Ordering::SeqCst);
        if let Err(e) = UnixStream::connect(&self.path) {
            eprintln!("fast-docker agent: close {}: {}", self.path.display(), e);
        }
        if let Err(e) = fs::remove_file(&self.path) {
            eprintln!("fast-docker agent: remove {}: {}", self.path.display(), e);
        }
        WAITING.lock().unwrap().retain(|key, _| !key.starts_with(&self.session));
    }
}

fn serve_tunnel(engine: UnixStream, tunnel: vmproto::Tunnel) -> Result<()> {
    let Some(mut client) = WAITING.lock().unwrap().remove(&tunnel.key) else {
        bail!("no command is waiting for this engine connection");
    };
    writeln!(client, "{}", tunnel.error.as_deref().unwrap_or(crate::engine::TUNNEL_OPEN))?;
    if tunnel.error.is_some() {
        return Ok(());
    }
    splice(client, engine)
}

fn exit_code(st: std::process::ExitStatus) -> i32 {
    st.code().unwrap_or_else(|| 128 + st.signal().unwrap_or(0))
}

fn pump_output(mut from: impl Read, out: Arc<Mutex<UnixStream>>, wrap: fn(Vec<u8>) -> Frame) {
    let mut buf = vec![0u8; 32 * 1024];
    loop {
        match from.read(&mut buf) {
            Ok(n) if n > 0 => {
                let mut w = out.lock().unwrap();
                if vmproto::write_frame(&mut *w, &wrap(buf[..n].to_vec())).is_err() {
                    return;
                }
            }
            _ => return,
        }
    }
}

fn exec_pipes(mut cmd: Command, mut conn: UnixStream, out: Arc<Mutex<UnixStream>>) -> Result<i32> {
    let mut child = cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().context("spawn fast-docker")?;
    let pid = child.id() as i32;
    let mut stdin = child.stdin.take();
    let stdout = child.stdout.take().unwrap();
    let stderr = child.stderr.take().unwrap();
    let o1 = out.clone();
    let t1 = std::thread::spawn(move || pump_output(stdout, o1, Frame::Stdout));
    let t2 = std::thread::spawn(move || pump_output(stderr, out, Frame::Stderr));
    std::thread::spawn(move || {
        while let Ok(Some(f)) = vmproto::read_frame(&mut conn) {
            match f {
                Frame::Stdin(b) => {
                    if let Some(s) = stdin.as_mut() {
                        if s.write_all(&b).is_err() {
                            stdin = None;
                        }
                    }
                }
                Frame::StdinEof => stdin = None,
                Frame::Signal(s) => unsafe {
                    libc::kill(pid, s);
                },
                _ => {}
            }
        }
    });
    let st = child.wait()?;
    let _ = t1.join();
    let _ = t2.join();
    Ok(exit_code(st))
}

fn exec_tty(mut cmd: Command, req: &ExecRequest, mut conn: UnixStream, out: Arc<Mutex<UnixStream>>) -> Result<i32> {
    let (mut master, mut slave) = (0, 0);
    let ws = libc::winsize { ws_row: req.rows, ws_col: req.cols, ws_xpixel: 0, ws_ypixel: 0 };
    if unsafe { libc::openpty(&mut master, &mut slave, std::ptr::null_mut(), std::ptr::null(), &ws) } != 0 {
        bail!("openpty: {}", io::Error::last_os_error());
    }
    let dup = |fd: RawFd| -> Stdio { unsafe { Stdio::from_raw_fd(libc::dup(fd)) } };
    cmd.stdin(dup(slave)).stdout(dup(slave)).stderr(dup(slave));
    unsafe {
        cmd.pre_exec(|| {
            if libc::setsid() < 0 || libc::ioctl(0, libc::TIOCSCTTY, 0) < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let spawned = cmd.spawn();
    unsafe { libc::close(slave) };
    let mut child = spawned.context("spawn fast-docker")?;
    let pid = child.id() as i32;
    let reader = unsafe { libc::dup(master) };
    let exited = Arc::new(AtomicBool::new(false));
    let mut writer = unsafe { fs::File::from_raw_fd(master) };
    let t = std::thread::spawn({
        let exited = exited.clone();
        move || pump_pty_until_exit(reader, out, &exited)
    });
    std::thread::spawn(move || {
        while let Ok(Some(f)) = vmproto::read_frame(&mut conn) {
            match f {
                Frame::Stdin(b) => {
                    let _ = writer.write_all(&b);
                }
                Frame::Resize(rows, cols) => {
                    let ws = libc::winsize { ws_row: rows, ws_col: cols, ws_xpixel: 0, ws_ypixel: 0 };
                    unsafe { libc::ioctl(writer.as_raw_fd(), libc::TIOCSWINSZ, &ws) };
                }
                Frame::Signal(s) => unsafe {
                    libc::kill(pid, s);
                },
                _ => {}
            }
        }
    });
    let st = child.wait()?;
    exited.store(true, Ordering::SeqCst);
    let _ = t.join();
    Ok(exit_code(st))
}

fn pump_pty_until_exit(master: RawFd, out: Arc<Mutex<UnixStream>>, exited: &AtomicBool) {
    let mut f = unsafe { fs::File::from_raw_fd(master) };
    let mut buf = vec![0u8; 32 * 1024];
    loop {
        let mut pfd = libc::pollfd { fd: master, events: libc::POLLIN, revents: 0 };
        let ready = unsafe { libc::poll(&mut pfd, 1, 100) };
        if ready == 0 {
            if exited.load(Ordering::SeqCst) {
                return;
            }
            continue;
        }
        match f.read(&mut buf) {
            Ok(n) if n > 0 => {
                if vmproto::write_frame(&mut *out.lock().unwrap(), &Frame::Stdout(buf[..n].to_vec())).is_err() {
                    return;
                }
            }
            _ => return,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn boot_params_read_home_and_time() {
        let p = boot_params("console=hvc0 fast-docker.home=/Users/me fast-docker.time=1765000000 fast-docker.dns=1.1.1.1,9.9.9.9 quiet");
        assert_eq!(p.home.as_deref(), Some("/Users/me"));
        assert_eq!(p.time, Some(1765000000));
        assert_eq!(p.dns, vec!["1.1.1.1", "9.9.9.9"]);
        let none = boot_params("console=hvc0");
        assert!(none.home.is_none() && none.dns.is_empty());
    }
}
