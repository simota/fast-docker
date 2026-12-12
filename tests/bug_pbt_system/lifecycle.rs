//! Container lifecycle: events, waits, auto-remove (bugs A-41, A-47, B-03, B-10, B-11,
//! B-12, B-23, F-37). Generated operation sequences run against real containers; the
//! expected event stream and exit codes come from a small state model written from
//! Docker 29's documented behaviour (kill, kill, stop, die for `stop`; start, restart for
//! `restart`; kill, die, destroy for `rm -f`; attach per attach request).

use crate::common::{self, Sys};
use proptest::prelude::*;
use serde_json::Value;
use std::collections::BTreeSet;
use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::time::{Duration, Instant};

/// The container's lifecycle events, in log order, as "action" or "action:attr".
/// Exec events are not part of the model.
fn events(s: &Sys, id: &str) -> Vec<String> {
    let text = std::fs::read_to_string(s.root.join("events.log")).unwrap_or_default();
    let mut out = Vec::new();
    for l in text.lines() {
        let Ok(v) = serde_json::from_str::<Value>(l) else { continue };
        if v["Type"] != "container" || v["Actor"]["ID"] != id {
            continue;
        }
        let a = v["Action"].as_str().unwrap_or_default().to_string();
        let attrs = &v["Actor"]["Attributes"];
        out.push(match a.as_str() {
            "kill" => format!("kill:{}", attrs["signal"].as_str().unwrap_or("?")),
            "die" => format!("die:{}", attrs["exitCode"].as_str().unwrap_or("?")),
            a if a.starts_with("exec_") => continue,
            _ => a,
        });
    }
    out
}

/// Waits until at least `n` lifecycle events were logged for `id` (asynchronous
/// shim events), then a little longer so that extra events would show up too.
fn settled_events(s: &Sys, id: &str, n: usize) -> Vec<String> {
    let deadline = Instant::now() + Duration::from_secs(15);
    while events(s, id).len() < n && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    std::thread::sleep(Duration::from_millis(300));
    events(s, id)
}

fn exists(s: &Sys, id: &str) -> bool {
    s.ids().iter().any(|x| x == id)
}

/// Waits until the container's program printed "ready" `n` times (it prints it
/// after installing its signal traps, once per start). A signal sent earlier would
/// reach PID 1 without a handler and be dropped by the kernel.
fn wait_ready(s: &Sys, id: &str, n: usize) {
    let deadline = Instant::now() + Duration::from_secs(15);
    while s.fast_docker(&["logs", id]).stdout.lines().filter(|l| *l == "ready").count() < n && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Waits until no shim process for `id` is left (its command line names the ID).
fn wait_shim_gone(id: &str) {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let alive = std::fs::read_dir("/proc").unwrap().flatten().any(|e| {
            e.file_name().to_string_lossy().chars().all(|c| c.is_ascii_digit())
                && std::fs::read(e.path().join("cmdline")).map(|b| String::from_utf8_lossy(&b).contains(id)).unwrap_or(false)
        });
        if !alive || Instant::now() > deadline {
            return;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

// ---------------------------------------------------------------------------------
// B-10, B-11, B-12, A-47: stop / restart / kill / rm -f sequences.

#[derive(Clone, Copy, Debug)]
enum Op {
    /// `stop -t T` (T used for a program that ignores SIGTERM).
    Stop(u8),
    /// `restart -t T`.
    Restart(u8),
    /// `kill` (SIGKILL), then `wait`.
    Kill9,
    /// `kill -s USR1`: the program exits with its own code; then `wait`.
    Finish,
    Start,
    Wait,
}

fn op() -> impl Strategy<Value = Op> {
    prop_oneof![
        3 => (0u8..2).prop_map(Op::Stop),
        3 => (0u8..2).prop_map(Op::Restart),
        2 => Just(Op::Kill9),
        2 => Just(Op::Finish),
        2 => Just(Op::Start),
        1 => Just(Op::Wait),
    ]
}

#[derive(Debug)]
struct Prog {
    obeys_term: bool,
    term_code: u8,
    usr1_code: u8,
}

impl Prog {
    fn script(&self) -> String {
        let term = if self.obeys_term { format!("exit {}", self.term_code) } else { String::new() };
        format!("trap '{}' TERM; trap 'exit {}' USR1; echo ready; while :; do sleep 0.05; done", term, self.usr1_code)
    }
}

fn prog() -> impl Strategy<Value = Prog> {
    (any::<bool>(), 0u8..=255, 0u8..=255).prop_map(|(obeys_term, term_code, usr1_code)| Prog { obeys_term, term_code, usr1_code })
}

/// Model of one container: is it running, and the exit code it last recorded.
struct Model {
    running: bool,
    code: i32,
    events: Vec<String>,
}

impl Model {
    fn stop_events(&mut self, p: &Prog) {
        self.events.push("kill:15".into());
        let code = if p.obeys_term {
            p.term_code as i32
        } else {
            self.events.push("kill:9".into());
            137
        };
        self.events.push("stop".into());
        self.events.push(format!("die:{}", code));
        self.running = false;
        self.code = code;
    }
}

/// With `strict == false` the start and restart events of one restart are compared
/// as a pair in either order (see b11_prop_restart_reported_after_start).
fn canon(v: &[String], strict: bool) -> Vec<String> {
    let mut v = v.to_vec();
    if !strict {
        for i in 1..v.len() {
            if v[i - 1] == "restart" && v[i] == "start" {
                v.swap(i - 1, i);
            }
        }
    }
    v
}

/// Runs one generated sequence and checks the event stream and wait codes.
fn lifecycle_case(p: &Prog, ops: &[Op], strict: bool) -> Result<(), TestCaseError> {
    let s = Sys::new();
    let o = s.fast_docker(&["run", "-d", "--network", "none", common::IMAGE, "sh", "-c", &p.script()]);
    prop_assert!(o.ok(), "{:?}", o);
    let id = o.stdout.trim().to_string();
    let mut starts = 1;
    wait_ready(&s, &id, starts);
    let mut m = Model { running: true, code: 0, events: vec!["create".into(), "start".into()] };
    let wait = |m: &Model| {
        let w = s.fast_docker(&["wait", &id]);
        assert!(w.ok(), "{:?}", w);
        assert_eq!(w.stdout.trim(), m.code.to_string(), "wait printed a code the process did not exit with");
    };
    for op in ops {
        let t = if p.obeys_term { "10".to_string() } else { match op { Op::Stop(t) | Op::Restart(t) => t.to_string(), _ => "0".into() } };
        match op {
            Op::Stop(_) => {
                let o = s.fast_docker(&["stop", "-t", &t, &id]);
                prop_assert!(o.ok(), "{:?}", o);
                if m.running {
                    m.stop_events(p);
                }
            }
            Op::Restart(_) => {
                let o = s.fast_docker(&["restart", "-t", &t, &id]);
                prop_assert!(o.ok(), "{:?}", o);
                if m.running {
                    m.stop_events(p);
                }
                m.events.push("start".into());
                m.events.push("restart".into());
                m.running = true;
                starts += 1;
                wait_ready(&s, &id, starts);
            }
            Op::Kill9 | Op::Finish => {
                let sig = if matches!(op, Op::Kill9) { "KILL" } else { "USR1" };
                let o = s.fast_docker(&["kill", "-s", sig, &id]);
                prop_assert_eq!(o.ok(), m.running, "{:?}", o);
                if m.running {
                    let (n, code) = if matches!(op, Op::Kill9) { (9, 137) } else { (10, p.usr1_code as i32) };
                    m.events.push(format!("kill:{}", n));
                    m.events.push(format!("die:{}", code));
                    m.running = false;
                    m.code = code;
                    wait(&m);
                }
            }
            Op::Start => {
                let o = s.fast_docker(&["start", &id]);
                prop_assert!(o.ok(), "{:?}", o);
                if !m.running {
                    m.events.push("start".into());
                    m.running = true;
                    starts += 1;
                    wait_ready(&s, &id, starts);
                }
            }
            Op::Wait => {
                if !m.running {
                    wait(&m);
                }
            }
        }
        // Shim events (die after kill, start after restart) are asynchronous.
        let got = settled_events(&s, &id, m.events.len());
        prop_assert_eq!(canon(&got, strict), canon(&m.events, strict), "after {:?} in {:?}", op, ops);
    }
    let o = s.fast_docker(&["rm", "-f", &id]);
    prop_assert!(o.ok(), "{:?}", o);
    if m.running {
        m.events.push("kill:9".into());
        m.events.push("die:137".into());
    }
    m.events.push("destroy".into());
    let got = settled_events(&s, &id, m.events.len());
    prop_assert_eq!(canon(&got, strict), canon(&m.events, strict), "after rm -f in {:?}", ops);
    prop_assert!(!exists(&s, &id));
    Ok(())
}

proptest! {
    #![proptest_config(common::config(10))]

    /// B-10 / B-11 / B-12 / A-47: for any sequence of stop, restart, kill, start and
    /// wait on a running container, followed by `rm -f`, the container's event
    /// stream is exactly the model's: `stop` gives kill(15) [kill(9) when escalated]
    /// stop die(code) with a single die; `restart` adds one start and one restart;
    /// `rm -f` of a running container gives kill(9) die(137) destroy. Every `wait`
    /// prints the exit status the process really had (never a made-up 137), and
    /// nothing is left after `rm -f`. (The order of a restart's start and restart
    /// events is checked separately below.)
    #[test]
    #[ignore = "system: needs root and cgroup2 (scripts/bug_pbt_system.sh)"]
    fn b10_prop_lifecycle_event_order_and_wait_codes(p in prog(), ops in proptest::collection::vec(op(), 1..5)) {
        lifecycle_case(&p, &ops, false)?;
    }

    /// B-11 (order): Docker reports a restart's `start` before its `restart`.
    /// Counterexample at HEAD: [Restart(0), Wait, Start] gave
    /// [create, start, kill:15, kill:9, stop, die:137, restart, start]: the CLI emits
    /// `restart` as soon as the shim reports the start, while the shim emits `start`
    /// only after reporting, so the two race.
    #[test]
    #[ignore = "fails at HEAD: a restart's restart event can precede its start event (race between CLI and shim)"]
    fn b11_prop_restart_reported_after_start(p in prog(), ops in proptest::collection::vec(op(), 1..5)) {
        lifecycle_case(&p, &ops, true)?;
    }
}

#[test]
#[ignore = "system: needs root and cgroup2 (scripts/bug_pbt_system.sh)"]
fn b10_example_stop_escalates_kill_kill_stop_die() {
    let s = Sys::new();
    let o = s.fast_docker(&["run", "-d", "--network", "none", common::IMAGE, "sleep", "1000"]);
    let id = o.stdout.trim().to_string();
    assert!(s.fast_docker(&["stop", "-t", "1", &id]).ok());
    assert_eq!(settled_events(&s, &id, 6), ["create", "start", "kill:15", "kill:9", "stop", "die:137"]);
}

#[test]
#[ignore = "system: needs root and cgroup2 (scripts/bug_pbt_system.sh)"]
fn b11_example_restart_emits_restart() {
    let s = Sys::new();
    let o = s.fast_docker(&["run", "-d", "--network", "none", common::IMAGE, "sh", "-c", "trap 'exit 3' TERM; echo ready; while :; do sleep 0.05; done"]);
    let id = o.stdout.trim().to_string();
    wait_ready(&s, &id, 1);
    assert!(s.fast_docker(&["restart", &id]).ok());
    // start/restart order: see b11_prop_restart_reported_after_start (a race at HEAD).
    let got = canon(&settled_events(&s, &id, 7), false);
    assert_eq!(got, ["create", "start", "kill:15", "stop", "die:3", "start", "restart"]);
}

#[test]
#[ignore = "system: needs root and cgroup2 (scripts/bug_pbt_system.sh)"]
fn b12_example_rm_force_emits_kill() {
    let s = Sys::new();
    let o = s.fast_docker(&["run", "-d", "--network", "none", common::IMAGE, "sleep", "1000"]);
    let id = o.stdout.trim().to_string();
    assert!(s.fast_docker(&["rm", "-f", &id]).ok());
    assert_eq!(settled_events(&s, &id, 5), ["create", "start", "kill:9", "die:137", "destroy"]);
}

#[test]
#[ignore = "system: needs root and cgroup2 (scripts/bug_pbt_system.sh)"]
fn a47_example_wait_right_after_exit_reports_real_code() {
    let s = Sys::new();
    for _ in 0..20 {
        let o = s.fast_docker(&["run", "-d", "--network", "none", common::IMAGE, "sh", "-c", "exit 42"]);
        let id = o.stdout.trim().to_string();
        assert_eq!(s.fast_docker(&["wait", &id]).stdout.trim(), "42");
        s.fast_docker(&["rm", "-f", &id]);
    }
}

// ---------------------------------------------------------------------------------
// B-03: attach events (Engine API).

/// Sends an attach request. The handle yields the response status and what was
/// read: everything until EOF when `to_eof`, else only the response head (the
/// connection is returned so the stream stays attached until it is dropped).
fn attach_request(sock: &std::path::Path, id: &str, query: &str, to_eof: bool) -> std::thread::JoinHandle<(u16, Vec<u8>, UnixStream)> {
    let mut st = UnixStream::connect(sock).unwrap();
    st.set_read_timeout(Some(Duration::from_secs(60))).unwrap();
    write!(st, "POST /containers/{}/attach?{} HTTP/1.1\r\nHost: docker\r\nConnection: Upgrade\r\nUpgrade: tcp\r\nContent-Length: 0\r\n\r\n", id, query).unwrap();
    std::thread::spawn(move || {
        let mut raw = Vec::new();
        let mut b = [0u8; 4096];
        loop {
            if !to_eof && raw.windows(4).any(|w| w == b"\r\n\r\n") {
                break;
            }
            match st.read(&mut b) {
                Ok(0) | Err(_) => break,
                Ok(n) => raw.extend_from_slice(&b[..n]),
            }
        }
        let head = String::from_utf8_lossy(&raw).split("\r\n").next().unwrap_or_default().to_string();
        let status = head.split_whitespace().nth(1).and_then(|s| s.parse().ok()).unwrap_or(0);
        (status, raw, st)
    })
}

proptest! {
    #![proptest_config(common::config(8))]

    /// B-03: every successful `POST /containers/{id}/attach` (before start, while
    /// running, or for logs after exit) emits exactly one `attach` event for that
    /// container, and attaches made before `start` are reported before `start`.
    #[test]
    #[ignore = "system: needs root and cgroup2 (scripts/bug_pbt_system.sh)"]
    fn b03_prop_each_attach_request_emits_one_attach_event(before in 0usize..3, running in 0usize..2, after in 0usize..2, code in 0u8..=255) {
        prop_assume!(before + running + after > 0);
        let mut s = Sys::new();
        s.api_start();
        let script = format!("trap 'exit {}' USR1; echo hi; echo ready; while :; do sleep 0.05; done", code);
        let o = s.fast_docker(&["create", "--network", "none", common::IMAGE, "sh", "-c", &script]);
        prop_assert!(o.ok(), "{:?}", o);
        let id = o.stdout.trim().to_string();
        let mut streams = Vec::new();
        for _ in 0..before {
            streams.push(attach_request(&s.sock, &id, "stream=1&stdout=1&stderr=1", false));
        }
        // The attach requests are registered before the start request is sent.
        let deadline = Instant::now() + Duration::from_secs(10);
        while events(&s, &id).iter().filter(|e| *e == "attach").count() < before && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        let (status, _, body) = s.api("POST", &format!("/containers/{}/start", id), None);
        prop_assert_eq!(status, 204, "{}", body);
        for _ in 0..running {
            streams.push(attach_request(&s.sock, &id, "logs=1&stream=1&stdout=1&stderr=1", false));
        }
        let deadline = Instant::now() + Duration::from_secs(10);
        while events(&s, &id).iter().filter(|e| *e == "attach").count() < before + running && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        wait_ready(&s, &id, 1);
        prop_assert!(s.fast_docker(&["kill", "-s", "USR1", &id]).ok());
        let w = s.fast_docker(&["wait", &id]);
        prop_assert_eq!(w.stdout.trim(), code.to_string());
        let mut open = Vec::new();
        for h in streams {
            let (status, _, conn) = h.join().unwrap();
            prop_assert!(status == 101 || status == 200, "attach status {}", status);
            open.push(conn);
        }
        for _ in 0..after {
            let (status, raw, _) = attach_request(&s.sock, &id, "logs=1&stream=0&stdout=1", true).join().unwrap();
            prop_assert!(status == 101 || status == 200, "attach status {}", status);
            prop_assert!(String::from_utf8_lossy(&raw).contains("hi"));
        }
        let mut want: Vec<String> = vec!["create".into()];
        want.extend(std::iter::repeat_n("attach".to_string(), before));
        want.push("start".into());
        want.extend(std::iter::repeat_n("attach".to_string(), running));
        want.push("kill:10".into());
        want.push(format!("die:{}", code));
        want.extend(std::iter::repeat_n("attach".to_string(), after));
        let got = settled_events(&s, &id, want.len());
        drop(open);
        prop_assert_eq!(got, want);
    }
}

#[test]
#[ignore = "system: needs root and cgroup2 (scripts/bug_pbt_system.sh)"]
fn b03_example_attach_then_start() {
    let mut s = Sys::new();
    s.api_start();
    let id = s.fast_docker(&["create", "--network", "none", common::IMAGE, "echo", "hi"]).stdout.trim().to_string();
    let h = attach_request(&s.sock, &id, "stream=1&stdout=1", true);
    let deadline = Instant::now() + Duration::from_secs(10);
    while !events(&s, &id).contains(&"attach".to_string()) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(s.api("POST", &format!("/containers/{}/start", id), None).0, 204);
    h.join().unwrap();
    assert_eq!(settled_events(&s, &id, 4), ["create", "attach", "start", "die:0"]);
}

// ---------------------------------------------------------------------------------
// B-23, A-41: failed starts of --rm containers.

#[derive(Clone, Debug)]
enum Start {
    /// The program runs and exits with this code.
    Good(u8),
    /// The command does not exist (127).
    MissingCommand(String),
    /// The command is not executable (126).
    NotExecutable,
    /// A `--device` whose host path does not exist (125).
    MissingDevice(String),
    /// The published host port is already bound on the host (125).
    PortInUse,
}

fn start_kind() -> impl Strategy<Value = Start> {
    prop_oneof![
        (0u8..=255).prop_map(Start::Good),
        "[a-z]{3,8}".prop_map(|c| Start::MissingCommand(format!("nosuch{}", c))),
        Just(Start::NotExecutable),
        "[a-z]{3,8}".prop_map(|d| Start::MissingDevice(format!("/dev/pbt-nope-{}", d))),
        Just(Start::PortInUse),
    ]
}

/// Runs `fast-docker run --rm [-d] ...` for a start kind; returns (output, container id
/// if one was printed or can be found by name).
fn run_rm(s: &Sys, k: &Start, detach: bool, name: &str, port: u16) -> common::Out {
    let mut a: Vec<String> = vec!["run".into(), "--rm".into(), "--name".into(), name.into()];
    if detach {
        a.push("-d".into());
    }
    match k {
        Start::PortInUse => {
            a.extend(["-p".into(), format!("127.0.0.1:{}:80", port)]);
        }
        Start::MissingDevice(d) => {
            a.extend(["--network".into(), "none".into(), "--device".into(), d.clone()]);
        }
        _ => a.extend(["--network".into(), "none".into()]),
    }
    a.push(common::IMAGE.into());
    match k {
        Start::Good(c) => a.extend(["sh".into(), "-c".into(), format!("exit {}", c)]),
        Start::MissingCommand(c) => a.push(c.clone()),
        Start::NotExecutable => a.push("/etc/passwd".into()),
        Start::MissingDevice(_) | Start::PortInUse => a.extend(["true".into()]),
    }
    let refs: Vec<&str> = a.iter().map(|x| x.as_str()).collect();
    s.fast_docker(&refs)
}

const OCI_PREFIX: &str = "failed to create task for container: failed to create shim task: OCI runtime create failed: runc create failed: unable to start container process: error during container init: ";

/// Docker's exit status and message for a failed start (125 for daemon errors).
fn expect_failure(k: &Start, o: &common::Out) -> Result<(), TestCaseError> {
    match k {
        Start::Good(_) => {}
        Start::MissingCommand(c) => {
            prop_assert_eq!(o.code, 127, "{:?}", o);
            prop_assert!(o.stderr.contains(&format!("{}exec: \"{}\": executable file not found in $PATH", OCI_PREFIX, c)), "{:?}", o);
        }
        Start::NotExecutable => {
            prop_assert_eq!(o.code, 126, "{:?}", o);
            prop_assert!(o.stderr.contains(OCI_PREFIX), "{:?}", o);
        }
        Start::MissingDevice(d) => {
            prop_assert_eq!(o.code, 125, "{:?}", o);
            prop_assert!(o.stderr.contains(&format!("error gathering device information while adding custom device \"{}\"", d)), "{:?}", o);
        }
        Start::PortInUse => prop_assert_eq!(o.code, 125, "{:?}", o),
    }
    Ok(())
}

proptest! {
    #![proptest_config(common::config(12))]

    /// B-23 / A-41: `run -d --rm` never leaves a container behind, whether the
    /// start fails (missing or non-executable command, missing device, host port in
    /// use) or the program runs and exits. A failed start reports Docker's exit
    /// status (127/126/125) and, for 126/127, the OCI runtime message.
    #[test]
    #[ignore = "system: needs root and cgroup2 (scripts/bug_pbt_system.sh)"]
    fn b23_prop_detached_rm_container_never_left_behind(kinds in proptest::collection::vec(start_kind(), 1..4)) {
        let s = Sys::new();
        let busy = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = busy.local_addr().unwrap().port();
        for (i, k) in kinds.iter().enumerate() {
            let name = format!("rm{}", i);
            let o = run_rm(&s, k, true, &name, port);
            if let Start::Good(_) = k {
                prop_assert!(o.ok(), "{:?}", o);
                let id = o.stdout.trim().to_string();
                // The program exits at once, so `wait` may run after the auto-remove
                // and then fails like Docker's with "No such container".
                let w = s.fast_docker(&["wait", &id]);
                prop_assert!(w.ok() || w.stderr.contains("No such container"), "{:?}", w);
                wait_shim_gone(&id);
            } else {
                prop_assert!(!o.ok(), "{:?}", o);
                expect_failure(k, &o)?;
            }
            let left: Vec<String> = s.fast_docker(&["ps", "-a", "--format", "{{.Names}}"]).stdout.lines().map(String::from).collect();
            prop_assert!(!left.contains(&name), "{} ({:?}) left behind: {:?}", name, k, left);
        }
        drop(busy);
    }

    /// B-23 (attached `run --rm`): the same contract for a run that is not detached.
    ///
    /// Counterexample at HEAD: kinds = [PortInUse]: `run --rm -p <busy port>` (not
    /// detached) exits 125 and leaves the container in state "created": the shim
    /// reports the port error without removing it, and `cli::run_attached` does not
    /// remove it either (only `ops::start_with_clients`, used by -d and the API, does).
    #[test]
    #[ignore = "fails at HEAD: attached run --rm with a host port in use leaves the container behind"]
    fn b23_prop_attached_rm_container_never_left_behind(kinds in proptest::collection::vec(start_kind(), 1..4)) {
        let s = Sys::new();
        let busy = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = busy.local_addr().unwrap().port();
        for (i, k) in kinds.iter().enumerate() {
            let name = format!("rm{}", i);
            let o = run_rm(&s, k, false, &name, port);
            match k {
                Start::Good(c) => prop_assert_eq!(o.code, *c as i32, "{:?}", o),
                _ => expect_failure(k, &o)?,
            }
            // The shim removes after exit; give it a moment.
            let deadline = Instant::now() + Duration::from_secs(10);
            let mut left: Vec<String>;
            loop {
                left = s.fast_docker(&["ps", "-a", "--format", "{{.Names}}"]).stdout.lines().map(String::from).collect();
                if !left.contains(&name) || Instant::now() > deadline {
                    break;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            prop_assert!(!left.contains(&name), "{} ({:?}) left behind: {:?}", name, k, left);
        }
        drop(busy);
    }
}

#[test]
#[ignore = "system: needs root and cgroup2 (scripts/bug_pbt_system.sh)"]
fn b23_example_port_conflict_rm() {
    let s = Sys::new();
    let busy = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = busy.local_addr().unwrap().port();
    let o = run_rm(&s, &Start::PortInUse, true, "pc", port);
    assert_eq!(o.code, 125, "{:?}", o);
    assert!(s.ids().is_empty());
}

#[test]
#[ignore = "system: needs root and cgroup2 (scripts/bug_pbt_system.sh)"]
fn a41_example_missing_command_message() {
    let s = Sys::new();
    let o = run_rm(&s, &Start::MissingCommand("nosuch".into()), false, "mc", 1);
    assert_eq!(o.code, 127, "{:?}", o);
    assert!(o.stderr.contains(OCI_PREFIX), "{:?}", o);
}

// ---------------------------------------------------------------------------------
// F-37: destroy is reported only for a container that was actually removed.

proptest! {
    #![proptest_config(common::config(8))]

    /// F-37: after an auto-remove container exits, a `destroy` event is reported
    /// if and only if its record is gone. Removal is made to fail (an immutable
    /// config.json) in some cases.
    #[test]
    #[ignore = "system: needs root and cgroup2 (scripts/bug_pbt_system.sh)"]
    fn f37_prop_destroy_event_iff_record_removed(cases in proptest::collection::vec((any::<bool>(), 0u8..=255), 1..4)) {
        let s = Sys::new();
        let mut pinned = Pinned(BTreeSet::new());
        for (fault, code) in &cases {
            let script = format!("trap 'exit {}' USR1; echo ready; while :; do sleep 0.05; done", code);
            let o = s.fast_docker(&["run", "-d", "--rm", "--network", "none", common::IMAGE, "sh", "-c", &script]);
            prop_assert!(o.ok(), "{:?}", o);
            let id = o.stdout.trim().to_string();
            let config = s.root.join("containers").join(&id).join("config.json");
            if *fault {
                prop_assert!(std::process::Command::new("chattr").arg("+i").arg(&config).status().unwrap().success());
                pinned.0.insert(config.clone());
            }
            wait_ready(&s, &id, 1);
            prop_assert!(s.fast_docker(&["kill", "-s", "USR1", &id]).ok());
            let deadline = Instant::now() + Duration::from_secs(15);
            while !events(&s, &id).iter().any(|e| e.starts_with("die:")) && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(20));
            }
            wait_shim_gone(&id);
            let destroyed = events(&s, &id).iter().any(|e| e == "destroy");
            let present = s.fast_docker(&["inspect", &id]).ok();
            prop_assert_eq!(destroyed, !present, "fault {}: events {:?}", fault, events(&s, &id));
            prop_assert_eq!(present, *fault);
        }
    }
}

/// Files made immutable by a case; made mutable again when the case ends (before
/// the store is cleaned up), also when it fails.
struct Pinned(BTreeSet<std::path::PathBuf>);

impl Drop for Pinned {
    fn drop(&mut self) {
        for p in &self.0 {
            let _ = std::process::Command::new("chattr").arg("-i").arg(p).status();
        }
    }
}
