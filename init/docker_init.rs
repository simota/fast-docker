use std::ffi::{c_char, CString};

#[repr(C)]
struct SigSet([u64; 16]);

#[repr(C)]
struct SigInfo([u64; 16]);

extern "C" {
    fn sigfillset(set: *mut SigSet) -> i32;
    fn sigemptyset(set: *mut SigSet) -> i32;
    fn sigprocmask(how: i32, set: *const SigSet, old: *mut SigSet) -> i32;
    fn sigwaitinfo(set: *const SigSet, info: *mut SigInfo) -> i32;
    fn fork() -> i32;
    fn execvp(file: *const c_char, argv: *const *const c_char) -> i32;
    fn setpgid(pid: i32, pgid: i32) -> i32;
    fn tcsetpgrp(fd: i32, pgrp: i32) -> i32;
    fn getpid() -> i32;
    fn kill(pid: i32, sig: i32) -> i32;
    fn waitpid(pid: i32, status: *mut i32, options: i32) -> i32;
    fn _exit(code: i32) -> !;
}

const SIG_BLOCK: i32 = 0;
const SIG_SETMASK: i32 = 2;
const SIGCHLD: i32 = 17;
const WNOHANG: i32 = 1;

fn exit_code(status: i32) -> i32 {
    let sig = status & 0x7f;
    if sig == 0 {
        (status >> 8) & 0xff
    } else if sig != 0x7f {
        128 + sig
    } else {
        125
    }
}

fn main() {
    let all: Vec<String> = std::env::args().skip(1).collect();
    let args: Vec<String> = match all.iter().position(|a| a == "--") {
        Some(i) => all[i + 1..].to_vec(),
        None => all,
    };
    if args.is_empty() {
        eprintln!("docker-init: no command given");
        std::process::exit(1);
    }
    let c: Vec<CString> = args.iter().map(|a| CString::new(a.as_str()).unwrap_or_default()).collect();
    unsafe {
        let mut set = SigSet([0; 16]);
        sigfillset(&mut set);
        sigprocmask(SIG_BLOCK, &set, std::ptr::null_mut());
        let child = fork();
        if child == 0 {
            let mut empty = SigSet([0; 16]);
            sigemptyset(&mut empty);
            sigprocmask(SIG_SETMASK, &empty, std::ptr::null_mut());
            setpgid(0, 0);
            tcsetpgrp(0, getpid());
            let mut argv: Vec<*const c_char> = c.iter().map(|s| s.as_ptr()).collect();
            argv.push(std::ptr::null());
            execvp(argv[0], argv.as_ptr());
            eprintln!("docker-init: exec {}: {}", args[0], std::io::Error::last_os_error());
            _exit(127);
        }
        loop {
            let mut info = SigInfo([0; 16]);
            let sig = sigwaitinfo(&set, &mut info);
            if sig < 0 {
                continue;
            }
            if sig != SIGCHLD {
                kill(child, sig);
                continue;
            }
            loop {
                let mut st = 0;
                let p = waitpid(-1, &mut st, WNOHANG);
                if p <= 0 {
                    break;
                }
                if p == child {
                    std::process::exit(exit_code(st));
                }
            }
        }
    }
}
