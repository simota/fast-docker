//! System properties for Engine API, exec, top, archive and CLI error bugs whose
//! contract is only observable end to end (tests/bug_pbt/bugs): A-02, A-05,
//! A-15, A-16, A-17, A-18, A-19, A-21, A-22, A-42, A-43, B-13, D-27.
//! Raw HTTP/1.1 over the API socket; expected values come from HTTP framing
//! rules, /proc, the container's own command, or Docker 29 texts written here.

use crate::common::{self, Sys};
use proptest::prelude::*;
use proptest::test_runner::{TestCaseError, TestRunner};
use serde_json::{json, Value};
use std::cell::RefCell;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::UnixStream;
use std::time::Duration;

fn check<S: Strategy>(cases: u32, strategy: S, f: impl Fn(S::Value) -> Result<(), TestCaseError>)
where
    S::Value: std::fmt::Debug,
{
    if let Err(e) = TestRunner::new(common::config(cases)).run(&strategy, f) {
        panic!("{}", e);
    }
}

#[derive(Debug)]
struct Resp {
    status: u16,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl Resp {
    fn header(&self, k: &str) -> Option<&str> {
        self.headers.iter().find(|(h, _)| h.eq_ignore_ascii_case(k)).map(|(_, v)| v.as_str())
    }
    fn closes(&self) -> bool {
        self.header("connection").is_some_and(|v| v.eq_ignore_ascii_case("close"))
    }
    fn json(&self) -> Value {
        serde_json::from_slice(&self.body).unwrap_or(Value::Null)
    }
    fn message(&self) -> String {
        self.json()["message"].as_str().unwrap_or_default().to_string()
    }
}

fn bad(msg: String) -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::InvalidData, msg)
}

/// One response, framed only by the rules a client applies (RFC 9112 §6.3).
/// `upgraded`: after a 101 or a raw-stream 200 without length, the rest of the
/// connection is the body.
fn read_resp(r: &mut BufReader<UnixStream>, head: bool) -> std::io::Result<Option<Resp>> {
    let mut line = String::new();
    if r.read_line(&mut line)? == 0 {
        return Ok(None);
    }
    let status = line.strip_prefix("HTTP/1.1 ").and_then(|s| s.get(..3)).and_then(|s| s.parse::<u16>().ok()).ok_or_else(|| bad(format!("bad status line {:?}", line)))?;
    let mut headers = Vec::new();
    loop {
        let mut h = String::new();
        if r.read_line(&mut h)? == 0 {
            return Err(bad("eof in headers".into()));
        }
        let h = h.trim_end_matches(['\r', '\n']);
        if h.is_empty() {
            break;
        }
        let (k, v) = h.split_once(':').ok_or_else(|| bad(format!("bad header {:?}", h)))?;
        headers.push((k.trim().to_string(), v.trim().to_string()));
    }
    let mut resp = Resp { status, headers, body: Vec::new() };
    if status == 101 {
        r.read_to_end(&mut resp.body)?;
        return Ok(Some(resp));
    }
    if head || status < 200 || status == 204 || status == 304 {
        return Ok(Some(resp));
    }
    if let Some(len) = resp.header("content-length") {
        let len: usize = len.parse().map_err(|_| bad("bad content-length".into()))?;
        resp.body = vec![0; len];
        r.read_exact(&mut resp.body)?;
    } else if resp.header("transfer-encoding").is_some_and(|t| t.contains("chunked")) {
        loop {
            let mut size = String::new();
            r.read_line(&mut size)?;
            let n = usize::from_str_radix(size.trim(), 16).map_err(|_| bad(format!("bad chunk size {:?}", size)))?;
            if n == 0 {
                let mut end = String::new();
                r.read_line(&mut end)?;
                break;
            }
            let mut chunk = vec![0; n + 2];
            r.read_exact(&mut chunk)?;
            resp.body.extend_from_slice(&chunk[..n]);
        }
    } else {
        r.read_to_end(&mut resp.body)?;
    }
    Ok(Some(resp))
}

struct Conn {
    r: BufReader<UnixStream>,
    w: UnixStream,
}

impl Conn {
    fn open(s: &mut Sys) -> Conn {
        s.api_start();
        let c = UnixStream::connect(&s.sock).unwrap();
        c.set_read_timeout(Some(Duration::from_secs(120))).unwrap();
        Conn { r: BufReader::new(c.try_clone().unwrap()), w: c }
    }
    fn send(&mut self, method: &str, target: &str, body: &[u8], extra: &str) -> std::io::Result<()> {
        let head = format!("{} {} HTTP/1.1\r\nHost: docker\r\n{}Content-Length: {}\r\n\r\n", method, target, extra, body.len());
        self.w.write_all(head.as_bytes())?;
        self.w.write_all(body)
    }
    fn call(&mut self, method: &str, target: &str, body: &[u8], extra: &str) -> Resp {
        self.send(method, target, body, extra).unwrap();
        read_resp(&mut self.r, method == "HEAD").unwrap().expect("server closed instead of answering")
    }
}

/// One request on a fresh connection.
fn call(s: &mut Sys, method: &str, target: &str, body: &[u8]) -> Resp {
    let extra = if body.is_empty() { "" } else { "Content-Type: application/json\r\n" };
    Conn::open(s).call(method, target, body, extra)
}

fn run_detached(s: &Sys, name: &str, extra: &[&str], cmd: &[&str]) -> String {
    let mut a = vec!["run", "-d", "--network", "none", "--name", name];
    a.extend_from_slice(extra);
    a.push(common::IMAGE);
    a.extend_from_slice(cmd);
    let o = s.fast_docker(&a);
    assert!(o.ok(), "{:?}", o);
    o.stdout.trim().to_string()
}

fn cname() -> impl Strategy<Value = String> {
    "[a-z][a-z0-9_.-]{2,9}"
}

static SEQ: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// A name unique within the test run (generated names may repeat across cases).
fn uniq(base: &str) -> String {
    format!("{}{}", base, SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed))
}

// ---------------------------------------------------------------- A-02

/// A-02: `docker version` shows the minimum API version the daemon enforces.
/// Fails at HEAD: cmd_version prints "(minimum version 1.24)" while GET
/// /version reports and the server enforces MinAPIVersion 1.40.
#[test]
#[ignore = "fails at HEAD: `fast-docker version` prints minimum version 1.24, the API enforces 1.40"]
fn a02_example_cli_version_minimum_matches_api() {
    let mut s = Sys::new();
    let min = call(&mut s, "GET", "/version", b"").json()["MinAPIVersion"].as_str().unwrap().to_string();
    let text = s.fast_docker(&["version"]).stdout;
    assert!(text.contains(&format!("(minimum version {})", min)), "{}", text);
}

// ---------------------------------------------------------------- A-05

#[derive(Debug, Clone)]
enum Op {
    Ping,
    StatsOnce,
    StatsStream,
    ArchiveGet(&'static str),
    ArchiveHead(&'static str),
    ImageSave,
    Events,
    Top,
    Inspect,
}

/// A-05: on one keep-alive connection, every response the server ends by
/// closing says `Connection: close`; any other response leaves the
/// connection usable for the next request (stats with stream=false, archive
/// GET/HEAD, image save, events, top, inspect).
#[test]
#[ignore = "system: needs root and cgroup2 (scripts/bug_pbt_system.sh)"]
fn a05_prop_connections_close_only_when_announced() {
    let s = RefCell::new(Sys::new());
    let id = run_detached(&s.borrow(), "a05", &[], &["sleep", "1000"]);
    let path = prop::sample::select(vec!["/etc/passwd", "/bin", "/etc", "/bin/sh"]);
    let op = prop_oneof![
        Just(Op::Ping),
        Just(Op::StatsOnce),
        Just(Op::StatsStream),
        path.clone().prop_map(Op::ArchiveGet),
        path.prop_map(Op::ArchiveHead),
        Just(Op::ImageSave),
        Just(Op::Events),
        Just(Op::Top),
        Just(Op::Inspect),
    ];
    check(12, prop::collection::vec(op, 1..7), |ops| {
        let mut s = s.borrow_mut();
        let mut c = Conn::open(&mut s);
        for (i, op) in ops.iter().chain(std::iter::once(&Op::Ping)).enumerate() {
            let (m, t) = match op {
                Op::Ping => ("GET", "/_ping".to_string()),
                Op::StatsOnce => ("GET", format!("/containers/{}/stats?stream=false", id)),
                Op::StatsStream => ("GET", format!("/containers/{}/stats?stream=true&one-shot=1", id)),
                Op::ArchiveGet(p) => ("GET", format!("/containers/{}/archive?path={}", id, p)),
                Op::ArchiveHead(p) => ("HEAD", format!("/containers/{}/archive?path={}", id, p)),
                Op::ImageSave => ("GET", format!("/images/get?names={}", common::IMAGE)),
                Op::Events => ("GET", "/events?since=1&until=2".to_string()),
                Op::Top => ("GET", format!("/containers/{}/top", id)),
                Op::Inspect => ("GET", format!("/containers/{}/json", id)),
            };
            if matches!(op, Op::StatsStream) {
                // A streamed body only ends when the server closes: it must say so.
                c.send(m, &t, b"", "").map_err(|e| TestCaseError::fail(format!("{} {}: {}", m, t, e)))?;
                let mut line = String::new();
                c.r.read_line(&mut line).map_err(|e| TestCaseError::fail(e.to_string()))?;
                let mut head = String::new();
                loop {
                    let mut h = String::new();
                    if c.r.read_line(&mut h).unwrap_or(0) == 0 || h == "\r\n" {
                        break;
                    }
                    head.push_str(&h);
                }
                prop_assert!(head.to_ascii_lowercase().contains("connection: close"), "streamed stats without Connection: close: {}", head);
                c = Conn::open(&mut s);
                continue;
            }
            c.send(m, &t, b"", "").map_err(|e| TestCaseError::fail(format!("request {} {} {} on a connection not marked close: {}", i, m, t, e)))?;
            let r = read_resp(&mut c.r, m == "HEAD").map_err(|e| TestCaseError::fail(format!("{} {}: {}", m, t, e)))?;
            let r = r.ok_or_else(|| TestCaseError::fail(format!("request {} {} {}: closed although the previous response did not say Connection: close (ops {:?})", i, m, t, ops)))?;
            prop_assert_eq!(r.status, 200, "{} {} {:?}", m, t, String::from_utf8_lossy(&r.body));
            if r.closes() {
                let mut probe = [0u8; 1];
                prop_assert_eq!(c.r.read(&mut probe).unwrap_or(0), 0, "{} {} said close but kept the connection open", m, t);
                c = Conn::open(&mut s);
            }
        }
        Ok(())
    });
}

// ---------------------------------------------------------------- A-15

/// A-15: GET /containers/{id}/top answers only for a running container; for a
/// created or stopped one it is 409 "... is not running", over any sequence
/// of start/stop/kill/restart.
#[test]
#[ignore = "system: needs root and cgroup2 (scripts/bug_pbt_system.sh)"]
fn a15_prop_top_answers_only_running_containers() {
    let s = RefCell::new(Sys::new());
    let op = prop::sample::select(vec!["start", "stop", "kill", "restart", "top"]);
    check(6, prop::collection::vec(op, 1..6), |ops| {
        let mut s = s.borrow_mut();
        let name = uniq("a15-");
        let o = s.fast_docker(&["create", "--network", "none", "--name", &name, common::IMAGE, "sleep", "1000"]);
        prop_assert!(o.ok(), "{:?}", o);
        let mut running = false;
        for op in ops.iter().chain(std::iter::once(&"top")) {
            match *op {
                "start" => {
                    prop_assert!(s.fast_docker(&["start", &name]).ok());
                    running = true;
                }
                "stop" => {
                    prop_assert!(s.fast_docker(&["stop", "-t", "0", &name]).ok());
                    running = false;
                }
                "kill" if running => {
                    prop_assert!(s.fast_docker(&["kill", &name]).ok());
                    running = false;
                }
                "restart" => {
                    prop_assert!(s.fast_docker(&["restart", "-t", "0", &name]).ok());
                    running = true;
                }
                _ => {}
            }
            let r = call(&mut s, "GET", &format!("/containers/{}/top", name), b"");
            if running {
                prop_assert_eq!(r.status, 200, "{:?} {}", ops, String::from_utf8_lossy(&r.body));
                prop_assert!(!r.json()["Processes"].as_array().map(|p| p.is_empty()).unwrap_or(true), "{}", String::from_utf8_lossy(&r.body));
            } else {
                prop_assert_eq!(r.status, 409, "{:?} {}", ops, String::from_utf8_lossy(&r.body));
                prop_assert!(r.message().contains("is not running"), "{}", r.message());
            }
        }
        let _ = s.fast_docker(&["rm", "-f", &name]);
        Ok(())
    });
}

/// A-15: top of a created (never started) container.
#[test]
#[ignore = "system: needs root and cgroup2 (scripts/bug_pbt_system.sh)"]
fn a15_example_top_of_created_container() {
    let mut s = Sys::new();
    assert!(s.fast_docker(&["create", "--network", "none", "--name", "c", common::IMAGE, "true"]).ok());
    assert_eq!(call(&mut s, "GET", "/containers/c/top", b"").status, 409);
}

// ---------------------------------------------------------------- A-16

fn container_pids(s: &mut Sys, name: &str) -> Vec<String> {
    let v = call(s, "GET", &format!("/containers/{}/top", name), b"").json();
    let col = v["Titles"].as_array().unwrap().iter().position(|t| t == "PID").unwrap();
    v["Processes"].as_array().unwrap().iter().map(|p| p[col].as_str().unwrap().to_string()).collect()
}

fn cmdline(pid: &str) -> String {
    let b = std::fs::read(format!("/proc/{}/cmdline", pid)).unwrap_or_default();
    String::from_utf8_lossy(&b).trim_end_matches('\0').replace('\0', " ")
}

/// A-16: `top` honours ps_args: the titles are exactly the columns requested
/// (custom headers via `-o key=HEADER`), each row has one field per title with
/// the last one keeping its spaces, and the rows are the container's
/// processes; without a PID column the request fails.
#[test]
#[ignore = "system: needs root and cgroup2 (scripts/bug_pbt_system.sh)"]
fn a16_prop_top_honours_ps_args() {
    let s = RefCell::new(Sys::new());
    run_detached(&s.borrow(), "a16", &[], &["sh", "-c", "sleep 1000 & sleep 999"]);
    let pids = container_pids(&mut s.borrow_mut(), "a16");
    assert!(pids.len() >= 2, "{:?}", pids);
    let extra = prop::sample::subsequence(vec!["ppid", "comm", "user", "stat", "nlwp"], 0..=5).prop_shuffle();
    check(16, (extra, "[A-Z]{2,6}", any::<bool>(), any::<bool>(), 0usize..6), |(extra, tag, with_pid, with_args, at)| {
        let mut s = s.borrow_mut();
        let mut cols: Vec<(String, String)> = extra.iter().enumerate().map(|(i, k)| (k.to_string(), format!("{}{}", tag, i))).collect();
        if with_pid {
            cols.insert(at.min(cols.len()), ("pid".into(), "PID".into()));
        }
        if with_args {
            cols.push(("args".into(), format!("{}ARGS", tag)));
        }
        if cols.is_empty() {
            return Ok(());
        }
        let ps_args: Vec<String> = cols.iter().map(|(k, h)| format!("-o {}={}", k, h)).collect();
        let q = ps_args.join(" ").replace(' ', "%20").replace('=', "%3D");
        let r = call(&mut s, "GET", &format!("/containers/a16/top?ps_args={}", q), b"");
        if !with_pid {
            prop_assert!(r.status >= 400, "{}", String::from_utf8_lossy(&r.body));
            prop_assert!(r.message().contains("Couldn't find PID field in ps output"), "{}", r.message());
            return Ok(());
        }
        prop_assert_eq!(r.status, 200, "{}", String::from_utf8_lossy(&r.body));
        let v = r.json();
        let titles: Vec<String> = cols.iter().map(|(_, h)| h.clone()).collect();
        prop_assert_eq!(&v["Titles"], &json!(titles));
        let pid_col = titles.iter().position(|t| t == "PID").unwrap();
        let rows = v["Processes"].as_array().unwrap();
        let mut seen: Vec<String> = Vec::new();
        for row in rows {
            let row = row.as_array().unwrap();
            prop_assert_eq!(row.len(), titles.len());
            let pid = row[pid_col].as_str().unwrap().to_string();
            prop_assert!(pids.contains(&pid), "pid {} not in the container {:?}", pid, pids);
            if with_args {
                let want = cmdline(&pid);
                prop_assert_eq!(row.last().unwrap().as_str().unwrap(), want.as_str());
            }
            seen.push(pid);
        }
        seen.sort();
        let mut want = pids.clone();
        want.sort();
        prop_assert_eq!(seen, want);
        Ok(())
    });
}

// ---------------------------------------------------------------- A-17

fn small_tar(name: &str) -> Vec<u8> {
    let mut b = tar::Builder::new(Vec::new());
    let mut h = tar::Header::new_gnu();
    h.set_size(4);
    h.set_mode(0o644);
    h.set_mtime(1);
    h.set_uid(0);
    h.set_gid(0);
    h.set_cksum();
    b.append_data(&mut h, name, &b"a17\n"[..]).unwrap();
    b.into_inner().unwrap()
}

/// A-17 body: PUT /containers/{id}/archive extracts into an existing
/// directory (200, the file appears), refuses a file destination (not 200/404,
/// "not a directory"), and answers a missing destination 404 "Could not find
/// the file <path> in container <name>". `states`: which container states to
/// generate (false: created, never started; true: running).
fn a17_put_archive_destination_kinds(states: Vec<bool>, cases: u32) {
    let s = RefCell::new(Sys::new());
    {
        let s = s.borrow();
        assert!(s.fast_docker(&["create", "--network", "none", "--name", "a17-created", common::IMAGE, "sleep", "1000"]).ok());
        run_detached(&s, "a17-running", &[], &["sleep", "1000"]);
    }
    let dest = prop_oneof![
        prop::sample::select(vec!["/data", "/tmp", "/etc", "/", "/data/"]).prop_map(|p| (p.to_string(), 0)),
        prop::sample::select(vec!["/etc/passwd", "/bin/sh"]).prop_map(|p| (p.to_string(), 1)),
        "[a-z]{3,8}".prop_map(|n| (format!("/nope-{}", n), 2)),
        "[a-z]{3,8}".prop_map(|n| (format!("/data/{}/x", n), 2)),
    ];
    check(cases, (dest, prop::sample::select(states), "[a-z]{3,8}"), |((path, kind), running, file)| {
        let mut s = s.borrow_mut();
        let name = if running { "a17-running" } else { "a17-created" };
        let file = format!("f-{}", file);
        let r = call(&mut s, "PUT", &format!("/containers/{}/archive?path={}", name, path), &small_tar(&file));
        match kind {
            0 => {
                prop_assert_eq!(r.status, 200, "{} {}", path, r.message());
                let back = call(&mut s, "HEAD", &format!("/containers/{}/archive?path={}/{}", name, path.trim_end_matches('/'), file), b"");
                prop_assert_eq!(back.status, 200);
            }
            1 => {
                prop_assert!(r.status != 200 && r.status != 404, "{} -> {}", path, r.status);
                prop_assert!(r.message().contains("not a directory"), "{}", r.message());
            }
            _ => {
                prop_assert_eq!(r.status, 404, "{} {}", path, r.message());
                prop_assert_eq!(r.message(), format!("Could not find the file {} in container {}", path, name));
            }
        }
        Ok(())
    });
}

/// A-17: the destination contract for a stopped (created) container, the
/// path the fix changed.
#[test]
#[ignore = "system: needs root and cgroup2 (scripts/bug_pbt_system.sh)"]
fn a17_prop_put_archive_destination_kinds() {
    a17_put_archive_destination_kinds(vec![false], 16);
}

/// A-17 for running containers too. Fails at HEAD: extracting into a running
/// container's existing directory that does not also exist on the host fails
/// with 404 "unpack f-aaa: No such file or directory (os error 2) while
/// canonicalizing /proc/<pid>/root/data" (minimal case: path=/data, running):
/// the tar crate canonicalizes /proc/<pid>/root/<dir>, which resolves against
/// the host's root rather than the container's.
#[test]
#[ignore = "fails at HEAD: PUT archive into a running container's directory that does not exist on the host"]
fn a17_prop_running_put_archive_destination_kinds() {
    // The failing region (running, /data) is ~5% of the space: 128 cases
    // make detection ~99.9% per run rather than ~56% with 16.
    a17_put_archive_destination_kinds(vec![false, true], 128);
}

// ---------------------------------------------------------------- A-18

fn path_stat(r: &Resp) -> Value {
    use base64::Engine;
    let raw = r.header("x-docker-container-path-stat").unwrap_or_default();
    let bytes = base64::engine::general_purpose::STANDARD.decode(raw).unwrap_or_default();
    serde_json::from_slice(&bytes).unwrap_or(Value::Null)
}

/// A-18: GET/HEAD archive of a path whose last component is a symlink
/// describes and archives the link itself (stat name, linkTarget, symlink
/// mode bit; a single symlink tar entry), whether its target exists, is
/// relative, absolute or escapes the root; a symlink in a parent component is
/// followed; a missing path is 404 naming the container.
#[test]
#[ignore = "system: needs root and cgroup2 (scripts/bug_pbt_system.sh)"]
fn a18_prop_archive_describes_the_symlink_not_its_target() {
    let s = RefCell::new(Sys::new());
    let target = prop::sample::select(vec!["/bin/sh", "/etc", "sh", "../bin/sh", "../etc", "/nope-target", "../../../../etc/passwd", "../../../../nope"]);
    check(8, (prop::collection::vec(target, 1..4), any::<bool>()), |(targets, head)| {
        let mut s = s.borrow_mut();
        let name = uniq("a18-");
        let mut script = String::from("ln -s /etc /data/dirlink");
        for (i, t) in targets.iter().enumerate() {
            script.push_str(&format!(" && ln -s {} /data/l{}", t, i));
        }
        let o = s.fast_docker(&["run", "--network", "none", "--name", &name, common::IMAGE, "sh", "-c", &script]);
        prop_assert!(o.ok(), "{:?}", o);
        let m = if head { "HEAD" } else { "GET" };
        for (i, t) in targets.iter().enumerate() {
            let p = format!("/data/l{}", i);
            let r = call(&mut s, m, &format!("/containers/{}/archive?path={}", name, p), b"");
            prop_assert_eq!(r.status, 200, "{} {} -> {}", m, p, r.message());
            let st = path_stat(&r);
            prop_assert_eq!(&st["name"], &json!(format!("l{}", i)));
            prop_assert_eq!(&st["linkTarget"], &json!(t), "{}", st);
            prop_assert!(st["mode"].as_u64().unwrap_or(0) & 0x0800_0000 != 0, "no symlink bit: {}", st);
            if !head {
                let mut a = tar::Archive::new(&r.body[..]);
                let entries: Vec<(tar::EntryType, String, String)> = a
                    .entries()
                    .unwrap()
                    .map(|e| {
                        let e = e.unwrap();
                        (e.header().entry_type(), e.path().unwrap().to_string_lossy().to_string(), e.link_name().unwrap().map(|l| l.to_string_lossy().to_string()).unwrap_or_default())
                    })
                    .collect();
                prop_assert_eq!(entries, vec![(tar::EntryType::Symlink, format!("l{}", i), t.to_string())]);
            }
        }
        let r = call(&mut s, m, &format!("/containers/{}/archive?path=/data/dirlink/passwd", name), b"");
        prop_assert_eq!(r.status, 200);
        let st = path_stat(&r);
        prop_assert_eq!((&st["name"], &st["linkTarget"]), (&json!("passwd"), &json!("")));
        let r = call(&mut s, "GET", &format!("/containers/{}/archive?path=/data/missing", name), b"");
        prop_assert_eq!(r.status, 404);
        prop_assert_eq!(r.message(), format!("Could not find the file /data/missing in container {}", name));
        Ok(())
    });
}

// ---------------------------------------------------------------- A-19

/// A-19: while a container is paused, exec is refused at creation (API: 409)
/// and by the CLI, both with "Container <name> is paused, unpause the
/// container before exec"; unpaused, both work.
#[test]
#[ignore = "system: needs root and cgroup2 (scripts/bug_pbt_system.sh)"]
fn a19_prop_exec_refused_while_paused() {
    let s = RefCell::new(Sys::new());
    let op = prop::sample::select(vec!["pause", "unpause", "api", "cli"]);
    check(6, (cname(), prop::collection::vec(op, 1..7)), |(base, ops)| {
        let mut s = s.borrow_mut();
        let name = uniq(&base);
        run_detached(&s, &name, &[], &["sleep", "1000"]);
        let mut paused = false;
        let want = format!("Container {} is paused, unpause the container before exec", name);
        for op in ops.iter().chain(["api", "cli"].iter()) {
            match *op {
                "pause" if !paused => {
                    prop_assert!(s.fast_docker(&["pause", &name]).ok());
                    paused = true;
                }
                "unpause" if paused => {
                    prop_assert!(s.fast_docker(&["unpause", &name]).ok());
                    paused = false;
                }
                "api" => {
                    let r = call(&mut s, "POST", &format!("/containers/{}/exec", name), json!({"Cmd": ["true"]}).to_string().as_bytes());
                    if paused {
                        prop_assert_eq!((r.status, r.message()), (409, want.clone()));
                    } else {
                        prop_assert_eq!(r.status, 201, "{}", r.message());
                    }
                }
                "cli" => {
                    let o = s.fast_docker(&["exec", &name, "true"]);
                    if paused {
                        prop_assert!(!o.ok() && o.stderr.contains(&want), "{:?}", o);
                    } else {
                        prop_assert!(o.ok(), "{:?}", o);
                    }
                }
                _ => {}
            }
        }
        if paused {
            let _ = s.fast_docker(&["unpause", &name]);
        }
        let _ = s.fast_docker(&["rm", "-f", &name]);
        Ok(())
    });
}

// ---------------------------------------------------------------- A-21 / A-22

/// A command that cannot be started, its exit code and runc's error text.
fn failing_cmd() -> impl Strategy<Value = (String, i64, String)> {
    prop_oneof![
        "[a-z]{3,8}".prop_map(|c| {
            let c = format!("nosuch{}", c);
            (c.clone(), 127, format!("exec: \"{}\": executable file not found in $PATH", c))
        }),
        "[a-z]{3,8}".prop_map(|c| {
            let p = format!("/nope/{}", c);
            (p.clone(), 127, format!("exec: \"{}\": stat {}: no such file or directory", p, p))
        }),
        prop::sample::select(vec!["/etc/passwd", "/bin", "/data"]).prop_map(|p| (p.to_string(), 126, format!("exec: \"{}\": permission denied", p))),
    ]
}

const OCI: &str = "OCI runtime exec failed: exec failed: unable to start container process: ";

/// Starts exec `id` as the docker CLI does (upgrade) and returns the response.
fn exec_start(s: &mut Sys, id: &str, tty: bool) -> Resp {
    let mut c = Conn::open(s);
    let body = json!({"Detach": false, "Tty": tty}).to_string();
    c.call("POST", &format!("/exec/{}/start", id), body.as_bytes(), "Content-Type: application/json\r\nConnection: Upgrade\r\nUpgrade: tcp\r\n")
}

/// Payload of a multiplexed stream (8-byte frame headers), or the raw bytes.
fn demux(b: &[u8], tty: bool) -> String {
    if tty {
        return String::from_utf8_lossy(b).to_string();
    }
    let mut out = Vec::new();
    let mut i = 0;
    while i + 8 <= b.len() {
        let n = u32::from_be_bytes([b[i + 4], b[i + 5], b[i + 6], b[i + 7]]) as usize;
        out.extend_from_slice(&b[i + 8..(i + 8 + n).min(b.len())]);
        i += 8 + n;
    }
    String::from_utf8_lossy(&out).to_string()
}

/// A-21: an attached exec whose process cannot be started is still upgraded
/// (101), its error is written into the stream, and exec inspect reports
/// Running=false with the exit code (127 not found, 126 not executable).
#[test]
#[ignore = "system: needs root and cgroup2 (scripts/bug_pbt_system.sh)"]
fn a21_prop_failed_exec_start_streams_error_and_records_exit_code() {
    let s = RefCell::new(Sys::new());
    run_detached(&s.borrow(), "a21", &[], &["sleep", "1000"]);
    check(10, (failing_cmd(), any::<bool>()), |((cmd, code, _), tty)| {
        let mut s = s.borrow_mut();
        let r = call(&mut s, "POST", "/containers/a21/exec", json!({"Cmd": [cmd], "Tty": tty, "AttachStdout": true, "AttachStderr": true}).to_string().as_bytes());
        prop_assert_eq!(r.status, 201, "{}", r.message());
        let id = r.json()["Id"].as_str().unwrap().to_string();
        let started = exec_start(&mut s, &id, tty);
        prop_assert_eq!(started.status, 101, "{}", String::from_utf8_lossy(&started.body));
        let out = demux(&started.body, tty);
        prop_assert!(out.starts_with(OCI), "{:?}", out);
        let v = call(&mut s, "GET", &format!("/exec/{}/json", id), b"").json();
        prop_assert_eq!((&v["Running"], &v["ExitCode"]), (&json!(false), &json!(code)), "{}", v);
        Ok(())
    });
}

/// A-22: the exec failure text is runc's, with no ": unknown" suffix, both in
/// the API stream and from `fast-docker exec` (which exits with the same code).
#[test]
#[ignore = "system: needs root and cgroup2 (scripts/bug_pbt_system.sh)"]
fn a22_prop_exec_failure_text_ends_with_the_cause() {
    let s = RefCell::new(Sys::new());
    run_detached(&s.borrow(), "a22", &[], &["sleep", "1000"]);
    check(10, (failing_cmd(), any::<bool>()), |((cmd, code, cause), tty)| {
        let mut s = s.borrow_mut();
        let want = format!("{}{}", OCI, cause);
        let o = s.fast_docker(&["exec", "a22", &cmd]);
        prop_assert_eq!(o.code as i64, code);
        prop_assert_eq!(o.stderr.trim_end(), want.as_str());
        let r = call(&mut s, "POST", "/containers/a22/exec", json!({"Cmd": [cmd], "Tty": tty, "AttachStdout": true, "AttachStderr": true}).to_string().as_bytes());
        let id = r.json()["Id"].as_str().unwrap_or_default().to_string();
        let started = exec_start(&mut s, &id, tty);
        let got = demux(&started.body, tty);
        prop_assert_eq!(got.trim_end(), want.as_str());
        Ok(())
    });
}

// ---------------------------------------------------------------- A-42

/// The endpoint ID in a port-binding failure, after checking the full text.
fn bind_failure_endpoint(msg: &str, name: &str, addr: &str) -> Option<String> {
    let head = format!("failed to set up container networking: driver failed programming external connectivity on endpoint {} (", name);
    let tail = format!("): Bind for {} failed: port is already allocated", addr);
    let eid = msg.strip_prefix(&head)?.strip_suffix(&tail)?;
    (eid.len() == 64 && eid.bytes().all(|b| b.is_ascii_hexdigit())).then(|| eid.to_string())
}

/// A-42: starting a container whose published port is taken fails with
/// Docker 29's text: "failed to set up container networking: driver failed
/// programming external connectivity on endpoint <name> (<endpoint id>):
/// Bind for <addr> failed: port is already allocated".
#[test]
#[ignore = "system: needs root and cgroup2 (scripts/bug_pbt_system.sh)"]
fn a42_prop_port_bind_failure_message() {
    let s = RefCell::new(Sys::new());
    check(6, (cname(), any::<bool>(), any::<bool>()), |(base, loopback, udp)| {
        let mut s = s.borrow_mut();
        let name = uniq(&base);
        let ip = if loopback { "127.0.0.1" } else { "0.0.0.0" };
        let (port, _hold_tcp, _hold_udp) = if udp {
            let u = std::net::UdpSocket::bind(format!("{}:0", ip)).unwrap();
            (u.local_addr().unwrap().port(), None, Some(u))
        } else {
            let l = std::net::TcpListener::bind(format!("{}:0", ip)).unwrap();
            (l.local_addr().unwrap().port(), Some(l), None)
        };
        let spec = format!("{}{}:80{}", if loopback { "127.0.0.1:" } else { "" }, port, if udp { "/udp" } else { "" });
        let o = s.fast_docker(&["create", "--name", &name, "-p", &spec, common::IMAGE, "sleep", "1000"]);
        prop_assert!(o.ok(), "{:?}", o);
        let r = call(&mut s, "POST", &format!("/containers/{}/start", name), b"");
        let addr = format!("{}:{}", ip, port);
        prop_assert!(r.status >= 400, "{}", r.status);
        prop_assert!(bind_failure_endpoint(&r.message(), &name, &addr).is_some(), "{:?}", r.message());
        let _ = s.fast_docker(&["rm", "-f", &name]);
        Ok(())
    });
}

/// A-42 (endpoint identity): the endpoint ID named in the failure is the one
/// the container's endpoint on that network has once it can start (moby
/// prints `ep.ID()`). Fails at HEAD: the message uses
/// random_id_stable(container id, network *name*), inspect uses
/// random_id_stable(container id, network *ID*) (network::endpoint_id).
#[test]
#[ignore = "fails at HEAD: port-binding failure names an endpoint ID that differs from inspect's EndpointID"]
fn a42_prop_failure_names_the_real_endpoint_id() {
    let mut s = Sys::new();
    let l = std::net::TcpListener::bind("0.0.0.0:0").unwrap();
    let port = l.local_addr().unwrap().port();
    assert!(s.fast_docker(&["create", "--name", "a42", "-p", &format!("{}:80", port), common::IMAGE, "sleep", "1000"]).ok());
    let r = call(&mut s, "POST", "/containers/a42/start", b"");
    let eid = bind_failure_endpoint(&r.message(), "a42", &format!("0.0.0.0:{}", port)).expect("message format");
    drop(l);
    assert_eq!(call(&mut s, "POST", "/containers/a42/start", b"").status, 204);
    let v = call(&mut s, "GET", "/containers/a42/json", b"").json();
    let nets = v["NetworkSettings"]["Networks"].as_object().unwrap();
    let ids: Vec<&Value> = nets.values().map(|n| &n["EndpointID"]).collect();
    assert!(ids.contains(&&json!(eid)), "{} not among {:?}", eid, ids);
}

// ---------------------------------------------------------------- A-43

/// A-43: removing a network that running containers are attached to fails
/// with Docker 29's text naming one of them:
/// `error while removing network: network <net> has active endpoints (name:"<c>" id:"<id12>")`.
#[test]
#[ignore = "system: needs root and cgroup2 (scripts/bug_pbt_system.sh)"]
fn a43_prop_network_rm_names_an_active_endpoint() {
    let s = RefCell::new(Sys::new());
    check(4, ("[a-z][a-z0-9]{2,6}", prop::collection::vec(cname(), 1..3)), |(net, bases)| {
        let mut s = s.borrow_mut();
        let net = uniq(&format!("{}-", net));
        let o = s.fast_docker(&["network", "create", &net]);
        prop_assert!(o.ok(), "{:?}", o);
        let mut active = Vec::new();
        for b in &bases {
            let name = uniq(b);
            let o = s.fast_docker(&["run", "-d", "--network", &net, "--name", &name, common::IMAGE, "sleep", "1000"]);
            prop_assert!(o.ok(), "{:?}", o);
            active.push(format!("(name:\"{}\" id:\"{}\")", name, &o.stdout.trim()[..12]));
        }
        let head = format!("error while removing network: network {} has active endpoints ", net);
        let o = s.fast_docker(&["network", "rm", &net]);
        prop_assert!(!o.ok());
        prop_assert!(active.iter().any(|a| o.stderr.contains(&format!("{}{}", head, a))), "{:?} not naming any of {:?}", o, active);
        let r = call(&mut s, "DELETE", &format!("/networks/{}", net), b"");
        prop_assert!(active.iter().any(|a| r.message() == format!("{}{}", head, a)), "{:?}", r.message());
        for b in s.ids() {
            let _ = s.fast_docker(&["rm", "-f", &b]);
        }
        let _ = s.fast_docker(&["network", "rm", &net]);
        Ok(())
    });
}

// ---------------------------------------------------------------- B-13

/// B-13: a `--device` whose host path does not exist fails with Docker's
/// "error gathering device information while adding custom device \"<src>\":
/// no such file or directory", naming only the host part of
/// `src[:dst[:perms]]`; an existing host path works.
#[test]
#[ignore = "system: needs root and cgroup2 (scripts/bug_pbt_system.sh)"]
fn b13_prop_missing_device_error_names_the_host_path() {
    let s = RefCell::new(Sys::new());
    let dst = prop::option::of(prop_oneof![Just("/dev/xdev".to_string()), "/dev/[a-z]{2,6}"]);
    let perms = prop::option::of(prop::sample::select(vec!["r", "rw", "rwm", "m"]));
    check(8, ("[a-z]{3,8}", any::<bool>(), dst, perms), |(n, exists, dst, perms)| {
        let s = s.borrow_mut();
        let src = if exists { "/dev/null".to_string() } else { format!("/dev/pbt-nope-{}", n) };
        let mut spec = src.clone();
        if let Some(d) = &dst {
            spec.push_str(&format!(":{}", d));
            if let Some(p) = perms {
                spec.push_str(&format!(":{}", p));
            }
        }
        let o = s.fast_docker(&["run", "--rm", "--network", "none", "--device", &spec, common::IMAGE, "true"]);
        if exists {
            prop_assert!(o.ok(), "{} {:?}", spec, o);
        } else {
            prop_assert!(!o.ok());
            let want = format!("error gathering device information while adding custom device \"{}\": no such file or directory", src);
            prop_assert!(o.stderr.contains(&want), "{} {:?}", spec, o);
        }
        Ok(())
    });
}

// ---------------------------------------------------------------- D-27

/// D-27: `run`/`create` frame errors like docker 29: a flag error found by
/// the client prints "fast-docker: <msg>" plus that subcommand's --help hint and
/// exits 125; a daemon error prints "Error response from daemon: <msg>" —
/// for `run` prefixed with "fast-docker: ", with the `run` hint and exit 125, for
/// `create` plainly with exit 1.
#[test]
#[ignore = "system: needs root and cgroup2 (scripts/bug_pbt_system.sh)"]
fn d27_prop_run_and_create_frame_errors_like_docker() {
    let s = RefCell::new(Sys::new());
    let error = prop_oneof![
        prop::sample::select(vec!["always", "unless-stopped", "on-failure"]).prop_map(|p| (vec!["--rm".to_string(), "--restart".into(), p.to_string()], true, "conflicting options: cannot specify both --restart and --rm".to_string(), common::IMAGE.to_string())),
        "[a-z]{3,8}".prop_map(|n| (vec!["--pull".to_string(), "never".into()], false, format!("No such image: nosuch{}:latest", n), format!("nosuch{}", n))),
        "[a-z]{1,6}".prop_map(|w| (vec!["-w".to_string(), w.clone()], false, format!("the working directory '{}' is invalid, it needs to be an absolute path", w), common::IMAGE.to_string())),
    ];
    check(12, (any::<bool>(), error), |(run, (flags, client, msg, image))| {
        let s = s.borrow_mut();
        let sub = if run { "run" } else { "create" };
        let mut a: Vec<&str> = vec![sub, "--network", "none"];
        a.extend(flags.iter().map(|x| x.as_str()));
        a.extend([image.as_str(), "true"]);
        let o = s.fast_docker(&a);
        let hint = |sub: &str| format!("\nRun 'fast-docker {} --help' for more information\n", sub);
        let (stderr, code) = if client {
            (format!("fast-docker: {}\n{}", msg, hint(sub)), 125)
        } else if run {
            (format!("fast-docker: Error response from daemon: {}\n{}", msg, hint("run")), 125)
        } else {
            (format!("Error response from daemon: {}\n", msg), 1)
        };
        prop_assert_eq!((o.stderr.as_str(), o.code), (stderr.as_str(), code), "{:?}", a);
        Ok(())
    });
}

/// D-27: `create` of a missing image exits 1 without the `run` hint.
#[test]
#[ignore = "system: needs root and cgroup2 (scripts/bug_pbt_system.sh)"]
fn d27_example_create_missing_image() {
    let s = Sys::new();
    let o = s.fast_docker(&["create", "--pull", "never", "nosuch"]);
    assert_eq!((o.code, o.stderr.as_str()), (1, "Error response from daemon: No such image: nosuch:latest\n"));
}
