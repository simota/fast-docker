use crate::cgroup;
use crate::container::Container;
use crate::logs::LogWriter;
use crate::network;
use crate::ops;
use crate::runtime::{self, Launched};
use crate::util::{self, check, close, cstr};
use anyhow::{bail, Result};
use std::io::{BufRead, BufReader};
use std::os::unix::io::{AsRawFd, FromRawFd, IntoRawFd, RawFd};
use std::os::unix::net::UnixListener;

#[derive(Clone, Copy)]
pub struct AttachIo {
    pub stdin: bool,
    pub tty: bool,
}

pub struct Handle {
    pub shim_pid: i32,
    reader: BufReader<std::fs::File>,
}

pub enum Started {
    Ok(i32),
    Err(i32, String),
}

impl Handle {
    fn line(&mut self) -> Option<String> {
        let mut s = String::new();
        match self.reader.read_line(&mut s) {
            Ok(n) if n > 0 => Some(s.trim_end().to_string()),
            _ => None,
        }
    }

    pub fn wait_started(&mut self) -> Started {
        match self.line() {
            Some(l) if l.starts_with("ok ") => Started::Ok(l[3..].parse().unwrap_or(0)),
            Some(l) if l.starts_with("err ") => {
                let rest = &l[4..];
                let (code, msg) = rest.split_once(' ').unwrap_or(("125", rest));
                Started::Err(code.parse().unwrap_or(125), msg.replace("\\n", "\n"))
            }
            _ => Started::Err(125, "container monitor exited unexpectedly".into()),
        }
    }

    pub fn wait_exit(&mut self) -> Option<i32> {
        let l = self.line()?;
        l.strip_prefix("exit ").and_then(|v| v.parse().ok())
    }
}

const ATTACH_SOCKET: &str = "attach.sock";

fn at_attach_socket<T>(dir: &std::path::Path, open: impl FnOnce(&std::path::Path) -> std::io::Result<T>) -> std::io::Result<T> {
    let dir = std::fs::File::open(dir)?;
    open(&std::path::PathBuf::from(format!("/proc/self/fd/{}", dir.as_raw_fd())).join(ATTACH_SOCKET))
}

fn listen_for_clients(dir: &std::path::Path) -> std::io::Result<UnixListener> {
    match std::fs::remove_file(dir.join(ATTACH_SOCKET)) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e),
        _ => {}
    }
    at_attach_socket(dir, |path| UnixListener::bind(path))
}

pub fn connect_client(dir: &std::path::Path) -> std::io::Result<std::os::unix::net::UnixStream> {
    at_attach_socket(dir, |path| std::os::unix::net::UnixStream::connect(path))
}

pub fn spawn(id: &str, attach: Option<AttachIo>, wait_clients: usize, restore: Option<&std::path::Path>) -> Result<Handle> {
    let exe = std::fs::read_link("/proc/self/exe")?;
    let args = [
        "fast-docker-shim".to_string(),
        "__shim".to_string(),
        id.to_string(),
        match attach {
            None => "-".to_string(),
            Some(a) => format!("{}{}", if a.stdin { "i" } else { "" }, if a.tty { "t" } else { "" }),
        },
        wait_clients.to_string(),
        restore.map(|p| p.to_string_lossy().to_string()).unwrap_or_else(|| "-".into()),
    ];
    let cexe = util::cpath(&exe);
    let cargs: Vec<_> = args.iter().map(|a| cstr(a)).collect();
    let mut argv: Vec<*const libc::c_char> = cargs.iter().map(|a| a.as_ptr()).collect();
    argv.push(std::ptr::null());
    let devnull = cstr("/dev/null");
    let (r, w) = util::pipe_cloexec()?;
    let pid = unsafe { libc::fork() };
    if pid < 0 {
        bail!("fork: {}", util::errno());
    }
    if pid == 0 {
        unsafe {
            libc::setsid();
            let null = libc::open(devnull.as_ptr(), libc::O_RDWR);
            match attach {
                None => {
                    libc::dup2(null, 0);
                    libc::dup2(null, 1);
                    libc::dup2(null, 2);
                }
                Some(a) if !a.stdin => {
                    libc::dup2(null, 0);
                }
                _ => {}
            }
            libc::dup2(w, 3);
            libc::syscall(libc::SYS_close_range, 4u32, u32::MAX, 0u32);
            let mut set: libc::sigset_t = std::mem::zeroed();
            libc::sigemptyset(&mut set);
            libc::sigprocmask(libc::SIG_SETMASK, &set, std::ptr::null_mut());
            libc::execv(cexe.as_ptr(), argv.as_ptr());
            libc::_exit(127);
        }
    }
    close(w);
    let file = unsafe { std::fs::File::from_raw_fd(r) };
    Ok(Handle { shim_pid: pid, reader: BufReader::new(file) })
}

pub fn shim_main(args: &[String]) -> i32 {
    let id = args.first().cloned().unwrap_or_default();
    let mode = args.get(1).cloned().unwrap_or_default();
    let wait: usize = args.get(2).and_then(|w| w.parse().ok()).unwrap_or(0);
    let restore = args.get(3).filter(|r| r.as_str() != "-").map(std::path::PathBuf::from);
    let attach = if mode == "-" { None } else { Some(AttachIo { stdin: mode.contains('i'), tty: mode.contains('t') }) };
    let w: RawFd = 3;
    match supervise(&id, attach, w, wait, restore) {
        Ok(()) => 0,
        Err(e) => {
            let msg = format!("err 125 {:#}", e).replace('\n', " ");
            let _ = util::write_all_fd(w, format!("{}\n", msg).as_bytes());
            1
        }
    }
}

fn report(fd: RawFd, line: &str) {
    if fd >= 0 {
        let _ = util::write_all_fd(fd, format!("{}\n", line).as_bytes());
    }
}

fn signalfd() -> Result<RawFd> {
    unsafe {
        let mut set: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut set);
        for s in [libc::SIGCHLD, libc::SIGWINCH, libc::SIGTERM, libc::SIGINT, libc::SIGHUP, libc::SIGQUIT, libc::SIGUSR1, libc::SIGUSR2, libc::SIGPIPE] {
            libc::sigaddset(&mut set, s);
        }
        libc::sigprocmask(libc::SIG_BLOCK, &set, std::ptr::null_mut());
        check(libc::signalfd(-1, &set, libc::SFD_CLOEXEC | libc::SFD_NONBLOCK), "signalfd")
    }
}

fn restart_wanted(c: &Container, code: i32, restarts: i64) -> bool {
    if c.state.stopping {
        return false;
    }
    match c.spec.restart_policy.as_str() {
        "always" | "unless-stopped" => true,
        "on-failure" => code != 0 && (c.spec.restart_max <= 0 || restarts < c.spec.restart_max),
        _ => false,
    }
}

/// Records dynamically allocated host ports on the latest committed record,
/// without writing back any other field of the shim's startup snapshot.
fn publish_allocated_ports(c: Container, ports: Vec<crate::container::PortBinding>) -> Result<Container> {
    if ports != c.spec.ports {
        return c.update_config(|current| {
            current.spec.ports = ports;
            Ok(())
        });
    }
    Ok(c)
}

/// Rotation of the container's log file: (max bytes per file, files kept). The
/// `local` driver rotates at 20 MiB over 5 files unless its options say otherwise.
pub(crate) fn log_rotation(spec: &crate::container::Spec) -> (u64, u32) {
    let local = spec.log_driver == "local";
    let max_size = spec.log_opts.get("max-size").and_then(|v| util::parse_bytes(v).ok()).unwrap_or(if local { 20 << 20 } else { 0 }).max(0) as u64;
    let max_file = spec.log_opts.get("max-file").and_then(|v| v.parse().ok()).unwrap_or(if local { 5 } else { 1 });
    (max_size, max_file)
}

pub fn supervise(id: &str, attach: Option<AttachIo>, result_fd: RawFd, wait_clients: usize, restore: Option<std::path::PathBuf>) -> Result<()> {
    let mut restore = restore;
    let sfd = signalfd()?;
    let mut c = Container::load(id)?;
    let (max_size, max_file) = log_rotation(&c.spec);
    let sink = match crate::logdrivers::open(&c) {
        Ok(s) => s,
        Err(e) => {
            let msg = format!("failed to create task for container: failed to initialize logging driver: {:#}", e);
            report(result_fd, &format!("err 125 {}", msg));
            c.update_state(|s| {
                s.status = "created".into();
                s.error = msg.clone();
            })?;
            return Ok(());
        }
    };
    let mut log = LogWriter::open_rotating(&c.log_path(), c.spec.log_driver != "none", max_size, max_file).with_sink(sink).with_attrs(&crate::logdrivers::extra_attrs(&c, &c.spec.log_opts));
    let mut ports = c.spec.ports.clone();
    let listeners = match network::bind_ports(&mut ports) {
        Ok(l) => l,
        Err(e) => {
            let endpoint = network::find(&c.spec.network).map(|n| network::endpoint_id(&c.id, &n)).unwrap_or_default();
            let msg = format!("failed to set up container networking: driver failed programming external connectivity on endpoint {} ({}): {}", c.name, endpoint, e);
            report(result_fd, &format!("err 125 {}", msg));
            c.update_state(|s| {
                s.status = "created".into();
                s.error = msg.clone();
            })?;
            return Ok(());
        }
    };
    c = publish_allocated_ports(c, ports)?;
    let listener = match listen_for_clients(&c.dir()) {
        Ok(l) => l,
        Err(e) => {
            let msg = format!("failed to create task for container: listen on {}: {}", c.dir().join(ATTACH_SOCKET).display(), e);
            report(result_fd, &format!("err 125 {}", msg));
            c.update_state(|s| {
                s.status = "created".into();
                s.error = msg.clone();
            })?;
            return Ok(());
        }
    };
    let mut pre_clients: Vec<Client> = Vec::new();
    for _ in 0..wait_clients {
        let mut p = libc::pollfd { fd: listener.as_raw_fd(), events: libc::POLLIN, revents: 0 };
        if unsafe { libc::poll(&mut p, 1, 10_000) } <= 0 {
            break;
        }
        if let Ok((s, _)) = listener.accept() {
            let _ = s.set_read_timeout(Some(std::time::Duration::from_secs(5)));
            let fd = s.into_raw_fd();
            let mut cl = Client { fd, stdin: false, want_out: true, want_err: true, header_done: false, header: Vec::new(), reading: true };
            let mut b = [0u8; 1];
            while let Ok(1) = util::read_fd(fd, &mut b) {
                if b[0] == b'\n' {
                    cl.apply_header();
                    break;
                }
                cl.header.push(b[0]);
            }
            pre_clients.push(cl);
        }
    }
    listener.set_nonblocking(true)?;
    let mut attach = attach;
    let mut result_fd = result_fd;
    let mut restarts: i64 = c.state.restart_count;
    let mut backoff_ms = 100u64;
    loop {
        let mut cur = c.current()?;
        let launched = match restore.take() {
            Some(dir) => runtime::restore(&mut cur, &dir),
            None => runtime::launch(&mut cur),
        };
        let l = match launched {
            Ok(l) => l,
            Err(e) => {
                let code = runtime::exit_code_of(&e);
                let msg = runtime::error_message(&e);
                cur.update_state(|s| {
                    s.status = if s.started_at == 0 { "created".into() } else { "exited".into() };
                    s.error = msg.clone();
                    s.exit_code = code;
                    s.pid = 0;
                    s.finished_at = util::now_nanos();
                })?;
                if cur.spec.auto_remove {
                    ops::record_exit(&cur.id, code);
                    if let Err(error) = ops::remove_files(&cur) {
                        eprintln!("remove container {} after failed start: {:#}", cur.id, error);
                    }
                }
                report(result_fd, &format!("err {} {}", code, msg.replace('\n', "\\n")));
                break;
            }
        };
        let monitor_pid = unsafe { libc::getpid() };
        let ip = cur.state.ip.clone();
        let (gw, mac, plen) = (cur.state.gateway.clone(), cur.state.mac.clone(), cur.state.prefix_len);
        let eps = cur.state.endpoints.clone();
        let started = util::now_nanos();
        cur.update_state(|s| {
            s.status = "running".into();
            s.pid = l.pid;
            s.pid_start = l.pid_start;
            s.monitor_pid = monitor_pid;
            s.started_at = started;
            s.exit_code = 0;
            s.error.clear();
            s.oom_killed = false;
            s.stopping = false;
            s.stop_requested = false;
            s.checkpointed = false;
            s.paused = false;
            s.health = if cur.spec.healthcheck.as_ref().map(|h| h.enabled()).unwrap_or(false) { "starting".into() } else { String::new() };
            s.health_failing = 0;
            s.health_log.clear();
            s.restart_count = restarts;
            s.ip = ip.clone();
            s.gateway = gw.clone();
            s.mac = mac.clone();
            s.prefix_len = plen;
            s.endpoints = eps.clone();
        })?;
        crate::events::container("start", &cur, &[]);
        report(result_fd, &format!("ok {}", l.pid));
        let dns = l.dns_pid;
        let proxy = if !listeners.is_empty() && !ip.is_empty() {
            spawn_proxy(&listeners, ip.parse().unwrap_or(std::net::Ipv4Addr::LOCALHOST))
        } else {
            None
        };
        let code = monitor(&cur, &l, &mut log, attach, &listener, sfd, std::mem::take(&mut pre_clients));
        for p in [proxy, dns].into_iter().flatten() {
            unsafe {
                libc::kill(p, libc::SIGKILL);
                let mut st = 0;
                libc::waitpid(p, &mut st, 0);
            }
        }
        cur = cur.current()?;
        crate::ops::unmount_plugin_volumes(&cur);
        network::detach_remote(&cur);
        let oom = cgroup::oom_killed(&cur.id);
        if oom {
            crate::events::container("oom", &cur, &[]);
        }
        if !cur.state.stop_requested {
            crate::events::container("die", &cur, &[("exitCode", &code.to_string())]);
        }
        cgroup::remove(&cur.id);
        network::release_all(&cur);
        let finished = util::now_nanos();
        cur = cur.current()?;
        let code = if cur.state.checkpointed { 0 } else { code };
        let restart = restart_wanted(&cur, code, restarts);
        cur.update_state(|s| {
            s.status = if restart { "restarting".into() } else { "exited".into() };
            s.exit_code = code;
            s.finished_at = finished;
            s.oom_killed = oom;
            s.pid = 0;
            s.ip.clear();
            s.endpoints.clear();
        })?;
        if !restart && cur.spec.auto_remove {
            ops::record_exit(&cur.id, code);
            match ops::remove_files(&cur) {
                Ok(()) => crate::events::container("destroy", &cur, &[]),
                Err(error) => eprintln!("remove container {} after exit: {:#}", cur.id, error),
            }
        }
        if result_fd >= 0 {
            report(result_fd, &format!("exit {}", code));
            close(result_fd);
            result_fd = -1;
        }
        if attach.is_some() {
            let devnull = cstr("/dev/null");
            unsafe {
                let n = libc::open(devnull.as_ptr(), libc::O_RDWR);
                libc::dup2(n, 0);
                libc::dup2(n, 1);
                libc::dup2(n, 2);
                close(n);
            }
            attach = None;
        }
        if !restart {
            break;
        }
        restarts += 1;
        let ran_ms = ((finished - started) / 1_000_000) as u64;
        if ran_ms > 10_000 {
            backoff_ms = 100;
        }
        std::thread::sleep(std::time::Duration::from_millis(backoff_ms));
        backoff_ms = (backoff_ms * 2).min(60_000);
        let st = cur.current()?.state;
        if st.stopping {
            cur.update_state(|s| s.status = "exited".into())?;
            break;
        }
    }
    log.flush();
    let _ = std::fs::remove_file(c.dir().join(ATTACH_SOCKET));
    Ok(())
}

fn spawn_proxy(listeners: &[network::Listener], target: std::net::Ipv4Addr) -> Option<i32> {
    let pid = unsafe { libc::fork() };
    if pid != 0 {
        return if pid > 0 { Some(pid) } else { None };
    }
    runtime::reset_signals();
    unsafe { libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) };
    let mut owned = Vec::new();
    for l in listeners {
        owned.push(match l {
            network::Listener::Tcp(t, p) => network::Listener::Tcp(t.try_clone().expect("dup listener"), *p),
            network::Listener::Udp(u, p) => network::Listener::Udp(u.try_clone().expect("dup socket"), *p),
        });
    }
    network::serve_ports(owned, target, crate::rootless::netns_fd());
    loop {
        std::thread::park();
    }
}

struct Client {
    fd: RawFd,
    stdin: bool,
    want_out: bool,
    want_err: bool,
    header_done: bool,
    header: Vec<u8>,
    reading: bool,
}

impl Client {
    fn apply_header(&mut self) {
        let hdr: serde_json::Value = serde_json::from_slice(&self.header).unwrap_or_default();
        self.stdin = hdr.get("stdin").and_then(|v| v.as_bool()).unwrap_or(false);
        self.want_out = hdr.get("stdout").and_then(|v| v.as_bool()).unwrap_or(true);
        self.want_err = hdr.get("stderr").and_then(|v| v.as_bool()).unwrap_or(true);
        self.header_done = true;
        self.header.clear();
    }
}

fn set_nonblock(fd: RawFd) {
    unsafe {
        let fl = libc::fcntl(fd, libc::F_GETFL);
        libc::fcntl(fd, libc::F_SETFL, fl | libc::O_NONBLOCK);
    }
}

pub fn frame_header(stream: u8, len: usize) -> [u8; 8] {
    let [a, b, c, d] = (len as u32).to_be_bytes();
    [stream, 0, 0, 0, a, b, c, d]
}

pub fn frame(stream: u8, data: &[u8]) -> Vec<u8> {
    let mut v = Vec::with_capacity(8 + data.len());
    v.extend_from_slice(&frame_header(stream, data.len()));
    v.extend_from_slice(data);
    v
}

fn copy_winsize(from: RawFd, to: RawFd) {
    unsafe {
        let mut ws: libc::winsize = std::mem::zeroed();
        if libc::ioctl(from, libc::TIOCGWINSZ, &mut ws) == 0 {
            libc::ioctl(to, libc::TIOCSWINSZ, &ws);
        }
    }
}

fn apply_resize_request(c: &Container, pty: RawFd) -> bool {
    let p = c.dir().join("resize");
    if let Ok(s) = std::fs::read_to_string(&p) {
        let _ = std::fs::remove_file(&p);
        let mut it = s.split_whitespace().filter_map(|x| x.parse::<u16>().ok());
        if let (Some(h), Some(w)) = (it.next(), it.next()) {
            let ws = libc::winsize { ws_row: h, ws_col: w, ws_xpixel: 0, ws_ypixel: 0 };
            unsafe { libc::ioctl(pty, libc::TIOCSWINSZ, &ws) };
            return true;
        }
    }
    false
}

fn start_probe(id: &str, h: &crate::health::HealthConfig) -> Option<RawFd> {
    let (r, w) = util::pipe_cloexec().ok()?;
    let pid = unsafe { libc::fork() };
    if pid < 0 {
        close(r);
        close(w);
        return None;
    }
    if pid == 0 {
        close(r);
        let log = crate::health::probe(id, h);
        let _ = util::write_all_fd(w, &serde_json::to_vec(&log).unwrap_or_default());
        unsafe { libc::_exit(0) };
    }
    close(w);
    Some(r)
}

fn monitor(c: &Container, l: &Launched, log: &mut LogWriter, attach: Option<AttachIo>, listener: &UnixListener, sfd: RawFd, pre: Vec<Client>) -> i32 {
    let tty = l.pty.is_some();
    let mut stdin_w = l.stdin_w;
    let mut outs: Vec<(RawFd, usize)> = Vec::new();
    if let Some(p) = l.pty {
        outs.push((p, 0));
    }
    if let Some(fd) = l.stdout_r {
        outs.push((fd, 0));
    }
    if let Some(fd) = l.stderr_r {
        outs.push((fd, 1));
    }
    let mut attach_in = attach.filter(|a| a.stdin).map(|_| 0);
    let mut attach_out = attach.is_some();
    if let (Some(a), Some(p)) = (attach, l.pty) {
        if a.tty {
            copy_winsize(1, p);
        }
    }
    let mut clients: Vec<Client> = pre;
    let mut exit_code: Option<i32> = None;
    let mut buf = vec![0u8; 32 * 1024];
    let health = c.spec.healthcheck.clone().filter(|h| h.enabled());
    let started = util::now_nanos();
    let mut next_probe = health.as_ref().map(|h| started + h.interval_ns() as i128);
    let mut probe: Option<RawFd> = None;

    let write_in = |stdin_w: &Option<RawFd>, data: &[u8]| {
        let target = l.pty.or(*stdin_w);
        if let Some(fd) = target {
            let _ = util::write_all_fd(fd, data);
        }
    };

    let emit = |stream: usize, data: &[u8], clients: &mut Vec<Client>, attach_out: &mut bool, log: &mut LogWriter| {
        log.write(stream, data);
        if *attach_out {
            let fd = if stream == 0 || tty { 1 } else { 2 };
            if util::write_all_fd(fd, data).is_err() {
                *attach_out = false;
            }
        }
        clients.retain(|cl| {
            if !cl.header_done {
                return true;
            }
            if (stream == 0 && !cl.want_out) || (stream == 1 && !cl.want_err) {
                return true;
            }
            let payload = if tty { data.to_vec() } else { frame(stream as u8 + 1, data) };
            if util::write_all_fd(cl.fd, &payload).is_err() {
                close(cl.fd);
                return false;
            }
            true
        });
    };

    loop {
        if exit_code.is_some() {
            for (fd, stream) in outs.drain(..) {
                set_nonblock(fd);
                loop {
                    match util::read_fd(fd, &mut buf) {
                        Ok(n) if n > 0 => {
                            let d = buf[..n].to_vec();
                            emit(stream, &d, &mut clients, &mut attach_out, log);
                        }
                        _ => break,
                    }
                }
                close(fd);
            }
            break;
        }
        let mut pfds: Vec<libc::pollfd> = Vec::new();
        let ev = libc::POLLIN;
        pfds.push(libc::pollfd { fd: sfd, events: ev, revents: 0 });
        for (fd, _) in &outs {
            pfds.push(libc::pollfd { fd: *fd, events: ev, revents: 0 });
        }
        let in_idx = pfds.len();
        if let Some(fd) = attach_in {
            pfds.push(libc::pollfd { fd, events: ev, revents: 0 });
        }
        let lis_idx = pfds.len();
        pfds.push(libc::pollfd { fd: listener.as_raw_fd(), events: ev, revents: 0 });
        let mut polled: Vec<(usize, usize)> = Vec::new();
        for (ci, cl) in clients.iter().enumerate() {
            if cl.reading {
                polled.push((ci, pfds.len()));
                pfds.push(libc::pollfd { fd: cl.fd, events: ev, revents: 0 });
            }
        }
        let probe_idx = pfds.len();
        if let Some(fd) = probe {
            pfds.push(libc::pollfd { fd, events: ev, revents: 0 });
        }
        let timeout = match (probe, next_probe) {
            (None, Some(t)) => ((t - util::now_nanos()) / 1_000_000).clamp(0, i32::MAX as i128) as i32,
            _ => -1,
        };
        let n = unsafe { libc::poll(pfds.as_mut_ptr(), pfds.len() as libc::nfds_t, timeout) };
        if n < 0 {
            continue;
        }
        if let (Some(fd), Some(h)) = (probe, &health) {
            if pfds[probe_idx].revents != 0 {
                let data = util::read_to_end_fd(fd);
                close(fd);
                probe = None;
                let result: crate::health::HealthLog = serde_json::from_slice(&data).unwrap_or_else(|_| crate::health::HealthLog {
                    start: util::now_nanos(),
                    end: util::now_nanos(),
                    exit_code: -1,
                    output: "health check process failed".into(),
                });
                if let Some(status) = crate::health::record(c, h, result, started) {
                    crate::events::container(&format!("health_status: {}", status), c, &[]);
                }
                next_probe = Some(util::now_nanos() + h.interval_ns() as i128);
            }
        }
        if let (None, Some(t), Some(h)) = (probe, next_probe, &health) {
            if util::now_nanos() >= t && exit_code.is_none() {
                probe = start_probe(&c.id, h);
                next_probe = Some(i128::MAX);
            }
        }
        if n == 0 {
            continue;
        }
        if pfds[0].revents != 0 {
            let mut si: libc::signalfd_siginfo = unsafe { std::mem::zeroed() };
            while unsafe { libc::read(sfd, &mut si as *mut _ as *mut libc::c_void, std::mem::size_of::<libc::signalfd_siginfo>()) } > 0 {
                let sig = si.ssi_signo as i32;
                match sig {
                    libc::SIGCHLD => loop {
                        let mut st = 0;
                        let p = unsafe { libc::waitpid(-1, &mut st, libc::WNOHANG) };
                        if p <= 0 {
                            break;
                        }
                        if p == l.pid {
                            exit_code = Some(runtime::wait_status_code(st));
                        }
                    },
                    libc::SIGWINCH => {
                        if let Some(p) = l.pty {
                            if !apply_resize_request(c, p) {
                                if let Some(a) = attach {
                                    if a.tty && attach_out {
                                        copy_winsize(1, p);
                                    }
                                }
                            }
                        }
                    }
                    libc::SIGPIPE => {}
                    s => unsafe {
                        libc::kill(l.pid, s);
                    },
                }
            }
        }
        let mut closed = Vec::new();
        for (i, (fd, stream)) in outs.iter().enumerate() {
            let re = pfds[1 + i].revents;
            if re == 0 {
                continue;
            }
            match util::read_fd(*fd, &mut buf) {
                Ok(n) if n > 0 => {
                    let d = buf[..n].to_vec();
                    emit(*stream, &d, &mut clients, &mut attach_out, log);
                }
                _ => closed.push(*fd),
            }
        }
        if !closed.is_empty() {
            outs.retain(|(fd, _)| {
                if closed.contains(fd) {
                    close(*fd);
                    false
                } else {
                    true
                }
            });
        }
        if attach_in.is_some() && pfds[in_idx].revents != 0 {
            match util::read_fd(0, &mut buf) {
                Ok(n) if n > 0 => write_in(&stdin_w, &buf[..n]),
                _ => {
                    attach_in = None;
                    if !tty {
                        if let Some(fd) = stdin_w.take() {
                            close(fd);
                        }
                    }
                }
            }
        }
        if pfds[lis_idx].revents != 0 {
            while let Ok((s, _)) = listener.accept() {
                let fd = s.into_raw_fd();
                clients.push(Client { fd, stdin: false, want_out: true, want_err: true, header_done: false, header: Vec::new(), reading: true });
            }
        }
        let mut drop_fds = Vec::new();
        let mut inputs: Vec<Vec<u8>> = Vec::new();
        let mut close_stdin = false;
        for (ci, pi) in polled {
            if pfds[pi].revents == 0 {
                continue;
            }
            let cl = &mut clients[ci];
            match util::read_fd(cl.fd, &mut buf) {
                Ok(n) if n > 0 => {
                    if !cl.header_done {
                        cl.header.extend_from_slice(&buf[..n]);
                        if let Some(pos) = cl.header.iter().position(|b| *b == b'\n') {
                            let rest = cl.header[pos + 1..].to_vec();
                            cl.header.truncate(pos);
                            cl.apply_header();
                            if cl.stdin && !rest.is_empty() {
                                inputs.push(rest);
                            }
                        }
                    } else if cl.stdin {
                        inputs.push(buf[..n].to_vec());
                    }
                }
                _ => {
                    if cl.stdin && c.spec.stdin_once {
                        close_stdin = true;
                    }
                    cl.stdin = false;
                    cl.reading = false;
                    if !cl.header_done || (!cl.want_out && !cl.want_err) {
                        drop_fds.push(cl.fd);
                    }
                }
            }
        }
        for d in inputs {
            write_in(&stdin_w, &d);
        }
        if close_stdin && !tty {
            if let Some(fd) = stdin_w.take() {
                close(fd);
            }
        }
        clients.retain(|cl| {
            if drop_fds.contains(&cl.fd) {
                close(cl.fd);
                false
            } else {
                true
            }
        });
    }
    log.flush();
    if let Some(fd) = stdin_w {
        close(fd);
    }
    for cl in clients {
        close(cl.fd);
    }
    exit_code.unwrap_or(137)
}

#[cfg(test)]
#[path = "bug_pbt/shim_store.rs"]
mod bug_pbt_store;

#[cfg(test)]
#[path = "bug_pbt/shim_g4b.rs"]
mod bug_pbt_g4b;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn attach_socket_works_below_a_path_longer_than_a_socket_address() {
        let root = std::env::temp_dir().join(format!("fast-docker-attach-{}", std::process::id()));
        let dir = root.join("d".repeat(200)).join("a".repeat(64));
        std::fs::create_dir_all(&dir).unwrap();
        for _ in 0..2 {
            let listener = listen_for_clients(&dir).unwrap();
            let mut client = connect_client(&dir).unwrap();
            std::io::Write::write_all(&mut client, b"hi").unwrap();
            drop(client);
            let mut got = String::new();
            std::io::Read::read_to_string(&mut listener.accept().unwrap().0, &mut got).unwrap();
            assert_eq!(got, "hi");
        }
        assert!(listen_for_clients(&root.join("missing")).is_err());
        std::fs::remove_dir_all(&root).unwrap();
    }
}

#[cfg(test)]
#[path = "bug_pbt/shim_g9.rs"]
mod bug_pbt_g9;
