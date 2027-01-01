use crate::cgroup;
use crate::container::{Container, Mount};
use crate::image;
use crate::mounts::{self, bind, ensure_target, mount, secure_join};
use crate::network::{self, Endpoint};
use crate::security;
use crate::util::{self, check, close, cpath, cstr};
use anyhow::{anyhow, bail, Context, Result};
use std::fs;
use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
use std::os::unix::io::RawFd;
use std::path::{Path, PathBuf};

pub const DEFAULT_PATH: &str = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";

pub struct Launched {
    pub pid: i32,
    pub pid_start: u64,
    pub stdin_w: Option<RawFd>,
    pub stdout_r: Option<RawFd>,
    pub stderr_r: Option<RawFd>,
    pub pty: Option<RawFd>,
    pub dns_pid: Option<i32>,
}

struct ChildCtx<'a> {
    c: &'a Container,
    layers: Vec<String>,
    endpoints: &'a [Endpoint],
    env: Vec<String>,
    tty: bool,
    stdin_r: Option<RawFd>,
    stdout_w: RawFd,
    stderr_w: RawFd,
    go_r: RawFd,
    console: Option<RawFd>,
    join_fds: Vec<(RawFd, libc::c_int)>,
    new_net: bool,
    new_uts: bool,
    init_exe: Option<PathBuf>,
}

type ChildResult<T> = std::result::Result<T, (i32, String)>;

fn e125(e: anyhow::Error) -> (i32, String) {
    (125, format!("{:#}", e))
}

pub fn container_env(c: &Container) -> Vec<String> {
    let mut env = c.spec.env.clone();
    let has = |env: &Vec<String>, k: &str| env.iter().any(|e| e.split('=').next() == Some(k));
    if !has(&env, "PATH") {
        env.insert(0, format!("PATH={}", DEFAULT_PATH));
    }
    if !has(&env, "HOSTNAME") {
        env.push(format!("HOSTNAME={}", c.spec.hostname));
    }
    if c.spec.tty && !has(&env, "TERM") {
        env.push("TERM=xterm".into());
    }
    env
}

pub fn find_executable(cmd: &str, env: &[String]) -> ChildResult<String> {
    let not_found = || (127, format!("exec: \"{}\": executable file not found in $PATH", cmd));
    if cmd.contains('/') {
        let md = fs::metadata(cmd).map_err(|_| {
            (127, format!("exec: \"{}\": stat {}: no such file or directory", cmd, cmd))
        })?;
        if md.is_dir() || md.mode() & 0o111 == 0 {
            return Err((126, format!("exec: \"{}\": permission denied", cmd)));
        }
        return Ok(cmd.to_string());
    }
    let path = env
        .iter()
        .find_map(|e| e.strip_prefix("PATH="))
        .unwrap_or(DEFAULT_PATH);
    for dir in path.split(':') {
        let p = Path::new(if dir.is_empty() { "." } else { dir }).join(cmd);
        if let Ok(md) = fs::metadata(&p) {
            if md.is_file() && md.mode() & 0o111 != 0 {
                return Ok(p.to_string_lossy().to_string());
            }
        }
    }
    Err(not_found())
}

fn send_fd(sock: RawFd, fd: RawFd) -> Result<()> {
    unsafe {
        let mut byte = [0u8; 1];
        let mut iov = libc::iovec { iov_base: byte.as_mut_ptr() as *mut _, iov_len: 1 };
        let space = libc::CMSG_SPACE(std::mem::size_of::<RawFd>() as u32) as usize;
        let mut cbuf = vec![0u8; space];
        let mut msg: libc::msghdr = std::mem::zeroed();
        msg.msg_iov = &mut iov;
        msg.msg_iovlen = 1;
        msg.msg_control = cbuf.as_mut_ptr() as *mut _;
        msg.msg_controllen = space as _;
        let cmsg = libc::CMSG_FIRSTHDR(&msg);
        (*cmsg).cmsg_level = libc::SOL_SOCKET;
        (*cmsg).cmsg_type = libc::SCM_RIGHTS;
        (*cmsg).cmsg_len = libc::CMSG_LEN(std::mem::size_of::<RawFd>() as u32) as _;
        std::ptr::write_unaligned(libc::CMSG_DATA(cmsg) as *mut RawFd, fd);
        if libc::sendmsg(sock, &msg, 0) < 0 {
            bail!("sendmsg: {}", util::errno());
        }
    }
    Ok(())
}

pub fn recv_fd(sock: RawFd) -> Option<RawFd> {
    unsafe {
        let mut byte = [0u8; 1];
        let mut iov = libc::iovec { iov_base: byte.as_mut_ptr() as *mut _, iov_len: 1 };
        let space = libc::CMSG_SPACE(std::mem::size_of::<RawFd>() as u32) as usize;
        let mut cbuf = vec![0u8; space];
        let mut msg: libc::msghdr = std::mem::zeroed();
        msg.msg_iov = &mut iov;
        msg.msg_iovlen = 1;
        msg.msg_control = cbuf.as_mut_ptr() as *mut _;
        msg.msg_controllen = space as _;
        if libc::recvmsg(sock, &mut msg, libc::MSG_CMSG_CLOEXEC) <= 0 {
            return None;
        }
        let cmsg = libc::CMSG_FIRSTHDR(&msg);
        if cmsg.is_null() || (*cmsg).cmsg_type != libc::SCM_RIGHTS {
            return None;
        }
        Some(std::ptr::read_unaligned(libc::CMSG_DATA(cmsg) as *const RawFd))
    }
}

pub fn open_pty(size: [u32; 2]) -> Result<(RawFd, RawFd, String)> {
    unsafe {
        let ptmx = cstr("/dev/ptmx");
        let master = check(libc::open(ptmx.as_ptr(), libc::O_RDWR | libc::O_NOCTTY | libc::O_CLOEXEC), "open /dev/ptmx")?;
        check(libc::unlockpt(master), "unlockpt")?;
        let [ws_row, ws_col] = size.map(|n| u16::try_from(n).unwrap_or(u16::MAX));
        check(libc::ioctl(master, libc::TIOCSWINSZ, &libc::winsize { ws_row, ws_col, ws_xpixel: 0, ws_ypixel: 0 }), "set the console size")?;
        let mut name = [0 as libc::c_char; 128];
        check(libc::ptsname_r(master, name.as_mut_ptr(), name.len()), "ptsname")?;
        let slave_name = std::ffi::CStr::from_ptr(name.as_ptr()).to_string_lossy().to_string();
        let slave = check(libc::open(name.as_ptr(), libc::O_RDWR | libc::O_NOCTTY), "open pty slave")?;
        Ok((master, slave, slave_name))
    }
}

fn setup_dev(root: &Path, c: &Container) -> Result<()> {
    let dev = root.join("dev");
    ensure_target(&dev, true)?;
    mount(Some("tmpfs"), &dev, Some("tmpfs"), libc::MS_NOSUID | libc::MS_STRICTATIME, Some("mode=755,size=65536k"))?;
    if c.spec.privileged {
        for e in fs::read_dir("/dev")?.flatten() {
            let md = match e.metadata() {
                Ok(m) => m,
                Err(_) => continue,
            };
            let ft = md.file_type();
            if (ft.is_char_device() || ft.is_block_device()) && e.file_name() != "console" && e.file_name() != "ptmx" {
                let name = e.file_name().to_string_lossy().to_string();
                let _ = mounts::mknod_bind_dev(root, &name);
            }
        }
        for sub in ["net/tun", "fuse"] {
            let src = Path::new("/dev").join(sub);
            if src.exists() {
                let t = dev.join(sub);
                let _ = ensure_target(&t, false).and_then(|_| bind(&src, &t, false, false));
            }
        }
    } else {
        for (d, major, minor) in [("null", 1, 3), ("zero", 1, 5), ("full", 1, 7), ("random", 1, 8), ("urandom", 1, 9), ("tty", 5, 0)] {
            if crate::rootless::active() {
                mounts::mknod_bind_dev(root, d).with_context(|| format!("/dev/{}", d))?;
            } else {
                let p = util::cpath(&dev.join(d));
                check(unsafe { libc::mknod(p.as_ptr(), libc::S_IFCHR | 0o666, libc::makedev(major, minor)) }, "mknod device")?;
                unsafe { libc::chmod(p.as_ptr(), 0o666) };
            }
        }
    }
    for d in &c.spec.devices {
        let mut parts = d.split(':');
        let src = parts.next().unwrap_or_default();
        let dst = parts.next().unwrap_or(src);
        let t = secure_join(root, dst);
        ensure_target(&t, false)?;
        bind(Path::new(src), &t, false, false)?;
    }
    let pts = dev.join("pts");
    fs::create_dir_all(&pts)?;
    mount(
        Some("devpts"),
        &pts,
        Some("devpts"),
        libc::MS_NOSUID | libc::MS_NOEXEC,
        Some("newinstance,ptmxmode=0666,mode=0620,gid=5"),
    )?;
    mounts::symlink("pts/ptmx", &dev.join("ptmx"));
    let shm = dev.join("shm");
    fs::create_dir_all(&shm)?;
    let shm_size = if c.spec.shm_size > 0 { c.spec.shm_size } else { 64 * 1024 * 1024 };
    mount(
        Some("shm"),
        &shm,
        Some("tmpfs"),
        libc::MS_NOSUID | libc::MS_NODEV | libc::MS_NOEXEC,
        Some(&format!("mode=1777,size={}", shm_size)),
    )?;
    let mq = dev.join("mqueue");
    fs::create_dir_all(&mq)?;
    let _ = mount(Some("mqueue"), &mq, Some("mqueue"), libc::MS_NOSUID | libc::MS_NODEV | libc::MS_NOEXEC, None);
    mounts::symlink("/proc/self/fd", &dev.join("fd"));
    mounts::symlink("/proc/self/fd/0", &dev.join("stdin"));
    mounts::symlink("/proc/self/fd/1", &dev.join("stdout"));
    mounts::symlink("/proc/self/fd/2", &dev.join("stderr"));
    mounts::symlink("/proc/kcore", &dev.join("core"));
    Ok(())
}

pub fn volume_dir(name: &str) -> PathBuf {
    util::root().join("volumes").join(name).join("_data")
}

fn user_mount(root: &Path, m: &Mount) -> Result<()> {
    let target = secure_join(root, &m.destination);
    match m.kind.as_str() {
        "tmpfs" => {
            ensure_target(&target, true)?;
            let mut opts: Vec<String> = m.options.iter().filter(|o| *o != "ro" && *o != "rw").cloned().collect();
            if !opts.iter().any(|o| o.starts_with("mode=")) {
                opts.push("mode=1777".into());
            }
            let mut flags = libc::MS_NOSUID | libc::MS_NODEV;
            if m.readonly {
                flags |= libc::MS_RDONLY;
            }
            mount(Some("tmpfs"), &target, Some("tmpfs"), flags, Some(&opts.join(",")))
        }
        "volume" => {
            let src = volume_dir(&m.name);
            fs::create_dir_all(&src)?;
            let marker = src.parent().unwrap().join(".initialized");
            if !marker.exists() {
                if target.is_dir() && fs::read_dir(&src)?.next().is_none() && !m.options.iter().any(|o| o == "nocopy") {
                    for e in fs::read_dir(&target)?.flatten() {
                        mounts::copy_tree(&e.path(), &src.join(e.file_name()))?;
                    }
                    let md = fs::metadata(&target)?;
                    let c = cpath(&src);
                    unsafe {
                        libc::chown(c.as_ptr(), md.uid(), md.gid());
                        libc::chmod(c.as_ptr(), md.mode() & 0o7777);
                    }
                }
                let _ = fs::write(&marker, "");
            }
            ensure_target(&target, true)?;
            bind(&src, &target, true, m.readonly)
        }
        _ => {
            let src = Path::new(&m.source);
            let md = fs::metadata(src).with_context(|| format!("bind source path does not exist: {}", m.source))?;
            ensure_target(&target, md.is_dir())?;
            bind(src, &target, true, m.readonly)?;
            if m.options.iter().any(|o| o == "rshared") {
                mount(None, &target, None, libc::MS_SHARED | libc::MS_REC, None)?;
            }
            Ok(())
        }
    }
}

fn setup_rootfs(ctx: &ChildCtx, root: &Path) -> Result<()> {
    let c = ctx.c;
    if c.spec.rootfs_propagation == "rshared" {
        mount(None, Path::new("/"), None, libc::MS_REC | libc::MS_SHARED, None)?;
        let info = fs::read_to_string("/proc/self/mountinfo").unwrap_or_default();
        let target = root.to_string_lossy().to_string();
        let parent = info
            .lines()
            .filter_map(|l| l.split_whitespace().nth(4))
            .filter(|mp| target == *mp || target.starts_with(&format!("{}/", mp.trim_end_matches('/'))) || *mp == "/")
            .max_by_key(|mp| mp.len())
            .unwrap_or("/")
            .to_string();
        mount(None, Path::new(&parent), None, libc::MS_PRIVATE, None)?;
    } else {
        mount(None, Path::new("/"), None, libc::MS_REC | libc::MS_PRIVATE, None)?;
    }
    let lr = cpath(&image::layers_root());
    check(unsafe { libc::chdir(lr.as_ptr()) }, "chdir layers")?;
    let opts = format!(
        "lowerdir={},upperdir={},workdir={}{}",
        ctx.layers.join(":"),
        c.upper().display(),
        c.work().display(),
        crate::rootless::overlay_extra_opts()
    );
    if opts.len() >= 4096 {
        bail!("too many image layers for overlay mount options ({} bytes)", opts.len());
    }
    mount(Some("overlay"), root, Some("overlay"), 0, Some(&opts))?;
    let proc_dir = root.join("proc");
    ensure_target(&proc_dir, true)?;
    mount(Some("proc"), &proc_dir, Some("proc"), libc::MS_NOSUID | libc::MS_NODEV | libc::MS_NOEXEC, None)?;
    setup_dev(root, c)?;
    let sys = root.join("sys");
    ensure_target(&sys, true)?;
    let ro = if c.spec.privileged { 0 } else { libc::MS_RDONLY };
    let sysfs = if ctx.new_net {
        mount(Some("sysfs"), &sys, Some("sysfs"), libc::MS_NOSUID | libc::MS_NODEV | libc::MS_NOEXEC | ro, None)
    } else {
        Err(anyhow!("shared network namespace"))
    };
    if sysfs.is_err() {
        bind(Path::new("/sys"), &sys, true, ro != 0)?;
    } else {
        let cg = sys.join("fs/cgroup");
        if cg.exists() {
            let _ = mount(
                Some("cgroup"),
                &cg,
                Some("cgroup2"),
                libc::MS_NOSUID | libc::MS_NODEV | libc::MS_NOEXEC | ro,
                None,
            );
        }
    }
    let dockerenv = root.join(".dockerenv");
    if fs::symlink_metadata(&dockerenv).is_err() {
        fs::File::create(&dockerenv)?;
        fs::set_permissions(&dockerenv, fs::Permissions::from_mode(0o755))?;
    }
    for name in ["hostname", "hosts", "resolv.conf"] {
        let src = c.dir().join(name);
        let target = secure_join(root, &format!("/etc/{}", name));
        if c.spec.mounts.iter().any(|m| m.destination == format!("/etc/{}", name)) {
            continue;
        }
        if fs::symlink_metadata(&target).map(|m| m.is_dir()).unwrap_or(false) {
            continue;
        }
        ensure_target(&target, false)?;
        bind(&src, &target, false, false)?;
    }
    if let Some(exe) = &ctx.init_exe {
        let t = root.join("sbin/docker-init");
        ensure_target(&t, false)?;
        bind(exe, &t, false, true)?;
    }
    let mut ms: Vec<&Mount> = c.spec.mounts.iter().collect();
    ms.sort_by_key(|m| m.destination.split('/').filter(|s| !s.is_empty()).count());
    for m in ms {
        user_mount(root, m).with_context(|| format!("mount {}", m.destination))?;
    }
    Ok(())
}

const MASKED: [&str; 11] = [
    "/proc/asound",
    "/proc/acpi",
    "/proc/kcore",
    "/proc/keys",
    "/proc/latency_stats",
    "/proc/timer_list",
    "/proc/timer_stats",
    "/proc/sched_debug",
    "/proc/scsi",
    "/sys/firmware",
    "/sys/devices/virtual/powercap",
];
const READONLY: [&str; 5] = ["/proc/bus", "/proc/fs", "/proc/irq", "/proc/sys", "/proc/sysrq-trigger"];

fn harden_proc() -> Result<()> {
    for p in MASKED {
        let path = Path::new(p);
        match fs::metadata(path) {
            Ok(md) if md.is_dir() => {
                mount(Some("tmpfs"), path, Some("tmpfs"), libc::MS_RDONLY, None)?;
            }
            Ok(_) => bind(Path::new("/dev/null"), path, false, false)?,
            Err(_) => {}
        }
    }
    for p in READONLY {
        let path = Path::new(p);
        if path.exists() {
            bind(path, path, true, true)?;
        }
    }
    Ok(())
}

fn apply_rlimits(ulimits: &[String]) -> Result<()> {
    for u in ulimits {
        let (name, vals) = u.split_once('=').ok_or_else(|| anyhow!("invalid ulimit {}", u))?;
        let (soft, hard) = match vals.split_once(':') {
            Some((s, h)) => (s.parse::<i64>()?, h.parse::<i64>()?),
            None => {
                let v = vals.parse::<i64>()?;
                (v, v)
            }
        };
        let res = match name {
            "nofile" => libc::RLIMIT_NOFILE,
            "nproc" => libc::RLIMIT_NPROC,
            "core" => libc::RLIMIT_CORE,
            "memlock" => libc::RLIMIT_MEMLOCK,
            "stack" => libc::RLIMIT_STACK,
            "fsize" => libc::RLIMIT_FSIZE,
            "cpu" => libc::RLIMIT_CPU,
            "as" => libc::RLIMIT_AS,
            "data" => libc::RLIMIT_DATA,
            "nice" => libc::RLIMIT_NICE,
            "rtprio" => libc::RLIMIT_RTPRIO,
            "msgqueue" => libc::RLIMIT_MSGQUEUE,
            "sigpending" => libc::RLIMIT_SIGPENDING,
            "locks" => libc::RLIMIT_LOCKS,
            _ => bail!("unknown ulimit {}", name),
        };
        let conv = |v: i64| if v < 0 { libc::RLIM_INFINITY } else { v as libc::rlim_t };
        let lim = libc::rlimit { rlim_cur: conv(soft), rlim_max: conv(hard) };
        check(unsafe { libc::setrlimit(res, &lim) }, "setrlimit")?;
    }
    Ok(())
}

pub fn reset_signals() {
    unsafe {
        let mut set: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut set);
        libc::sigprocmask(libc::SIG_SETMASK, &set, std::ptr::null_mut());
        for s in 1..32 {
            if s != libc::SIGKILL && s != libc::SIGSTOP {
                libc::signal(s, libc::SIG_DFL);
            }
        }
    }
}

pub fn close_extra_fds() {
    unsafe {
        if libc::syscall(libc::SYS_close_range, 3u32, u32::MAX, 4u32) != 0 {
            for fd in 3..4096 {
                let fl = libc::fcntl(fd, libc::F_GETFD);
                if fl >= 0 {
                    libc::fcntl(fd, libc::F_SETFD, fl | libc::FD_CLOEXEC);
                }
            }
        }
    }
}

pub struct SecurityProfile {
    pub caps: u64,
    pub seccomp: bool,
    pub no_new_privs: bool,
}

pub fn security_profile(c: &Container) -> Result<SecurityProfile> {
    let opts = &c.spec.security_opt;
    let has_opt = |k: &str| opts.iter().any(|o| o.replace(':', "=") == k);
    Ok(SecurityProfile {
        caps: security::capability_set(c.spec.privileged, &c.spec.cap_add, &c.spec.cap_drop)?,
        seccomp: !c.spec.privileged && !has_opt("seccomp=unconfined"),
        no_new_privs: has_opt("no-new-privileges") || has_opt("no-new-privileges=true"),
    })
}

pub fn finalize_and_exec(
    c: &Container,
    args: &[String],
    env: Vec<String>,
    user_spec: &str,
    workdir: &str,
    profile: &SecurityProfile,
    tty_slave: Option<&str>,
) -> ChildResult<()> {
    let user = security::resolve_user(user_spec, &c.spec.group_add).map_err(e125)?;
    let mut env = env;
    if !env.iter().any(|e| e.starts_with("HOME=")) {
        env.push(format!("HOME={}", user.home));
    }
    let wd = if workdir.is_empty() { "/" } else { workdir };
    if !Path::new(wd).exists() {
        fs::create_dir_all(wd).map_err(|e| (125, format!("mkdir {}: {}", wd, e)))?;
        let cw = cstr(wd);
        unsafe {
            libc::chown(cw.as_ptr(), user.uid, user.gid);
        }
    }
    let cw = cstr(wd);
    if unsafe { libc::chdir(cw.as_ptr()) } != 0 {
        return Err((125, format!("chdir to cwd (\"{}\") set in config.json failed: {}", wd, util::errno())));
    }
    if let Some(s) = tty_slave {
        let cs = cstr(s);
        unsafe {
            libc::chown(cs.as_ptr(), user.uid, 5);
        }
    }
    if args.is_empty() {
        return Err((125, "no command specified".into()));
    }
    let exe = find_executable(&args[0], &env)?;
    if !c.spec.privileged {
        security::drop_bounding(profile.caps).map_err(e125)?;
    }
    if profile.seccomp {
        security::install_seccomp(profile.caps).map_err(e125)?;
    }
    if profile.no_new_privs {
        unsafe {
            libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0);
        }
    }
    security::switch_user(&user).map_err(e125)?;
    if user.uid == 0 {
        security::set_caps(profile.caps).map_err(e125)?;
    }
    reset_signals();
    close_extra_fds();
    let cexe = cstr(&exe);
    let cargs = mounts::cstring_vec(args);
    let cenv = mounts::cstring_vec(&env);
    let mut argv: Vec<*const libc::c_char> = cargs.iter().map(|s| s.as_ptr()).collect();
    argv.push(std::ptr::null());
    let mut envp: Vec<*const libc::c_char> = cenv.iter().map(|s| s.as_ptr()).collect();
    envp.push(std::ptr::null());
    unsafe {
        libc::execve(cexe.as_ptr(), argv.as_ptr(), envp.as_ptr());
    }
    let err = util::errno();
    let code = if err.raw_os_error() == Some(libc::ENOENT) { 127 } else { 126 };
    Err((code, format!("exec {}: {}", exe, err)))
}

fn child_main(ctx: &ChildCtx) -> ChildResult<()> {
    let c = ctx.c;
    let mut b = [0u8; 1];
    if util::read_fd(ctx.go_r, &mut b).unwrap_or(0) == 0 {
        unsafe { libc::_exit(1) };
    }
    for (fd, kind) in &ctx.join_fds {
        check(unsafe { libc::setns(*fd, *kind) }, "setns").map_err(e125)?;
        close(*fd);
    }
    if c.spec.cgroupns_mode != "host" && unsafe { libc::unshare(libc::CLONE_NEWCGROUP) } != 0 {
        return Err((125, format!("unshare cgroup namespace: {}", util::errno())));
    }
    unsafe { libc::setsid() };
    if c.spec.oom_score_adj != 0 {
        fs::write("/proc/self/oom_score_adj", c.spec.oom_score_adj.to_string()).map_err(|e| (125, format!("write oom_score_adj: {}", e)))?;
    }
    if !ctx.tty {
        unsafe {
            if let Some(fd) = ctx.stdin_r {
                libc::dup2(fd, 0);
            }
            libc::dup2(ctx.stdout_w, 1);
            libc::dup2(ctx.stderr_w, 2);
        }
    }
    let root = c.merged();
    setup_rootfs(ctx, &root).map_err(e125)?;
    mounts::pivot_root(&root).map_err(e125)?;
    if !ctx.tty && ctx.stdin_r.is_none() {
        let p = cstr("/dev/null");
        unsafe {
            let fd = libc::open(p.as_ptr(), libc::O_RDONLY);
            libc::dup2(fd, 0);
            if fd > 2 {
                libc::close(fd);
            }
        }
    }
    for (k, v) in &c.spec.sysctls {
        let p = format!("/proc/sys/{}", k.replace('.', "/"));
        fs::write(&p, v).map_err(|e| (125, format!("sysctl {}={}: {}", k, v, e)))?;
    }
    if !c.spec.privileged {
        harden_proc().map_err(e125)?;
    }
    if util::read_fd(ctx.go_r, &mut b).unwrap_or(0) == 0 {
        unsafe { libc::_exit(1) };
    }
    close(ctx.go_r);
    if ctx.new_net {
        network::configure_inside(ctx.endpoints, true).map_err(e125)?;
    }
    if ctx.new_uts {
        let h = c.spec.hostname.as_bytes();
        unsafe { libc::sethostname(h.as_ptr() as *const _, h.len()) };
        if !c.spec.domainname.is_empty() {
            let d = c.spec.domainname.as_bytes();
            unsafe { libc::setdomainname(d.as_ptr() as *const _, d.len()) };
        }
    }
    if c.spec.read_only {
        mount(None, Path::new("/"), None, libc::MS_REMOUNT | libc::MS_BIND | libc::MS_RDONLY, None).map_err(e125)?;
    }
    apply_rlimits(&c.spec.ulimits).map_err(e125)?;
    let mut slave_name = None;
    if ctx.tty {
        let (master, slave, name) = open_pty(c.spec.console_size).map_err(e125)?;
        send_fd(ctx.console.unwrap(), master).map_err(e125)?;
        close(master);
        unsafe {
            libc::dup2(slave, 0);
            libc::dup2(slave, 1);
            libc::dup2(slave, 2);
            libc::ioctl(0, libc::TIOCSCTTY, 0);
        }
        if slave > 2 {
            close(slave);
        }
        slave_name = Some(name);
    }
    let profile = security_profile(c).map_err(e125)?;
    let mut args: Vec<String> = c.spec.entrypoint.iter().chain(c.spec.cmd.iter()).cloned().collect();
    if ctx.init_exe.is_some() {
        let mut a = vec!["/sbin/docker-init".to_string(), "--".to_string()];
        a.extend(args);
        args = a;
    }
    finalize_and_exec(c, &args, ctx.env.clone(), &c.spec.user, &c.spec.working_dir, &profile, slave_name.as_deref())
}

fn write_etc_files(c: &Container, own: &[crate::container::EndpointState]) -> Result<()> {
    fs::write(c.dir().join("hostname"), format!("{}\n", c.spec.hostname))?;
    let hosts = if c.spec.network == "host" {
        network::host_network_hosts(&fs::read_to_string("/etc/hosts").unwrap_or_default(), &c.spec.extra_hosts)?
    } else if let Some(other) = c.spec.network.strip_prefix("container:") {
        crate::container::find(other).ok().and_then(|o| fs::read_to_string(o.dir().join("hosts")).ok()).unwrap_or_default()
    } else {
        let mut links = String::new();
        for l in &c.spec.links {
            let (name, alias) = l.split_once(':').unwrap_or((l, l));
            if let Ok(o) = crate::container::find(name) {
                if let Some(ip) = o.endpoints().first().map(|e| e.ip.clone()).filter(|i| !i.is_empty()) {
                    links.push_str(&format!("{}\t{} {} {}\n", ip, alias, &o.id[..12], o.name));
                }
            }
        }
        network::hosts_file(c, own, &links)
    };
    fs::write(c.dir().join("hosts"), hosts)?;
    let upstream = if c.spec.network == "host" && c.spec.dns.is_empty() {
        fs::read_to_string("/etc/resolv.conf").unwrap_or_default()
    } else {
        let ipv6 = network::uses_embedded_dns(c) || own.iter().any(|e| !e.ipv6.is_empty());
        network::host_resolv(&c.spec.dns, &c.spec.dns_search, &c.spec.dns_options, ipv6)
    };
    fs::write(c.dir().join("resolv.upstream"), &upstream)?;
    let resolv = if network::uses_embedded_dns(c) {
        network::embedded_resolv(&upstream, &c.spec.dns_search, &c.spec.dns_options)
    } else if let Some(other) = c.spec.network.strip_prefix("container:") {
        crate::container::find(other).ok().and_then(|o| fs::read_to_string(o.dir().join("resolv.conf")).ok()).unwrap_or(upstream)
    } else {
        upstream
    };
    fs::write(c.dir().join("resolv.conf"), resolv)?;
    Ok(())
}

fn open_ns(pid: i32, kind: &str) -> Result<RawFd> {
    let p = cstr(&format!("/proc/{}/ns/{}", pid, kind));
    check(unsafe { libc::open(p.as_ptr(), libc::O_RDONLY | libc::O_CLOEXEC) }, "open namespace")
}

fn empty_layer() -> Result<String> {
    let d = image::layers_root().join("empty");
    fs::create_dir_all(&d)?;
    Ok("empty".into())
}

pub fn launch(c: &mut Container) -> Result<Launched> {
    for d in &c.spec.devices {
        let src = d.split(':').next().unwrap_or_default();
        if fs::metadata(src).is_err() {
            bail!("error gathering device information while adding custom device \"{}\": no such file or directory", src);
        }
    }
    let img = image::load(&c.spec.image_id).with_context(|| format!("image {} not found", c.spec.image))?;
    let mut layers = img.overlay_lowers();
    if layers.is_empty() {
        layers.push(empty_layer()?);
    }
    for d in [c.upper(), c.work(), c.merged()] {
        fs::create_dir_all(&d)?;
    }
    let mut mounted_plugins: Vec<(String, String)> = Vec::new();
    for i in 0..c.spec.mounts.len() {
        let m = c.spec.mounts[i].clone();
        if m.kind != "volume" {
            continue;
        }
        let driver = crate::ops::volume_driver_of(&m.name);
        if driver == "local" {
            crate::ops::mount_local_volume(&m.name)?;
            continue;
        }
        match crate::plugins::volume_mount(&driver, &m.name, &c.id) {
            Ok(mp) => {
                mounted_plugins.push((driver, m.name.clone()));
                c.spec.mounts[i].kind = "bind".into();
                c.spec.mounts[i].source = mp.to_string_lossy().to_string();
            }
            Err(e) => {
                for (d, n) in &mounted_plugins {
                    let _ = crate::plugins::volume_unmount(d, n, &c.id);
                }
                return Err(e);
            }
        }
    }
    let mut endpoints: Vec<Endpoint> = Vec::new();
    let mut join_fds = Vec::new();
    let mut new_net = true;
    let mut flags = libc::CLONE_NEWNS;
    match c.spec.network.as_str() {
        "host" => new_net = false,
        "none" | "" => {}
        n if n.starts_with("container:") => {
            let other = crate::container::find(&n[10..])?;
            if !other.running() {
                bail!("cannot join network of a non running container: {}", other.id);
            }
            join_fds.push((open_ns(other.state.pid, "net")?, libc::CLONE_NEWNET));
            new_net = false;
        }
        _ => {
            let mac = network::parse_mac(&c.spec.mac_address);
            for (i, att) in c.attachments().into_iter().enumerate() {
                let prepared = network::find(&att.name).and_then(|nw| {
                    network::ensure_bridge(&nw)?;
                    network::prepare_endpoint(&nw, &c.id, &format!("eth{}", i), &att, if i == 0 { mac } else { None })
                });
                match prepared {
                    Ok(ep) => endpoints.push(ep),
                    Err(e) => {
                        network::release_all(c);
                        return Err(e);
                    }
                }
            }
            if let Some(ep) = endpoints.first() {
                c.state.ip = ep.ip.to_string();
                c.state.gateway = ep.gateway.to_string();
                c.state.prefix_len = ep.prefix;
                c.state.mac = network::mac_string(ep.mac);
            }
        }
    }
    c.state.endpoints = endpoints.iter().map(|e| e.state()).collect();
    if new_net {
        flags |= libc::CLONE_NEWNET;
    }
    let new_uts = c.spec.uts_mode != "host";
    if new_uts {
        flags |= libc::CLONE_NEWUTS;
    }
    match c.spec.ipc_mode.as_str() {
        "host" => {}
        m if m.starts_with("container:") => {
            let other = crate::container::find(&m[10..])?;
            join_fds.push((open_ns(other.state.pid, "ipc")?, libc::CLONE_NEWIPC));
        }
        _ => flags |= libc::CLONE_NEWIPC,
    }
    let mut pid_join: Option<RawFd> = None;
    match c.spec.pid_mode.as_str() {
        "host" => {}
        m if m.starts_with("container:") => {
            let other = crate::container::find(&m[10..])?;
            if !other.running() {
                bail!("cannot join PID of a non running container: {}", other.id);
            }
            pid_join = Some(open_ns(other.state.pid, "pid")?);
        }
        _ => flags |= libc::CLONE_NEWPID,
    }
    if !c.spec.device_requests.is_empty() {
        let vendor_spec = ["/etc/cdi", "/var/run/cdi"].iter().flat_map(|d| fs::read_dir(d).into_iter().flatten().flatten()).any(|e| {
            fs::read_to_string(e.path()).is_ok_and(|t| ["nvidia.com/gpu", "amd.com/gpu", "intel.com/gpu"].iter().any(|k| t.contains(k)))
        });
        if !vendor_spec {
            bail!("failed to discover GPU vendor from CDI: no known GPU vendor found");
        }
        bail!("CDI device injection is not supported by fast-docker");
    }
    write_etc_files(c, &c.state.endpoints)?;
    let cg = if crate::rootless::active() {
        let cg = cgroup::create(&c.id, &c.spec).ok();
        let limited = c.spec.memory > 0 || c.spec.nano_cpus > 0 || c.spec.cpu_quota > 0 || c.spec.cpu_shares > 0 || c.spec.pids_limit > 0 || !c.spec.cpuset_cpus.is_empty();
        if cg.is_none() && limited {
            eprintln!("WARNING: rootless mode without a delegated cgroup v2 subtree: resource limits are discarded");
        }
        cg
    } else {
        Some(cgroup::create(&c.id, &c.spec)?)
    };
    let init_exe = if c.spec.init { Some(crate::init::binary()?) } else { None };

    let (go_r, go_w) = util::pipe_cloexec()?;
    let (err_r, err_w) = util::pipe_cloexec()?;
    let tty = c.spec.tty;
    let (mut stdin_r, mut stdin_w, mut out_r, mut out_w, mut errp_r, mut errp_w) = (None, None, None, -1, None, -1);
    let mut console = (None, None);
    if tty {
        let mut sv = [0; 2];
        check(
            unsafe { libc::socketpair(libc::AF_UNIX, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0, sv.as_mut_ptr()) },
            "socketpair",
        )?;
        console = (Some(sv[0]), Some(sv[1]));
    } else {
        if c.spec.open_stdin {
            let (r, w) = util::pipe_cloexec()?;
            stdin_r = Some(r);
            stdin_w = Some(w);
        }
        let (r, w) = util::pipe_cloexec()?;
        out_r = Some(r);
        out_w = w;
        let (r, w) = util::pipe_cloexec()?;
        errp_r = Some(r);
        errp_w = w;
    }
    let env = container_env(c);
    let ctx = ChildCtx {
        c,
        layers,
        endpoints: &endpoints,
        env,
        tty,
        stdin_r,
        stdout_w: out_w,
        stderr_w: errp_w,
        go_r,
        console: console.1,
        join_fds: join_fds.clone(),
        new_net,
        new_uts,
        init_exe,
    };
    let (pid_r, pid_w) = util::pipe_cloexec()?;
    unsafe { libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0) };
    let helper = unsafe { libc::fork() };
    if helper < 0 {
        bail!("fork: {}", util::errno());
    }
    if helper == 0 {
        close(pid_r);
        if unsafe { libc::unshare(flags) } != 0 {
            let _ = util::write_all_fd(err_w, format!("125\ncreate namespaces: {}", util::errno()).as_bytes());
            unsafe { libc::_exit(125) };
        }
        if let Some(fd) = pid_join {
            if unsafe { libc::setns(fd, libc::CLONE_NEWPID) } != 0 {
                let _ = util::write_all_fd(err_w, format!("125\njoin pid namespace: {}", util::errno()).as_bytes());
                unsafe { libc::_exit(125) };
            }
            close(fd);
        }
        let pid = unsafe { libc::fork() };
        if pid < 0 {
            let _ = util::write_all_fd(err_w, format!("125\nfork container init: {}", util::errno()).as_bytes());
            unsafe { libc::_exit(125) };
        }
        if pid == 0 {
            close(pid_w);
            close(go_w);
            close(err_r);
            if let Some(fd) = stdin_w {
                close(fd);
            }
            if let Some(fd) = out_r {
                close(fd);
            }
            if let Some(fd) = errp_r {
                close(fd);
            }
            if let Some(fd) = console.0 {
                close(fd);
            }
            let res = child_main(&ctx);
            if let Err((code, msg)) = res {
                let _ = util::write_all_fd(err_w, format!("{}\n{}", code, msg).as_bytes());
                unsafe { libc::_exit(code) };
            }
            unsafe { libc::_exit(0) };
        }
        let _ = util::write_all_fd(pid_w, &pid.to_ne_bytes());
        unsafe { libc::_exit(0) };
    }
    close(pid_w);
    if let Some(fd) = pid_join {
        close(fd);
    }
    let mut pb = [0u8; 4];
    let got = util::read_fd(pid_r, &mut pb).unwrap_or(0);
    close(pid_r);
    unsafe {
        let mut st = 0;
        libc::waitpid(helper, &mut st, 0);
    }
    if got != 4 {
        close(go_w);
        close(err_w);
        let msg = util::read_to_end_fd(err_r);
        close(err_r);
        cgroup::remove(&c.id);
        network::release_all(c);
        let s = String::from_utf8_lossy(&msg).to_string();
        let (code, text) = s.split_once('\n').unwrap_or(("125", &s));
        return Err(start_error(code.parse().unwrap_or(125), text));
    }
    let pid = i32::from_ne_bytes(pb);
    drop(ctx);
    close(go_r);
    close(err_w);
    for (fd, _) in &join_fds {
        close(*fd);
    }
    if let Some(fd) = stdin_r.take() {
        close(fd);
    }
    if out_w >= 0 {
        close(out_w);
        out_w = -1;
    }
    if errp_w >= 0 {
        close(errp_w);
        errp_w = -1;
    }
    let _ = (out_w, errp_w);
    if let Some(fd) = console.1 {
        close(fd);
    }
    let fail = |msg: String| -> anyhow::Error {
        unsafe {
            libc::kill(pid, libc::SIGKILL);
            let mut st = 0;
            libc::waitpid(pid, &mut st, 0);
        }
        cgroup::remove(&c.id);
        network::release_all(c);
        anyhow!(msg)
    };
    let mut dns_pid = None;
    let setup = (|| -> Result<()> {
        if let Some(cg) = &cg {
            cgroup::add_pid(cg, pid)?;
        }
        let _ = util::write_all_fd(go_w, b"c");
        for ep in &endpoints {
            network::attach_endpoint_for(ep, pid, &c.id)?;
        }
        if network::uses_embedded_dns(c) {
            let upstream = fs::read_to_string(c.dir().join("resolv.upstream")).unwrap_or_default();
            dns_pid = crate::dns::spawn(pid, crate::dns::Me { id: c.id.clone(), initial: endpoints.iter().map(|e| e.network.name.clone()).collect() }, c.spec.dns_search.clone(), crate::dns::upstreams_from(&upstream));
        }
        let _ = util::write_all_fd(go_w, b"n");
        Ok(())
    })();
    close(go_w);
    let kill_dns = |d: Option<i32>| {
        if let Some(p) = d {
            unsafe {
                libc::kill(p, libc::SIGKILL);
                let mut st = 0;
                libc::waitpid(p, &mut st, 0);
            }
        }
    };
    if let Err(e) = setup {
        kill_dns(dns_pid);
        unsafe { libc::kill(pid, libc::SIGKILL) };
        let msg = util::read_to_end_fd(err_r);
        close(err_r);
        let text = String::from_utf8_lossy(&msg).to_string();
        let detail = match text.split_once('\n') {
            Some((_, t)) if !t.is_empty() => t.to_string(),
            _ => format!("{:#}", e),
        };
        return Err(fail(detail));
    }
    let mut pty = None;
    if let Some(sock) = console.0 {
        pty = recv_fd(sock);
        close(sock);
    }
    let msg = util::read_to_end_fd(err_r);
    close(err_r);
    if !msg.is_empty() {
        let s = String::from_utf8_lossy(&msg).to_string();
        let (code, text) = s.split_once('\n').unwrap_or(("125", &s));
        if let Some(fd) = pty {
            close(fd);
        }
        kill_dns(dns_pid);
        let e = fail(text.to_string());
        return Err(e.context(ExitCodeHint(code.parse().unwrap_or(125))));
    }
    Ok(Launched {
        pid,
        pid_start: util::process_start_time(pid).unwrap_or(0),
        stdin_w,
        stdout_r: out_r,
        stderr_r: errp_r,
        pty,
        dns_pid,
    })
}

#[derive(Debug, Clone, Copy)]
pub struct ExitCodeHint(pub i32);

impl std::fmt::Display for ExitCodeHint {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        write!(f, "exit code {}", self.0)
    }
}

pub fn start_error(code: i32, text: &str) -> anyhow::Error {
    if (code == 126 || code == 127) && !text.starts_with("failed to create task") {
        return anyhow!("failed to create task for container: failed to create shim task: OCI runtime create failed: runc create failed: unable to start container process: error during container init: {}", text).context(ExitCodeHint(code));
    }
    anyhow!("{}", text).context(ExitCodeHint(code))
}

pub fn exit_code_of(e: &anyhow::Error) -> i32 {
    e.downcast_ref::<ExitCodeHint>().map(|h| h.0).unwrap_or(125)
}

pub fn error_message(e: &anyhow::Error) -> String {
    let skip = usize::from(e.downcast_ref::<ExitCodeHint>().is_some());
    e.chain().skip(skip).map(|x| x.to_string()).collect::<Vec<_>>().join(": ")
}

pub fn wait_status_code(status: i32) -> i32 {
    if libc::WIFEXITED(status) {
        libc::WEXITSTATUS(status)
    } else if libc::WIFSIGNALED(status) {
        128 + libc::WTERMSIG(status)
    } else {
        125
    }
}

pub fn restore(c: &mut Container, ckdir: &Path) -> Result<Launched> {
    let meta = crate::checkpoint::load(ckdir)?;
    let img = image::load(&c.spec.image_id).with_context(|| format!("image {} not found", c.spec.image))?;
    let mut layers = img.overlay_lowers();
    if layers.is_empty() {
        layers.push(empty_layer()?);
    }
    for d in [c.upper(), c.work(), c.merged()] {
        fs::create_dir_all(&d)?;
    }
    let mut endpoints: Vec<Endpoint> = Vec::new();
    for e in &meta.endpoints {
        let nw = network::find(&e.network)?;
        network::ensure_bridge(&nw)?;
        let att = crate::container::NetAttach { name: e.network.clone(), aliases: e.aliases.clone(), ipv4: e.ip.clone(), ipv6: e.ipv6.clone(), link_local: e.link_local.clone() };
        match network::prepare_endpoint(&nw, &c.id, &e.ifname, &att, network::parse_mac(&e.mac)) {
            Ok(ep) => endpoints.push(ep),
            Err(err) => {
                network::release_all(c);
                return Err(err);
            }
        }
    }
    if let Some(ep) = endpoints.first() {
        c.state.ip = ep.ip.to_string();
        c.state.gateway = ep.gateway.to_string();
        c.state.prefix_len = ep.prefix;
        c.state.mac = network::mac_string(ep.mac);
    }
    c.state.endpoints = endpoints.iter().map(|e| e.state()).collect();
    write_etc_files(c, &c.state.endpoints)?;
    let cg = cgroup::create(&c.id, &c.spec)?;
    unsafe { libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0) };

    let mut holder = None;
    if meta.external_net {
        let (r, w) = util::pipe_cloexec()?;
        let (gr, gw) = util::pipe_cloexec()?;
        let h = unsafe { libc::fork() };
        if h < 0 {
            bail!("fork: {}", util::errno());
        }
        if h == 0 {
            close(r);
            close(gw);
            if unsafe { libc::unshare(libc::CLONE_NEWNET) } != 0 {
                unsafe { libc::_exit(1) };
            }
            let _ = util::write_all_fd(w, b"r");
            let mut b = [0u8; 1];
            if util::read_fd(gr, &mut b).unwrap_or(0) == 0 {
                unsafe { libc::_exit(1) };
            }
            let ok = network::configure_inside(&endpoints, true).is_ok();
            let _ = util::write_all_fd(w, if ok { b"c" } else { b"e" });
            loop {
                unsafe { libc::pause() };
            }
        }
        close(w);
        close(gr);
        let mut b = [0u8; 1];
        let ready = util::read_fd(r, &mut b).unwrap_or(0) == 1;
        let attached = ready && endpoints.iter().all(|ep| network::attach_endpoint_for(ep, h, &c.id).is_ok());
        let _ = util::write_all_fd(gw, b"g");
        close(gw);
        let configured = attached && util::read_fd(r, &mut b).unwrap_or(0) == 1 && b[0] == b'c';
        close(r);
        if !configured {
            unsafe {
                libc::kill(h, libc::SIGKILL);
                let mut st = 0;
                libc::waitpid(h, &mut st, 0);
            }
            network::release_all(c);
            bail!("restore: preparing the network namespace failed");
        }
        holder = Some(h);
    }

    let (mut stdin_r, mut stdin_w) = (None, None);
    if c.spec.open_stdin {
        let (r, w) = util::pipe_cloexec()?;
        stdin_r = Some(r);
        stdin_w = Some(w);
    }
    let (out_r, out_w) = util::pipe_cloexec()?;
    let (err_r, err_w) = util::pipe_cloexec()?;
    let pidfile = ckdir.join("restore.pid");
    let _ = fs::remove_file(&pidfile);
    let lr = cpath(&image::layers_root());
    let opts = format!("lowerdir={},upperdir={},workdir={}", layers.join(":"), c.upper().display(), c.work().display());
    let merged = c.merged();
    let mut args: Vec<String> = vec![
        "criu".into(),
        "restore".into(),
        "-D".into(),
        ckdir.to_string_lossy().to_string(),
        "-o".into(),
        "restore.log".into(),
        "--manage-cgroups=ignore".into(),
        "--tcp-established".into(),
        "--file-locks".into(),
        "--ext-unix-sk".into(),
        "--restore-detached".into(),
        "--pidfile".into(),
        pidfile.to_string_lossy().to_string(),
        "--root".into(),
        merged.to_string_lossy().to_string(),
    ];
    let sources = crate::checkpoint::mount_sources(c);
    let root_view = merged.clone();
    for (key, mp) in &meta.mounts {
        let src = sources
            .iter()
            .find(|(d, _)| d == mp || fs::canonicalize(mounts::secure_join(&root_view, d)).ok() == Some(root_view.join(mp.trim_start_matches('/'))))
            .map(|(_, s)| s.clone())
            .ok_or_else(|| anyhow!("restore: no source for external mount {}", mp))?;
        args.push("--ext-mount-map".into());
        args.push(format!("{}:{}", key, src.display()));
    }
    let fds: [(i32, Option<RawFd>); 3] = [(10, stdin_r), (11, Some(out_w)), (12, Some(err_w))];
    for (i, (target, fd)) in fds.iter().enumerate() {
        if fd.is_some() && meta.stdio.get(i).map(|s| s.starts_with("pipe:")).unwrap_or(false) {
            args.push("--inherit-fd".into());
            args.push(format!("fd[{}]:{}", target, meta.stdio[i]));
        }
    }
    if holder.is_some() {
        args.push("--inherit-fd".into());
        args.push("fd[13]:extnet".into());
    }
    let cargs: Vec<_> = args.iter().map(|a| cstr(a)).collect();
    let mut argv: Vec<*const libc::c_char> = cargs.iter().map(|a| a.as_ptr()).collect();
    argv.push(std::ptr::null());
    let criu = cstr("criu");
    let netns_path = holder.map(|h| cstr(&format!("/proc/{}/ns/net", h)));
    let cg_procs = cpath(&cg.join("cgroup.procs"));
    let child = unsafe { libc::fork() };
    if child < 0 {
        bail!("fork: {}", util::errno());
    }
    if child == 0 {
        unsafe {
            let me = format!("{}", libc::getpid());
            let fd = libc::open(cg_procs.as_ptr(), libc::O_WRONLY);
            libc::write(fd, me.as_ptr() as *const _, me.len());
            libc::close(fd);
            if libc::unshare(libc::CLONE_NEWNS) != 0 {
                libc::_exit(120);
            }
            let slash = cstr("/");
            libc::mount(std::ptr::null(), slash.as_ptr(), std::ptr::null(), libc::MS_REC | libc::MS_PRIVATE, std::ptr::null());
            libc::chdir(lr.as_ptr());
            if mount(Some("overlay"), &merged, Some("overlay"), 0, Some(&opts)).is_err() {
                libc::_exit(121);
            }
            for (target, fd) in fds.iter() {
                if let Some(fd) = fd {
                    libc::dup2(*fd, *target);
                }
            }
            if let Some(p) = &netns_path {
                let nfd = libc::open(p.as_ptr(), libc::O_RDONLY);
                libc::dup2(nfd, 13);
            }
            libc::execvp(criu.as_ptr(), argv.as_ptr());
            libc::_exit(127);
        }
    }
    let mut st = 0;
    unsafe { libc::waitpid(child, &mut st, 0) };
    for fd in [stdin_r.take(), Some(out_w), Some(err_w)].into_iter().flatten() {
        close(fd);
    }
    if let Some(h) = holder {
        unsafe {
            libc::kill(h, libc::SIGKILL);
            let mut s2 = 0;
            libc::waitpid(h, &mut s2, 0);
        }
    }
    let pid: i32 = fs::read_to_string(&pidfile).ok().and_then(|s| s.trim().parse().ok()).unwrap_or(0);
    if wait_status_code(st) != 0 || pid <= 0 {
        let log = fs::read_to_string(ckdir.join("restore.log")).unwrap_or_default();
        let msg = log.lines().filter(|l| l.contains("Error")).take(5).collect::<Vec<_>>().join("; ");
        cgroup::remove(&c.id);
        network::release_all(c);
        if let Some(fd) = stdin_w {
            close(fd);
        }
        close(out_r);
        close(err_r);
        bail!("criu restore failed (status {}): {}", wait_status_code(st), msg);
    }
    let dns_pid = if network::uses_embedded_dns(c) {
        let upstream = fs::read_to_string(c.dir().join("resolv.upstream")).unwrap_or_default();
        crate::dns::spawn(pid, crate::dns::Me { id: c.id.clone(), initial: c.state.endpoints.iter().map(|e| e.network.clone()).collect() }, c.spec.dns_search.clone(), crate::dns::upstreams_from(&upstream))
    } else {
        None
    };
    Ok(Launched {
        pid,
        pid_start: util::process_start_time(pid).unwrap_or(0),
        stdin_w,
        stdout_r: Some(out_r),
        stderr_r: Some(err_r),
        pty: None,
        dns_pid,
    })
}

#[cfg(test)]
#[path = "bug_pbt/runtime_g4b.rs"]
mod bug_pbt_g4b;
