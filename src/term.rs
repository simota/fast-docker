use crate::util;
use std::os::unix::io::RawFd;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};

pub struct RawMode {
    fd: RawFd,
    orig: libc::termios,
}

impl RawMode {
    pub fn enable(fd: RawFd) -> Option<RawMode> {
        unsafe {
            if libc::isatty(fd) != 1 {
                return None;
            }
            let mut t: libc::termios = std::mem::zeroed();
            if libc::tcgetattr(fd, &mut t) != 0 {
                return None;
            }
            let orig = t;
            libc::cfmakeraw(&mut t);
            t.c_oflag |= libc::OPOST;
            libc::tcsetattr(fd, libc::TCSANOW, &t);
            Some(RawMode { fd, orig })
        }
    }
}

impl Drop for RawMode {
    fn drop(&mut self) {
        unsafe {
            libc::tcsetattr(self.fd, libc::TCSANOW, &self.orig);
        }
    }
}

pub fn is_tty(fd: RawFd) -> bool {
    unsafe { libc::isatty(fd) == 1 }
}

pub fn copy_winsize(from: RawFd, to: RawFd) {
    unsafe {
        let mut ws: libc::winsize = std::mem::zeroed();
        if libc::ioctl(from, libc::TIOCGWINSZ, &mut ws) == 0 {
            libc::ioctl(to, libc::TIOCSWINSZ, &ws);
        }
    }
}

static WINCH: AtomicBool = AtomicBool::new(false);

extern "C" fn on_winch(_: libc::c_int) {
    WINCH.store(true, Ordering::SeqCst);
}

pub fn pump_pty(master: RawFd, interactive: bool) {
    unsafe {
        libc::signal(libc::SIGWINCH, on_winch as *const () as libc::sighandler_t);
    }
    let mut buf = vec![0u8; 32 * 1024];
    let mut stdin_open = interactive;
    loop {
        if WINCH.swap(false, Ordering::SeqCst) {
            copy_winsize(1, master);
        }
        let mut pfds = vec![libc::pollfd { fd: master, events: libc::POLLIN, revents: 0 }];
        if stdin_open {
            pfds.push(libc::pollfd { fd: 0, events: libc::POLLIN, revents: 0 });
        }
        let n = unsafe { libc::poll(pfds.as_mut_ptr(), pfds.len() as libc::nfds_t, -1) };
        if n < 0 {
            continue;
        }
        if pfds[0].revents != 0 {
            match util::read_fd(master, &mut buf) {
                Ok(n) if n > 0 => {
                    let _ = util::write_all_fd(1, &buf[..n]);
                }
                _ => return,
            }
        }
        if stdin_open && pfds[1].revents != 0 {
            match util::read_fd(0, &mut buf) {
                Ok(n) if n > 0 => {
                    if util::write_all_fd(master, &buf[..n]).is_err() {
                        return;
                    }
                }
                _ => stdin_open = false,
            }
        }
    }
}

static mut FORWARD_TARGET: Option<&'static AtomicI32> = None;

extern "C" fn on_forward(sig: libc::c_int) {
    unsafe {
        let target = std::ptr::addr_of!(FORWARD_TARGET).read();
        if let Some(t) = target {
            let pid = t.load(Ordering::SeqCst);
            if pid > 0 {
                libc::kill(pid, sig);
            }
        }
    }
}

pub fn forward_signals(target: &'static AtomicI32) {
    unsafe {
        std::ptr::addr_of_mut!(FORWARD_TARGET).write(Some(target));
        for s in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP, libc::SIGQUIT, libc::SIGUSR1, libc::SIGUSR2] {
            libc::signal(s, on_forward as *const () as libc::sighandler_t);
        }
    }
}

pub static WINCH_TARGET: AtomicI32 = AtomicI32::new(0);

extern "C" fn on_winch_forward(_: libc::c_int) {
    let pid = WINCH_TARGET.load(Ordering::SeqCst);
    if pid > 0 {
        unsafe {
            libc::kill(pid, libc::SIGWINCH);
        }
    }
}

pub fn forward_winch(pid: i32) {
    WINCH_TARGET.store(pid, Ordering::SeqCst);
    unsafe {
        libc::signal(libc::SIGWINCH, on_winch_forward as *const () as libc::sighandler_t);
    }
}
