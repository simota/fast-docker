//! Property tests for past bugs in the Engine API server (tests/bug_pbt/bugs/*.json):
//! request parsing, version negotiation, HTTP framing, status mapping and
//! error texts. Requests go through the real `Conn`/`handle_conn` over a
//! `UnixStream::pair()`; routes that read the store run in a child process
//! with an isolated FAST_DOCKER_ROOT (`isolated`). Expected values come from HTTP/1.1
//! framing rules, the version range the server reports, or fixed Docker texts,
//! never from the server's own helpers.

use super::*;
use proptest::prelude::*;
use proptest::test_runner::{TestCaseError, TestRunner};
use std::fmt::Debug;

// ---------------------------------------------------------------- harness

/// Runs `body` in a child test process with its own FAST_DOCKER_ROOT, so routes that
/// read `util::root()` (and process-wide flags) cannot see or disturb other tests.
fn isolated(test: &str, body: impl FnOnce()) {
    if std::env::var("FAST_DOCKER_API_PBT_TEST").as_deref() == Ok(test) {
        body();
        return;
    }
    let root = std::env::temp_dir().join(format!("fast-docker-api-pbt-{}", util::random_id()));
    std::fs::create_dir_all(&root).unwrap();
    let out = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", test, "--nocapture", "--include-ignored", "--test-threads=1"])
        .env("FAST_DOCKER_API_PBT_TEST", test)
        .env("FAST_DOCKER_ROOT", &root)
        .output()
        .unwrap();
    let _ = std::fs::remove_dir_all(&root);
    let text = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    assert!(out.status.success(), "child case failed:\n{}", text);
    assert!(text.contains("1 passed"), "child ran no test:\n{}", text);
}

/// A proptest run usable inside `isolated` (no macro test function there).
fn check<S: Strategy>(cases: u32, strategy: S, f: impl Fn(S::Value) -> Result<(), TestCaseError>)
where
    S::Value: Debug,
{
    let config = ProptestConfig { cases, failure_persistence: None, ..ProptestConfig::default() };
    if let Err(e) = TestRunner::new(config).run(&strategy, f) {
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
}

/// Reads one HTTP/1.1 response using only the framing rules a client applies
/// (RFC 9112 §6.3): no body for HEAD, 1xx, 204 and 304; else Content-Length,
/// chunked, or read-to-close. Ok(None) means the server closed the connection.
fn read_resp(r: &mut BufReader<UnixStream>, head: bool) -> io::Result<Option<Resp>> {
    let mut line = String::new();
    if r.read_line(&mut line)? == 0 {
        return Ok(None);
    }
    let status = line
        .strip_prefix("HTTP/1.1 ")
        .and_then(|s| s.get(..3))
        .and_then(|s| s.parse::<u16>().ok())
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, format!("bad status line {:?}", line)))?;
    let mut headers = Vec::new();
    loop {
        let mut h = String::new();
        if r.read_line(&mut h)? == 0 {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "eof in headers"));
        }
        let h = h.trim_end_matches(['\r', '\n']);
        if h.is_empty() {
            break;
        }
        let (k, v) = h.split_once(':').ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, format!("bad header {:?}", h)))?;
        headers.push((k.trim().to_string(), v.trim().to_string()));
    }
    let mut resp = Resp { status, headers, body: Vec::new() };
    if head || status < 200 || status == 204 || status == 304 {
        return Ok(Some(resp));
    }
    if let Some(len) = resp.header("content-length") {
        let len: usize = len.parse().map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "bad content-length"))?;
        resp.body = vec![0; len];
        r.read_exact(&mut resp.body)?;
    } else if resp.header("transfer-encoding").is_some_and(|t| t.contains("chunked")) {
        loop {
            let mut size = String::new();
            r.read_line(&mut size)?;
            let n = usize::from_str_radix(size.trim(), 16).map_err(|_| io::Error::new(io::ErrorKind::InvalidData, format!("bad chunk size {:?}", size)))?;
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

struct Client {
    r: BufReader<UnixStream>,
    w: UnixStream,
}

impl Client {
    /// A connection served by the production `handle_conn` on its own thread.
    fn new(st: Shared) -> Client {
        let (c, s) = UnixStream::pair().unwrap();
        std::thread::spawn(move || {
            let reader = BufReader::new(s.try_clone().unwrap());
            let mut conn = Conn { reader, stream: s, body_used: false, pre: None, head: false };
            let _ = handle_conn(&mut conn, &st);
        });
        c.set_read_timeout(Some(Duration::from_secs(60))).unwrap();
        Client { r: BufReader::new(c.try_clone().unwrap()), w: c }
    }

    fn send(&mut self, method: &str, target: &str, body: &str) -> io::Result<()> {
        self.w.write_all(raw_request(method, target, body).as_bytes())
    }

    fn call(&mut self, method: &str, target: &str, body: &str) -> Resp {
        self.send(method, target, body).unwrap();
        read_resp(&mut self.r, method == "HEAD").unwrap().expect("server closed instead of answering")
    }
}

fn raw_request(method: &str, target: &str, body: &str) -> String {
    let ct = if body.is_empty() { "" } else { "Content-Type: application/json\r\n" };
    format!("{} {} HTTP/1.1\r\nHost: docker\r\n{}Content-Length: {}\r\n\r\n{}", method, target, ct, body.len(), body)
}

fn fresh_state() -> Shared {
    Arc::new(State::default())
}

/// Percent-encodes everything but RFC 3986 unreserved characters.
fn pct(s: &str) -> String {
    s.bytes()
        .map(|b| if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) { (b as char).to_string() } else { format!("%{:02X}", b) })
        .collect()
}

/// Parses the request head of `raw` with the production `Conn::read_request`.
fn parse_request(raw: &str) -> Request {
    let (mut c, s) = UnixStream::pair().unwrap();
    c.write_all(raw.as_bytes()).unwrap();
    let reader = BufReader::new(s.try_clone().unwrap());
    let mut conn = Conn { reader, stream: s, body_used: false, pre: None, head: false };
    conn.read_request().unwrap().expect("a request")
}

fn word() -> impl Strategy<Value = String> {
    prop::sample::select(vec!["zork", "frob", "qux1", "nada", "x-y", "w.z", "q9"]).prop_map(String::from)
}

// ---------------------------------------------------------------- A-01

fn query_key() -> impl Strategy<Value = String> {
    prop::sample::select(vec!["names", "t", "changes", "a b", "k=x", "&", "100%", "é"]).prop_map(String::from)
}

fn query_value() -> impl Strategy<Value = String> {
    "[a-z0-9&=%+ /:é]{0,6}"
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 256, ..ProptestConfig::default() })]

    /// A-01: every repeated query parameter is kept, in order, whatever its key
    /// or value contains; `q(k)` is the last value given for k.
    #[test]
    fn a01_prop_repeated_query_parameters_are_all_kept(
        pairs in prop::collection::vec((query_key(), query_value(), any::<bool>()), 0..10),
    ) {
        let qs: Vec<String> = pairs
            .iter()
            .map(|(k, v, bare)| if v.is_empty() && *bare { pct(k) } else { format!("{}={}", pct(k), pct(v)) })
            .collect();
        let req = parse_request(&format!("GET /v1.47/images/get?{} HTTP/1.1\r\nHost: d\r\n\r\n", qs.join("&")));
        let want: Vec<(String, String)> = pairs.iter().map(|(k, v, _)| (k.clone(), v.clone())).collect();
        prop_assert_eq!(&req.query, &want);
        for (k, _, _) in &pairs {
            let last = pairs.iter().rev().find(|(x, _, _)| x == k).map(|(_, v, _)| v.as_str());
            prop_assert_eq!(req.q(k), last);
        }
        prop_assert_eq!(req.q("absent"), None);
        prop_assert_eq!(req.path.as_str(), "/images/get");
    }
}

/// A-01: `docker save a:1 a:2` sends names twice; both must reach the handler.
#[test]
fn a01_example_save_two_tags() {
    let req = parse_request("GET /v1.47/images/get?names=a%3A1&names=a%3A2 HTTP/1.1\r\n\r\n");
    let names: Vec<&str> = req.query.iter().filter(|(k, _)| k == "names").map(|(_, v)| v.as_str()).collect();
    assert_eq!(names, ["a:1", "a:2"]);
}

// ---------------------------------------------------------------- A-02

fn parse_version(s: &str) -> (u64, u64) {
    let (a, b) = s.split_once('.').unwrap();
    (a.parse().unwrap(), b.parse().unwrap())
}

/// A version path segment: well formed (with boundary values and leading zeros)
/// or malformed (which must not be taken as a version at all).
fn version_segment() -> impl Strategy<Value = (String, Option<(u64, u64)>)> {
    let major = prop_oneof![Just(0u64), Just(1), Just(1), Just(1), Just(2), 0..4u64, Just(u32::MAX as u64)];
    let minor = prop_oneof![Just(0u64), 36..62u64, 36..62u64, Just(99), Just(u32::MAX as u64), 0..100u64];
    prop_oneof![
        4 => (major, minor, any::<bool>()).prop_map(|(a, b, zero)| (format!("{}.{}{}", a, if zero { "0" } else { "" }, b), Some((a, b)))),
        1 => prop::sample::select(vec!["1.x", "x.40", "1.40a", "1-40", "", "1_47", "one.40"]).prop_map(|s| (s.to_string(), None)),
    ]
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 256, ..ProptestConfig::default() })]

    /// A-02: a `/v<major>.<minor>` prefix is served iff the version lies within
    /// the range the server itself reports (`MinAPIVersion`..=`ApiVersion` of
    /// GET /version); outside it the answer is 400; a malformed prefix is not a
    /// version and the path stays unknown (404).
    #[test]
    fn a02_prop_served_versions_are_exactly_the_reported_range(
        segs in prop::collection::vec(version_segment(), 1..5),
    ) {
        let st = fresh_state();
        let mut c = Client::new(st);
        let reported = c.call("GET", "/version", "").json();
        let min = parse_version(reported["MinAPIVersion"].as_str().unwrap());
        let max = parse_version(reported["ApiVersion"].as_str().unwrap());
        for (seg, v) in &segs {
            let r = c.call("GET", &format!("/v{}/_ping", seg), "");
            let body = String::from_utf8_lossy(&r.body).to_string();
            match v {
                Some(v) if min <= *v && *v <= max => prop_assert_eq!((r.status, body.as_str()), (200, "OK"), "/v{}", seg),
                Some(v) => {
                    prop_assert_eq!(r.status, 400, "/v{} -> {}", seg, body);
                    let side = if *v < min { "too old" } else { "too new" };
                    prop_assert!(body.contains(side), "/v{} -> {}", seg, body);
                }
                None => prop_assert_eq!(r.status, 404, "/v{} -> {}", seg, body),
            }
        }
    }
}

/// A-02: the cases from the commit: 1.12 and 1.99 rejected, 1.40 served, a
/// non-numeric version not stripped, MinAPIVersion 1.40.
#[test]
fn a02_example_out_of_range_versions_rejected() {
    let mut c = Client::new(fresh_state());
    assert_eq!(c.call("GET", "/v1.12/_ping", "").status, 400);
    assert_eq!(c.call("GET", "/v1.99/_ping", "").status, 400);
    assert_eq!(c.call("GET", "/v1.40/_ping", "").status, 200);
    assert_eq!(c.call("GET", "/v1.abc/_ping", "").status, 404);
    assert_eq!(c.call("GET", "/version", "").json()["MinAPIVersion"], "1.40");
}

// ---------------------------------------------------------------- A-03

/// A-03: with experimental off or on (system service --experimental), the
/// Docker-Experimental header, GET /version (`Experimental` present only when
/// on; Components[0].Details.Experimental) and GET /info ExperimentalBuild
/// all report that flag.
#[test]
fn a03_prop_experimental_follows_the_daemon_flag() {
    isolated("api::bug_pbt::a03_prop_experimental_follows_the_daemon_flag", || {
        check(64, prop::collection::vec((any::<bool>(), 0usize..3), 1..6), |steps| {
            let mut c = Client::new(fresh_state());
            for (on, which) in steps {
                cli::EXPERIMENTAL.store(on, std::sync::atomic::Ordering::Relaxed);
                match which {
                    0 => {
                        let r = c.call("GET", "/version", "");
                        prop_assert_eq!(r.header("docker-experimental"), Some(if on { "true" } else { "false" }));
                        let v = r.json();
                        prop_assert_eq!(v.get("Experimental").cloned(), if on { Some(json!(true)) } else { None });
                        prop_assert_eq!(&v["Components"][0]["Details"]["Experimental"], &json!(on.to_string()));
                    }
                    1 => {
                        let r = c.call("GET", "/info", "");
                        prop_assert_eq!(r.status, 200);
                        prop_assert_eq!(r.header("docker-experimental"), Some(if on { "true" } else { "false" }));
                        prop_assert_eq!(&r.json()["ExperimentalBuild"], &json!(on));
                    }
                    _ => {
                        let r = c.call("GET", "/_ping", "");
                        prop_assert_eq!(r.header("docker-experimental"), Some(if on { "true" } else { "false" }));
                    }
                }
            }
            Ok(())
        });
    });
}

/// A-03: a daemon started without --experimental reports false everywhere.
#[test]
fn a03_example_default_daemon_is_not_experimental() {
    isolated("api::bug_pbt::a03_example_default_daemon_is_not_experimental", || {
        let mut c = Client::new(fresh_state());
        let r = c.call("GET", "/version", "");
        assert_eq!(r.header("docker-experimental"), Some("false"));
        assert!(r.json().get("Experimental").is_none());
        assert_eq!(c.call("GET", "/info", "").json()["ExperimentalBuild"], false);
    });
}

// ---------------------------------------------------------------- A-04 / A-05

#[derive(Debug, Clone)]
enum Op {
    HeadArchiveMissing(String),
    HeadSwarmUnknown(String),
    HeadPing,
    GetPing,
    GetVersion,
    GetMissingContainer(String),
    EventsBounded,
    ContainersJson,
}

impl Op {
    fn request(&self) -> (&'static str, String) {
        match self {
            Op::HeadArchiveMissing(id) => ("HEAD", format!("/v1.47/containers/{}/archive?path=/etc", id)),
            Op::HeadSwarmUnknown(w) => ("HEAD", format!("/swarm/{}", w)),
            Op::HeadPing => ("HEAD", "/_ping".into()),
            Op::GetPing => ("GET", "/_ping".into()),
            Op::GetVersion => ("GET", "/version".into()),
            Op::GetMissingContainer(id) => ("GET", format!("/containers/{}/json", id)),
            Op::EventsBounded => ("GET", "/events?since=1&until=2".into()),
            Op::ContainersJson => ("GET", "/containers/json?all=1".into()),
        }
    }
    fn status(&self) -> u16 {
        match self {
            Op::HeadArchiveMissing(_) | Op::HeadSwarmUnknown(_) | Op::GetMissingContainer(_) => 404,
            _ => 200,
        }
    }
}

fn missing_id() -> impl Strategy<Value = String> {
    "[a-z][a-z0-9]{2,10}".prop_map(|s| format!("nope-{}", s))
}

fn head_op() -> impl Strategy<Value = Op> {
    prop_oneof![
        missing_id().prop_map(Op::HeadArchiveMissing),
        word().prop_map(Op::HeadSwarmUnknown),
        Just(Op::HeadPing),
        Just(Op::GetPing),
        missing_id().prop_map(Op::GetMissingContainer),
    ]
}

/// A-04: HEAD requests whose handler fails (missing container archive, unknown
/// swarm path) are answered without a body, so pipelined responses on a
/// keep-alive connection stay in sync: every response parses with the HEAD
/// framing rule and carries the expected status, and a final ping answers OK.
#[test]
fn a04_prop_failed_head_requests_have_no_body_on_the_wire() {
    isolated("api::bug_pbt::a04_prop_failed_head_requests_have_no_body_on_the_wire", || {
        check(96, prop::collection::vec(head_op(), 1..8), |ops| {
            let mut c = Client::new(fresh_state());
            let mut raw = String::new();
            for op in &ops {
                let (m, t) = op.request();
                raw.push_str(&raw_request(m, &t, ""));
            }
            raw.push_str(&raw_request("GET", "/_ping", ""));
            c.w.write_all(raw.as_bytes()).unwrap();
            for op in &ops {
                let (m, t) = op.request();
                let r = read_resp(&mut c.r, m == "HEAD").map_err(|e| TestCaseError::fail(format!("after {} {}: {}", m, t, e)))?;
                let r = r.ok_or_else(|| TestCaseError::fail(format!("closed after {} {}", m, t)))?;
                prop_assert_eq!(r.status, op.status(), "{} {}", m, t);
                if m == "HEAD" {
                    prop_assert!(r.header("content-length").is_none_or(|l| l == "0") || r.status == 200, "{} {} announced a body: {:?}", m, t, r.headers);
                }
            }
            let last = read_resp(&mut c.r, false).map_err(|e| TestCaseError::fail(format!("final ping: {}", e)))?;
            let last = last.ok_or_else(|| TestCaseError::fail("closed before final ping"))?;
            prop_assert_eq!((last.status, last.body.as_slice()), (200, b"OK".as_slice()));
            Ok(())
        });
    });
}

/// A-04: the commit's case, HEAD of a missing container's archive.
#[test]
fn a04_example_head_archive_of_missing_container() {
    isolated("api::bug_pbt::a04_example_head_archive_of_missing_container", || {
        let mut c = Client::new(fresh_state());
        c.w.write_all((raw_request("HEAD", "/containers/nope/archive?path=/", "") + &raw_request("GET", "/_ping", "")).as_bytes()).unwrap();
        assert_eq!(read_resp(&mut c.r, true).unwrap().unwrap().status, 404);
        let ping = read_resp(&mut c.r, false).unwrap().unwrap();
        assert_eq!((ping.status, ping.body.as_slice()), (200, b"OK".as_slice()));
    });
}

/// A-04 (general form): RFC 9110 §9.3.2 forbids a body in *any* HEAD response.
#[test]
fn a04_prop_every_head_response_has_no_body_on_the_wire() {
    isolated("api::bug_pbt::a04_prop_every_head_response_has_no_body_on_the_wire", || {
        let path = prop_oneof![
            word().prop_map(|w| format!("/{}", w)),
            word().prop_map(|w| format!("/images/x/{}", w)),
            word().prop_map(|w| format!("/plugins/x/{}", w)),
            Just("/v1.12/_ping".to_string()),
            Just("/v1.99/_ping".to_string()),
            Just("/containers/json".to_string()),
            missing_id().prop_map(|id| format!("/containers/{}/archive?path=/", id)),
        ];
        check(64, prop::collection::vec(path, 1..5), |paths| {
            let mut c = Client::new(fresh_state());
            let mut raw = String::new();
            for p in &paths {
                raw.push_str(&raw_request("HEAD", p, ""));
            }
            raw.push_str(&raw_request("GET", "/_ping", ""));
            c.w.write_all(raw.as_bytes()).unwrap();
            for p in &paths {
                read_resp(&mut c.r, true).map_err(|e| TestCaseError::fail(format!("after HEAD {}: {}", p, e)))?.ok_or_else(|| TestCaseError::fail(format!("closed after HEAD {}", p)))?;
            }
            let last = read_resp(&mut c.r, false).map_err(|e| TestCaseError::fail(format!("final ping after {:?}: {}", paths, e)))?;
            let last = last.ok_or_else(|| TestCaseError::fail("closed before final ping"))?;
            prop_assert_eq!((last.status, last.body.as_slice()), (200, b"OK".as_slice()), "after {:?}", paths);
            Ok(())
        });
    });
}

fn conn_op() -> impl Strategy<Value = Op> {
    prop_oneof![
        Just(Op::GetPing),
        Just(Op::HeadPing),
        Just(Op::GetVersion),
        Just(Op::EventsBounded),
        Just(Op::ContainersJson),
        missing_id().prop_map(Op::GetMissingContainer),
        missing_id().prop_map(Op::HeadArchiveMissing),
    ]
}

/// A-05: a server that closes a connection after a response announces it
/// with `Connection: close` (RFC 9112 §9.6). A client that reuses every
/// connection not so marked always gets an answer to its next request, and
/// a connection marked close is really closed.
#[test]
fn a05_prop_connections_close_only_when_announced() {
    isolated("api::bug_pbt::a05_prop_connections_close_only_when_announced", || {
        check(64, prop::collection::vec(conn_op(), 1..8), |ops| {
            let st = fresh_state();
            let mut c = Client::new(st.clone());
            for (i, op) in ops.iter().chain(std::iter::once(&Op::GetPing)).enumerate() {
                let (m, t) = op.request();
                c.send(m, &t, "").map_err(|e| TestCaseError::fail(format!("request {} {} {} on a connection not marked close: {}", i, m, t, e)))?;
                let r = read_resp(&mut c.r, m == "HEAD").map_err(|e| TestCaseError::fail(format!("{} {}: {}", m, t, e)))?;
                let r = r.ok_or_else(|| TestCaseError::fail(format!("request {} {} {}: server closed a connection whose last response did not say Connection: close", i, m, t)))?;
                prop_assert_eq!(r.status, op.status(), "{} {}", m, t);
                if r.closes() {
                    let mut probe = [0u8; 1];
                    prop_assert_eq!(c.r.read(&mut probe).unwrap_or(0), 0, "{} {} said close but kept the connection open", m, t);
                    c = Client::new(st.clone());
                }
            }
            Ok(())
        });
    });
}

/// A-05: a streamed (chunked) response ends with a close; it must say so.
#[test]
fn a05_example_events_stream_announces_close() {
    isolated("api::bug_pbt::a05_example_events_stream_announces_close", || {
        let mut c = Client::new(fresh_state());
        let r = c.call("GET", "/events?since=1&until=2", "");
        assert!(r.closes(), "{:?}", r.headers);
    });
}

// ---------------------------------------------------------------- A-20

fn exec_user() -> impl Strategy<Value = Option<String>> {
    prop_oneof![Just(None), Just(Some(String::new())), "[a-z0-9:]{1,8}".prop_map(Some)]
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 128, ..ProptestConfig::default() })]

    /// A-20: GET /exec/{id}/json has `ProcessConfig.user` exactly when the exec
    /// was created with a non-empty user (moby: omitempty), with that value.
    #[test]
    fn a20_prop_exec_inspect_user_is_omitempty(
        users in prop::collection::vec((exec_user(), prop::collection::vec("[a-z]{1,5}", 1..3), any::<bool>()), 1..5),
    ) {
        let st = fresh_state();
        let mut ids = Vec::new();
        for (i, (user, cmd, tty)) in users.iter().enumerate() {
            let id = format!("{:064x}", i + 1);
            let opts = ExecOpts { cmd: cmd.clone(), tty: *tty, user: user.clone(), ..Default::default() };
            st.execs.lock().unwrap().insert(id.clone(), ExecRecord { container: "c".repeat(64), opts, running: false, exit_code: None, pid: 0, pty: None });
            ids.push(id);
        }
        let mut c = Client::new(st);
        for (id, (user, cmd, _)) in ids.iter().zip(&users) {
            let v = c.call("GET", &format!("/exec/{}/json", id), "").json();
            let pc = v["ProcessConfig"].as_object().cloned().unwrap_or_default();
            let want = user.as_ref().filter(|u| !u.is_empty()).map(|u| json!(u));
            prop_assert_eq!(pc.get("user").cloned(), want, "user {:?}", user);
            prop_assert_eq!(&pc["entrypoint"], &json!(cmd[0]));
        }
    }
}

/// A-20: an exec without a user has no `user` key.
#[test]
fn a20_example_no_user_key() {
    let st = fresh_state();
    st.execs.lock().unwrap().insert("e1".into(), ExecRecord { container: "c".into(), opts: ExecOpts { cmd: vec!["true".into()], ..Default::default() }, running: false, exit_code: None, pid: 0, pty: None });
    let v = Client::new(st).call("GET", "/exec/e1/json", "").json();
    assert!(v["ProcessConfig"].get("user").is_none(), "{}", v);
}

// ---------------------------------------------------------------- A-25

/// A request reaching one of the "unknown route" arms: the main router, the
/// image router, the plugin router or the swarm router.
fn unknown_route() -> impl Strategy<Value = (String, String)> {
    let method = prop::sample::select(vec!["GET", "POST", "PUT", "DELETE", "PATCH"]);
    let no_delete = prop::sample::select(vec!["GET", "POST", "PUT", "PATCH"]);
    prop_oneof![
        (method.clone(), prop::collection::vec(word(), 1..3)).prop_map(|(m, ws)| (m.to_string(), format!("/{}", ws.join("/")))),
        (Just("PATCH"), word(), word()).prop_map(|(m, a, b)| (m.to_string(), format!("/containers/{}/{}", a, b))),
        (no_delete.clone(), word(), word()).prop_map(|(m, a, b)| (m.to_string(), format!("/images/{}/{}", a, b))),
        (no_delete, word(), word()).prop_map(|(m, a, b)| (m.to_string(), format!("/plugins/{}/{}", a, b))),
        (method, word()).prop_map(|(m, a)| (m.to_string(), format!("/swarm/{}", a))),
        (Just("PATCH"), word(), word()).prop_map(|(m, a, b)| (m.to_string(), format!("/tasks/{}/{}", a, b))),
    ]
}

/// A-25: every unknown route answers 404 with exactly Docker's message
/// "page not found", with or without a version prefix.
#[test]
fn a25_prop_unknown_routes_say_page_not_found() {
    isolated("api::bug_pbt::a25_prop_unknown_routes_say_page_not_found", || {
        check(128, (unknown_route(), any::<bool>()), |((m, path), versioned)| {
            let mut c = Client::new(fresh_state());
            let target = if versioned { format!("/v1.47{}", path) } else { path.clone() };
            let r = c.call(&m, &target, "");
            prop_assert_eq!(r.status, 404, "{} {}", m, target);
            prop_assert_eq!(&r.json(), &json!({"message": "page not found"}), "{} {}", m, target);
            Ok(())
        });
    });
}

/// A-25: the commit's case.
#[test]
fn a25_example_unknown_path() {
    isolated("api::bug_pbt::a25_example_unknown_path", || {
        let r = Client::new(fresh_state()).call("GET", "/v1.47/nonexistent", "");
        assert_eq!((r.status, r.json()), (404, json!({"message": "page not found"})));
    });
}

// ---------------------------------------------------------------- F-40

/// Messages that a classifier by wording would map to 404, 409, 400 or 500.
fn misleading_message() -> impl Strategy<Value = String> {
    let word = prop::sample::select(vec!["No such file or directory", "not found", "conflict", "is running", "invalid type: integer", "Invalid", "requires", "is paused", "has active endpoints", "EIO", ""]);
    ("[a-z /.]{0,12}", word, "[a-z ]{0,8}").prop_map(|(a, w, b)| format!("{}{}{}", a, w, b))
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 512, ..ProptestConfig::default() })]

    /// F-40: an error caused by a failed store read is a server failure (500)
    /// whatever its text says and however much context wraps it; a typed
    /// invalid-parameter error is 400 and an HttpError keeps its code.
    #[test]
    fn f40_prop_status_follows_the_error_type_not_its_text(
        msg in misleading_message(),
        ctx in prop::collection::vec(misleading_message(), 0..3),
        kind in 0usize..3,
        code in prop::sample::select(vec![401u16, 403, 404, 409, 503]),
    ) {
        let (mut e, want) = match kind {
            0 => (anyhow::Error::new(crate::errdefs::StoreReadError(msg.clone())), 500),
            1 => (crate::errdefs::invalid_parameter(msg.clone()), 400),
            _ => (anyhow::Error::new(HttpError(code, msg.clone())), code),
        };
        for c in &ctx {
            e = e.context(c.clone());
        }
        prop_assert_eq!(status_of(&e), want, "{:#}", e);
        // A store read failure is also 500 as context over an io/parse error.
        let parse = serde_json::from_str::<Value>("{\"id\": ").unwrap_err();
        let wrapped = anyhow::Error::new(parse).context(crate::errdefs::StoreReadError(msg.clone()));
        prop_assert_eq!(status_of(&wrapped), 500, "{:#}", wrapped);
    }
}

/// F-40: a corrupt or unreadable container record answers 500 (by ID and by
/// name), while an unknown reference stays 404 and a healthy record 200.
/// Generated: whether the record is corrupt and how (one record per case, in
/// a store emptied before each case).
#[test]
fn f40_prop_store_read_failures_are_500_and_misses_404() {
    isolated("api::bug_pbt::f40_prop_store_read_failures_are_500_and_misses_404", || {
        let corruption = prop::sample::select(vec![
            "{broken",
            "{\"id\": 5}",
            "{\"id\": \"No such container\", \"name\": 7}",
            "",
            "DIR",
        ]);
        let n = std::sync::atomic::AtomicUsize::new(0);
        check(32, (prop::option::of(corruption), any::<bool>()), |(bad, versioned)| {
            let i = n.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let _ = std::fs::remove_dir_all(container::containers_root());
            let mut c = Client::new(fresh_state());
            let mut ctr = Container { id: format!("{:064x}", i + 1), name: format!("f40-{}", i), created: 1, ..Default::default() };
            ctr.create().unwrap();
            let config = ctr.dir().join("config.json");
            match bad {
                Some("DIR") => {
                    std::fs::remove_file(&config).unwrap();
                    std::fs::create_dir(&config).unwrap();
                }
                Some(text) => std::fs::write(&config, text).unwrap(),
                None => {}
            }
            let want = if bad.is_some() { 500 } else { 200 };
            let v = if versioned { "/v1.47" } else { "" };
            for target in [format!("{}/containers/{}/json", v, ctr.id), format!("{}/containers/{}/json", v, ctr.name)] {
                let r = c.call("GET", &target, "");
                prop_assert_eq!(r.status, want, "{} ({:?}) -> {}", target, bad, String::from_utf8_lossy(&r.body));
            }
            // An unknown reference is a 404 while the store is readable (with an
            // unreadable record the store cannot prove absence).
            if bad.is_none() {
                let r = c.call("GET", &format!("{}/containers/nope-{}/json", v, i), "");
                prop_assert_eq!(r.status, 404);
            }
            Ok(())
        });
    });
}

/// F-40: a corrupt config.json is a 500, not "No such container".
#[test]
fn f40_example_corrupt_record_is_500() {
    isolated("api::bug_pbt::f40_example_corrupt_record_is_500", || {
        let mut ctr = Container { id: format!("{:064x}", 7), name: "corrupt".into(), created: 1, ..Default::default() };
        ctr.create().unwrap();
        std::fs::write(ctr.dir().join("config.json"), "{broken").unwrap();
        assert_eq!(Client::new(fresh_state()).call("GET", &format!("/containers/{}/json", ctr.id), "").status, 500);
    });
}

// ---------------------------------------------------------------- D-25

/// One invalid create request per generated case: (which check, free text,
/// number). The text may contain words a message classifier would read as
/// "conflict" or "not found".
fn invalid_create() -> impl Strategy<Value = (usize, String, u16)> {
    let text = prop_oneof![Just("conflict".to_string()), Just("No such".to_string()), Just("is running".to_string()), "[a-z]{1,6}"];
    (0usize..6, text, prop_oneof![1u16..10, 1001u16..2000])
}

fn build_invalid_create((kind, text, weight): &(usize, String, u16)) -> CreateOpts {
    let mut o = CreateOpts::for_image("pbt");
    match kind {
        0 => o.workdir = Some(format!("rel-{}", text)),
        1 => o.runtime = format!("rt-{}", text.replace(' ', "-")),
        2 => {
            o.spec.restart_policy = ["always", "unless-stopped", "on-failure"][text.len() % 3].into();
            o.spec.auto_remove = true;
        }
        3 => o.spec.restart_policy = format!("p-{}", text),
        4 => {
            o.publish = vec!["80".into()];
            o.spec.network = format!("container:{}", text.replace(' ', "-"));
        }
        _ => o.spec.blkio_weight = *weight,
    }
    o
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 256, ..ProptestConfig::default() })]

    /// D-25: every daemon-side create check failure is an invalid parameter and
    /// answers 400, whatever its wording (`--rm` with a restart policy used to
    /// be 409 because its text contains "conflict").
    #[test]
    fn d25_prop_create_validation_failures_are_400(case in invalid_create()) {
        let o = build_invalid_create(&case);
        let e = crate::ops::validate_create(&o).expect_err("generated request is invalid");
        prop_assert_eq!(status_of(&e), 400, "{:#}", e);
    }
}

/// D-25: AutoRemove with RestartPolicy always.
#[test]
fn d25_example_autoremove_with_restart_is_400() {
    let mut o = CreateOpts::for_image("alpine");
    o.spec.auto_remove = true;
    o.spec.restart_policy = "always".into();
    assert_eq!(status_of(&crate::ops::validate_create(&o).unwrap_err()), 400);
}

// ---------------------------------------------------------------- D-28 / D-29

/// A reference to an image that is not in the store, and Docker's familiar
/// form of it (docker.io/ and library/ dropped, `:latest` added when there is
/// neither tag nor digest).
fn missing_ref() -> impl Strategy<Value = (String, String)> {
    let name = "[a-z][a-z0-9]{2,7}";
    let tag = "[a-z0-9][a-z0-9.]{0,5}";
    prop_oneof![
        name.prop_map(|n| (n.clone(), format!("{}:latest", n))),
        (name, tag).prop_map(|(n, t)| (format!("{}:{}", n, t), format!("{}:{}", n, t))),
        name.prop_map(|n| (format!("library/{}", n), format!("{}:latest", n))),
        (name, tag).prop_map(|(n, t)| (format!("docker.io/library/{}:{}", n, t), format!("{}:{}", n, t))),
        (name, name).prop_map(|(u, n)| (format!("docker.io/{}/{}", u, n), format!("{}/{}:latest", u, n))),
        (name, name).prop_map(|(u, n)| (format!("{}/{}", u, n), format!("{}/{}:latest", u, n))),
        name.prop_map(|n| (format!("localhost:5000/{}", n), format!("localhost:5000/{}:latest", n))),
        (name, "[0-9a-f]{64}").prop_map(|(n, d)| (format!("{}@sha256:{}", n, d), format!("{}@sha256:{}", n, d))),
    ]
}

/// D-28: `run|create --pull never` and `POST /containers/create` name a
/// missing image the same way, in Docker's familiar form.
#[test]
fn d28_prop_missing_image_named_alike_by_cli_and_api() {
    isolated("api::bug_pbt::d28_prop_missing_image_named_alike_by_cli_and_api", || {
        check(128, missing_ref(), |(r, familiar)| {
            let want = format!("No such image: {}", familiar);
            let cli = ops::ensure_image(&r, "never", None, &mut io::sink()).expect_err("missing image");
            prop_assert_eq!(runtime::error_message(&cli), want.clone(), "cli {}", r);
            let api = Client::new(fresh_state()).call("POST", "/v1.47/containers/create", &json!({"Image": r}).to_string());
            prop_assert_eq!(api.status, 404, "api {}", r);
            prop_assert_eq!(&api.json()["message"], &json!(want), "api {}", r);
            Ok(())
        });
    });
}

/// D-28: the commit's case.
#[test]
fn d28_example_nosuch_gets_latest() {
    isolated("api::bug_pbt::d28_example_nosuch_gets_latest", || {
        let e = ops::ensure_image("nosuch", "never", None, &mut io::sink()).unwrap_err();
        assert_eq!(e.to_string(), "No such image: nosuch:latest");
    });
}

/// Imports a one-file image as `pbt:latest` into the isolated store.
fn import_small_image() {
    let dir = std::env::temp_dir().join(format!("fast-docker-api-pbt-img-{}", util::random_id()));
    std::fs::create_dir_all(&dir).unwrap();
    let tar_path = dir.join("rootfs.tar");
    {
        let mut b = tar::Builder::new(std::fs::File::create(&tar_path).unwrap());
        let mut d = tar::Header::new_gnu();
        d.set_entry_type(tar::EntryType::Directory);
        d.set_size(0);
        d.set_mode(0o755);
        d.set_mtime(1);
        d.set_uid(0);
        d.set_gid(0);
        d.set_cksum();
        b.append_data(&mut d, "etc/", io::empty()).unwrap();
        let mut h = tar::Header::new_gnu();
        h.set_mtime(1);
        h.set_uid(0);
        h.set_gid(0);
        h.set_size(3);
        h.set_mode(0o644);
        h.set_cksum();
        b.append_data(&mut h, "etc/hello", &b"hi\n"[..]).unwrap();
        b.finish().unwrap();
    }
    crate::transfer::import(&tar_path.to_string_lossy(), Some("pbt:latest"), &[], None).unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}

/// An API create body with exactly one invalid setting: (which, free text).
fn invalid_setting() -> impl Strategy<Value = (usize, String)> {
    (0usize..6, "[a-z]{1,6}".prop_filter("a valid restart policy", |t| !["no", "always"].contains(&t.as_str())))
}

fn invalid_body(image: &str, (kind, text): &(usize, String)) -> Value {
    let mut b = json!({"Image": image, "HostConfig": {}});
    match kind {
        0 => b["WorkingDir"] = json!(format!("rel/{}", text)),
        1 => b["HostConfig"]["RestartPolicy"] = json!({"Name": text}),
        2 => b["HostConfig"] = json!({"AutoRemove": true, "RestartPolicy": {"Name": "always"}}),
        3 => b["HostConfig"]["Runtime"] = json!(format!("rt-{}", text)),
        4 => b["HostConfig"] = json!({"NetworkMode": format!("container:{}", text), "PortBindings": {"80/tcp": [{"HostPort": "8080"}]}}),
        _ => b["HostConfig"]["BlkioWeight"] = json!(1001 + text.len()),
    }
    b
}

/// D-29: settings are checked before the image is looked up (moby's
/// verifyContainerSettings), so a create request with an invalid setting is
/// answered 400 with the same message whether or not its image exists.
#[test]
fn d29_prop_invalid_settings_win_over_missing_image() {
    isolated("api::bug_pbt::d29_prop_invalid_settings_win_over_missing_image", || {
        import_small_image();
        check(64, (invalid_setting(), missing_ref()), |(setting, (missing, _))| {
            let mut c = Client::new(fresh_state());
            let present = c.call("POST", "/v1.47/containers/create", &invalid_body("pbt:latest", &setting).to_string());
            let absent = c.call("POST", "/v1.47/containers/create", &invalid_body(&missing, &setting).to_string());
            prop_assert_eq!(present.status, 400, "{}", String::from_utf8_lossy(&present.body));
            prop_assert_eq!(absent.status, 400, "{} {}", missing, String::from_utf8_lossy(&absent.body));
            prop_assert_eq!(present.json()["message"].clone(), absent.json()["message"].clone());
            Ok(())
        });
    });
}

/// G-86: a create request without a command, of its own or of the image, is the
/// client's error (moby wraps `mergeAndVerifyConfig` in `InvalidParameter`).
#[test]
fn g86_prop_a_create_without_a_command_is_a_client_error() {
    isolated("api::bug_pbt::g86_prop_a_create_without_a_command_is_a_client_error", || {
        import_small_image();
        let argv = |word: &'static str| prop_oneof![Just(Value::Null), Just(json!([])), Just(json!([word])), Just(json!([word, "-x"]))];
        check(32, (prop_oneof![argv("/ep"), Just(json!([""]))], argv("/cmd")), |(entrypoint, cmd)| {
            let some = |v: &Value| v.as_array().is_some_and(|a| a.iter().any(|w| w != ""));
            let r = Client::new(fresh_state()).call("POST", "/v1.47/containers/create", &json!({"Image": "pbt:latest", "Entrypoint": entrypoint, "Cmd": cmd, "HostConfig": {"NetworkMode": "none"}}).to_string());
            if some(&entrypoint) || some(&cmd) {
                prop_assert_eq!(r.status, 201, "{}", String::from_utf8_lossy(&r.body));
            } else {
                prop_assert_eq!(r.status, 400, "{}", String::from_utf8_lossy(&r.body));
                prop_assert_eq!(r.json()["message"].clone(), "no command specified");
            }
            Ok(())
        });
    });
}

/// D-29: a relative WorkingDir with a missing image.
#[test]
fn d29_example_relative_workdir_and_missing_image() {
    isolated("api::bug_pbt::d29_example_relative_workdir_and_missing_image", || {
        let r = Client::new(fresh_state()).call("POST", "/containers/create", r#"{"Image":"nosuch","WorkingDir":"rel"}"#);
        assert_eq!(r.status, 400, "{}", String::from_utf8_lossy(&r.body));
    });
}
