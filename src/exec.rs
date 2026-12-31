use crate::cgroup;
use crate::container::Container;
use crate::runtime::{self, ExitCodeHint};
use crate::term;
use crate::util::{self, check, close, cstr};
use anyhow::{anyhow, bail, Result};
use std::os::unix::io::RawFd;

#[derive(Default, Clone)]
pub struct ExecOpts {
    pub cmd: Vec<String>,
    pub tty: bool,
    pub interactive: bool,
    pub detach: bool,
    pub env: Vec<String>,
    pub user: Option<String>,
    pub workdir: Option<String>,
    pub privileged: bool,
    pub console_size: [u32; 2],
}

pub struct ExecProcess {
    pub pid: i32,
    pub pty: Option<RawFd>,
    pub stdin_w: Option<RawFd>,
    pub stdout_r: Option<RawFd>,
    pub stderr_r: Option<RawFd>,
}

pub enum ExecIo {
    Inherit,
    Pipes,
    Null,
}

pub fn spawn(c: &Container, o: &ExecOpts, io: ExecIo) -> Result<ExecProcess> {
    if !c.running() {
        bail!("container {} is not running", c.id);
    }
    if c.state.paused {
        bail!("Container {} is paused, unpause the container before exec", c.name);
    }
    let pid = c.state.pid;
    let mut ns_fds = Vec::new();
    for (name, kind) in [
        ("ipc", libc::CLONE_NEWIPC),
        ("uts", libc::CLONE_NEWUTS),
        ("net", libc::CLONE_NEWNET),
        ("pid", libc::CLONE_NEWPID),
        ("cgroup", libc::CLONE_NEWCGROUP),
        ("mnt", libc::CLONE_NEWNS),
    ] {
        let p = cstr(&format!("/proc/{}/ns/{}", pid, name));
        let fd = check(unsafe { libc::open(p.as_ptr(), libc::O_RDONLY | libc::O_CLOEXEC) }, "open namespace")?;
        ns_fds.push((fd, kind));
    }
    let mut env = runtime::container_env(c);
    for e in &o.env {
        let key = e.split('=').next().unwrap_or_default().to_string();
        env.retain(|x| x.split('=').next() != Some(&key));
        if e.contains('=') {
            env.push(e.clone());
        }
    }
    if o.tty && !env.iter().any(|e| e.starts_with("TERM=")) {
        env.push("TERM=xterm".into());
    }
    let user = o.user.clone().unwrap_or_else(|| c.spec.user.clone());
    let workdir = o.workdir.clone().unwrap_or_else(|| c.spec.working_dir.clone());
    let mut profile = runtime::security_profile(c)?;
    if o.privileged {
        profile.caps = crate::security::capability_set(true, &[], &[])?;
        profile.seccomp = false;
    }
    let (err_r, err_w) = util::pipe_cloexec()?;
    let (pid_r, pid_w) = util::pipe_cloexec()?;
    let mut console = (None, None);
    let mut pipes: [Option<(RawFd, RawFd)>; 3] = [None, None, None];
    if o.tty {
        let mut sv = [0; 2];
        check(
            unsafe { libc::socketpair(libc::AF_UNIX, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0, sv.as_mut_ptr()) },
            "socketpair",
        )?;
        console = (Some(sv[0]), Some(sv[1]));
    } else if let ExecIo::Pipes = io {
        if o.interactive {
            pipes[0] = Some(util::pipe_cloexec()?);
        }
        pipes[1] = Some(util::pipe_cloexec()?);
        pipes[2] = Some(util::pipe_cloexec()?);
    }
    let cg = cgroup::path_for(&c.id);
    unsafe { libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0) };
    let inherit = matches!(io, ExecIo::Inherit);
    let child = unsafe { libc::fork() };
    if child < 0 {
        bail!("fork: {}", util::errno());
    }
    if child == 0 {
        close(err_r);
        close(pid_r);
        if let Some(fd) = console.0 {
            close(fd);
        }
        let _ = cgroup::add_pid(&cg, unsafe { libc::getpid() });
        for (fd, kind) in &ns_fds {
            if unsafe { libc::setns(*fd, *kind) } != 0 {
                let _ = util::write_all_fd(err_w, format!("125\nsetns: {}", util::errno()).as_bytes());
                unsafe { libc::_exit(125) };
            }
            close(*fd);
        }
        let gc = unsafe { libc::fork() };
        if gc < 0 {
            unsafe { libc::_exit(125) };
        }
        if gc > 0 {
            let _ = util::write_all_fd(pid_w, &gc.to_ne_bytes());
            unsafe { libc::_exit(0) };
        }
        close(pid_w);
        unsafe { libc::setsid() };
        if let Some(sock) = console.1 {
            match runtime::open_pty(o.console_size) {
                Ok((master, slave, _)) => {
                    let _ = send_fd(sock, master);
                    close(master);
                    unsafe {
                        libc::dup2(slave, 0);
                        libc::dup2(slave, 1);
                        libc::dup2(slave, 2);
                        libc::ioctl(0, libc::TIOCSCTTY, 0);
                    }
                }
                Err(e) => {
                    let _ = util::write_all_fd(err_w, format!("125\n{:#}", e).as_bytes());
                    unsafe { libc::_exit(125) };
                }
            }
        } else if let ExecIo::Null = io {
            let n = cstr("/dev/null");
            unsafe {
                let fd = libc::open(n.as_ptr(), libc::O_RDWR);
                for std in 0..3 {
                    libc::dup2(fd, std);
                }
            }
        } else if !inherit {
            unsafe {
                match pipes[0] {
                    Some((r, _)) => {
                        libc::dup2(r, 0);
                    }
                    None => {
                        let n = cstr("/dev/null");
                        let fd = libc::open(n.as_ptr(), libc::O_RDONLY);
                        libc::dup2(fd, 0);
                    }
                }
                libc::dup2(pipes[1].unwrap().1, 1);
                libc::dup2(pipes[2].unwrap().1, 2);
            }
        } else if !o.interactive {
            let n = cstr("/dev/null");
            unsafe {
                let fd = libc::open(n.as_ptr(), libc::O_RDONLY);
                libc::dup2(fd, 0);
            }
        }
        let res = runtime::finalize_and_exec(c, &o.cmd, env.clone(), &user, &workdir, &profile, None);
        if let Err((code, msg)) = res {
            let _ = util::write_all_fd(err_w, format!("{}\n{}", code, msg).as_bytes());
            unsafe { libc::_exit(code) };
        }
        unsafe { libc::_exit(0) };
    }
    close(err_w);
    close(pid_w);
    for (fd, _) in &ns_fds {
        close(*fd);
    }
    if let Some(fd) = console.1 {
        close(fd);
    }
    let mut st = 0;
    unsafe { libc::waitpid(child, &mut st, 0) };
    let mut pb = [0u8; 4];
    let got = util::read_fd(pid_r, &mut pb).unwrap_or(0);
    close(pid_r);
    let mut pty = None;
    if let Some(sock) = console.0 {
        if got == 4 {
            pty = runtime::recv_fd(sock);
        }
        close(sock);
    }
    let mut ours: [Option<RawFd>; 3] = [None, None, None];
    for (i, p) in pipes.iter().enumerate() {
        if let Some((r, w)) = p {
            if i == 0 {
                close(*r);
                ours[0] = Some(*w);
            } else {
                close(*w);
                ours[i] = Some(*r);
            }
        }
    }
    let msg = util::read_to_end_fd(err_r);
    close(err_r);
    if !msg.is_empty() || got != 4 {
        let s = String::from_utf8_lossy(&msg).to_string();
        let (code, text) = s.split_once('\n').unwrap_or(("126", &s));
        if got == 4 {
            let gpid = i32::from_ne_bytes(pb);
            unsafe {
                let mut st = 0;
                libc::waitpid(gpid, &mut st, libc::WNOHANG);
            }
        }
        return Err(anyhow!("OCI runtime exec failed: exec failed: unable to start container process: {}", text)
            .context(ExitCodeHint(code.parse().unwrap_or(126))));
    }
    crate::events::container(&format!("exec_start: {}", o.cmd.join(" ")), c, &[]);
    Ok(ExecProcess { pid: i32::from_ne_bytes(pb), pty, stdin_w: ours[0], stdout_r: ours[1], stderr_r: ours[2] })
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

static EXEC_PID: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(0);

pub fn reap(pid: i32) -> i32 {
    let mut st = 0;
    loop {
        let r = unsafe { libc::waitpid(pid, &mut st, 0) };
        if r == pid {
            return runtime::wait_status_code(st);
        }
        if r < 0 && util::errno().raw_os_error() != Some(libc::EINTR) {
            return 0;
        }
    }
}

pub fn run_cli(c: &Container, o: &ExecOpts) -> Result<i32> {
    let io = if o.tty || o.detach { ExecIo::Pipes } else { ExecIo::Inherit };
    let p = spawn(c, o, if o.detach { ExecIo::Inherit } else { io })?;
    if o.detach {
        return Ok(0);
    }
    EXEC_PID.store(p.pid, std::sync::atomic::Ordering::SeqCst);
    if let Some(master) = p.pty {
        let raw = if o.interactive { crate::tty::RawMode::enable(0) } else { None };
        term::copy_winsize(1, master);
        term::pump_pty(master, o.interactive);
        drop(raw);
        close(master);
    } else {
        term::forward_signals(&EXEC_PID);
    }
    let code = reap(p.pid);
    crate::events::container("exec_die", c, &[("exitCode", &code.to_string())]);
    Ok(code)
}
