use crate::cli;
use crate::filters::{self, Filters};
use crate::container::{self, Container};
use crate::exec::{self, ExecIo, ExecOpts};
use crate::image;
use crate::inspect;
use crate::logs;
use crate::network;
use crate::ops::{self, CreateOpts};
use crate::reference::Reference;
use crate::runtime;
use crate::shim;
use crate::util;
use anyhow::{anyhow, bail, Context, Result};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::unix::io::{AsRawFd, FromRawFd, IntoRawFd};
use std::os::unix::net::{UnixListener, UnixStream};
use std::sync::{Arc, Mutex};
use std::time::Duration;

struct Request {
    method: String,
    path: String,
    query: Vec<(String, String)>,
    headers: HashMap<String, String>,
    version: Option<(u32, u32)>,
}

impl Request {
    fn q(&self, k: &str) -> Option<&str> {
        self.query.iter().rev().find(|(key, _)| key == k).map(|(_, v)| v.as_str())
    }
    fn qbool(&self, k: &str) -> bool {
        matches!(self.q(k), Some("1") | Some("true") | Some("True"))
    }
    fn wants_upgrade(&self) -> bool {
        self.headers.contains_key("upgrade")
    }
}

/// `POST /commit?pause=`: moby pauses when the value is absent or empty
/// (API >= 1.13); otherwise only 0/no/false/none (any case) turn it off.
fn commit_pause(v: Option<&str>) -> bool {
    match v {
        None | Some("") => true,
        Some(v) => !matches!(v.to_ascii_lowercase().as_str(), "0" | "no" | "false" | "none"),
    }
}

#[derive(Debug)]
struct HttpError(u16, String);

impl std::fmt::Display for HttpError {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        write!(f, "{}", self.1)
    }
}

impl std::error::Error for HttpError {}

fn not_found(msg: impl Into<String>) -> anyhow::Error {
    anyhow::Error::new(HttpError(404, msg.into()))
}

pub(crate) fn status_of(e: &anyhow::Error) -> u16 {
    if let Some(h) = e.downcast_ref::<HttpError>() {
        return h.0;
    }
    if e.downcast_ref::<crate::errdefs::InvalidParameter>().is_some() {
        return 400;
    }
    if e.downcast_ref::<crate::errdefs::StoreReadError>().is_some() {
        return 500;
    }
    if let Some(h) = e.downcast_ref::<crate::swarm::SwarmError>() {
        return h.0;
    }
    let m = runtime::error_message(e);
    if m.contains("No such") || m.contains("not found") || m.contains("no such") {
        404
    } else if m.contains("onflict") || m.contains("already in use") || m.contains("is running") || m.contains("is not running") || m.contains("is in use") || m.contains("is paused") || m.contains("has active endpoints") {
        409
    } else if m.contains("invalid") || m.contains("Invalid") || m.contains("requires") {
        400
    } else {
        500
    }
}

fn reason(code: u16) -> &'static str {
    match code {
        200 => "OK",
        201 => "Created",
        204 => "No Content",
        304 => "Not Modified",
        400 => "Bad Request",
        403 => "Forbidden",
        404 => "Not Found",
        409 => "Conflict",
        _ => "Internal Server Error",
    }
}

fn url_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'+' => out.push(b' '),
            b'%' if i + 2 < b.len() => {
                if let Ok(v) = u8::from_str_radix(&s[i + 1..i + 3], 16) {
                    out.push(v);
                    i += 3;
                    continue;
                }
                out.push(b'%');
            }
            c => out.push(c),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).to_string()
}

struct Conn {
    reader: BufReader<UnixStream>,
    stream: UnixStream,
    body_used: bool,
    pre: Option<Vec<u8>>,
    head: bool,
}

impl Conn {
    fn read_request(&mut self) -> Result<Option<Request>> {
        let mut line = String::new();
        if self.reader.read_line(&mut line)? == 0 {
            return Ok(None);
        }
        let line = line.trim_end().to_string();
        if line.is_empty() {
            return self.read_request();
        }
        let mut parts = line.split_whitespace();
        let method = parts.next().unwrap_or_default().to_string();
        let target = parts.next().unwrap_or_default().to_string();
        self.head = method == "HEAD";
        let mut headers = HashMap::new();
        loop {
            let mut h = String::new();
            if self.reader.read_line(&mut h)? == 0 {
                break;
            }
            let h = h.trim_end();
            if h.is_empty() {
                break;
            }
            if let Some((k, v)) = h.split_once(':') {
                headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
            }
        }
        let (path, qs) = target.split_once('?').unwrap_or((&target, ""));
        let query: Vec<(String, String)> = qs
            .split('&')
            .filter(|s| !s.is_empty())
            .map(|kv| {
                let (k, v) = kv.split_once('=').unwrap_or((kv, ""));
                (url_decode(k), url_decode(v))
            })
            .collect();
        let mut path = path.to_string();
        let mut version = None;
        if let Some(rest) = path.strip_prefix("/v") {
            let end = rest.find('/').unwrap_or(rest.len());
            if let Some((major, minor)) = rest[..end].split_once('.') {
                if let (Ok(major), Ok(minor)) = (major.parse::<u32>(), minor.parse::<u32>()) {
                    version = Some((major, minor));
                    path = rest[end..].to_string();
                }
            }
        }
        Ok(Some(Request { method, path, query, headers, version }))
    }

    fn body_reader<'a>(&'a mut self, req: &Request) -> Box<dyn Read + 'a> {
        if self.body_used {
            return Box::new(io::empty());
        }
        self.body_used = true;
        if let Some(b) = self.pre.take() {
            return Box::new(io::Cursor::new(b));
        }
        if req.headers.get("transfer-encoding").map(|t| t.contains("chunked")).unwrap_or(false) {
            Box::new(ChunkedReader { inner: &mut self.reader, remaining: 0, done: false })
        } else {
            let len: u64 = req.headers.get("content-length").and_then(|l| l.parse().ok()).unwrap_or(0);
            Box::new((&mut self.reader).take(len))
        }
    }

    fn body(&mut self, req: &Request) -> Result<Vec<u8>> {
        let mut v = Vec::new();
        self.body_reader(req).read_to_end(&mut v)?;
        Ok(v)
    }

    fn body_json(&mut self, req: &Request) -> Result<Value> {
        let b = self.body(req)?;
        if b.is_empty() {
            return Ok(Value::Null);
        }
        serde_json::from_slice(&b).map_err(|e| anyhow::Error::new(HttpError(400, format!("invalid JSON body: {}", e))))
    }

    fn send(&mut self, code: u16, ctype: &str, body: &[u8], extra: &[(&str, &str)]) -> Result<()> {
        self.send_head(code, ctype, body.len() as u64, extra)?;
        if !self.head {
            self.stream.write_all(body)?;
        }
        Ok(())
    }

    fn send_file(&mut self, ctype: &str, path: &std::path::Path, extra: &[(&str, &str)]) -> Result<()> {
        let file = std::fs::File::open(path)?;
        let len = file.metadata()?.len();
        self.send_head(200, ctype, len, extra)?;
        let sent = io::copy(&mut file.take(len), &mut self.stream)?;
        if sent != len {
            self.stream.shutdown(std::net::Shutdown::Both)?;
            bail!("sent {} of {} bytes of {}", sent, len, path.display());
        }
        Ok(())
    }

    fn send_head(&mut self, code: u16, ctype: &str, len: u64, extra: &[(&str, &str)]) -> Result<()> {
        let mut head = format!(
            "HTTP/1.1 {} {}\r\nApi-Version: {}\r\nDocker-Experimental: {}\r\nOstype: linux\r\nServer: fast-docker/{}\r\nContent-Length: {}\r\n",
            code,
            reason(code),
            cli::API_VERSION,
            cli::experimental(),
            cli::VERSION,
            len
        );
        if !ctype.is_empty() {
            head.push_str(&format!("Content-Type: {}\r\n", ctype));
        }
        for (k, v) in extra {
            head.push_str(&format!("{}: {}\r\n", k, v));
        }
        head.push_str("\r\n");
        self.stream.write_all(head.as_bytes())?;
        Ok(())
    }

    fn json(&mut self, code: u16, v: &Value) -> Result<()> {
        let mut b = serde_json::to_vec(v)?;
        b.push(b'\n');
        self.send(code, "application/json", &b, &[])
    }

    fn empty(&mut self, code: u16) -> Result<()> {
        self.send(code, "", &[], &[])
    }

    fn error(&mut self, code: u16, msg: &str) -> Result<()> {
        self.json(code, &json!({ "message": msg }))
    }

    fn start_stream(&mut self, ctype: &str) -> Result<()> {
        let head = format!(
            "HTTP/1.1 200 OK\r\nApi-Version: {}\r\nOstype: linux\r\nContent-Type: {}\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n",
            cli::API_VERSION,
            ctype
        );
        self.stream.write_all(head.as_bytes())?;
        Ok(())
    }

    fn chunk(&mut self, data: &[u8]) -> io::Result<()> {
        if data.is_empty() {
            return Ok(());
        }
        self.stream.write_all(format!("{:x}\r\n", data.len()).as_bytes())?;
        self.stream.write_all(data)?;
        self.stream.write_all(b"\r\n")?;
        self.stream.flush()
    }

    fn end_stream(&mut self) -> Result<()> {
        self.stream.write_all(b"0\r\n\r\n")?;
        Ok(())
    }

    fn hijack(&mut self, req: &Request) -> Result<(Box<dyn Read + Send>, UnixStream)> {
        let proto = req.headers.get("upgrade").map(|s| s.as_str()).unwrap_or("h2c");
        self.stream.write_all(format!("HTTP/1.1 101 Switching Protocols\r\nConnection: Upgrade\r\nUpgrade: {}\r\n\r\n", proto).as_bytes())?;
        let buffered = io::Cursor::new(self.reader.buffer().to_vec());
        let r = BufReader::with_capacity(64 * 1024, buffered.chain(self.stream.try_clone()?));
        Ok((Box::new(r), self.stream.try_clone()?))
    }

    fn upgrade(&mut self, req: &Request, ctype: &str) -> Result<()> {
        let head = if req.wants_upgrade() {
            format!("HTTP/1.1 101 UPGRADED\r\nContent-Type: {}\r\nConnection: Upgrade\r\nUpgrade: tcp\r\nApi-Version: {}\r\n\r\n", ctype, cli::API_VERSION)
        } else {
            format!("HTTP/1.1 200 OK\r\nContent-Type: {}\r\nApi-Version: {}\r\n\r\n", ctype, cli::API_VERSION)
        };
        self.stream.write_all(head.as_bytes())?;
        Ok(())
    }
}

struct ChunkedReader<'a, R: BufRead> {
    inner: &'a mut R,
    remaining: usize,
    done: bool,
}

impl<R: BufRead> Read for ChunkedReader<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.done {
            return Ok(0);
        }
        if self.remaining == 0 {
            let mut line = String::new();
            self.inner.read_line(&mut line)?;
            if line.trim().is_empty() {
                line.clear();
                self.inner.read_line(&mut line)?;
            }
            let size = usize::from_str_radix(line.trim().split(';').next().unwrap_or("0"), 16).unwrap_or(0);
            if size == 0 {
                let mut trailer = String::new();
                self.inner.read_line(&mut trailer)?;
                self.done = true;
                return Ok(0);
            }
            self.remaining = size;
        }
        let n = buf.len().min(self.remaining);
        let n = self.inner.read(&mut buf[..n])?;
        self.remaining -= n;
        if self.remaining == 0 {
            let mut crlf = [0u8; 2];
            self.inner.read_exact(&mut crlf)?;
        }
        Ok(n)
    }
}

struct ExecRecord {
    container: String,
    opts: ExecOpts,
    running: bool,
    exit_code: Option<i32>,
    pid: i32,
    pty: Option<i32>,
}

#[derive(Default)]
struct State {
    execs: Mutex<HashMap<String, ExecRecord>>,
    pending_attach: Mutex<HashMap<String, usize>>,
}

type Shared = Arc<State>;

static AUTHZ: std::sync::OnceLock<Vec<String>> = std::sync::OnceLock::new();

fn authorize(conn: &mut Conn, req: &Request) -> Result<Option<String>> {
    let plugins = match AUTHZ.get() {
        Some(p) if !p.is_empty() => p,
        _ => return Ok(None),
    };
    let len: usize = req.headers.get("content-length").and_then(|l| l.parse().ok()).unwrap_or(0);
    let is_json = req.headers.get("content-type").map(|t| t.contains("json")).unwrap_or(false);
    let mut body = Vec::new();
    if is_json && len > 0 && len <= 1 << 20 {
        body = conn.body(req)?;
        conn.body_used = false;
        conn.pre = Some(body.clone());
    }
    use base64::Engine;
    let mut headers = serde_json::Map::new();
    for (k, v) in req.headers.iter().filter(|(k, _)| *k != REGISTRY_AUTH) {
        headers.insert(k.clone(), json!(v));
    }
    let uri = if req.query.is_empty() {
        req.path.clone()
    } else {
        format!("{}?{}", req.path, req.query.iter().map(|(k, v)| format!("{}={}", k, v)).collect::<Vec<_>>().join("&"))
    };
    for name in plugins {
        let c = crate::plugins::get(name, "authz")?;
        let mut payload = json!({"User": "", "UserAuthNMethod": "", "RequestMethod": req.method, "RequestURI": uri, "RequestHeaders": headers});
        if !body.is_empty() {
            payload["RequestBody"] = json!(base64::engine::general_purpose::STANDARD.encode(&body));
        }
        let v = c.call("AuthZPlugin.AuthZReq", &payload)?;
        if !v["Allow"].as_bool().unwrap_or(false) {
            return Ok(Some(format!("authorization denied by plugin {}: {}", name, v["Msg"].as_str().unwrap_or_default())));
        }
    }
    Ok(None)
}

pub fn serve_with(path: &str, authz: Vec<String>) -> Result<i32> {
    let _ = AUTHZ.set(authz);
    serve(path)
}

fn server_state() -> Shared {
    static STATE: std::sync::OnceLock<Shared> = std::sync::OnceLock::new();
    STATE
        .get_or_init(|| {
            unsafe {
                libc::signal(libc::SIGPIPE, libc::SIG_IGN);
                libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0);
            }
            std::thread::spawn(|| loop {
                std::thread::sleep(Duration::from_secs(2));
                unsafe {
                    let mut st = 0;
                    while libc::waitpid(-1, &mut st, libc::WNOHANG | libc::__WALL) > 0 {}
                }
            });
            Arc::new(State::default())
        })
        .clone()
}

fn serve_stream(s: UnixStream, st: Shared) {
    std::thread::spawn(move || {
        let reader = match s.try_clone() {
            Ok(r) => BufReader::new(r),
            Err(_) => return,
        };
        let mut conn = Conn { reader, stream: s, body_used: false, pre: None, head: false };
        let _ = handle_conn(&mut conn, &st);
    });
}

pub fn connect_in_process() -> Result<UnixStream> {
    let (client, server) = UnixStream::pair().context("socketpair")?;
    serve_stream(server, server_state());
    Ok(client)
}

pub fn serve(path: &str) -> Result<i32> {
    let path = path.trim_start_matches("unix://");
    let _ = std::fs::remove_file(path);
    if let Some(p) = std::path::Path::new(path).parent() {
        std::fs::create_dir_all(p)?;
    }
    let listener = UnixListener::bind(path).with_context(|| format!("listen on {}", path))?;
    let state = server_state();
    eprintln!("fast-docker API listening on unix://{}", path);
    for s in listener.incoming().flatten() {
        serve_stream(s, state.clone());
    }
    Ok(0)
}

enum Next {
    KeepAlive,
    Close,
}

fn handle_conn(conn: &mut Conn, st: &Shared) -> Result<()> {
    loop {
        let req = match conn.read_request()? {
            Some(r) => r,
            None => return Ok(()),
        };
        conn.body_used = false;
        conn.pre = None;
        if req.path != "/_ping" {
            match authorize(conn, &req) {
                Ok(None) => {}
                Ok(Some(msg)) => {
                    let _ = conn.body(&req);
                    conn.error(403, &msg)?;
                    continue;
                }
                Err(e) => {
                    let _ = conn.body(&req);
                    conn.error(500, &format!("{:#}", e))?;
                    continue;
                }
            }
        }
        match route(conn, &req, st) {
            Ok(Next::KeepAlive) => {}
            Ok(Next::Close) => return Ok(()),
            Err(e) => {
                let code = status_of(&e);
                let msg = runtime::error_message(&e);
                let _ = conn.body(&req);
                if req.method == "HEAD" {
                    conn.send(code, "", b"", &[])?;
                } else {
                    conn.error(code, &msg)?;
                }
            }
        }
    }
}

fn segs(path: &str) -> Vec<String> {
    path.split('/').filter(|s| !s.is_empty()).map(url_decode).collect()
}

fn find_container(name: &str) -> Result<Container> {
    container::find(name).map_err(|e| {
        if e.downcast_ref::<crate::errdefs::ContainerLookupError>().is_some() {
            not_found(format!("No such container: {}", name))
        } else {
            e
        }
    })
}

pub const MIN_API_VERSION: (u32, u32) = (1, 40);

fn api_version() -> (u32, u32) {
    let (a, b) = cli::API_VERSION.split_once('.').expect("API_VERSION is major.minor");
    (a.parse().expect("API_VERSION major"), b.parse().expect("API_VERSION minor"))
}

fn route(conn: &mut Conn, req: &Request, st: &Shared) -> Result<Next> {
    let s = segs(&req.path);
    let sv: Vec<&str> = s.iter().map(|x| x.as_str()).collect();
    let m = req.method.as_str();
    inspect::set_request_api_minor(req.version.map(|v| v.1).unwrap_or(api_version().1));
    if let Some((major, minor)) = req.version {
        let v = format!("{}.{}", major, minor);
        if (major, minor) < MIN_API_VERSION {
            let text = format!("client version {} is too old. Minimum supported API version is {}.{}, please upgrade your client to a newer version\n", v, MIN_API_VERSION.0, MIN_API_VERSION.1);
            conn.send(400, "text/plain; charset=utf-8", text.as_bytes(), &[])?;
            return Ok(Next::KeepAlive);
        }
        if (major, minor) > api_version() {
            conn.error(400, &format!("client version {} is too new. Maximum supported API version is {}", v, cli::API_VERSION))?;
            return Ok(Next::KeepAlive);
        }
    }
    match (m, sv.as_slice()) {
        ("GET" | "HEAD", ["_ping"]) => {
            conn.send(200, "text/plain; charset=utf-8", if m == "HEAD" { b"" } else { b"OK" }, &[("Builder-Version", "2"), ("Cache-Control", "no-cache, no-store, must-revalidate"), ("Pragma", "no-cache")])?;
        }
        ("GET", ["version"]) => conn.json(200, &cli::version_json())?,
        ("GET", ["info"]) => conn.json(200, &cli::info_json()?)?,
        ("GET", ["events"]) => {
            let since = req.q("since").and_then(crate::events::parse_time);
            let until = req.q("until").and_then(crate::events::parse_time);
            let f = crate::events::Filter::new(Filters::from_query(req.q("filters"))?)?;
            conn.start_stream("application/json")?;
            let fd = conn.stream.as_raw_fd();
            let follow = until.map(|u| u > util::now_nanos()).unwrap_or(true);
            crate::events::read(since, until, follow, &f, |ev| !peer_gone(fd) && conn.chunk(format!("{}\n", ev).as_bytes()).is_ok());
            let _ = conn.end_stream();
            return Ok(Next::Close);
        }
        ("GET", ["system", "df"]) => {
            let types: Vec<&str> = req.query.iter().filter(|(k, _)| k.as_str() == "type").map(|(_, v)| v.as_str()).collect();
            let mut df = system_df(&types)?;
            if inspect::api_at_least(52) {
                df_usage(&mut df);
            }
            conn.json(200, &df)?;
        }
        ("POST", ["auth"]) => {
            let body = conn.body_json(req)?;
            let server = body["serveraddress"].as_str().map(String::from).filter(|s| !s.is_empty());
            let user = body["username"].as_str().unwrap_or_default().to_string();
            let pass = body["password"].as_str().unwrap_or_default().to_string();
            let host = server.clone().unwrap_or_else(|| "registry-1.docker.io".into());
            let host = host.trim_start_matches("https://").trim_start_matches("http://").trim_end_matches('/').trim_end_matches("/v1").to_string();
            let host = if host == "index.docker.io" || host == "docker.io" { "registry-1.docker.io".to_string() } else { host };
            let probe = Reference::parse(&format!("{}/library/probe", if host == "registry-1.docker.io" { "docker.io" } else { &host }))?;
            let mut reg = crate::registry::Registry::new(&probe);
            reg.set_basic(Some(crate::registry::encode_basic(&user, &pass)));
            reg.check_login(&host).map_err(|e| anyhow::Error::new(HttpError(401, format!("{:#}", e))))?;
            conn.json(200, &json!({"Status": "Login Succeeded", "IdentityToken": ""}))?;
        }
        ("GET", ["containers", "json"]) => {
            let all = req.qbool("all");
            let filter = filters::ContainerFilter::compile(Filters::from_query(req.q("filters"))?)?;
            let list: Vec<Value> = filter.candidates(all)?
                .iter()
                .filter(|c| !crate::managed::is_internal(c))
                .filter(|c| filter.matches(c))
                .map(|c| {
                    let mut v = container_summary(c);
                    if req.qbool("size") {
                        inspect::add_size(c, &mut v);
                    }
                    v
                })
                .collect();
            let limit: usize = req.q("limit").and_then(|l| l.parse().ok()).filter(|l: &usize| *l > 0).unwrap_or(usize::MAX);
            conn.json(200, &Value::Array(list.into_iter().take(limit).collect()))?;
        }
        ("POST", ["containers", "create"]) => {
            let body = conn.body_json(req)?;
            let (c, warnings) = create_from_api(req.q("name"), &body, req.q("platform"))?;
            conn.json(201, &json!({"Id": c.id, "Warnings": warnings}))?;
        }
        ("POST", ["containers", "prune"]) => {
            let (deleted, freed) = ops::prune_containers(&filters::PruneFilter::compile(Filters::from_query(req.q("filters"))?, &[])?)?;
            conn.json(200, &json!({"ContainersDeleted": deleted, "SpaceReclaimed": freed}))?;
        }
        ("GET", ["containers", id, "json"]) => {
            let c = find_container(id)?;
            let mut v = inspect::container(&c);
            if req.qbool("size") {
                inspect::add_size(&c, &mut v);
            }
            conn.json(200, &v)?;
        }
        ("POST", ["containers", id, "update"]) => {
            let c = find_container(id)?;
            let b = conn.body_json(req)?;
            ops::update(&c, &update_from_api(&b))?;
            conn.json(200, &json!({"Warnings": []}))?;
        }
        ("POST", ["containers", id, "checkpoints"]) => {
            let c = find_container(id)?;
            let b = conn.body_json(req)?;
            let name = b["CheckpointID"].as_str().unwrap_or_default().to_string();
            let dir = b["CheckpointDir"].as_str().filter(|d| !d.is_empty()).map(String::from);
            let exit = b["Exit"].as_bool().unwrap_or(true);
            crate::checkpoint::create(&c, &name, dir.as_deref(), !exit)?;
            conn.empty(201)?;
        }
        ("GET", ["containers", id, "checkpoints"]) => {
            let c = find_container(id)?;
            let list: Vec<Value> = crate::checkpoint::list(&c, req.q("dir")).into_iter().map(|m| json!({"Name": m.name})).collect();
            conn.json(200, &Value::Array(list))?;
        }
        ("DELETE", ["containers", id, "checkpoints", name]) => {
            let c = find_container(id)?;
            crate::checkpoint::remove(&c, name, req.q("dir"))?;
            conn.empty(204)?;
        }
        ("POST", ["containers", id, "start"]) if req.q("checkpoint").map(|v| !v.is_empty()).unwrap_or(false) => {
            let c = find_container(id)?;
            ops::start_from_checkpoint(&c, req.q("checkpoint").unwrap_or_default(), req.q("checkpoint-dir"))?;
            conn.empty(204)?;
        }
        ("POST", ["containers", id, "start"]) => {
            let c = find_container(id)?;
            if c.running() {
                conn.empty(304)?;
            } else {
                let waiting = st.pending_attach.lock().unwrap().remove(&c.id).unwrap_or(0);
                ops::start_with_clients(&c, waiting)?;
                conn.empty(204)?;
            }
        }
        ("POST", ["containers", id, "stop"]) => {
            let c = find_container(id)?;
            if !c.running() {
                conn.empty(304)?;
            } else {
                ops::stop(&c, req.q("t").and_then(|t| t.parse().ok()), req.q("signal"))?;
                conn.empty(204)?;
            }
        }
        ("POST", ["containers", id, "restart"]) => {
            let c = find_container(id)?;
            ops::restart(&c, req.q("t").and_then(|t| t.parse().ok()), req.q("signal"))?;
            conn.empty(204)?;
        }
        ("POST", ["containers", id, "kill"]) => {
            let c = find_container(id)?;
            ops::kill(&c, req.q("signal").unwrap_or("KILL"))?;
            conn.empty(204)?;
        }
        ("POST", ["containers", id, "pause"]) => {
            let c = find_container(id)?;
            ops::pause(&c, true)?;
            conn.empty(204)?;
        }
        ("POST", ["containers", id, "unpause"]) => {
            let c = find_container(id)?;
            ops::pause(&c, false)?;
            conn.empty(204)?;
        }
        ("POST", ["containers", id, "rename"]) => {
            let c = find_container(id)?;
            ops::rename(&c, req.q("name").unwrap_or_default())?;
            conn.empty(204)?;
        }
        ("POST", ["containers", id, "resize"]) => {
            let c = find_container(id)?;
            let (h, w) = (req.q("h").unwrap_or("24"), req.q("w").unwrap_or("80"));
            std::fs::write(c.dir().join("resize"), format!("{} {}", h, w))?;
            if c.state.monitor_pid > 0 {
                unsafe { libc::kill(c.state.monitor_pid, libc::SIGWINCH) };
            }
            conn.empty(200)?;
        }
        ("POST", ["containers", id, "wait"]) => {
            let condition = req.q("condition").unwrap_or("not-running").to_string();
            let c = find_container(id)?;
            let since = util::now_nanos();
            conn.start_stream("application/json")?;
            let result = match wait_condition(&c, &condition, since, conn.stream.as_raw_fd()) {
                Ok(code) => json!({"StatusCode": code, "Error": null}),
                Err(e) => json!({"StatusCode": -1, "Error": {"Message": runtime::error_message(&e)}}),
            };
            let _ = conn.chunk(format!("{}\n", result).as_bytes());
            conn.end_stream()?;
        }
        ("DELETE", ["containers", id]) => {
            let c = find_container(id)?;
            ops::remove(&c, req.qbool("force"), req.qbool("v"))?;
            conn.empty(204)?;
        }
        ("GET", ["containers", id, "logs"]) => {
            let c = find_container(id)?;
            stream_logs(conn, req, &c)?;
            return Ok(Next::Close);
        }
        ("POST", ["containers", id, "attach"]) => {
            let c = find_container(id)?;
            attach(conn, req, &c, st)?;
            return Ok(Next::Close);
        }
        ("GET", ["containers", id, "top"]) => {
            let c = find_container(id)?;
            if !c.running() {
                bail!("container {} is not running", c.id);
            }
            if let Some(args) = req.q("ps_args").filter(|a| !a.trim().is_empty()) {
                conn.json(200, &top_ps(&crate::cgroup::pids(&c.id), args)?)?;
                return Ok(Next::KeepAlive);
            }
            let mut procs = Vec::new();
            for pid in crate::cgroup::pids(&c.id) {
                let cmd = std::fs::read(format!("/proc/{}/cmdline", pid)).unwrap_or_default();
                let cmd = String::from_utf8_lossy(&cmd).replace('\0', " ").trim().to_string();
                let status = std::fs::read_to_string(format!("/proc/{}/status", pid)).unwrap_or_default();
                let field = |k: &str| status.lines().find_map(|l| l.strip_prefix(k).map(|v| v.split_whitespace().next().unwrap_or("").to_string())).unwrap_or_default();
                procs.push(json!([field("Uid:"), pid.to_string(), field("PPid:"), "0", "-", "?", "00:00:00", cmd]));
            }
            conn.json(200, &json!({"Titles": ["UID", "PID", "PPID", "C", "STIME", "TTY", "TIME", "CMD"], "Processes": procs}))?;
        }
        ("GET", ["containers", id, "stats"]) => {
            let c = find_container(id)?;
            let stream = req.q("stream").map(|v| v != "0" && v != "false").unwrap_or(true);
            stats(conn, &c, stream, req.qbool("one-shot"))?;
            return Ok(if stream { Next::Close } else { Next::KeepAlive });
        }
        ("GET", ["containers", id, "changes"]) => {
            let c = find_container(id)?;
            let mut list = changes(&c)?;
            list.sort_by(|a, b| a["Path"].as_str().cmp(&b["Path"].as_str()));
            let body = format!("[{}]", list.iter().map(|e| format!("{{\"Path\":{},\"Kind\":{}}}", e["Path"], e["Kind"])).collect::<Vec<_>>().join(","));
            conn.send(200, "application/json", format!("{}\n", body).as_bytes(), &[])?;
        }
        ("GET" | "HEAD", ["containers", id, "archive"]) => {
            let c = find_container(id)?;
            let path = req.q("path").unwrap_or("/").to_string();
            archive_get(conn, &c, &path, m == "HEAD")?;
        }
        ("PUT", ["containers", id, "archive"]) if find_container(id).is_ok_and(|c| c.running()) => {
            let c = find_container(id)?;
            let path = req.q("path").unwrap_or("/").to_string();
            let copy_uid_gid = go_bool(req.q("copyUIDGID"));
            let root = std::path::PathBuf::from(format!("/proc/{}/root", c.state.pid));
            {
                let mut body = conn.body_reader(req);
                let extracted = extract_archive(&c, &root, &path, copy_uid_gid, &mut body);
                io::copy(&mut body, &mut io::sink())?;
                extracted?;
            }
            conn.empty(200)?;
        }
        ("PUT", ["containers", id, "archive"]) => {
            let c = find_container(id)?;
            let path = req.q("path").unwrap_or("/").to_string();
            let tmp = crate::transfer::tempfile_path::TempPath::new()?;
            {
                let mut f = std::fs::File::create(tmp.path())?;
                io::copy(&mut conn.body_reader(req), &mut f)?;
            }
            let tp = tmp.path().to_path_buf();
            let copy_uid_gid = go_bool(req.q("copyUIDGID"));
            let target = c.clone();
            crate::transfer::with_rootfs(&c, move |root| extract_archive(&target, root, &path, copy_uid_gid, std::fs::File::open(&tp)?))
                .map_err(|e| match e.to_string() {
                    message if message.starts_with("Could not find") => not_found(message),
                    message if message == ROOTFS_READ_ONLY || message == VOLUME_READ_ONLY => anyhow::Error::new(HttpError(400, message)),
                    _ => e,
                })?;
            conn.empty(200)?;
        }
        ("GET", ["containers", id, "export"]) => {
            let c = find_container(id)?;
            let tmp = crate::transfer::tempfile_path::TempPath::new()?;
            crate::transfer::export(&c.id, Some(&tmp.path().to_string_lossy()))?;
            conn.send_file("application/x-tar", tmp.path(), &[])?;
        }
        ("POST", ["containers", id, "exec"]) => {
            let c = find_container(id)?;
            if !c.running() {
                bail!("container {} is not running", c.id);
            }
            if c.state.paused {
                bail!("Container {} is paused, unpause the container before exec", c.name);
            }
            let body = conn.body_json(req)?;
            let strs = |v: &Value| -> Vec<String> { v.as_array().map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect()).unwrap_or_default() };
            let opts = ExecOpts {
                cmd: strs(&body["Cmd"]),
                tty: body["Tty"].as_bool().unwrap_or(false),
                interactive: body["AttachStdin"].as_bool().unwrap_or(false),
                detach: false,
                env: strs(&body["Env"]),
                user: body["User"].as_str().filter(|s| !s.is_empty()).map(String::from),
                workdir: body["WorkingDir"].as_str().filter(|s| !s.is_empty()).map(String::from),
                privileged: body["Privileged"].as_bool().unwrap_or(false),
                console_size: serde_json::from_value(body["ConsoleSize"].clone()).unwrap_or_default(),
            };
            let eid = util::random_id();
            st.execs.lock().unwrap().insert(eid.clone(), ExecRecord { container: c.id.clone(), opts, running: false, exit_code: None, pid: 0, pty: None });
            conn.json(201, &json!({"Id": eid}))?;
        }
        ("POST", ["exec", id, "start"]) => {
            let body = conn.body_json(req)?;
            if let (Ok(size), Some(e)) = (serde_json::from_value(body["ConsoleSize"].clone()), st.execs.lock().unwrap().get_mut(*id)) {
                e.opts.console_size = size;
            }
            exec_start(conn, req, st, id, body["Detach"].as_bool().unwrap_or(false))?;
            return Ok(Next::Close);
        }
        ("POST", ["exec", id, "resize"]) => {
            let execs = st.execs.lock().unwrap();
            let e = execs.get(*id).ok_or_else(|| not_found(format!("No such exec instance: {}", id)))?;
            if let Some(fd) = e.pty {
                let ws = libc::winsize { ws_row: req.q("h").and_then(|v| v.parse().ok()).unwrap_or(24), ws_col: req.q("w").and_then(|v| v.parse().ok()).unwrap_or(80), ws_xpixel: 0, ws_ypixel: 0 };
                unsafe { libc::ioctl(fd, libc::TIOCSWINSZ, &ws) };
            }
            drop(execs);
            conn.empty(200)?;
        }
        ("GET", ["exec", id, "json"]) => {
            let execs = st.execs.lock().unwrap();
            let e = execs.get(*id).ok_or_else(|| not_found(format!("No such exec instance: {}", id)))?;
            let mut v = json!({
                "ID": id, "Running": e.running, "ExitCode": e.exit_code, "Pid": e.pid,
                "ContainerID": e.container, "OpenStdin": e.opts.interactive, "OpenStdout": true, "OpenStderr": true, "CanRemove": false, "DetachKeys": "",
                "ProcessConfig": {"tty": e.opts.tty, "entrypoint": e.opts.cmd.first(), "arguments": e.opts.cmd.iter().skip(1).collect::<Vec<_>>(), "privileged": e.opts.privileged},
            });
            if let Some(u) = e.opts.user.as_ref().filter(|u| !u.is_empty()) {
                v["ProcessConfig"]["user"] = json!(u);
            }
            drop(execs);
            conn.json(200, &v)?;
        }
        ("POST", ["commit"]) => {
            let _ = conn.body(req);
            let name = req.q("container").ok_or_else(|| anyhow::Error::new(HttpError(400, "container is required".into())))?.to_string();
            let repo = req.q("repo").filter(|r| !r.is_empty()).map(|r| match req.q("tag").filter(|t| !t.is_empty()) {
                Some(t) => format!("{}:{}", r, t),
                None => r.to_string(),
            });
            let changes: Vec<String> = req.query.iter().filter(|(k, _)| k.as_str() == "changes").flat_map(|(_, v)| v.split('\n').map(String::from).collect::<Vec<_>>()).filter(|c| !c.trim().is_empty()).collect();
            let id = crate::transfer::commit(&name, repo.as_deref(), req.q("author").filter(|a| !a.is_empty()).map(String::from), req.q("comment").filter(|c| !c.is_empty()).map(String::from), &changes, commit_pause(req.q("pause")))?;
            conn.json(201, &json!({"Id": id}))?;
        }
        ("GET", ["images", "search"]) => {
            let term = req.q("term").unwrap_or_default().to_string();
            let limit = req.q("limit").and_then(|l| l.parse().ok()).filter(|l: &usize| *l > 0).unwrap_or(25);
            conn.json(200, &Value::Array(crate::registry::search_filtered(&term, limit, &Filters::from_query(req.q("filters"))?)?))?;
        }
        ("GET", ["images", "json"]) => {
            let filter = filters::ImageFilter::compile(Filters::from_query(req.q("filters"))?)?;
            let list: Vec<Value> = image::list()?
                .iter()
                .filter(|i| i.listed() && filter.matches(i))
                .map(|i| -> Result<Value> {
                    let mut v = image_summary(i);
                    if req.qbool("manifests") {
                        v["Manifests"] = json!(manifest_summaries(i)?);
                    }
                    if filter.has_reference() {
                        v["RepoTags"] = json!(i.tags.iter().filter(|t| filter.reference_match(t)).collect::<Vec<_>>());
                        v["RepoDigests"] = json!(i.meta.repo_digests.iter().filter(|d| filter.reference_match(d.split('@').next().unwrap_or_default())).collect::<Vec<_>>());
                    }
                    Ok(v)
                })
                .collect::<Result<_>>()?;
            conn.json(200, &Value::Array(list))?;
        }
        ("POST", ["images", "create"]) => {
            with_registry_auth(req, req.q("fromImage").unwrap_or_default(), || image_create(conn, req))?;
            return Ok(Next::Close);
        }
        ("POST", ["images", "load"]) => {
            let tmp = crate::transfer::tempfile_path::TempPath::new()?;
            {
                let mut f = std::fs::File::create(tmp.path())?;
                io::copy(&mut conn.body_reader(req), &mut f)?;
            }
            let out = capture_stdout(|| crate::transfer::load(Some(&tmp.path().to_string_lossy()), false))?;
            conn.start_stream("application/json")?;
            for line in out.lines() {
                let _ = conn.chunk(format!("{}\n", json!({"stream": format!("{}\n", line)})).as_bytes());
            }
            conn.end_stream()?;
            return Ok(Next::Close);
        }
        ("GET", ["images", "get"]) => {
            let names: Vec<String> = req.query.iter().filter(|(k, _)| k.as_str() == "names").map(|(_, v)| v.clone()).collect();
            image_save(conn, &names)?;
            return Ok(Next::Close);
        }
        ("POST", ["images", "prune"]) => {
            let pf = filters::PruneFilter::compile(Filters::from_query(req.q("filters"))?, &["dangling"])?;
            let all = pf.filters().bool_value("dangling")? == Some(false);
            let (report, freed) = ops::prune_images(all, &pf)?;
            let deleted: Vec<Value> = report
                .iter()
                .map(|e| match e {
                    ops::ImagePruned::Untagged(t) => json!({"Untagged": t}),
                    ops::ImagePruned::Deleted(id) => json!({"Deleted": id}),
                })
                .collect();
            conn.json(200, &json!({"ImagesDeleted": deleted, "SpaceReclaimed": freed}))?;
        }
        ("POST", ["build"]) => {
            build(conn, req)?;
            return Ok(Next::Close);
        }
        (_, ["swarm", ..]) | (_, ["nodes", ..]) | (_, ["services", ..]) | (_, ["tasks", ..]) | (_, ["secrets", ..]) | (_, ["configs", ..]) => {
            return swarm_route(conn, req, m, &sv);
        }
        ("GET", ["distribution", rest @ ..]) if rest.last() == Some(&"json") => {
            let name = rest[..rest.len() - 1].join("/");
            conn.json(200, &distribution(&name)?)?;
        }
        ("POST", ["grpc"]) => {
            let (r, w) = conn.hijack(req)?;
            crate::h2::serve(r, w, Arc::new(crate::buildkit::handle))?;
            return Ok(Next::Close);
        }
        ("POST", ["session"]) => {
            let id = req.headers.get("x-docker-expose-session-uuid").cloned().unwrap_or_default();
            let (r, w) = conn.hijack(req)?;
            crate::buildkit::serve_session(&id, r, w)?;
            return Ok(Next::Close);
        }
        ("POST", ["build", "prune"]) => {
            // `reserved-space` replaced `keep-storage` in API 1.48; both mean
            // "keep this many bytes of cache".
            let keep = ["reserved-space", "keep-storage"].iter().find_map(|k| req.q(k).filter(|v| !v.is_empty())).map(|v| v.parse::<u64>().map_err(|_| crate::errdefs::invalid_parameter(format!("invalid keep-storage value {:?}", v)))).transpose()?.unwrap_or(0);
            let p = crate::build::CachePrune::from_filters(&Filters::from_query(req.q("filters"))?, keep)?;
            let (deleted, freed) = crate::build::prune_cache(&p)?;
            conn.json(200, &json!({"CachesDeleted": deleted, "SpaceReclaimed": freed}))?;
        }
        (_, ["images", rest @ ..]) if !rest.is_empty() => {
            image_routes(conn, req, m, rest)?;
        }
        ("GET", ["plugins"]) => {
            let list: Vec<Value> = crate::managed::list().iter().map(crate::managed::inspect).collect();
            conn.json(200, &Value::Array(list))?;
        }
        ("GET", ["plugins", "privileges"]) => {
            let remote = req.q("remote").unwrap_or_default().to_string();
            conn.json(200, &Value::Array(crate::managed::fetch_privileges(&remote)?))?;
        }
        ("POST", ["plugins", "pull"]) => {
            let remote = req.q("remote").unwrap_or_default().to_string();
            let alias = req.q("name").filter(|n| !n.is_empty()).map(String::from);
            let _ = conn.body(req);
            conn.start_stream("application/json")?;
            let res = {
                let mut w = JsonLines { conn, key: "status", buf: Vec::new(), started: true };
                crate::managed::install(&remote, alias.as_deref(), &[], &mut w)
            };
            if let Err(e) = res {
                let msg = runtime::error_message(&e);
                let _ = conn.chunk(format!("{}\r\n", json!({"errorDetail": {"message": msg}, "error": msg})).as_bytes());
            }
            conn.end_stream()?;
            return Ok(Next::Close);
        }
        ("POST", ["plugins", "create"]) => {
            let name = req.q("name").unwrap_or_default().to_string();
            let ctx = crate::transfer::tempfile_path::TempPath::new()?;
            std::fs::create_dir_all(ctx.path())?;
            {
                let r = conn.body_reader(req);
                tar::Archive::new(r).unpack(ctx.path())?;
            }
            crate::managed::create(&name, ctx.path())?;
            conn.empty(204)?;
        }
        (_, ["plugins", rest @ ..]) if !rest.is_empty() => {
            let (name, action) = match rest.last() {
                Some(&a) if ["json", "enable", "disable", "set", "push"].contains(&a) && rest.len() > 1 => (rest[..rest.len() - 1].join("/"), a),
                _ => (rest.join("/"), ""),
            };
            match (m, action) {
                ("GET", "json") => {
                    let p = crate::managed::find(&name).map_err(|e| not_found(e.to_string()))?;
                    conn.json(200, &crate::managed::inspect(&p))?;
                }
                ("POST", "enable") => {
                    let t = req.q("timeout").and_then(|t| t.parse().ok()).filter(|t: &u64| *t > 0).unwrap_or(30);
                    crate::managed::enable(&name, Duration::from_secs(t))?;
                    conn.empty(200)?;
                }
                ("POST", "disable") => {
                    crate::managed::disable(&name, req.qbool("force"))?;
                    conn.empty(200)?;
                }
                ("POST", "set") => {
                    let body = conn.body_json(req)?;
                    crate::managed::set(&name, &strs(&body))?;
                    conn.empty(204)?;
                }
                ("POST", "push") => {
                    let _ = conn.body(req);
                    conn.start_stream("application/json")?;
                    let res = {
                        let mut w = JsonLines { conn, key: "status", buf: Vec::new(), started: true };
                        crate::managed::push(&name, &mut w)
                    };
                    if let Err(e) = res {
                        let msg = runtime::error_message(&e);
                        let _ = conn.chunk(format!("{}\r\n", json!({"errorDetail": {"message": msg}, "error": msg})).as_bytes());
                    }
                    conn.end_stream()?;
                    return Ok(Next::Close);
                }
                ("DELETE", "") => {
                    crate::managed::remove(&name, req.qbool("force"))?;
                    conn.json(200, &json!({}))?;
                }
                _ => {
                    let _ = conn.body(req);
                    conn.error(404, "page not found")?;
                }
            }
        }
        ("GET", ["networks"]) => {
            let filter = filters::NetworkFilter::compile(Filters::from_query(req.q("filters"))?)?;
            let used: HashSet<String> = if filter.needs_used() { container::list_all()?.into_iter().flat_map(|c| c.network_names()).collect() } else { HashSet::new() };
            let list: Vec<Value> = network::list()?
                .iter()
                .filter(|n| filter.matches(n, &used))
                .map(inspect::network)
                .collect::<Result<_>>()?;
            conn.json(200, &Value::Array(list))?;
        }
        ("POST", ["networks", "create"]) => {
            let body = conn.body_json(req)?;
            let name = body["Name"].as_str().ok_or_else(|| anyhow::Error::new(HttpError(400, "network name is required".into())))?;
            if let Ok(n) = network::find(name) {
                if body["CheckDuplicate"].as_bool() == Some(false) {
                    conn.json(201, &json!({"Id": n.id, "Warning": ""}))?;
                    return Ok(Next::KeepAlive);
                }
            }
            let labels: BTreeMap<String, String> = body["Labels"].as_object().map(|o| o.iter().map(|(k, v)| (k.clone(), v.as_str().unwrap_or_default().to_string())).collect()).unwrap_or_default();
            let cfgs = body["IPAM"]["Config"].as_array().cloned().unwrap_or_default();
            let opts = network::CreateNet {
                subnets: cfgs.iter().filter_map(|c| c["Subnet"].as_str().map(String::from)).collect(),
                gateways: cfgs.iter().filter_map(|c| c["Gateway"].as_str().map(String::from)).collect(),
                internal: body["Internal"].as_bool().unwrap_or(false),
                ipv6: body["EnableIPv6"].as_bool().unwrap_or(false),
                labels,
                driver: body["Driver"].as_str().unwrap_or("bridge").to_string(),
                options: body["Options"].as_object().map(|o| o.iter().map(|(k, v)| (k.clone(), v.as_str().unwrap_or_default().to_string())).collect()).unwrap_or_default(),
                ipam_driver: body["IPAM"]["Driver"].as_str().unwrap_or_default().to_string(),
                attachable: body["Attachable"].as_bool().unwrap_or(false),
                ingress: body["Ingress"].as_bool().unwrap_or(false),
            };
            let n = network::create(name, opts)?;
            conn.json(201, &json!({"Id": n.id, "Warning": ""}))?;
        }
        ("POST", ["networks", "prune"]) => {
            let deleted = ops::prune_networks(&filters::PruneFilter::compile(Filters::from_query(req.q("filters"))?, &[])?)?;
            conn.json(200, &json!({"NetworksDeleted": deleted}))?;
        }
        ("GET", ["networks", id]) => {
            let n = network::find(id).map_err(|_| not_found(format!("network {} not found", id)))?;
            conn.json(200, &inspect::network(&n)?)?;
        }
        ("DELETE", ["networks", id]) => {
            network::find(id).map_err(|_| not_found(format!("network {} not found", id)))?;
            network::remove(id)?;
            conn.empty(204)?;
        }
        ("POST", ["networks", id, "connect"]) => {
            let body = conn.body_json(req)?;
            let n = network::find(id).map_err(|_| not_found(format!("network {} not found", id)))?;
            let c = find_container(body["Container"].as_str().unwrap_or_default())?;
            let ec = &body["EndpointConfig"];
            let att = container::NetAttach {
                name: n.name.clone(),
                aliases: strs(&ec["Aliases"]),
                ipv4: ec["IPAMConfig"]["IPv4Address"].as_str().unwrap_or_default().to_string(),
                ipv6: ec["IPAMConfig"]["IPv6Address"].as_str().unwrap_or_default().to_string(),
                link_local: strs(&ec["IPAMConfig"]["LinkLocalIPs"]),
            };
            network::connect(&c, &n, att)?;
            conn.empty(200)?;
        }
        ("POST", ["networks", id, "disconnect"]) => {
            let body = conn.body_json(req)?;
            let n = network::find(id).map_err(|_| not_found(format!("network {} not found", id)))?;
            let c = find_container(body["Container"].as_str().unwrap_or_default())?;
            network::disconnect(&c, &n)?;
            conn.empty(200)?;
        }
        ("GET", ["volumes"]) => {
            let filter = filters::VolumeFilter::compile(Filters::from_query(req.q("filters"))?)?;
            let list: Vec<Value> = ops::filtered_volumes(&filter)?
                .iter()
                .map(inspect::volume)
                .collect();
            conn.json(200, &json!({"Volumes": list, "Warnings": []}))?;
        }
        ("POST", ["volumes", "create"]) => {
            let body = conn.body_json(req)?;
            let name = body["Name"].as_str().filter(|s| !s.is_empty()).map(String::from).unwrap_or_else(util::random_id);
            let labels: BTreeMap<String, String> = body["Labels"].as_object().map(|o| o.iter().map(|(k, v)| (k.clone(), v.as_str().unwrap_or_default().to_string())).collect()).unwrap_or_default();
            let opts: BTreeMap<String, String> = body["DriverOpts"].as_object().map(|o| o.iter().map(|(k, v)| (k.clone(), v.as_str().unwrap_or_default().to_string())).collect()).unwrap_or_default();
            let v = ops::create_volume(&name, body["Driver"].as_str().unwrap_or("local"), opts, labels, false)?;
            conn.json(201, &inspect::volume(&v))?;
        }
        ("POST", ["volumes", "prune"]) => {
            let pf = filters::PruneFilter::compile(Filters::from_query(req.q("filters"))?, &["all"])?;
            let all = pf.filters().bool_value("all")?.unwrap_or(false);
            let (deleted, freed) = ops::prune_volumes(all, &pf)?;
            conn.json(200, &json!({"VolumesDeleted": deleted, "SpaceReclaimed": freed}))?;
        }
        ("GET", ["volumes", name]) => {
            let v = ops::list_volumes().into_iter().find(|v| v.name == *name).ok_or_else(|| not_found(format!("get {}: no such volume", name)))?;
            conn.json(200, &inspect::volume(&v))?;
        }
        ("DELETE", ["volumes", name]) => {
            ops::remove_volume(name, req.qbool("force")).map_err(|e| if e.to_string().contains("no such volume") { not_found(e.to_string()) } else { e })?;
            conn.empty(204)?;
        }
        _ => {
            let _ = conn.body(req);
            conn.error(404, "page not found")?;
        }
    }
    Ok(Next::KeepAlive)
}

fn container_summary(c: &Container) -> Value {
    let ports: Vec<Value> = if c.running() {
        c.spec.ports.iter().flat_map(|p| p.host_ips().into_iter().map(move |ip| json!({"IP": ip, "PrivatePort": p.container_port, "PublicPort": p.host_port, "Type": p.proto}))).collect()
    } else {
        c.spec.exposed_ports.iter().map(|e| {
            let (p, t) = e.split_once('/').unwrap_or((e, "tcp"));
            json!({"PrivatePort": p.parse::<u16>().unwrap_or(0), "Type": t})
        }).collect()
    };
    let networks = inspect::networks_json(c);
    let state = if c.running() && c.state.paused { "paused".to_string() } else { c.state.status.clone() };
    let mut v = json!({
        "Id": c.id,
        "Names": [format!("/{}", c.name)],
        "Image": c.spec.image,
        "ImageID": image::load(&c.spec.image_id).map(|i| i.display_id().to_string()).unwrap_or_else(|_| c.spec.image_id.clone()),
        "Command": c.command_line(),
        "Created": (c.created / 1_000_000_000) as i64,
        "Ports": ports,
        "Labels": c.spec.labels,
        "State": state,
        "Status": c.status_string(),
        "HostConfig": {"NetworkMode": if c.spec.network == network::DEFAULT_NETWORK { "bridge".to_string() } else { c.spec.network.clone() }},
        "NetworkSettings": {"Networks": networks},
        "Mounts": inspect::mounts_json(c),
    });
    if inspect::api_at_least(48) {
        if let Ok(img) = image::load(&c.spec.image_id).map(|i| i.with_ref(&c.spec.image)) {
            v["ImageManifestDescriptor"] = img.manifest_descriptor();
        }
    }
    if inspect::api_at_least(52) {
        v["Health"] = inspect::health_summary(c);
    }
    v
}

/// The `GET /system/df` body without the API-version dependent usage
/// summaries; `types` (`image`, `container`, `volume`, `build-cache`) limits
/// it to those sections, empty means all. `system df` renders this same data.
pub fn system_df(types: &[&str]) -> Result<Value> {
    let want = |t: &str| types.is_empty() || types.contains(&t);
    let mut df = json!({});
    if want("image") {
        let (images, layers_size) = df_images()?;
        df["LayersSize"] = json!(layers_size);
        df["Images"] = json!(images);
    }
    if want("container") {
        let containers: Vec<Value> = container::list_all()?
            .iter()
            .map(|c| {
                let mut v = container_summary(c);
                if let Some(o) = v.as_object_mut() {
                    o.remove("ImageManifestDescriptor");
                }
                inspect::add_size(c, &mut v);
                v
            })
            .collect();
        df["Containers"] = json!(containers);
    }
    if want("volume") {
        let used = ops::volumes_in_use()?;
        let volumes: Vec<Value> = ops::list_volumes().iter().map(|v| {
            let mut x = inspect::volume(v);
            x["UsageData"] = json!({"Size": util::dir_size(&ops::volumes_root().join(&v.name)), "RefCount": if used.contains(&v.name) { 1 } else { 0 }});
            x
        }).collect();
        df["Volumes"] = json!(volumes);
    }
    if want("build-cache") {
        df["BuildCache"] = json!(crate::build::cache_records());
    }
    Ok(df)
}

pub fn df_images() -> Result<(Vec<Value>, u64)> {
    let imgs: Vec<image::Image> = image::list()?.into_iter().filter(|i| i.listed()).collect();
    let containers = container::list_all()?;
    let mut uses: HashMap<String, usize> = HashMap::new();
    for i in &imgs {
        for d in i.config.rootfs.diff_ids.iter().collect::<std::collections::BTreeSet<_>>() {
            *uses.entry(d.clone()).or_default() += 1;
        }
    }
    let layers_size: u64 = uses.keys().map(|d| image::layer_size(d)).sum();
    let out = imgs
        .iter()
        .map(|i| {
            let mut v = image_summary(i);
            let shared: u64 = i.config.rootfs.diff_ids.iter().collect::<std::collections::BTreeSet<_>>().into_iter().filter(|d| uses.get(*d).copied().unwrap_or(0) > 1).map(|d| image::layer_size(d)).sum();
            v["SharedSize"] = json!(shared);
            v["Containers"] = json!(containers.iter().filter(|c| c.spec.image_id == i.id || i.variant_of.contains(&c.spec.image_id) || c.spec.image_id == i.display_id()).count());
            v
        })
        .collect();
    Ok((out, layers_size))
}

fn blob_size(digest: &str) -> Option<u64> {
    image::read_blob(digest).ok().map(|b| b.len() as u64)
}

fn manifest_summaries(i: &image::Image) -> Result<Vec<Value>> {
    let top = i.descriptor();
    let entries: Vec<Value> = if [crate::registry::MT_OCI_INDEX, crate::registry::MT_DOCKER_LIST].contains(&top["mediaType"].as_str().unwrap_or_default()) {
        top["digest"]
            .as_str()
            .and_then(|d| image::read_blob(d).ok())
            .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
            .and_then(|v| v["manifests"].as_array().cloned())
            .unwrap_or_default()
    } else {
        let mut d = i.manifest_descriptor();
        if let Some(o) = d.as_object_mut() {
            o.remove("platform");
        }
        vec![d]
    };
    let containers = container::list_all()?;
    Ok(entries
        .iter()
        .map(|entry| {
            let digest = entry["digest"].as_str().unwrap_or_default();
            let manifest: Option<Value> = image::read_blob(digest).ok().and_then(|b| serde_json::from_slice(&b).ok());
            let attestation = entry["annotations"]["vnd.docker.reference.type"] == "attestation-manifest";
            let (mut content, mut unpacked, mut available, mut config_id) = (0u64, 0u64, false, None);
            if let Some(m) = &manifest {
                let cfg = m["config"]["digest"].as_str().unwrap_or_default().to_string();
                let layers = m["layers"].as_array().cloned().unwrap_or_default();
                let cfg_size = blob_size(&cfg);
                let diff_ids: Vec<String> = image::load(&cfg).map(|img| img.config.rootfs.diff_ids).unwrap_or_default();
                let unpacked_all = !attestation && !diff_ids.is_empty() && diff_ids.iter().all(|d| image::layer_dir(d).exists());
                let layer_bytes: Vec<u64> = layers
                    .iter()
                    .enumerate()
                    .filter_map(|(n, l)| {
                        let d = l["digest"].as_str()?;
                        blob_size(d).or_else(|| diff_ids.get(n).and_then(|id| image::layer_blob_info(id)).filter(|b| b.digest == d).map(|b| b.size))
                    })
                    .collect();
                available = cfg_size.is_some() && (layer_bytes.len() == layers.len() || unpacked_all);
                if available {
                    content = blob_size(digest).unwrap_or(0) + cfg_size.unwrap_or(0) + layer_bytes.iter().sum::<u64>();
                    if unpacked_all {
                        unpacked = diff_ids.iter().map(|d| image::layer_size(d)).sum();
                        config_id = Some(cfg);
                    }
                }
            }
            let mut v = json!({
                "ID": digest,
                "Descriptor": entry,
                "Available": available,
                "Size": {"Content": content, "Total": content + unpacked},
            });
            if attestation {
                v["Kind"] = json!("attestation");
                v["AttestationData"] = json!({"For": entry["annotations"]["vnd.docker.reference.digest"]});
            } else if entry["platform"]["os"] == "unknown" {
                v["Kind"] = json!("unknown");
            } else {
                let users: Vec<&String> = containers.iter().filter(|c| config_id.as_deref() == Some(c.spec.image_id.as_str())).map(|c| &c.id).collect();
                v["Kind"] = json!("image");
                v["ImageData"] = json!({
                    "Platform": entry.get("platform").cloned().unwrap_or_else(|| json!({"architecture": i.config.architecture, "os": i.config.os})),
                    "Size": {"Unpacked": unpacked},
                    "Containers": if users.is_empty() { Value::Null } else { json!(users) },
                });
            }
            v
        })
        .collect())
}

fn image_summary(i: &image::Image) -> Value {
    let mut v = json!({
        "Id": i.display_id(),
        "ParentId": i.meta.parent,
        "RepoTags": i.tags,
        "RepoDigests": i.meta.repo_digests,
        "Created": (i.created_nanos() / 1_000_000_000) as i64,
        "Size": i.meta.size,
        "SharedSize": -1,
        "Labels": i.config.config.labels.clone().unwrap_or_default(),
        "Containers": -1,
    });
    if inspect::api_at_least(48) {
        v["Descriptor"] = i.descriptor();
    }
    v
}

fn strs(v: &Value) -> Vec<String> {
    match v {
        Value::Array(a) => a.iter().filter_map(|x| x.as_str().map(String::from)).collect(),
        Value::String(s) => vec![s.clone()],
        _ => vec![],
    }
}

/// The update request a `POST /containers/{id}/update` body stands for.
pub(crate) fn update_from_api(b: &Value) -> ops::Update {
    let restart = b["RestartPolicy"]["Name"].as_str().filter(|n| !n.is_empty()).map(|n| {
        let max = b["RestartPolicy"]["MaximumRetryCount"].as_i64().unwrap_or(0);
        if max > 0 { format!("{}:{}", n, max) } else { n.to_string() }
    });
    let pos = |k: &str| b[k].as_i64().filter(|v| *v != 0);
    ops::Update {
        memory: pos("Memory"),
        memory_swap: pos("MemorySwap"),
        memory_reservation: pos("MemoryReservation"),
        nano_cpus: pos("NanoCpus"),
        cpu_shares: pos("CpuShares"),
        cpu_quota: pos("CpuQuota"),
        cpu_period: pos("CpuPeriod"),
        cpuset_cpus: b["CpusetCpus"].as_str().filter(|s| !s.is_empty()).map(String::from),
        pids_limit: b["PidsLimit"].as_i64().map(|v| if v <= 0 { -1 } else { v }),
        restart,
    }
}

/// Translates a `POST /containers/create` body into a create request. Checks
/// that apply to the CLI as well live in `ops::validate_create`.
fn create_from_api(name: Option<&str>, b: &Value, platform: Option<&str>) -> Result<(Container, Vec<&'static str>)> {
    let o = create_opts_from_api(name, b, platform)?;
    let warnings = ops::create_warnings(&o);
    let mut sink = io::sink();
    Ok((ops::create(o, &mut sink)?, warnings))
}

/// The create request a `POST /containers/create` body stands for.
pub(crate) fn create_opts_from_api(name: Option<&str>, b: &Value, platform: Option<&str>) -> Result<CreateOpts> {
    let image = b["Image"].as_str().ok_or_else(|| anyhow::Error::new(HttpError(400, "Config cannot be empty in order to create a container".into())))?;
    let hc = &b["HostConfig"];
    let mut o = CreateOpts::for_image(image);
    o.name = name.filter(|n| !n.is_empty()).map(String::from);
    o.platform = platform.map(String::from);
    if !b["Cmd"].is_null() {
        o.cmd = Some(strs(&b["Cmd"]));
    }
    if !b["Entrypoint"].is_null() {
        o.entrypoint = Some(strs(&b["Entrypoint"]));
    }
    o.env = strs(&b["Env"]);
    o.workdir = b["WorkingDir"].as_str().filter(|s| !s.is_empty()).map(String::from);
    o.runtime = hc["Runtime"].as_str().unwrap_or_default().to_string();
    o.user = b["User"].as_str().filter(|s| !s.is_empty()).map(String::from);
    o.volumes = strs(&hc["Binds"]);
    if let Some(vols) = b["Volumes"].as_object() {
        for dst in vols.keys() {
            if !o.volumes.iter().any(|v| v.split(':').nth(1).map(|d| d == dst).unwrap_or(false)) {
                o.volumes.push(dst.clone());
            }
        }
    }
    if let Some(ms) = hc["Mounts"].as_array() {
        for m in ms {
            let mut spec = format!("type={},target={}", m["Type"].as_str().unwrap_or("volume"), m["Target"].as_str().unwrap_or_default());
            if let Some(s) = m["Source"].as_str().filter(|s| !s.is_empty()) {
                spec.push_str(&format!(",source={}", s));
            }
            if m["ReadOnly"].as_bool().unwrap_or(false) {
                spec.push_str(",readonly");
            }
            if let Some(sz) = m["TmpfsOptions"]["SizeBytes"].as_i64() {
                spec.push_str(&format!(",tmpfs-size={}", sz));
            }
            if m["VolumeOptions"]["NoCopy"].as_bool().unwrap_or(false) {
                spec.push_str(",volume-nocopy");
            }
            if let Some(d) = m["VolumeOptions"]["DriverConfig"]["Name"].as_str().filter(|d| !d.is_empty()) {
                spec.push_str(&format!(",volume-driver={}", d));
            }
            if let Some(o) = m["VolumeOptions"]["DriverConfig"]["Options"].as_object() {
                for (k, v) in o {
                    spec.push_str(&format!(",volume-opt={}={}", k, v.as_str().unwrap_or_default()));
                }
            }
            o.mounts.push(spec);
        }
    }
    if let Some(t) = hc["Tmpfs"].as_object() {
        for (k, v) in t {
            let opts = v.as_str().unwrap_or_default();
            o.tmpfs.push(if opts.is_empty() { k.clone() } else { format!("{}:{}", k, opts) });
        }
    }
    if let Some(pb) = hc["PortBindings"].as_object() {
        for (cport, binds) in pb {
            for bnd in binds.as_array().cloned().unwrap_or_default() {
                let ip = bnd["HostIp"].as_str().unwrap_or_default();
                let hp = bnd["HostPort"].as_str().unwrap_or_default();
                let spec = if ip.is_empty() { format!("{}:{}", hp, cport) } else { format!("{}:{}:{}", ip, hp, cport) };
                o.publish.push(spec);
            }
        }
    }
    if let Some(ep) = b["ExposedPorts"].as_object() {
        o.expose = ep.keys().cloned().collect();
    }
    let s = &mut o.spec;
    s.tty = b["Tty"].as_bool().unwrap_or(false);
    s.open_stdin = b["OpenStdin"].as_bool().unwrap_or(false);
    s.stdin_once = b["StdinOnce"].as_bool().unwrap_or(false);
    s.hostname = b["Hostname"].as_str().unwrap_or_default().to_string();
    s.domainname = b["Domainname"].as_str().unwrap_or_default().to_string();
    if let Some(l) = b["Labels"].as_object() {
        s.labels = l.iter().map(|(k, v)| (k.clone(), v.as_str().unwrap_or_default().to_string())).collect();
    }
    s.healthcheck = crate::health::HealthConfig::from_json(&b["Healthcheck"]);
    s.stop_signal = b["StopSignal"].as_str().unwrap_or_default().to_string();
    s.stop_timeout = b["StopTimeout"].as_i64();
    let nm = hc["NetworkMode"].as_str().unwrap_or_default();
    s.network = match nm {
        "" | "default" => network::DEFAULT_NETWORK.into(),
        other => other.to_string(),
    };
    s.mac_address = b["MacAddress"].as_str().unwrap_or_default().to_string();
    if let Some(ecfg) = b["NetworkingConfig"]["EndpointsConfig"].as_object() {
        let mut list: Vec<(String, &Value)> = ecfg.iter().map(|(k, v)| (if k == "default" { network::DEFAULT_NETWORK.to_string() } else { k.clone() }, v)).collect();
        if let Some(pos) = list.iter().position(|(k, _)| *k == s.network) {
            let first = list.remove(pos);
            list.insert(0, first);
        }
        for (i, (net, cfg)) in list.into_iter().enumerate() {
            let att = container::NetAttach {
                name: net.clone(),
                aliases: strs(&cfg["Aliases"]),
                ipv4: cfg["IPAMConfig"]["IPv4Address"].as_str().unwrap_or_default().to_string(),
                ipv6: cfg["IPAMConfig"]["IPv6Address"].as_str().unwrap_or_default().to_string(),
                link_local: strs(&cfg["IPAMConfig"]["LinkLocalIPs"]),
            };
            if let Some(m) = cfg["MacAddress"].as_str().filter(|m| !m.is_empty()) {
                s.mac_address = m.to_string();
            }
            if i == 0 && (s.network == network::DEFAULT_NETWORK || s.network == net) {
                s.network = net;
                s.network_aliases = att.aliases;
                s.ip = att.ipv4;
                s.ip6 = att.ipv6;
                s.link_local_ips = att.link_local;
            } else if s.network != net {
                s.extra_networks.push(att);
            }
        }
    }
    s.publish_all = hc["PublishAllPorts"].as_bool().unwrap_or(false);
    s.auto_remove = hc["AutoRemove"].as_bool().unwrap_or(false);
    s.restart_policy = hc["RestartPolicy"]["Name"].as_str().filter(|x| !x.is_empty()).unwrap_or("no").to_string();
    s.restart_max = hc["RestartPolicy"]["MaximumRetryCount"].as_i64().unwrap_or(0);
    s.memory = hc["Memory"].as_i64().unwrap_or(0);
    s.memory_swap = hc["MemorySwap"].as_i64().unwrap_or(0);
    s.memory_reservation = hc["MemoryReservation"].as_i64().unwrap_or(0);
    s.nano_cpus = hc["NanoCpus"].as_i64().unwrap_or(0);
    s.cpu_shares = hc["CpuShares"].as_i64().unwrap_or(0);
    s.cpu_quota = hc["CpuQuota"].as_i64().unwrap_or(0);
    s.cpu_period = hc["CpuPeriod"].as_i64().unwrap_or(0);
    s.cpuset_cpus = hc["CpusetCpus"].as_str().unwrap_or_default().to_string();
    s.cpuset_mems = hc["CpusetMems"].as_str().unwrap_or_default().to_string();
    s.cgroup_parent = hc["CgroupParent"].as_str().unwrap_or_default().to_string();
    s.cgroupns_mode = hc["CgroupnsMode"].as_str().unwrap_or_default().to_string();
    if hc["CpuRealtimePeriod"].as_i64().unwrap_or(0) != 0 || hc["CpuRealtimeRuntime"].as_i64().unwrap_or(0) != 0 {
        return Err(anyhow::Error::new(HttpError(400, "kernel does not support CPU real-time scheduler".into())));
    }
    s.blkio_weight = u16::try_from(hc["BlkioWeight"].as_u64().unwrap_or(0)).unwrap_or(u16::MAX);
    let list = |k: &str| hc[k].as_array().cloned().unwrap_or_default();
    s.blkio_weight_device = list("BlkioWeightDevice");
    s.blkio_read_bps = list("BlkioDeviceReadBps");
    s.blkio_write_bps = list("BlkioDeviceWriteBps");
    s.blkio_read_iops = list("BlkioDeviceReadIOps");
    s.blkio_write_iops = list("BlkioDeviceWriteIOps");
    s.device_cgroup_rules = strs(&hc["DeviceCgroupRules"]);
    s.device_requests = list("DeviceRequests");
    if let Some(a) = hc["Annotations"].as_object() {
        s.annotations = a.iter().map(|(k, v)| (k.clone(), v.as_str().unwrap_or_default().to_string())).collect();
    }
    s.pids_limit = hc["PidsLimit"].as_i64().unwrap_or(0);
    s.oom_score_adj = hc["OomScoreAdj"].as_i64().unwrap_or(0);
    s.privileged = hc["Privileged"].as_bool().unwrap_or(false);
    s.cap_add = strs(&hc["CapAdd"]);
    s.cap_drop = strs(&hc["CapDrop"]);
    s.security_opt = strs(&hc["SecurityOpt"]);
    s.read_only = hc["ReadonlyRootfs"].as_bool().unwrap_or(false);
    s.shm_size = hc["ShmSize"].as_i64().unwrap_or(0);
    s.console_size = serde_json::from_value(hc["ConsoleSize"].clone()).unwrap_or_default();
    s.init = hc["Init"].as_bool().unwrap_or(false);
    s.dns = strs(&hc["Dns"]);
    s.dns_search = strs(&hc["DnsSearch"]);
    s.dns_options = strs(&hc["DnsOptions"]);
    s.extra_hosts = strs(&hc["ExtraHosts"]).iter().map(|h| h.replacen('=', ":", 1)).collect();
    s.group_add = strs(&hc["GroupAdd"]);
    s.ipc_mode = hc["IpcMode"].as_str().unwrap_or_default().to_string();
    s.pid_mode = hc["PidMode"].as_str().unwrap_or_default().to_string();
    s.uts_mode = hc["UTSMode"].as_str().unwrap_or_default().to_string();
    s.log_driver = hc["LogConfig"]["Type"].as_str().unwrap_or_default().to_string();
    if let Some(o) = hc["LogConfig"]["Config"].as_object() {
        s.log_opts = o.iter().map(|(k, v)| (k.clone(), v.as_str().unwrap_or_default().to_string())).collect();
    }
    s.volumes_from = strs(&hc["VolumesFrom"]);
    s.volume_driver = hc["VolumeDriver"].as_str().unwrap_or_default().to_string();
    s.links = strs(&hc["Links"]).iter().map(|l| {
        let (n, a) = l.split_once(':').unwrap_or((l, l));
        format!("{}:{}", n.trim_start_matches('/'), a.rsplit('/').next().unwrap_or(a))
    }).collect();
    if let Some(u) = hc["Ulimits"].as_array() {
        s.ulimits = u.iter().map(|x| format!("{}={}:{}", x["Name"].as_str().unwrap_or_default(), x["Soft"].as_i64().unwrap_or(0), x["Hard"].as_i64().unwrap_or(0))).collect();
    }
    if let Some(sy) = hc["Sysctls"].as_object() {
        s.sysctls = sy.iter().map(|(k, v)| (k.clone(), v.as_str().unwrap_or_default().to_string())).collect();
    }
    if let Some(d) = hc["Devices"].as_array() {
        s.devices = d.iter().map(|x| format!("{}:{}", x["PathOnHost"].as_str().unwrap_or_default(), x["PathInContainer"].as_str().unwrap_or_default())).collect();
    }
    o.oom_kill_disable = hc["OomKillDisable"].as_bool();
    o.memory_swappiness = hc["MemorySwappiness"].as_i64();
    Ok(o)
}

fn peer_gone(fd: i32) -> bool {
    let mut p = libc::pollfd { fd, events: libc::POLLIN | libc::POLLRDHUP, revents: 0 };
    let n = unsafe { libc::poll(&mut p, 1, 0) };
    n > 0 && (p.revents & (libc::POLLHUP | libc::POLLRDHUP | libc::POLLERR)) != 0
}

fn wait_condition(c: &Container, condition: &str, since: i128, conn_fd: i32) -> Result<i32> {
    loop {
        if peer_gone(conn_fd) {
            return Ok(-1);
        }
        match c.current() {
            Ok(cur) => {
                let stopped = cur.state.status != "running" && cur.state.status != "restarting";
                match condition {
                    "next-exit" => {
                        if stopped && cur.state.finished_at >= since && (cur.state.started_at > 0 || !cur.state.error.is_empty()) {
                            return Ok(cur.state.exit_code);
                        }
                    }
                    "removed" => {}
                    _ => {
                        if stopped && !(cur.state.status == "created" && cur.state.started_at == 0 && cur.state.error.is_empty() && cur.state.monitor_pid > 0) {
                            return Ok(cur.state.exit_code);
                        }
                    }
                }
            }
            Err(e) if e.downcast_ref::<crate::errdefs::ContainerLookupError>().is_some() => return Ok(ops::recorded_exit(&c.id).unwrap_or(0)),
            Err(e) => return Err(e),
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

struct LogOutput<W: Write> {
    writer: io::BufWriter<W>,
    tty: bool,
    follow: bool,
    first: bool,
}

impl<W: Write> LogOutput<W> {
    fn new(writer: W, tty: bool, follow: bool) -> Self {
        Self { writer: io::BufWriter::with_capacity(16 * 1024, writer), tty, follow, first: true }
    }

    fn send(&mut self, stream: u8, data: &[u8]) -> io::Result<()> {
        if !self.tty {
            self.writer.write_all(&shim::frame_header(stream, data.len()))?;
        }
        self.writer.write_all(data)?;
        if self.first || self.follow {
            self.writer.flush()?;
            self.first = data.is_empty();
        }
        Ok(())
    }
}

fn stream_logs(conn: &mut Conn, req: &Request, c: &Container) -> Result<()> {
    if c.spec.log_driver == "none" {
        bail!("configured logging driver does not support reading");
    }
    let tty = c.spec.tty;
    let want_out = req.qbool("stdout");
    let want_err = req.qbool("stderr");
    let since = req.q("since").and_then(|s| s.parse::<f64>().ok()).filter(|v| *v > 0.0).map(|v| (v * 1e9) as i128);
    let until = req.q("until").and_then(|s| s.parse::<f64>().ok()).filter(|v| *v > 0.0).map(|v| (v * 1e9) as i128);
    let opts = logs::ReadOpts {
        follow: req.qbool("follow"),
        tail: req.q("tail").filter(|t| *t != "all").and_then(|t| t.parse().ok()),
        since,
        until,
        timestamps: req.qbool("timestamps"),
        details: req.qbool("details"),
    };
    let head = format!(
        "HTTP/1.1 200 OK\r\nApi-Version: {}\r\nContent-Type: {}\r\nConnection: close\r\n\r\n",
        cli::API_VERSION,
        if tty { "application/vnd.docker.raw-stream" } else { "application/vnd.docker.multiplexed-stream" }
    );
    conn.stream.write_all(head.as_bytes())?;
    let id = c.id.clone();
    let mut out = LogOutput::new(&mut conn.stream, tty, opts.follow);
    let mut connected = true;
    let result = logs::read(
        &c.log_path(),
        &opts,
        || Container::load(&id).map(|c| c.running() || c.state.status == "restarting").unwrap_or(false),
        |e, data| {
            let is_err = e.stream == "stderr";
            if (is_err && !want_err) || (!is_err && !want_out) {
                return true;
            }
            connected = out.send(if is_err { 2 } else { 1 }, data).is_ok();
            connected
        },
    );
    if connected {
        connected = out.writer.flush().is_ok();
    }
    let _ = out.writer.into_parts();
    if !connected {
        return Ok(());
    }
    result
}

fn pump(a: UnixStream, b: UnixStream) {
    let (mut a_r, mut b_w) = (a.try_clone().expect("clone"), b.try_clone().expect("clone"));
    let t = std::thread::spawn(move || {
        let _ = io::copy(&mut a_r, &mut b_w);
        let _ = b_w.shutdown(std::net::Shutdown::Write);
    });
    let (mut b_r, mut a_w) = (b, a);
    let _ = io::copy(&mut b_r, &mut a_w);
    let _ = a_w.shutdown(std::net::Shutdown::Both);
    let _ = t.join();
}

fn attach(conn: &mut Conn, req: &Request, c: &Container, st: &Shared) -> Result<()> {
    let stdin = req.qbool("stdin");
    let ctype = if c.spec.tty { "application/vnd.docker.raw-stream" } else { "application/vnd.docker.multiplexed-stream" };
    let mut upstream = None;
    if c.running() {
        upstream = Some(shim::connect_client(&c.dir()).context("attach to container monitor")?);
    } else {
        *st.pending_attach.lock().unwrap().entry(c.id.clone()).or_insert(0) += 1;
    }
    crate::events::container("attach", c, &[]);
    conn.upgrade(req, ctype)?;
    if req.qbool("logs") {
        let opts = logs::ReadOpts { follow: false, tail: None, since: None, until: None, timestamps: false, details: false };
        let mut out = conn.stream.try_clone()?;
        let tty = c.spec.tty;
        logs::read(&c.log_path(), &opts, || false, |e, data| {
            let payload = if tty { data.to_vec() } else { shim::frame(if e.stream == "stderr" { 2 } else { 1 }, data) };
            out.write_all(&payload).is_ok()
        })?;
    }
    if !req.qbool("stream") && req.q("stream").is_some() {
        return Ok(());
    }
    for _ in 0..3000 {
        if upstream.is_some() {
            break;
        }
        upstream = shim::connect_client(&c.dir()).ok();
        if upstream.is_none() {
            std::thread::sleep(Duration::from_millis(10));
        }
    }
    let mut up = upstream.ok_or_else(|| anyhow!("container did not start"))?;
    up.write_all(format!("{}\n", json!({"stdin": stdin, "stdout": req.qbool("stdout"), "stderr": req.qbool("stderr")})).as_bytes())?;
    let buffered = conn.reader.buffer().to_vec();
    if !buffered.is_empty() && stdin {
        up.write_all(&buffered)?;
    }
    pump(conn.stream.try_clone()?, up);
    Ok(())
}

const ROOTFS_READ_ONLY: &str = "container rootfs is marked read-only";
const VOLUME_READ_ONLY: &str = "mounted volume is marked read-only";

fn go_bool(value: Option<&str>) -> bool {
    !matches!(value.unwrap_or_default().trim().to_lowercase().as_str(), "" | "0" | "no" | "false" | "none")
}

fn extract_archive(c: &Container, root: &std::path::Path, path: &str, copy_uid_gid: bool, mut tar: impl Read) -> Result<()> {
    let dst = crate::mounts::secure_join(root, path);
    if !dst.exists() {
        return Err(not_found(format!("Could not find the file {} in container {}", path, c.name)));
    }
    if !dst.is_dir() {
        bail!("extraction point is not a directory");
    }
    let inside = std::path::Path::new("/").join(dst.strip_prefix(root)?);
    match c.spec.mounts.iter().find(|m| inside.starts_with(&m.destination)) {
        Some(m) if m.readonly => return Err(anyhow::Error::new(HttpError(400, VOLUME_READ_ONLY.into()))),
        None if c.spec.read_only => return Err(anyhow::Error::new(HttpError(400, ROOTFS_READ_ONLY.into()))),
        _ => {}
    }
    let owner = if copy_uid_gid && !c.spec.user.is_empty() { Some(crate::security::archive_owner(root, &c.spec.user)?) } else { None };
    if c.running() {
        return crate::transfer::unpack_in_root(root, &dst, owner, &mut tar);
    }
    image::unpack_tar_as(tar, &dst, owner)
}

fn exec_start(conn: &mut Conn, req: &Request, st: &Shared, id: &str, detach: bool) -> Result<()> {
    let (cid, mut opts) = {
        let execs = st.execs.lock().unwrap();
        let e = execs.get(id).ok_or_else(|| not_found(format!("No such exec instance: {}", id)))?;
        (e.container.clone(), e.opts.clone())
    };
    let c = find_container(&cid)?;
    opts.detach = detach;
    let p = match exec::spawn(&c, &opts, if detach { ExecIo::Null } else { ExecIo::Pipes }) {
        Ok(p) => p,
        Err(e) if !detach && runtime::exit_code_of(&e) != 125 => {
            if let Some(x) = st.execs.lock().unwrap().get_mut(id) {
                x.running = false;
                x.exit_code = Some(runtime::exit_code_of(&e));
            }
            conn.upgrade(req, if opts.tty { "application/vnd.docker.raw-stream" } else { "application/vnd.docker.multiplexed-stream" })?;
            let line = format!("{}\r\n", runtime::error_message(&e));
            let data = if opts.tty { line.into_bytes() } else { crate::shim::frame(1, line.as_bytes()) };
            conn.stream.write_all(&data)?;
            return Ok(());
        }
        Err(e) => return Err(e),
    };
    {
        let mut execs = st.execs.lock().unwrap();
        if let Some(e) = execs.get_mut(id) {
            e.running = true;
            e.pid = p.pid;
            e.pty = p.pty;
        }
    }
    let st2 = st.clone();
    let id2 = id.to_string();
    let pid = p.pid;
    let waiter = std::thread::spawn(move || {
        let code = exec::reap(pid);
        if let Some(e) = st2.execs.lock().unwrap().get_mut(&id2) {
            e.running = false;
            e.exit_code = Some(code);
            e.pty = None;
        }
    });
    if detach {
        conn.empty(200)?;
        return Ok(());
    }
    let tty = p.pty.is_some();
    conn.upgrade(req, if tty { "application/vnd.docker.raw-stream" } else { "application/vnd.docker.multiplexed-stream" })?;
    let out = conn.stream.try_clone()?;
    let input = conn.stream.try_clone()?;
    let in_target = p.pty.or(p.stdin_w);
    if let Some(fd) = in_target {
        let dup = unsafe { libc::dup(fd) };
        let is_pty = tty;
        let buffered = conn.reader.buffer().to_vec();
        std::thread::spawn(move || {
            let mut w = unsafe { std::fs::File::from_raw_fd(dup) };
            if !buffered.is_empty() {
                let _ = w.write_all(&buffered);
            }
            let mut r = input;
            let mut buf = [0u8; 8192];
            loop {
                match r.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        if w.write_all(&buf[..n]).is_err() {
                            break;
                        }
                    }
                }
            }
            if !is_pty {
                drop(w);
            } else {
                let _ = w.into_raw_fd();
                unsafe { libc::close(dup) };
            }
        });
        if !tty {
            unsafe { libc::close(fd) };
        }
    }
    let mut out = out;
    let mut srcs: Vec<(i32, u8)> = Vec::new();
    if let Some(m) = p.pty {
        srcs.push((m, 0));
    }
    if let Some(fd) = p.stdout_r {
        srcs.push((fd, 1));
    }
    if let Some(fd) = p.stderr_r {
        srcs.push((fd, 2));
    }
    let mut buf = vec![0u8; 32 * 1024];
    while !srcs.is_empty() {
        let mut pfds: Vec<libc::pollfd> = srcs.iter().map(|(fd, _)| libc::pollfd { fd: *fd, events: libc::POLLIN, revents: 0 }).collect();
        if unsafe { libc::poll(pfds.as_mut_ptr(), pfds.len() as libc::nfds_t, -1) } < 0 {
            continue;
        }
        let mut done = Vec::new();
        for (i, pfd) in pfds.iter().enumerate() {
            if pfd.revents == 0 {
                continue;
            }
            let (fd, stream) = srcs[i];
            match util::read_fd(fd, &mut buf) {
                Ok(n) if n > 0 => {
                    let payload = if stream == 0 { buf[..n].to_vec() } else { shim::frame(stream, &buf[..n]) };
                    if out.write_all(&payload).is_err() {
                        done.push(fd);
                    }
                }
                _ => done.push(fd),
            }
        }
        srcs.retain(|(fd, _)| {
            if done.contains(fd) {
                unsafe { libc::close(*fd) };
                false
            } else {
                true
            }
        });
    }
    let _ = waiter.join();
    let _ = out.shutdown(std::net::Shutdown::Both);
    let _ = conn.stream.as_raw_fd();
    Ok(())
}

fn system_cpu_ns() -> u64 {
    let s = std::fs::read_to_string("/proc/stat").unwrap_or_default();
    let tick = unsafe { libc::sysconf(libc::_SC_CLK_TCK) } as u64;
    s.lines()
        .next()
        .map(|l| l.split_whitespace().skip(1).filter_map(|x| x.parse::<u64>().ok()).sum::<u64>())
        .unwrap_or(0)
        * (1_000_000_000 / tick.max(1))
}

fn stats_json(c: &Container, pre: &Option<(u64, u64, String)>) -> (Value, (u64, u64, String)) {
    let s = crate::cgroup::stats(&c.id);
    let sys = system_cpu_ns();
    let ncpu = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1);
    let (rx, tx) = if c.running() {
        let d = std::fs::read_to_string(format!("/proc/{}/net/dev", c.state.pid)).unwrap_or_default();
        d.lines().skip(2).filter_map(|l| l.split_once(':')).filter(|(n, _)| n.trim() != "lo").map(|(_, r)| {
            let f: Vec<u64> = r.split_whitespace().filter_map(|x| x.parse().ok()).collect();
            (f.first().copied().unwrap_or(0), f.get(8).copied().unwrap_or(0))
        }).fold((0, 0), |a, b| (a.0 + b.0, a.1 + b.1))
    } else {
        (0, 0)
    };
    let now = util::rfc3339(util::now_nanos());
    let cpu_total = s.cpu_usage_usec * 1000;
    let (pre_total, pre_sys, pre_read) = pre.clone().unwrap_or((0, 0, util::rfc3339(0)));
    let mut precpu = json!({"cpu_usage": {"total_usage": pre_total, "usage_in_kernelmode": 0, "usage_in_usermode": 0}, "throttling_data": {"periods": 0, "throttled_periods": 0, "throttled_time": 0}});
    if pre_sys > 0 {
        precpu["system_cpu_usage"] = json!(pre_sys);
        precpu["online_cpus"] = json!(ncpu);
    }
    let v = json!({
        "read": now,
        "preread": pre_read,
        "id": c.id,
        "name": format!("/{}", c.name),
        "os_type": "linux",
        "num_procs": 0,
        "storage_stats": {},
        "pids_stats": {"current": s.pids},
        "cpu_stats": {"cpu_usage": {"total_usage": cpu_total, "usage_in_kernelmode": 0, "usage_in_usermode": 0}, "system_cpu_usage": sys, "online_cpus": ncpu, "throttling_data": {"periods": 0, "throttled_periods": 0, "throttled_time": 0}},
        "precpu_stats": precpu,
        "memory_stats": {"usage": s.mem_usage, "limit": s.mem_limit, "stats": {"inactive_file": 0}},
        "networks": {"eth0": {"rx_bytes": rx, "tx_bytes": tx, "rx_packets": 0, "tx_packets": 0, "rx_errors": 0, "tx_errors": 0, "rx_dropped": 0, "tx_dropped": 0}},
        "blkio_stats": {"io_service_bytes_recursive": [{"major": 0, "minor": 0, "op": "read", "value": s.io_read}, {"major": 0, "minor": 0, "op": "write", "value": s.io_write}]},
    });
    (v, (cpu_total, sys, now))
}

fn stats(conn: &mut Conn, c: &Container, stream: bool, one_shot: bool) -> Result<()> {
    let mut pre = None;
    if !stream && !one_shot {
        let (_, p) = stats_json(c, &None);
        pre = Some(p);
        std::thread::sleep(Duration::from_millis(500));
    }
    if !stream {
        let (v, _) = stats_json(c, &pre);
        conn.json(200, &v)?;
        return Ok(());
    }
    conn.start_stream("application/json")?;
    loop {
        let cur = Container::load(&c.id).unwrap_or_else(|_| c.clone());
        let (v, p) = stats_json(&cur, &pre);
        pre = Some(p);
        if conn.chunk(format!("{}\n", v).as_bytes()).is_err() {
            return Ok(());
        }
        std::thread::sleep(Duration::from_secs(1));
    }
}

fn changes(c: &Container) -> Result<Vec<Value>> {
    let img = image::load(&c.spec.image_id)?;
    let layers = img.layer_dirs();
    let mut out = Vec::new();
    let mut stack = vec![std::path::PathBuf::new()];
    while let Some(rel) = stack.pop() {
        if let Ok(rd) = std::fs::read_dir(c.upper().join(&rel)) {
            for e in rd.flatten() {
                use std::os::unix::fs::{FileTypeExt, MetadataExt};
                let relp = rel.join(e.file_name());
                if crate::transfer::init_only(&c.upper(), &relp) {
                    continue;
                }
                let md = match std::fs::symlink_metadata(e.path()) {
                    Ok(m) => m,
                    Err(_) => continue,
                };
                let kind = if md.file_type().is_char_device() && md.rdev() == 0 {
                    2
                } else if layers.iter().any(|l| std::fs::symlink_metadata(l.join(&relp)).is_ok()) {
                    0
                } else {
                    1
                };
                out.push(json!({"Path": format!("/{}", relp.display()), "Kind": kind}));
                if md.is_dir() && kind != 2 {
                    stack.push(relp);
                }
            }
        }
    }
    Ok(out)
}

fn archive_get(conn: &mut Conn, c: &Container, path: &str, head_only: bool) -> Result<()> {
    let tmp = crate::transfer::tempfile_path::TempPath::new()?;
    let stat_tmp = crate::transfer::tempfile_path::TempPath::new()?;
    let (tp, sp) = (tmp.path().to_path_buf(), stat_tmp.path().to_path_buf());
    let p = path.to_string();
    let cname = c.name.clone();
    crate::transfer::with_rootfs(c, move |root| {
        use std::os::unix::fs::MetadataExt;
        let (full, name) = crate::transfer::resolve_archive_source(root, &p);
        let md = std::fs::symlink_metadata(&full).map_err(|_| not_found(format!("Could not find the file {} in container {}", p, cname)))?;
        if crate::transfer::names_directory(&p) && !md.is_dir() {
            bail!("lstat {}: not a directory", p);
        }
        let link = if md.file_type().is_symlink() { std::fs::read_link(&full).map(|l| l.to_string_lossy().to_string()).unwrap_or_default() } else { String::new() };
        let mode_bits = (md.mode() & 0o777) | if md.is_dir() { 0x8000_0000 } else { 0 } | if md.file_type().is_symlink() { 0x0800_0000 } else { 0 };
        std::fs::write(&sp, json!({"name": name, "size": md.len(), "mode": mode_bits, "mtime": util::rfc3339(md.mtime() as i128 * 1_000_000_000), "linkTarget": link}).to_string())?;
        crate::transfer::write_copy_archive(&full, &name, std::fs::File::create(&tp)?)
    })
    .map_err(|e| if e.to_string().contains("Could not find") { not_found(e.to_string()) } else { e })?;
    use base64::Engine;
    let stat = base64::engine::general_purpose::STANDARD.encode(std::fs::read(stat_tmp.path())?);
    if head_only {
        let head = format!("HTTP/1.1 200 OK\r\nApi-Version: {}\r\nX-Docker-Container-Path-Stat: {}\r\nContent-Length: 0\r\n\r\n", cli::API_VERSION, stat);
        conn.stream.write_all(head.as_bytes())?;
        return Ok(());
    }
    conn.send_file("application/x-tar", tmp.path(), &[("X-Docker-Container-Path-Stat", &stat)])
}

struct JsonLines<'a> {
    conn: &'a mut Conn,
    key: &'static str,
    buf: Vec<u8>,
    started: bool,
}

impl Write for JsonLines<'_> {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        self.buf.extend_from_slice(data);
        while let Some(pos) = self.buf.iter().position(|b| *b == b'\n') {
            let line: Vec<u8> = self.buf.drain(..=pos).collect();
            let text = String::from_utf8_lossy(&line).to_string();
            let msg = if self.key == "status" {
                let t = text.trim_end();
                match t.split_once(": ") {
                    Some((id, st)) if id.len() == 12 && id.chars().all(|c| c.is_ascii_hexdigit()) => json!({"status": st, "id": id}),
                    _ => json!({"status": t}),
                }
            } else {
                json!({ "stream": text })
            };
            if !self.started {
                self.conn.start_stream("application/json").map_err(io::Error::other)?;
                self.started = true;
            }
            self.conn.chunk(format!("{}\r\n", msg).as_bytes())?;
        }
        Ok(data.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn names_tag_or_digest(name: &str) -> bool {
    name.contains('@') || name.rsplit('/').next().is_some_and(|last| last.contains(':'))
}

/// The references `POST /images/{name}/push` pushes: `name:tag` for an
/// explicit tag; every local tag of the repository when the name has neither
/// tag nor digest (the name itself when there is none); otherwise the name.
fn push_targets(name: &str, explicit_tag: Option<&str>, local_tags: impl FnOnce() -> Result<Vec<String>>) -> Result<Vec<String>> {
    let parsed = Reference::parse(name)?;
    Ok(match explicit_tag {
        Some(t) => vec![format!("{}:{}", name, t)],
        None if !names_tag_or_digest(name) => {
            let repo = parsed.familiar_name();
            let mut tags: Vec<String> = local_tags()?
                .into_iter()
                .filter_map(|k| k.rsplit_once(':').filter(|(r, _)| *r == repo).map(|(_, t)| t.to_string()))
                .collect();
            tags.sort();
            tags.dedup();
            if tags.is_empty() {
                vec![name.to_string()]
            } else {
                tags.into_iter().map(|t| format!("{}:{}", name, t)).collect()
            }
        }
        None => vec![name.to_string()],
    })
}

/// One line of `transfer::push` output as a push progress record: layer
/// lines (`<12 hex>: Pushed` / `Layer already exists`) become id records.
fn push_progress_record(l: &str) -> Value {
    match l.split_once(": ").filter(|(id, st)| id.len() == 12 && id.chars().all(|c| c.is_ascii_hexdigit()) && matches!(*st, "Pushed" | "Layer already exists")) {
        Some((id, st)) => json!({"status": st, "progressDetail": {}, "id": id}),
        None => json!({"status": l}),
    }
}

const REGISTRY_AUTH: &str = "x-registry-auth";

fn registry_auth(req: &Request) -> Option<String> {
    use base64::Engine;
    let encoded = req.headers.get(REGISTRY_AUTH)?.trim_end_matches('=');
    let auth: Value = serde_json::from_slice(&base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(encoded).ok()?).ok()?;
    let user = auth["username"].as_str().filter(|u| !u.is_empty())?;
    Some(crate::registry::encode_basic(user, auth["password"].as_str()?))
}

fn with_registry_auth<T>(req: &Request, image: &str, body: impl FnOnce() -> T) -> T {
    let (Some(auth), Ok(target)) = (registry_auth(req), Reference::parse(image)) else { return body() };
    crate::registry::with_credentials(Arc::new(move |registry| (registry == target.registry).then(|| auth.clone())), body)
}

fn image_create(conn: &mut Conn, req: &Request) -> Result<()> {
    if let Some(src) = req.q("fromSrc") {
        let tmp = crate::transfer::tempfile_path::TempPath::new()?;
        let src = src.to_string();
        if src == "-" {
            let mut f = std::fs::File::create(tmp.path())?;
            io::copy(&mut conn.body_reader(req), &mut f)?;
        } else {
            let resp = ureq::get(&src).call()?;
            let mut f = std::fs::File::create(tmp.path())?;
            io::copy(&mut resp.into_reader(), &mut f)?;
        }
        let repo = req.q("repo").map(|r| match req.q("tag") {
            Some(t) if !t.is_empty() => format!("{}:{}", r, t),
            _ => r.to_string(),
        });
        let changes: Vec<String> = req.query.iter().filter(|(k, _)| k.as_str() == "changes").map(|(_, v)| v.clone()).collect();
        let id = crate::transfer::import(&tmp.path().to_string_lossy(), repo.as_deref(), &changes, req.q("message").map(String::from))?;
        conn.start_stream("application/json")?;
        let _ = conn.chunk(format!("{}\r\n", json!({"status": id})).as_bytes());
        conn.end_stream()?;
        return Ok(());
    }
    let from = req.q("fromImage").ok_or_else(|| anyhow::Error::new(HttpError(400, "fromImage is required".into())))?;
    let name = match req.q("tag") {
        Some(t) if !t.is_empty() && t.starts_with("sha256:") => format!("{}@{}", from, t),
        Some(t) if !t.is_empty() => format!("{}:{}", from, t),
        _ => from.to_string(),
    };
    let _ = conn.body(req);
    let platform = req.q("platform").filter(|p| !p.is_empty()).map(String::from);
    let all_tags = req.q("tag").is_none_or(|t| t.is_empty()) && !names_tag_or_digest(from);
    let names: Vec<String> = if all_tags {
        let r = Reference::parse(from)?;
        let mut tags = crate::registry::Registry::new(&r).list_tags().map_err(|e| anyhow::Error::new(HttpError(404, runtime::error_message(&e))))?;
        tags.reverse();
        tags.into_iter().map(|t| format!("{}:{}", from, t)).collect()
    } else {
        vec![name]
    };
    let (result, started) = {
        let mut w = JsonLines { conn, key: "status", buf: Vec::new(), started: false };
        let mut r = Ok(String::new());
        for n in &names {
            let mut po = image::PullOutput { out: &mut w, quiet: false };
            r = image::pull(n, platform.as_deref(), &mut po);
            if r.is_err() {
                break;
            }
        }
        (r, w.started)
    };
    match result {
        Err(e) if !started => {
            let status = if e.downcast_ref::<image::PullDenied>().is_some() { 404 } else { 500 };
            return Err(anyhow::Error::new(HttpError(status, runtime::error_message(&e))));
        }
        Err(e) => {
            let msg = runtime::error_message(&e);
            let _ = conn.chunk(format!("{}\r\n", json!({"errorDetail": {"message": msg}, "error": msg})).as_bytes());
        }
        Ok(_) => {}
    }
    conn.end_stream()?;
    Ok(())
}

fn capture_stdout<F: FnOnce() -> Result<()>>(f: F) -> Result<String> {
    static LOCK: Mutex<()> = Mutex::new(());
    let _g = LOCK.lock().unwrap();
    let (r, w) = util::pipe_cloexec()?;
    let saved = unsafe { libc::dup(1) };
    unsafe { libc::dup2(w, 1) };
    util::close(w);
    let reader = std::thread::spawn(move || util::read_to_end_fd(r));
    let res = f();
    let _ = io::stdout().flush();
    unsafe {
        libc::dup2(saved, 1);
        libc::close(saved);
    }
    let out = reader.join().map_err(|_| anyhow!("capture thread failed"))?;
    res?;
    Ok(String::from_utf8_lossy(&out).to_string())
}

fn image_save(conn: &mut Conn, names: &[String]) -> Result<()> {
    let items = crate::transfer::save_items(names).map_err(|e| if e.to_string().starts_with("No such image") { not_found(e.to_string()) } else { e })?;
    conn.start_stream("application/x-tar")?;
    let w = io::BufWriter::with_capacity(1 << 20, ChunkWriter { conn });
    crate::transfer::save_to(w, &items, true)?.flush()?;
    conn.end_stream()?;
    Ok(())
}

struct ChunkWriter<'a> {
    conn: &'a mut Conn,
}

impl Write for ChunkWriter<'_> {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        self.conn.chunk(data)?;
        Ok(data.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn image_routes(conn: &mut Conn, req: &Request, m: &str, rest: &[&str]) -> Result<()> {
    let (name, action) = match rest.last() {
        Some(&a) if ["json", "tag", "history", "push", "get"].contains(&a) && rest.len() > 1 => (rest[..rest.len() - 1].join("/"), a),
        _ => (rest.join("/"), ""),
    };
    let resolve = |n: &str| -> Result<String> { image::resolve(n)?.ok_or_else(|| not_found(format!("No such image: {}", n))) };
    match (m, action) {
        ("GET", "json") => {
            let id = resolve(&name)?;
            conn.json(200, &inspect::image(&image::load(&id)?.with_ref(&name)))?;
        }
        ("POST", "tag") => {
            let id = resolve(&name)?;
            let repo = req.q("repo").unwrap_or_default();
            let target = match req.q("tag") {
                Some(t) if !t.is_empty() => format!("{}:{}", repo, t),
                _ => repo.to_string(),
            };
            image::tag(&id, &target)?;
            image::copy_descriptors(&name, &target)?;
            conn.empty(201)?;
        }
        ("GET", "history") => {
            let id = resolve(&name)?;
            let img = image::load(&id)?;
            let mut layers = img.config.rootfs.diff_ids.iter();
            let hist: Vec<Value> = img.config.history.iter().map(|h| {
                let size = if h.empty_layer { 0 } else { layers.next().map(|d| image::layer_size(d)).unwrap_or(0) };
                (h, size)
            }).collect::<Vec<_>>().into_iter().rev().enumerate().map(|(i, (h, size))| json!({
                "Id": if i == 0 { img.id.clone() } else { "<missing>".into() },
                "Created": (h.created.as_deref().and_then(util::parse_rfc3339).unwrap_or(0) / 1_000_000_000) as i64,
                "CreatedBy": h.created_by.clone().unwrap_or_default(),
                "Tags": if i == 0 { json!(img.tags) } else { Value::Null },
                "Size": size,
                "Comment": h.comment.clone().unwrap_or_default(),
            })).collect();
            conn.json(200, &Value::Array(hist))?;
        }
        ("POST", "push") => {
            let explicit_tag = req.q("tag").filter(|t| !t.is_empty());
            let targets = push_targets(&name, explicit_tag, || Ok(image::list()?.iter().flat_map(|i| i.tags.clone()).collect()))?;
            let _ = conn.body(req);
            let fallbacks = targets.iter().map(|t| crate::transfer::push_index_fallback(t)).collect::<Result<Vec<_>>>()?;
            conn.start_stream("application/json")?;
            for (n, (target, fallback)) in targets.iter().zip(fallbacks).enumerate() {
                match with_registry_auth(req, target, || capture_stdout(|| crate::transfer::push(target, false))) {
                    Ok(out) => {
                        for (i, l) in out.lines().enumerate() {
                            if i == 0 && n > 0 && l.starts_with("The push refers to repository") {
                                if let Some(aux) = &fallback {
                                    let _ = conn.chunk(format!("{}\r\n", json!({"progressDetail": {}, "aux": aux})).as_bytes());
                                }
                                continue;
                            }
                            let msg = push_progress_record(l);
                            let _ = conn.chunk(format!("{}\r\n", msg).as_bytes());
                            if let (0, 0, Some(aux)) = (n, i, &fallback) {
                                let _ = conn.chunk(format!("{}\r\n", json!({"progressDetail": {}, "aux": aux})).as_bytes());
                            }
                        }
                    }
                    Err(e) => {
                        let msg = runtime::error_message(&e);
                        let _ = conn.chunk(format!("{}\r\n", json!({"errorDetail": {"message": msg}, "error": msg})).as_bytes());
                        break;
                    }
                }
            }
            conn.end_stream()?;
        }
        ("GET", "get") => {
            image_save(conn, &[name])?;
        }
        ("DELETE", "") => {
            let id = resolve(&name)?;
            let img = image::load(&id)?;
            let force = req.qbool("force");
            let mut out = Vec::new();
            let key = Reference::parse(&name).ok().and_then(|r| r.tagged_key()).filter(|k| img.tags.contains(k));
            if let (Some(k), true) = (&key, img.tags.len() > 1) {
                image::untag(k)?;
                out.push(json!({"Untagged": k}));
            } else {
                let users: Vec<Container> = container::list_all()?.into_iter().filter(|c| c.spec.image_id == id).collect();
                if !users.is_empty() && !force {
                    bail!("conflict: unable to remove repository reference \"{}\" (must force) - container {} is using its referenced image {}", name, users[0].short_id(), img.short_id());
                }
                for t in &img.tags {
                    out.push(json!({"Untagged": t}));
                }
                if users.is_empty() {
                    image::delete(&id)?;
                    out.push(json!({"Deleted": img.display_id()}));
                    image::gc_layers()?;
                } else {
                    for t in &img.tags {
                        image::untag(t)?;
                    }
                }
            }
            conn.json(200, &Value::Array(out))?;
        }
        _ => {
            let _ = conn.body(req);
            conn.error(404, "page not found")?;
        }
    }
    Ok(())
}

fn distribution(name: &str) -> Result<Value> {
    let r = Reference::parse(name)?;
    let mut reg = crate::registry::Registry::new(&r);
    let reference = r.digest.clone().or_else(|| r.tag.clone()).unwrap_or_else(|| "latest".into());
    let (bytes, mt, digest) = reg.get_manifest(&reference)?;
    let v: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    let platforms: Vec<Value> = match v["manifests"].as_array() {
        Some(ms) => ms.iter().filter_map(|m| m.get("platform").cloned()).collect(),
        None => {
            let (arch, variant) = image::host_platform();
            vec![json!({"architecture": arch, "os": "linux", "variant": variant})]
        }
    };
    Ok(json!({"Descriptor": {"mediaType": mt, "digest": digest, "size": bytes.len()}, "Platforms": platforms}))
}

fn swarm_route(conn: &mut Conn, req: &Request, m: &str, sv: &[&str]) -> Result<Next> {
    use crate::swarm;
    let version = req.q("version").and_then(|v| v.parse::<u64>().ok());
    let filters = Filters::from_query(req.q("filters"))?.to_hash_map();
    let kind_of = |k: &str| if k == "secrets" { "secrets" } else { "configs" };
    match (m, sv) {
        ("GET", ["swarm"]) => conn.json(200, &swarm::inspect()?)?,
        ("POST", ["swarm", "init"]) => {
            let body = conn.body_json(req)?;
            conn.json(200, &json!(swarm::init(&body)?))?;
        }
        ("POST", ["swarm", "join"]) => {
            let body = conn.body_json(req)?;
            swarm::join(&body)?;
            conn.send(200, "text/plain", b"", &[])?;
        }
        ("POST", ["swarm", "leave"]) => {
            let _ = conn.body(req);
            swarm::leave(req.qbool("force"))?;
            conn.send(200, "text/plain", b"", &[])?;
        }
        ("POST", ["swarm", "update"]) => {
            let body = conn.body_json(req)?;
            swarm::update(version, &body, req.qbool("rotateWorkerToken"), req.qbool("rotateManagerToken"), req.qbool("rotateManagerUnlockKey"))?;
            conn.send(200, "text/plain", b"", &[])?;
        }
        ("GET", ["swarm", "unlockkey"]) => conn.json(200, &swarm::unlock_key()?)?,
        ("POST", ["swarm", "unlock"]) => {
            let body = conn.body_json(req)?;
            swarm::unlock(body["UnlockKey"].as_str().unwrap_or_default())?;
            conn.send(200, "text/plain", b"", &[])?;
        }
        ("GET", ["nodes"]) => conn.json(200, &Value::Array(swarm::nodes(&filters)?))?,
        ("GET", ["nodes", id]) => conn.json(200, &swarm::node(id)?)?,
        ("POST", ["nodes", id, "update"]) => {
            let body = conn.body_json(req)?;
            swarm::node_update(id, version, &body)?;
            conn.send(200, "text/plain", b"", &[])?;
        }
        ("DELETE", ["nodes", id]) => swarm::node_remove(id, req.qbool("force"))?,
        ("GET", ["services"]) => conn.json(200, &Value::Array(swarm::services(&filters, req.qbool("status"))?))?,
        ("POST", ["services", "create"]) => {
            let body = conn.body_json(req)?;
            conn.json(201, &swarm::service_create(&body)?)?;
        }
        ("GET", ["services", id]) => conn.json(200, &swarm::service(id)?)?,
        ("POST", ["services", id, "update"]) => {
            let body = conn.body_json(req)?;
            conn.json(200, &swarm::service_update(id, version, &body, req.q("rollback") == Some("previous"))?)?;
        }
        ("DELETE", ["services", id]) => {
            swarm::service_remove(id)?;
            conn.send(200, "text/plain", b"", &[])?;
        }
        ("GET", [k @ ("services" | "tasks"), id, "logs"]) => {
            let opts = swarm::LogOpts {
                follow: req.qbool("follow"),
                tail: req.q("tail").filter(|t| *t != "all").and_then(|t| t.parse().ok()),
                since: req.q("since").and_then(|s| s.parse::<f64>().ok()).filter(|v| *v > 0.0).map(|v| (v * 1e9) as i128),
                timestamps: req.qbool("timestamps"),
                stdout: req.qbool("stdout"),
                stderr: req.qbool("stderr"),
                details: req.qbool("details"),
            };
            if *k == "services" {
                swarm::service(id)?;
            } else {
                swarm::task(id)?;
            }
            let head = format!("HTTP/1.1 200 OK\r\nApi-Version: {}\r\nContent-Type: application/vnd.docker.multiplexed-stream\r\nConnection: close\r\n\r\n", cli::API_VERSION);
            conn.stream.write_all(head.as_bytes())?;
            let mut out = conn.stream.try_clone()?;
            let _ = swarm::logs(id, *k == "tasks", &opts, &mut out);
            return Ok(Next::Close);
        }
        ("GET", ["tasks"]) => conn.json(200, &Value::Array(swarm::tasks(&filters)?))?,
        ("GET", ["tasks", id]) => conn.json(200, &swarm::task(id)?)?,
        ("GET", [k @ ("secrets" | "configs")]) => conn.json(200, &Value::Array(swarm::secrets(kind_of(k), &filters)?))?,
        ("POST", [k @ ("secrets" | "configs"), "create"]) => {
            let body = conn.body_json(req)?;
            conn.json(201, &swarm::secret_create(kind_of(k), &body)?)?;
        }
        ("GET", [k @ ("secrets" | "configs"), id]) => conn.json(200, &swarm::secret(kind_of(k), id)?)?,
        ("POST", [k @ ("secrets" | "configs"), id, "update"]) => {
            let body = conn.body_json(req)?;
            swarm::secret_update(kind_of(k), id, version, &body)?;
            conn.send(200, "text/plain", b"", &[])?;
        }
        ("DELETE", [k @ ("secrets" | "configs"), id]) => {
            swarm::secret_remove(kind_of(k), id)?;
            conn.send(204, "text/plain", b"", &[])?;
        }
        _ => return Err(not_found("page not found".to_string())),
    }
    Ok(Next::KeepAlive)
}

fn build(conn: &mut Conn, req: &Request) -> Result<()> {
    let ctx = crate::transfer::tempfile_path::TempPath::new()?;
    std::fs::create_dir_all(ctx.path())?;
    {
        let r = conn.body_reader(req);
        let mut br = io::BufReader::new(r);
        let gz = br.fill_buf().map(|b| b.starts_with(&[0x1f, 0x8b])).unwrap_or(false);
        let reader: Box<dyn Read> = if gz { Box::new(flate2::read::MultiGzDecoder::new(br)) } else { Box::new(br) };
        let mut ar = tar::Archive::new(reader);
        ar.set_preserve_permissions(true);
        ar.unpack(ctx.path())?;
    }
    let mut tags: Vec<String> = req.query.iter().filter(|(k, _)| k.as_str() == "t").map(|(_, v)| v.clone()).collect();
    tags.sort();
    let build_args: Vec<String> = req
        .q("buildargs")
        .and_then(|s| serde_json::from_str::<BTreeMap<String, Value>>(s).ok())
        .map(|m| m.into_iter().filter_map(|(k, v)| v.as_str().map(|v| format!("{}={}", k, v))).collect())
        .unwrap_or_default();
    let labels: Vec<String> = req
        .q("labels")
        .and_then(|s| serde_json::from_str::<BTreeMap<String, String>>(s).ok())
        .map(|m| m.into_iter().map(|(k, v)| format!("{}={}", k, v)).collect())
        .unwrap_or_default();
    let df = req.q("dockerfile").map(|d| ctx.path().join(d).to_string_lossy().to_string());
    let opts = crate::build::BuildOpts {
        tags,
        attest_names: vec![],
        provenance: None,
        sbom: None,
        dockerfile: df,
        build_args,
        no_cache: req.qbool("nocache"),
        quiet: req.qbool("q"),
        target: req.q("target").filter(|t| !t.is_empty()).map(String::from),
        labels,
        platform: req.q("platform").filter(|p| !p.is_empty()).map(String::from),
        pull: req.qbool("pull"),
        context: ctx.path().to_string_lossy().to_string(),
        secrets: vec![],
        ssh: vec![],
        session: None,
        named_contexts: vec![],
        extra_hosts: req.q("extrahosts").map(|h| h.split(',').filter(|x| !x.is_empty()).map(String::from).collect()).unwrap_or_default(),
    };
    conn.start_stream("application/json")?;
    let res = {
        let w = JsonLines { conn, key: "stream", buf: Vec::new(), started: true };
        crate::build::build_with_output(&opts, Box::new(w))
    };
    match res {
        Ok(id) => {
            let shown = image::load(&id).map(|i| i.display_id().to_string()).unwrap_or(id);
            let msg = if opts.quiet { json!({"stream": format!("{}\n", shown)}) } else { json!({"aux": {"ID": shown}}) };
            let _ = conn.chunk(format!("{}\r\n", msg).as_bytes());
        }
        Err(e) => {
            let msg = runtime::error_message(&e);
            let _ = conn.chunk(format!("{}\r\n", json!({"errorDetail": {"message": msg}, "error": msg})).as_bytes());
        }
    }
    conn.end_stream()?;
    Ok(())
}


fn top_ps(pids: &[i32], args: &str) -> Result<Value> {
    let list: Vec<String> = pids.iter().map(|p| p.to_string()).collect();
    let out = std::process::Command::new("ps").args(args.split_whitespace()).arg("-q").arg(list.join(",")).output()?;
    if !out.status.success() {
        bail!("Error running ps: {}", String::from_utf8_lossy(&out.stderr).trim());
    }
    let text = String::from_utf8_lossy(&out.stdout).to_string();
    let mut lines = text.lines();
    let titles: Vec<String> = lines.next().unwrap_or_default().split_whitespace().map(String::from).collect();
    let pid_col = titles.iter().position(|t| t == "PID").ok_or_else(|| anyhow!("Couldn't find PID field in ps output"))?;
    let mut procs = Vec::new();
    for line in lines.filter(|l| !l.trim().is_empty()) {
        let mut fields: Vec<String> = Vec::new();
        let mut rest = line.trim_start();
        while fields.len() + 1 < titles.len() {
            let end = rest.find(char::is_whitespace).unwrap_or(rest.len());
            fields.push(rest[..end].to_string());
            rest = rest[end..].trim_start();
        }
        fields.push(rest.to_string());
        if fields.get(pid_col).and_then(|p| p.parse::<i32>().ok()).is_some_and(|p| pids.contains(&p)) {
            procs.push(fields);
        }
    }
    Ok(json!({"Titles": titles, "Processes": procs}))
}

fn df_usage(df: &mut Value) {
    fn usage(items: &[Value], active: usize, reclaimable: u64, total: u64) -> Value {
        if items.is_empty() {
            return json!({});
        }
        let mut u = json!({"Items": items, "TotalCount": items.len(), "TotalSize": total});
        if active > 0 {
            u["ActiveCount"] = json!(active);
        }
        if reclaimable > 0 {
            u["Reclaimable"] = json!(reclaimable);
        }
        u
    }
    let items = |df: &Value, k: &str| -> Option<Vec<Value>> { df.get(k).and_then(|v| v.as_array()).cloned() };
    if let Some(images) = items(df, "Images") {
        // Layers shared by several images count once, as in `LayersSize`.
        let total: u64 = df["LayersSize"].as_u64().unwrap_or_else(|| images.iter().map(|i| i["Size"].as_u64().unwrap_or(0)).sum());
        let reclaim: u64 = images.iter().filter(|i| i["Containers"].as_u64() == Some(0)).map(|i| i["Size"].as_u64().unwrap_or(0).saturating_sub(i["SharedSize"].as_u64().unwrap_or(0))).sum();
        let active = images.iter().filter(|i| i["Containers"].as_u64().unwrap_or(0) > 0).count();
        df["ImageUsage"] = usage(&images, active, reclaim, total);
    }
    if let Some(containers) = items(df, "Containers") {
        let total: u64 = containers.iter().map(|c| c["SizeRw"].as_u64().unwrap_or(0)).sum();
        // Paused and restarting containers hold their writable layer too.
        let live = |c: &Value| matches!(c["State"].as_str(), Some("running" | "paused" | "restarting"));
        let reclaim: u64 = containers.iter().filter(|c| !live(c)).map(|c| c["SizeRw"].as_u64().unwrap_or(0)).sum();
        let active = containers.iter().filter(|c| live(c)).count();
        df["ContainerUsage"] = usage(&containers, active, reclaim, total);
    }
    if let Some(volumes) = items(df, "Volumes") {
        let size = |v: &Value| v["UsageData"]["Size"].as_u64().unwrap_or(0);
        let total: u64 = volumes.iter().map(size).sum();
        let reclaim: u64 = volumes.iter().filter(|v| v["UsageData"]["RefCount"].as_u64() == Some(0)).map(size).sum();
        let active = volumes.iter().filter(|v| v["UsageData"]["RefCount"].as_u64().unwrap_or(0) > 0).count();
        df["VolumeUsage"] = usage(&volumes, active, reclaim, total);
    }
    if let Some(cache) = items(df, "BuildCache") {
        let total: u64 = cache.iter().map(|c| c["Size"].as_u64().unwrap_or(0)).sum();
        df["BuildCacheUsage"] = usage(&cache, 0, total, total);
    }
}

#[cfg(test)]
mod registry_auth_tests {
    use super::*;
    use base64::Engine;

    fn request(auth: &str) -> Request {
        Request { method: "POST".into(), path: String::new(), query: vec![], headers: HashMap::from([(REGISTRY_AUTH.to_string(), auth.to_string())]), version: None }
    }

    fn encoded(auth: Value) -> String {
        base64::engine::general_purpose::URL_SAFE.encode(auth.to_string())
    }

    #[test]
    fn credentials_reach_only_the_registry_of_the_image() {
        let req = request(&encoded(json!({"username": "u", "password": "p", "serveraddress": "other.invalid"})));
        let used = |registry: &str| crate::registry::docker_config_auth(registry);
        let (target, other) = with_registry_auth(&req, "target.invalid/t:1", || (used("target.invalid"), used("other.invalid")));
        assert_eq!(target, Some(crate::registry::encode_basic("u", "p")));
        assert_eq!(other, None);
        assert_eq!(used("target.invalid"), None);
    }

    #[test]
    fn a_long_password_arrives_whole_with_and_without_padding() {
        for len in 4096..4099 {
            let password: String = ('!'..='~').cycle().take(len).collect();
            let header = encoded(json!({"username": "AWS", "password": password}));
            let expected = Some(crate::registry::encode_basic("AWS", &password));
            assert_eq!(registry_auth(&request(&header)), expected);
            assert_eq!(registry_auth(&request(header.trim_end_matches('='))), expected);
        }
    }

    #[test]
    fn a_header_without_a_user_carries_no_credentials() {
        for header in [String::new(), encoded(json!({})), encoded(json!({"username": "", "password": ""}))] {
            assert_eq!(registry_auth(&request(&header)), None);
        }
    }
}

#[cfg(test)]
mod log_output_tests {
    use super::LogOutput;

    #[test]
    fn history_sends_first_payload_then_batches_complete_frames() {
        let mut out = LogOutput::new(Vec::new(), false, false);
        out.send(1, b"").unwrap();
        out.send(2, b"x").unwrap();
        let first = b"\x01\0\0\0\0\0\0\0\x02\0\0\0\0\0\0\x01x";
        assert_eq!(out.writer.get_ref(), first);
        out.send(1, b"ab").unwrap();
        assert_eq!(out.writer.get_ref(), first);
        let large = vec![42; 65536];
        out.send(2, &large).unwrap();
        out.send(1, b"z").unwrap();
        let expected = [
            first.as_slice(), b"\x01\0\0\0\0\0\0\x02ab",
            b"\x02\0\0\0\0\x01\0\0", &large, b"\x01\0\0\0\0\0\0\x01z",
        ].concat();
        assert_eq!(out.writer.into_inner().unwrap(), expected);
    }

    #[test]
    fn follow_sends_each_record_immediately_in_both_modes() {
        for tty in [false, true] {
            let mut out = LogOutput::new(Vec::new(), tty, true);
            for i in 1..=3 {
                out.send(1, b"log").unwrap();
                let record: &[u8] = if tty { b"log" } else { b"\x01\0\0\0\0\0\0\x03log" };
                assert_eq!(*out.writer.get_ref(), record.repeat(i));
            }
        }
    }
}

// This driver keeps the benchmark on the production HTTP/logging path in
// environments where the rootless/container setup cannot be run. It is never
// compiled into the fast-docker binary and never starts without an explicit socket.
#[cfg(test)]
mod log_benchmark {
    #[test]
    #[ignore = "long-running API benchmark server; used by scripts/bench_logs.py"]
    fn serve_logs_benchmark() {
        let inherited = std::env::var("FAST_DOCKER_BENCH_FDS").ok();
        let socket = std::env::var("FAST_DOCKER_BENCH_SOCKET").ok();
        if inherited.is_none() && socket.is_none() {
            return;
        }
        assert!(std::env::var_os("FAST_DOCKER_ROOT").is_some(), "benchmark requires an isolated FAST_DOCKER_ROOT");
        if let Some(inherited) = inherited {
            use std::os::fd::FromRawFd;
            let mut seen = std::collections::HashSet::new();
            let state = super::server_state();
            for value in inherited.split(',') {
                let fd: i32 = value.parse().expect("numeric benchmark file descriptor");
                assert!(fd >= 3 && seen.insert(fd), "unique non-standard benchmark file descriptor");
                let mut kind: libc::c_int = 0;
                let mut length = std::mem::size_of_val(&kind) as libc::socklen_t;
                let valid = unsafe {
                    libc::getsockopt(fd, libc::SOL_SOCKET, libc::SO_TYPE, (&mut kind as *mut libc::c_int).cast(), &mut length)
                };
                assert!(valid == 0 && kind == libc::SOCK_STREAM, "benchmark descriptor must be a stream socket");
                // The benchmark parent transfers each unique inherited descriptor
                // to this process; the production connection thread owns it.
                let stream = unsafe { std::os::unix::net::UnixStream::from_raw_fd(fd) };
                super::serve_stream(stream, state.clone());
            }
            loop {
                std::thread::park();
            }
        }
        super::serve(&socket.expect("benchmark socket path")).expect("benchmark API server");
    }
}

#[cfg(test)]
#[path = "bug_pbt/api_g3.rs"]
mod bug_pbt_g3;

#[cfg(test)]
#[path = "bug_pbt/api_g6b.rs"]
pub(crate) mod bug_pbt_g6b;

#[cfg(test)]
#[path = "bug_pbt/api.rs"]
mod bug_pbt;

#[cfg(test)]
#[path = "bug_pbt/api_g8.rs"]
mod bug_pbt_g8;

#[cfg(test)]
#[path = "bug_pbt/api_g4b.rs"]
mod bug_pbt_g4b;

#[cfg(test)]
mod commit_query_tests {
    use super::commit_pause;

    #[test]
    fn pause_defaults_on_and_only_false_words_turn_it_off() {
        for on in [None, Some(""), Some("1"), Some("true"), Some("yes"), Some("True")] {
            assert!(commit_pause(on), "{:?}", on);
        }
        for off in ["0", "no", "false", "none", "FALSE", "No"] {
            assert!(!commit_pause(Some(off)), "{:?}", off);
        }
    }
}
