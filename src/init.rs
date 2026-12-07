use crate::util::cstr;

pub fn main() -> i32 {
    let args: Vec<String> = std::env::args().skip(1).skip_while(|a| a != "--").skip(1).collect();
    let args = if args.is_empty() { std::env::args().skip(1).collect::<Vec<_>>() } else { args };
    if args.is_empty() {
        eprintln!("docker-init: no command given");
        return 1;
    }
    unsafe {
        let mut set: libc::sigset_t = std::mem::zeroed();
        libc::sigfillset(&mut set);
        libc::sigprocmask(libc::SIG_BLOCK, &set, std::ptr::null_mut());
        let child = libc::fork();
        if child == 0 {
            let mut empty: libc::sigset_t = std::mem::zeroed();
            libc::sigemptyset(&mut empty);
            libc::sigprocmask(libc::SIG_SETMASK, &empty, std::ptr::null_mut());
            libc::setpgid(0, 0);
            libc::tcsetpgrp(0, libc::getpid());
            let c: Vec<_> = args.iter().map(|a| cstr(a)).collect();
            let mut argv: Vec<*const libc::c_char> = c.iter().map(|s| s.as_ptr()).collect();
            argv.push(std::ptr::null());
            libc::execvp(argv[0], argv.as_ptr());
            eprintln!("docker-init: exec {}: {}", args[0], std::io::Error::last_os_error());
            libc::_exit(127);
        }
        loop {
            let mut info: libc::siginfo_t = std::mem::zeroed();
            let sig = libc::sigwaitinfo(&set, &mut info);
            if sig < 0 {
                continue;
            }
            if sig != libc::SIGCHLD {
                libc::kill(child, sig);
                continue;
            }
            loop {
                let mut st = 0;
                let p = libc::waitpid(-1, &mut st, libc::WNOHANG);
                if p <= 0 {
                    break;
                }
                if p == child {
                    return crate::runtime::wait_status_code(st);
                }
            }
        }
    }
}
