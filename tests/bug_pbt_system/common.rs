//! Shared harness for system property tests: an isolated FAST_DOCKER_ROOT per case, a tiny
//! image built from host binaries (no registry access needed), the real fast-docker binary
//! (FAST_DOCKER_PBT_BIN, set by scripts/bug_pbt_system.sh) and an Engine API socket.
#![allow(dead_code)]

use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

pub const IMAGE: &str = "pbt:latest";

pub struct Out {
    pub code: i32,
    pub stdout: String,
    pub stderr: String,
}

impl Out {
    pub fn ok(&self) -> bool {
        self.code == 0
    }
}

impl std::fmt::Debug for Out {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "exit {}\nstdout: {}\nstderr: {}", self.code, self.stdout, self.stderr)
    }
}

pub fn bin() -> PathBuf {
    PathBuf::from(std::env::var("FAST_DOCKER_PBT_BIN").unwrap_or_else(|_| env!("CARGO_BIN_EXE_fast-docker").to_string()))
}

fn random_hex() -> String {
    let mut b = [0u8; 8];
    std::fs::File::open("/dev/urandom").unwrap().read_exact(&mut b).unwrap();
    b.iter().map(|x| format!("{:02x}", x)).collect()
}

/// A rootfs tar with bash, coreutils-style tools and their libraries, built once.
pub fn rootfs_tar() -> &'static Path {
    static TAR: OnceLock<PathBuf> = OnceLock::new();
    TAR.get_or_init(|| {
        let dir = std::env::temp_dir().join(format!("fast-docker-pbt-rootfs-{}", std::process::id()));
        let fs_dir = dir.join("fs");
        std::fs::create_dir_all(fs_dir.join("bin")).unwrap();
        for d in ["etc", "tmp", "proc", "sys", "dev", "root", "var", "data"] {
            std::fs::create_dir_all(fs_dir.join(d)).unwrap();
        }
        let tools = ["bash", "sh", "sleep", "cat", "echo", "ls", "true", "false", "env", "id", "hostname", "kill", "head", "wc", "touch", "mkdir", "rm", "ln", "stat", "dd", "printf", "grep", "stty"];
        let mut libs = std::collections::BTreeSet::new();
        for t in tools {
            let Some(src) = which(t) else { continue };
            let real = std::fs::canonicalize(&src).unwrap();
            std::fs::copy(&real, fs_dir.join("bin").join(t)).unwrap();
            let ldd = Command::new("ldd").arg(&real).output().unwrap();
            for w in String::from_utf8_lossy(&ldd.stdout).split_whitespace() {
                if w.starts_with('/') {
                    libs.insert(w.to_string());
                }
            }
        }
        for l in libs {
            let dst = fs_dir.join(l.trim_start_matches('/'));
            std::fs::create_dir_all(dst.parent().unwrap()).unwrap();
            std::fs::copy(&l, &dst).unwrap();
        }
        std::fs::write(fs_dir.join("etc/passwd"), "root:x:0:0:root:/root:/bin/sh\nnobody:x:65534:65534:nobody:/:/bin/false\n").unwrap();
        std::fs::write(fs_dir.join("etc/group"), "root:x:0:\nnogroup:x:65534:\n").unwrap();
        let tar = dir.join("rootfs.tar");
        let st = Command::new("tar").arg("-C").arg(&fs_dir).arg("-cf").arg(&tar).arg(".").status().unwrap();
        assert!(st.success());
        tar
    })
}

fn which(t: &str) -> Option<PathBuf> {
    for d in ["/usr/bin", "/bin", "/usr/sbin", "/sbin"] {
        let p = Path::new(d).join(t);
        if p.exists() {
            return Some(p);
        }
    }
    None
}

/// One isolated fast-docker store. Dropping it removes every container and network it made.
pub struct Sys {
    pub root: PathBuf,
    service: Option<std::process::Child>,
    pub sock: PathBuf,
}

impl Sys {
    pub fn new() -> Sys {
        let root = PathBuf::from(format!("/tmp/fast-docker-pbt-{}", random_hex()));
        std::fs::create_dir_all(&root).unwrap();
        let sock = root.join("api.sock");
        let s = Sys { root, service: None, sock };
        let o = s.fast_docker(&["import", rootfs_tar().to_str().unwrap(), IMAGE]);
        assert!(o.ok(), "import failed: {:?}", o);
        s
    }

    pub fn cmd(&self) -> Command {
        let mut c = Command::new(bin());
        c.env("FAST_DOCKER_ROOT", &self.root);
        c
    }

    pub fn fast_docker(&self, args: &[&str]) -> Out {
        self.fast_docker_in(args, None)
    }

    pub fn fast_docker_in(&self, args: &[&str], stdin: Option<&[u8]>) -> Out {
        let mut c = self.cmd();
        c.args(args).stdout(Stdio::piped()).stderr(Stdio::piped());
        c.stdin(if stdin.is_some() { Stdio::piped() } else { Stdio::null() });
        let mut child = c.spawn().unwrap();
        if let Some(input) = stdin {
            let mut w = child.stdin.take().unwrap();
            let data = input.to_vec();
            std::thread::spawn(move || {
                let _ = w.write_all(&data);
            });
        }
        let deadline = Instant::now() + Duration::from_secs(120);
        loop {
            if child.try_wait().unwrap().is_some() {
                break;
            }
            if Instant::now() > deadline {
                let _ = child.kill();
                panic!("fast-docker {:?} timed out", args);
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        let o = child.wait_with_output().unwrap();
        Out { code: o.status.code().unwrap_or(-1), stdout: String::from_utf8_lossy(&o.stdout).into(), stderr: String::from_utf8_lossy(&o.stderr).into() }
    }

    /// Starts the Engine API on a private socket (once).
    pub fn api_start(&mut self) {
        if self.service.is_some() {
            return;
        }
        let child = self
            .cmd()
            .args(["system", "service", "--socket", self.sock.to_str().unwrap()])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        self.service = Some(child);
        let deadline = Instant::now() + Duration::from_secs(20);
        while UnixStream::connect(&self.sock).is_err() {
            assert!(Instant::now() < deadline, "API socket did not come up");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// One HTTP/1.1 request; returns (status, headers, body). Handles chunked bodies.
    pub fn api(&mut self, method: &str, path: &str, body: Option<&str>) -> (u16, String, String) {
        self.api_start();
        self.api_on_running(method, path, body.unwrap_or(""))
    }

    /// [`Sys::api`] on a service the test started itself.
    pub fn api_on_running(&self, method: &str, path: &str, body: &str) -> (u16, String, String) {
        let mut s = UnixStream::connect(&self.sock).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(120))).unwrap();
        let ct = if body.is_empty() { String::new() } else { "Content-Type: application/json\r\n".into() };
        write!(s, "{} {} HTTP/1.1\r\nHost: docker\r\n{}Content-Length: {}\r\nConnection: close\r\n\r\n{}", method, path, ct, body.len(), body).unwrap();
        parse_http(&read_response(&mut s))
    }

    pub fn ids(&self) -> Vec<String> {
        self.fast_docker(&["ps", "-aq", "--no-trunc"]).stdout.lines().map(String::from).collect()
    }
}

/// Reads one response, stopping at the end of its framing (Content-Length, chunked
/// terminator, or EOF), so a server that keeps the connection open does not stall.
pub fn read_response(s: &mut UnixStream) -> Vec<u8> {
    let mut raw = Vec::new();
    let mut buf = [0u8; 65536];
    loop {
        if let Some(end) = find(&raw, b"\r\n\r\n") {
            let head = String::from_utf8_lossy(&raw[..end]).to_ascii_lowercase();
            let body = &raw[end + 4..];
            if let Some(len) = head.lines().find_map(|l| l.strip_prefix("content-length:")).and_then(|v| v.trim().parse::<usize>().ok()) {
                if body.len() >= len {
                    return raw;
                }
            } else if head.contains("transfer-encoding: chunked") {
                if body.ends_with(b"0\r\n\r\n") {
                    return raw;
                }
            } else if head.starts_with("http/1.1 204") || head.starts_with("http/1.1 304") {
                return raw;
            }
        }
        match s.read(&mut buf) {
            Ok(0) | Err(_) => return raw,
            Ok(n) => raw.extend_from_slice(&buf[..n]),
        }
    }
}

fn find(h: &[u8], n: &[u8]) -> Option<usize> {
    h.windows(n.len()).position(|w| w == n)
}

pub fn parse_http(raw: &[u8]) -> (u16, String, String) {
    let text = String::from_utf8_lossy(raw).to_string();
    let (head, rest) = text.split_once("\r\n\r\n").unwrap_or((&text, ""));
    let status = head.split_whitespace().nth(1).and_then(|s| s.parse().ok()).unwrap_or(0);
    let body = if head.to_ascii_lowercase().contains("transfer-encoding: chunked") {
        let mut out = String::new();
        let mut r = rest;
        while let Some((len, after)) = r.split_once("\r\n") {
            let n = usize::from_str_radix(len.trim(), 16).unwrap_or(0);
            if n == 0 || after.len() < n {
                break;
            }
            out.push_str(&after[..n]);
            r = after[n..].trim_start_matches("\r\n");
        }
        out
    } else {
        rest.to_string()
    };
    (status, head.to_string(), body)
}

impl Drop for Sys {
    fn drop(&mut self) {
        if let Some(mut c) = self.service.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
        let ids = self.ids();
        if !ids.is_empty() {
            let mut a = vec!["rm", "-f", "-v"];
            a.extend(ids.iter().map(|s| s.as_str()));
            let _ = self.fast_docker(&a);
        }
        for n in self.fast_docker(&["network", "ls", "-q", "--filter", "type=custom"]).stdout.lines() {
            let _ = self.fast_docker(&["network", "rm", n]);
        }
        // Unmount anything left below the root before deleting it.
        if let Ok(m) = std::fs::read_to_string("/proc/self/mountinfo") {
            let root = self.root.to_string_lossy().to_string();
            let mut points: Vec<String> = m.lines().filter_map(|l| l.split(' ').nth(4)).filter(|p| p.starts_with(&root)).map(String::from).collect();
            points.sort_by_key(|p| std::cmp::Reverse(p.len()));
            for p in points {
                let _ = Command::new("umount").arg("-l").arg(&p).status();
            }
        }
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

/// Proptest config for system cases: few, slow cases, fixed by PROPTEST_RNG_SEED when set.
pub fn config(cases: u32) -> proptest::test_runner::Config {
    proptest::test_runner::Config { cases, failure_persistence: None, ..proptest::test_runner::Config::default() }
}
