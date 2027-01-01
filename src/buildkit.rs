use crate::build::{self, BuildOpts, BuildSession};
use crate::h2::{self, Conn, Stream};
use crate::image;
use crate::proto::{self, Reader, Writer};
use crate::reference::Reference;
use crate::transfer::tempfile_path::TempPath;
use crate::util;
use anyhow::{anyhow, bail, Context, Result};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::io::{Read, Write};
use std::os::unix::fs::{symlink, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

const CONTROL: &str = "/moby.buildkit.v1.Control/";
const BRIDGE: &str = "/moby.buildkit.v1.frontend.LLBBridge/";
const BUILDKIT_VERSION: &str = "v0.18.2";
const LLB_CAPS: &[&str] = &["exporter.image.attestations"];
const FRONTEND_CAPS: &[&str] = &["solve.base", "solve.inlinereturn", "resolveimage", "resolveimage.resolvemode", "readfile", "return", "returnmap", "readdir", "statfile", "importcaches", "proto.refarray"];

struct Registry<T> {
    m: Mutex<HashMap<String, T>>,
    cv: Condvar,
}

impl<T: Clone> Registry<T> {
    fn new() -> Self {
        Registry { m: Mutex::new(HashMap::new()), cv: Condvar::new() }
    }

    fn put(&self, k: &str, v: T) {
        self.m.lock().unwrap().insert(k.to_string(), v);
        self.cv.notify_all();
    }

    fn remove(&self, k: &str) {
        self.m.lock().unwrap().remove(k);
    }

    fn wait(&self, k: &str, timeout: Duration) -> Option<T> {
        let deadline = Instant::now() + timeout;
        let mut m = self.m.lock().unwrap();
        loop {
            if let Some(v) = m.get(k) {
                return Some(v.clone());
            }
            let now = Instant::now();
            if now >= deadline {
                return None;
            }
            m = self.cv.wait_timeout(m, deadline - now).unwrap().0;
        }
    }
}

fn sessions() -> &'static Registry<Arc<Conn>> {
    static R: OnceLock<Registry<Arc<Conn>>> = OnceLock::new();
    R.get_or_init(Registry::new)
}

fn builds() -> &'static Registry<Arc<Build>> {
    static R: OnceLock<Registry<Arc<Build>>> = OnceLock::new();
    R.get_or_init(Registry::new)
}

#[derive(Clone, Default)]
struct Vertex {
    digest: String,
    name: String,
    started: i128,
    completed: i128,
    cached: bool,
    error: String,
}

impl Vertex {
    fn encode(&self) -> Vec<u8> {
        let mut w = Writer::new();
        w.str(1, &self.digest).str(3, &self.name).bool(4, self.cached);
        if self.started > 0 {
            w.msg(5, &proto::timestamp(self.started));
        }
        if self.completed > 0 {
            w.msg(6, &proto::timestamp(self.completed));
        }
        w.str(7, &self.error);
        Writer::new().msg(1, &w.done()).done()
    }
}

#[derive(Default)]
struct BuildState {
    events: Vec<Vec<u8>>,
    done: bool,
    finished: Option<Instant>,
    returned: Option<std::result::Result<Vec<(String, String)>, String>>,
    refs: HashMap<String, String>,
}

struct Build {
    id: String,
    session: String,
    st: Mutex<BuildState>,
    cv: Condvar,
    cur: Mutex<Option<Vertex>>,
    seq: AtomicUsize,
    export_names: Vec<String>,
}

impl Build {
    fn new(id: &str, session: &str) -> Build {
        Build { id: id.into(), session: session.into(), st: Mutex::new(BuildState::default()), cv: Condvar::new(), cur: Mutex::new(None), seq: AtomicUsize::new(0), export_names: Vec::new() }
    }

    fn emit(&self, ev: Vec<u8>) {
        self.st.lock().unwrap().events.push(ev);
        self.cv.notify_all();
    }

    fn start(&self, name: &str) {
        self.complete(None);
        let n = self.seq.fetch_add(1, Ordering::SeqCst);
        let digest = format!("sha256:{}", hex::encode(Sha256::digest(format!("{}/{}/{}", self.id, n, name))));
        let v = Vertex { digest, name: name.into(), started: util::now_nanos(), ..Default::default() };
        self.emit(v.encode());
        *self.cur.lock().unwrap() = Some(v);
    }

    fn log(&self, data: &[u8]) {
        if self.cur.lock().unwrap().is_none() {
            self.start("[internal] build");
        }
        let digest = self.cur.lock().unwrap().as_ref().map(|v| v.digest.clone()).unwrap_or_default();
        let log = Writer::new().str(1, &digest).msg(2, &proto::timestamp(util::now_nanos())).int(3, 1).bytes(4, data).done();
        self.emit(Writer::new().msg(3, &log).done());
    }

    fn status(&self, id: &str, current: u64) {
        if self.cur.lock().unwrap().is_none() {
            self.start("[internal] build");
        }
        let digest = self.cur.lock().unwrap().as_ref().map(|v| v.digest.clone()).unwrap_or_default();
        let now = proto::timestamp(util::now_nanos());
        let st = Writer::new().str(1, id).str(2, &digest).int(4, current as i64).msg(6, &now).msg(7, &now).msg(8, &now).done();
        self.emit(Writer::new().msg(2, &st).done());
    }

    fn warn(&self, w: &crate::frontend::Warning, filename: &str, src: &str) {
        let digest = self.cur.lock().unwrap().as_ref().map(|v| v.digest.clone()).unwrap_or_default();
        let pos = |line: usize| Writer::new().int(1, line as i64).done();
        let range = Writer::new().msg(1, &pos(w.start)).msg(2, &pos(w.end)).done();
        let info = Writer::new().str(1, filename).bytes(2, src.as_bytes()).str(4, crate::frontend::LANGUAGE).done();
        let vw = Writer::new()
            .str(1, &digest)
            .int(2, 1)
            .bytes(3, crate::frontend::warning_short(w).as_bytes())
            .bytes(4, w.description.as_bytes())
            .str(5, w.url)
            .msg(6, &info)
            .msg(7, &range)
            .done();
        self.emit(Writer::new().msg(4, &vw).done());
    }

    fn cached(&self) {
        let mut cur = self.cur.lock().unwrap();
        if let Some(v) = cur.as_mut() {
            v.cached = true;
            let ev = v.encode();
            drop(cur);
            self.emit(ev);
        }
    }

    fn complete(&self, err: Option<&str>) {
        let v = self.cur.lock().unwrap().take();
        if let Some(mut v) = v {
            v.completed = util::now_nanos();
            if let Some(e) = err {
                v.error = e.to_string();
            }
            self.emit(v.encode());
        }
    }

    fn finish(&self) {
        let mut st = self.st.lock().unwrap();
        st.done = true;
        st.finished = Some(Instant::now());
        self.cv.notify_all();
    }

    fn set_returned(&self, r: std::result::Result<Vec<(String, String)>, String>) {
        self.st.lock().unwrap().returned = Some(r);
        self.cv.notify_all();
    }
}

fn register_build(b: Arc<Build>) {
    let reg = builds();
    reg.m.lock().unwrap().retain(|_, v| v.st.lock().unwrap().finished.map(|t| t.elapsed() < Duration::from_secs(300)).unwrap_or(true));
    reg.put(&b.id.clone(), b);
}

fn map_field(m: &mut BTreeMap<String, String>, b: &[u8]) -> Result<()> {
    let (k, v) = proto::map_entry(b)?;
    m.insert(k, String::from_utf8_lossy(&v).to_string());
    Ok(())
}

fn worker_record() -> Vec<u8> {
    let (arch, variant) = image::host_platform();
    let platform = Writer::new().str(1, &arch).str(2, "linux").str(3, variant.as_deref().unwrap_or("")).done();
    let hostname = fs::read_to_string("/proc/sys/kernel/hostname").unwrap_or_default().trim().to_string();
    let mut labels = BTreeMap::new();
    labels.insert("org.mobyproject.buildkit.worker.executor".to_string(), "oci".to_string());
    labels.insert("org.mobyproject.buildkit.worker.hostname".to_string(), hostname);
    labels.insert("org.mobyproject.buildkit.worker.network".to_string(), "host".to_string());
    labels.insert("org.mobyproject.buildkit.worker.snapshotter".to_string(), "overlayfs".to_string());
    Writer::new().str(1, "fast-docker").map(2, &labels).msg(3, &platform).msg(5, &buildkit_version()).done()
}

fn buildkit_version() -> Vec<u8> {
    Writer::new().str(1, "github.com/moby/buildkit").str(2, BUILDKIT_VERSION).str(3, env!("CARGO_PKG_VERSION")).done()
}

/// A `moby.buildkit.v1.PruneRequest`: `filter` (1, each a comma-separated
/// list of `key==value`, `key~=value` or bare `key` conditions, all of which
/// must hold), `keepDuration` (3, nanoseconds of recent use to keep) and
/// `reservedSpace`/`keepBytes` (4). `all` (2) selects nothing extra: no fast-docker
/// cache record is ever in use.
fn prune_request(req: &[u8]) -> Result<build::CachePrune> {
    let mut f = crate::filters::Filters::default();
    let mut all_of = Vec::new();
    let mut keep_duration = 0i64;
    let mut keep_bytes = 0u64;
    let mut r = proto::Reader::new(req);
    while let Some((field, v)) = r.next()? {
        match field {
            1 => {
                for cond in v.string().split(',').map(str::trim).filter(|c| !c.is_empty()) {
                    let (k, op, val) = ["!=", "==", "~=", "="].iter().find_map(|op| cond.split_once(op).map(|(k, v)| (k, *op, v))).unwrap_or((cond, "==", "true"));
                    if op == "!=" {
                        return Err(crate::errdefs::invalid_parameter(format!("unsupported prune filter {:?}", cond)));
                    }
                    let k = k.trim();
                    match k {
                        "until" => {}
                        // Conditions in one expression all hold: keep them
                        // apart from `Filters`, whose values of a key are
                        // alternatives.
                        "id" | "type" | "description" => all_of.push((k.to_string(), val.trim().to_string())),
                        _ => f.add(k, val.trim()),
                    }
                }
            }
            3 => keep_duration = v.uint() as i64,
            4 => keep_bytes = v.uint(),
            _ => {}
        }
    }
    let mut p = build::CachePrune::from_filters(&f, keep_bytes)?;
    p.all_of = all_of;
    if keep_duration > 0 {
        p.until = Some(util::now_nanos() - keep_duration as i128);
    }
    Ok(p)
}

fn usage_records() -> Vec<(PathBuf, Vec<u8>)> {
    let mut out = Vec::new();
    let Ok(rd) = fs::read_dir(build::cache_dir()) else { return out };
    for e in rd.flatten() {
        let Ok(cfg) = util::read_json::<image::ImageConfig>(&e.path()) else { continue };
        let md = e.metadata().ok();
        let mtime = md.as_ref().and_then(|m| m.modified().ok()).and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map(|d| d.as_nanos() as i128).unwrap_or(0);
        let size = cfg.rootfs.diff_ids.last().map(|d| image::layer_size(d)).unwrap_or(0);
        let desc = cfg.history.last().and_then(|h| h.created_by.clone()).unwrap_or_default();
        let rec = Writer::new()
            .str(1, &e.file_name().to_string_lossy())
            .uint(4, size)
            .msg(6, &proto::timestamp(mtime))
            .msg(7, &proto::timestamp(mtime))
            .int(8, 1)
            .str(9, &desc)
            .str(10, "regular")
            .done();
        out.push((e.path(), rec));
    }
    out
}

const CONTENT: &str = "/containerd.services.content.v1.Content/";
const HISTORY_COMPLETE: i64 = 1;

fn history() -> &'static Mutex<HashMap<String, Vec<serde_json::Value>>> {
    static H: std::sync::OnceLock<Mutex<HashMap<String, Vec<serde_json::Value>>>> = std::sync::OnceLock::new();
    H.get_or_init(|| Mutex::new(HashMap::new()))
}

fn record_history(build_ref: &str, images: &[(Option<String>, String)]) {
    let statements: Vec<serde_json::Value> = images
        .iter()
        .flat_map(|(_, id)| crate::transfer::attestations_for(id))
        .filter_map(|(_, manifest)| serde_json::from_slice::<serde_json::Value>(&manifest).ok())
        .flat_map(|m| m["layers"].as_array().cloned().unwrap_or_default())
        .collect();
    history().lock().unwrap().insert(build_ref.to_string(), statements);
}

fn descriptor_msg(d: &serde_json::Value) -> Vec<u8> {
    let mut w = Writer::new();
    w.str(1, d["mediaType"].as_str().unwrap_or_default()).str(2, d["digest"].as_str().unwrap_or_default()).int(3, d["size"].as_i64().unwrap_or(0));
    for (k, v) in d["annotations"].as_object().into_iter().flatten() {
        w.msg(5, &Writer::new().str(1, k).str(2, v.as_str().unwrap_or_default()).done());
    }
    w.done()
}

fn listen_build_history(s: &mut Stream) -> Result<()> {
    let req = s.recv()?.unwrap_or_default();
    let mut build_ref = String::new();
    let mut r = Reader::new(&req);
    while let Some((f, v)) = r.next()? {
        if f == 2 {
            build_ref = v.string();
        }
    }
    let Some(statements) = history().lock().unwrap().get(&build_ref).cloned() else { return Ok(()) };
    let mut result = Writer::new();
    for d in &statements {
        result.msg(2, &descriptor_msg(d));
    }
    let record = Writer::new().str(1, &build_ref).str(2, "dockerfile.v0").msg(10, &result.done()).done();
    s.send(&Writer::new().int(1, HISTORY_COMPLETE).msg(2, &record).done())
}

fn content(s: &mut Stream, method: &str) -> Result<()> {
    let req = s.recv()?.unwrap_or_default();
    let (mut digest, mut offset, mut size) = (String::new(), 0u64, 0u64);
    let mut r = Reader::new(&req);
    while let Some((f, v)) = r.next()? {
        match f {
            1 => digest = v.string(),
            2 => offset = v.uint(),
            3 => size = v.uint(),
            _ => {}
        }
    }
    let data = image::read_blob(&digest).map_err(|_| h2::Status { code: h2::NOT_FOUND, message: format!("content digest {}: not found", digest) })?;
    match method {
        "Info" => s.send(&Writer::new().msg(1, &Writer::new().str(1, &digest).int(2, data.len() as i64).done()).done()),
        "Read" => {
            let start = (offset as usize).min(data.len());
            let end = if size == 0 { data.len() } else { (start + size as usize).min(data.len()) };
            for (i, chunk) in data[start..end].chunks(1 << 20).enumerate() {
                s.send(&Writer::new().int(1, (start + i * (1 << 20)) as i64).bytes(2, chunk).done())?;
            }
            Ok(())
        }
        _ => Err(h2::Status { code: h2::UNIMPLEMENTED, message: format!("unknown method {}{}", CONTENT, method) }.into()),
    }
}

fn unary(s: &mut Stream, f: impl FnOnce(&[u8]) -> Result<Vec<u8>>) -> Result<()> {
    let req = s.recv()?.unwrap_or_default();
    let resp = f(&req)?;
    s.send(&resp)
}

pub fn handle(mut s: Stream) {
    let path = s.path().to_string();
    let res = dispatch(&mut s, &path);
    let _ = match res {
        Ok(()) => s.finish(0, ""),
        Err(e) => {
            let code = h2::status_code(&e).unwrap_or(h2::UNKNOWN);
            s.finish(code, &crate::runtime::error_message(&e))
        }
    };
}

fn dispatch(s: &mut Stream, path: &str) -> Result<()> {
    if let Some(m) = path.strip_prefix(CONTROL) {
        return match m {
            "Solve" => unary(s, solve),
            "Status" => status(s),
            "ListenBuildHistory" => listen_build_history(s),
            "ListWorkers" => unary(s, |_| Ok(Writer::new().msg(1, &worker_record()).done())),
            "Info" => unary(s, |_| Ok(Writer::new().msg(1, &buildkit_version()).done())),
            "DiskUsage" => unary(s, |_| {
                let mut w = Writer::new();
                for (_, r) in usage_records() {
                    w.msg(1, &r);
                }
                Ok(w.done())
            }),
            "Prune" => {
                let req = s.recv()?;
                let selected: std::collections::HashSet<PathBuf> = build::select_cache(&prune_request(&req.unwrap_or_default())?).into_iter().map(|(p, _)| p).collect();
                let mut removed = false;
                for (p, r) in usage_records() {
                    if selected.contains(&p) {
                        fs::remove_file(&p)?;
                        removed = true;
                        s.send(&r)?;
                    }
                }
                if removed {
                    image::gc_layers()?;
                }
                Ok(())
            }
            _ => Err(h2::Status { code: h2::UNIMPLEMENTED, message: format!("unknown method {}", path) }.into()),
        };
    }
    if let Some(m) = path.strip_prefix(BRIDGE) {
        let bid = s.header("buildkit-controlapi-buildid").unwrap_or("").to_string();
        let b = builds().wait(&bid, Duration::from_secs(10)).ok_or_else(|| h2::Status { code: h2::NOT_FOUND, message: format!("no such job {}", bid) })?;
        return match m {
            "Ping" => unary(s, |_| Ok(pong())),
            "Solve" => unary(s, |req| bridge_solve(&b, req)),
            "Return" => unary(s, |req| {
                b.set_returned(parse_return(req)?);
                Ok(Vec::new())
            }),
            "Inputs" => unary(s, |_| Ok(Vec::new())),
            _ => Err(h2::Status { code: h2::UNIMPLEMENTED, message: format!("{} is not supported by fast-docker", path) }.into()),
        };
    }
    if let Some(m) = path.strip_prefix(CONTENT) {
        return content(s, m);
    }
    Err(h2::Status { code: h2::UNIMPLEMENTED, message: format!("unknown service {}", path) }.into())
}

fn pong() -> Vec<u8> {
    let mut w = Writer::new();
    for c in FRONTEND_CAPS {
        w.msg(1, &Writer::new().str(1, c).bool(2, true).done());
    }
    for c in LLB_CAPS {
        w.msg(2, &Writer::new().str(1, c).bool(2, true).done());
    }
    w.msg(3, &worker_record());
    w.done()
}

struct SolveReq {
    id: String,
    has_def: bool,
    session: String,
    frontend: String,
    attrs: BTreeMap<String, String>,
    exporters: Vec<(String, BTreeMap<String, String>)>,
}

fn parse_solve(b: &[u8]) -> Result<SolveReq> {
    let mut r = Reader::new(b);
    let mut req = SolveReq { id: String::new(), has_def: false, session: String::new(), frontend: String::new(), attrs: BTreeMap::new(), exporters: Vec::new() };
    let (mut legacy_exp, mut legacy_attrs) = (String::new(), BTreeMap::new());
    while let Some((f, v)) = r.next()? {
        match f {
            1 => req.id = v.string(),
            2 => req.has_def = has_definition(v.bytes())?,
            3 => legacy_exp = v.string(),
            4 => map_field(&mut legacy_attrs, v.bytes())?,
            5 => req.session = v.string(),
            6 => req.frontend = v.string(),
            7 => map_field(&mut req.attrs, v.bytes())?,
            13 => {
                let mut er = Reader::new(v.bytes());
                let (mut t, mut a) = (String::new(), BTreeMap::new());
                while let Some((f, v)) = er.next()? {
                    match f {
                        1 => t = v.string(),
                        2 => map_field(&mut a, v.bytes())?,
                        _ => {}
                    }
                }
                req.exporters.push((t, a));
            }
            _ => {}
        }
    }
    if req.exporters.is_empty() && !legacy_exp.is_empty() {
        req.exporters.push((legacy_exp, legacy_attrs));
    }
    Ok(req)
}

fn has_definition(b: &[u8]) -> Result<bool> {
    let mut r = Reader::new(b);
    while let Some((f, _)) = r.next()? {
        if f == 1 {
            return Ok(true);
        }
    }
    Ok(false)
}

fn solve(b: &[u8]) -> Result<Vec<u8>> {
    let req = parse_solve(b)?;
    let mut build = Build::new(&req.id, &req.session);
    build.export_names = req
        .exporters
        .iter()
        .filter(|(kind, _)| matches!(kind.as_str(), "moby" | "image"))
        .flat_map(|(_, a)| a.get("name").map(|n| n.split(',').map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect::<Vec<_>>()).unwrap_or_default())
        .collect();
    let build = Arc::new(build);
    register_build(build.clone());
    let result = (|| -> Result<BTreeMap<String, String>> {
        let images = if req.frontend.is_empty() && !req.has_def {
            let mut st = build.st.lock().unwrap();
            loop {
                if let Some(r) = st.returned.take() {
                    let refs = r.map_err(|e| anyhow!(e))?;
                    if refs.iter().all(|(_, r)| r.is_empty()) {
                        return Ok(BTreeMap::new());
                    }
                    let mut out = Vec::new();
                    for (k, ref_id) in refs {
                        let id = st.refs.get(&ref_id).cloned().ok_or_else(|| anyhow!("build returned an unknown result {:?}", ref_id))?;
                        out.push((if k.is_empty() { None } else { Some(k) }, id));
                    }
                    break out;
                }
                if sessions().m.lock().unwrap().get(&req.session).map(|c| c.is_closed()).unwrap_or(false) {
                    bail!("build session {} closed", req.session);
                }
                st = build.cv.wait_timeout(st, Duration::from_secs(1)).unwrap().0;
            }
        } else if req.has_def {
            bail!("LLB definitions are not supported by fast-docker; use the dockerfile.v0 frontend");
        } else {
            match run_frontend(&build, &req.frontend, &req.attrs)? {
                FrontendResult::Images(images) => images,
                FrontendResult::Meta(_) => return Ok(BTreeMap::new()),
            }
        };
        let resp = export(&build, &req.exporters, &images)?;
        record_history(&req.id, &images);
        Ok(resp)
    })();
    if let Err(e) = &result {
        build.complete(Some(&crate::runtime::error_message(e)));
    }
    build.finish();
    let resp = result?;
    Ok(Writer::new().map(1, &resp).done())
}

fn status(s: &mut Stream) -> Result<()> {
    let req = s.recv()?.unwrap_or_default();
    let mut r = Reader::new(&req);
    let mut id = String::new();
    while let Some((f, v)) = r.next()? {
        if f == 1 {
            id = v.string();
        }
    }
    let b = builds().wait(&id, Duration::from_secs(60)).ok_or_else(|| h2::Status { code: h2::NOT_FOUND, message: format!("no such job {}", id) })?;
    let mut sent = 0;
    loop {
        let (batch, done) = {
            let mut st = b.st.lock().unwrap();
            if sent == st.events.len() && !st.done {
                st = b.cv.wait_timeout(st, Duration::from_secs(1)).unwrap().0;
            }
            (st.events[sent..].to_vec(), st.done)
        };
        for ev in &batch {
            s.send(ev)?;
        }
        sent += batch.len();
        if done && batch.is_empty() {
            return Ok(());
        }
        if s.is_closed() {
            bail!("client disconnected");
        }
    }
}

fn parse_return(b: &[u8]) -> Result<std::result::Result<Vec<(String, String)>, String>> {
    let mut r = Reader::new(b);
    let mut refs = Vec::new();
    let mut err: Option<String> = None;
    while let Some((f, v)) = r.next()? {
        match f {
            1 => refs = result_refs(v.bytes())?,
            2 => {
                let mut er = Reader::new(v.bytes());
                let (mut code, mut msg) = (0, String::new());
                while let Some((f, v)) = er.next()? {
                    match f {
                        1 => code = v.uint(),
                        2 => msg = v.string(),
                        _ => {}
                    }
                }
                if code != 0 {
                    err = Some(msg);
                }
            }
            _ => {}
        }
    }
    Ok(match err {
        Some(e) => Err(e),
        None => Ok(refs),
    })
}

fn ref_id(b: &[u8]) -> Result<String> {
    let mut r = Reader::new(b);
    while let Some((f, v)) = r.next()? {
        if f == 1 {
            return Ok(v.string());
        }
    }
    Ok(String::new())
}

fn result_refs(b: &[u8]) -> Result<Vec<(String, String)>> {
    let mut r = Reader::new(b);
    let mut out = Vec::new();
    while let Some((f, v)) = r.next()? {
        match f {
            1 => out.push((String::new(), v.string())),
            3 => out.push((String::new(), ref_id(v.bytes())?)),
            2 | 4 => {
                let mut mr = Reader::new(v.bytes());
                while let Some((mf, e)) = mr.next()? {
                    if mf == 1 {
                        let (k, val) = proto::map_entry(e.bytes())?;
                        let id = if f == 4 { ref_id(&val)? } else { String::from_utf8_lossy(&val).to_string() };
                        out.push((k, id));
                    }
                }
            }
            _ => {}
        }
    }
    if out.is_empty() {
        out.push((String::new(), String::new()));
    }
    Ok(out)
}

fn bridge_solve(b: &Arc<Build>, req: &[u8]) -> Result<Vec<u8>> {
    let mut r = Reader::new(req);
    let (mut frontend, mut attrs, mut has_def, mut inputs) = (String::new(), BTreeMap::new(), false, false);
    while let Some((f, v)) = r.next()? {
        match f {
            1 => has_def = has_definition(v.bytes())?,
            2 => frontend = v.string(),
            3 => map_field(&mut attrs, v.bytes())?,
            13 => inputs = true,
            _ => {}
        }
    }
    if has_def || inputs {
        bail!("LLB definitions and frontend inputs are not supported by fast-docker");
    }
    let images = match run_frontend(b, &frontend, &attrs)? {
        FrontendResult::Images(images) => images,
        FrontendResult::Meta(meta) => return Ok(Writer::new().msg(3, &Writer::new().map_bytes(10, &meta).done()).done()),
    };
    let mut meta = BTreeMap::new();
    let mut result = Writer::new();
    if let [(None, id)] = images.as_slice() {
        let ref_id = format!("ref-{}", util::random_id());
        b.st.lock().unwrap().refs.insert(ref_id.clone(), id.clone());
        meta.insert("containerimage.config".to_string(), image::read_blob(id)?);
        result.msg(3, &Writer::new().str(1, &ref_id).done());
    } else {
        let mut refmap = Writer::new();
        let mut plats = Vec::new();
        for (p, id) in &images {
            let p = p.clone().unwrap_or_default();
            let ref_id = format!("ref-{}", util::random_id());
            b.st.lock().unwrap().refs.insert(ref_id.clone(), id.clone());
            refmap.msg(1, &Writer::new().str(1, &p).msg(2, &Writer::new().str(1, &ref_id).done()).done());
            meta.insert(format!("containerimage.config/{}", p), image::read_blob(id)?);
            let cfg = image::load(id)?.config;
            let mut pj = serde_json::json!({"architecture": cfg.architecture, "os": "linux"});
            if let Some(v) = &cfg.variant {
                pj["variant"] = serde_json::json!(v);
            }
            plats.push(serde_json::json!({"id": p, "platform": pj}));
        }
        meta.insert("refs.platforms".to_string(), serde_json::to_vec(&serde_json::json!({"platforms": plats}))?);
        result.msg(4, &refmap.done());
    }
    result.map_bytes(10, &meta);
    Ok(Writer::new().msg(3, &result.done()).done())
}

struct SessionBridge {
    conn: Arc<Conn>,
    build: Arc<Build>,
    agents: Mutex<HashMap<String, Agent>>,
    prefix: String,
}

struct Agent {
    dir: TempPath,
    stop: Arc<AtomicBool>,
}

impl Drop for SessionBridge {
    fn drop(&mut self) {
        for a in self.agents.lock().unwrap().values() {
            a.stop.store(true, Ordering::SeqCst);
            let _ = UnixStream::connect(a.dir.path().join("agent.sock"));
        }
    }
}

impl BuildSession for SessionBridge {
    fn secret(&self, id: &str) -> Result<Option<Vec<u8>>> {
        match self.conn.unary("/moby.buildkit.secrets.v1.Secrets/GetSecret", &[], &Writer::new().str(1, id).done()) {
            Ok(resp) => {
                let mut r = Reader::new(&resp);
                while let Some((f, v)) = r.next()? {
                    if f == 1 {
                        return Ok(Some(v.bytes().to_vec()));
                    }
                }
                Ok(Some(Vec::new()))
            }
            Err(e) if matches!(h2::status_code(&e), Some(h2::NOT_FOUND) | Some(h2::UNIMPLEMENTED)) => Ok(None),
            Err(e) => Err(e.context(format!("secret {}", id))),
        }
    }

    fn ssh_agent(&self, id: &str) -> Result<Option<PathBuf>> {
        let mut agents = self.agents.lock().unwrap();
        if let Some(a) = agents.get(id) {
            return Ok(Some(a.dir.path().join("agent.sock")));
        }
        match self.conn.unary("/moby.sshforward.v1.SSH/CheckAgent", &[], &Writer::new().str(1, id).done()) {
            Ok(_) => {}
            Err(e) if matches!(h2::status_code(&e), Some(h2::NOT_FOUND) | Some(h2::UNIMPLEMENTED)) => return Ok(None),
            Err(e) => return Err(e.context(format!("ssh agent {}", id))),
        }
        let dir = TempPath::new()?;
        fs::create_dir_all(dir.path())?;
        let sock = dir.path().join("agent.sock");
        let listener = UnixListener::bind(&sock)?;
        fs::set_permissions(&sock, fs::Permissions::from_mode(0o600))?;
        let stop = Arc::new(AtomicBool::new(false));
        let (conn, stop2, id2) = (self.conn.clone(), stop.clone(), id.to_string());
        std::thread::spawn(move || {
            for c in listener.incoming() {
                if stop2.load(Ordering::SeqCst) {
                    break;
                }
                if let Ok(c) = c {
                    let (conn, id) = (conn.clone(), id2.clone());
                    std::thread::spawn(move || {
                        let _ = forward_agent(&conn, &id, c);
                    });
                }
            }
        });
        agents.insert(id.to_string(), Agent { dir, stop });
        Ok(Some(sock))
    }

    fn step(&self, name: &str) {
        match (self.prefix.is_empty(), name.strip_prefix('[')) {
            (false, Some(rest)) => self.build.start(&format!("[{} {}", self.prefix, rest)),
            _ => self.build.start(name),
        }
    }

    fn completed_status(&self, id: &str) {
        self.build.status(id, 0);
    }

    fn cached(&self) {
        self.build.cached();
    }
}

fn forward_agent(conn: &Arc<Conn>, id: &str, c: UnixStream) -> Result<()> {
    let mut s = conn.call("/moby.sshforward.v1.SSH/ForwardAgent", &[("buildkit.ssh.id", id)])?;
    let w = s.writer();
    let mut rd = c.try_clone()?;
    let up = std::thread::spawn(move || {
        let mut buf = vec![0u8; 32 * 1024];
        loop {
            match rd.read(&mut buf) {
                Ok(n) if n > 0 => {
                    if w.send(&Writer::new().bytes(1, &buf[..n]).done()).is_err() {
                        break;
                    }
                }
                _ => break,
            }
        }
        let _ = w.close_send();
    });
    let mut out = c;
    while let Some(m) = s.recv()? {
        let mut r = Reader::new(&m);
        while let Some((f, v)) = r.next()? {
            if f == 1 {
                out.write_all(v.bytes())?;
            }
        }
    }
    let _ = out.shutdown(std::net::Shutdown::Both);
    let _ = up.join();
    Ok(())
}

struct LogWriter(Arc<Build>);

impl Write for LogWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.log(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn credentials(conn: &Arc<Conn>, registry: &str) -> Option<String> {
    let host = if registry == crate::reference::DEFAULT_REGISTRY { "registry-1.docker.io" } else { registry };
    let resp = conn.unary("/moby.filesync.v1.Auth/Credentials", &[], &Writer::new().str(1, host).done()).ok()?;
    let mut r = Reader::new(&resp);
    let (mut user, mut secret) = (String::new(), String::new());
    while let Ok(Some((f, v))) = r.next() {
        match f {
            1 => user = v.string(),
            2 => secret = v.string(),
            _ => {}
        }
    }
    if user.is_empty() && secret.is_empty() {
        None
    } else {
        Some(crate::registry::encode_basic(&user, &secret))
    }
}

fn ignore_patterns(text: &str) -> Vec<String> {
    text.lines().map(|l| l.trim()).filter(|l| !l.is_empty() && !l.starts_with('#')).map(String::from).collect()
}

enum FrontendResult {
    Images(Vec<(Option<String>, String)>),
    Meta(BTreeMap<String, Vec<u8>>),
}

fn run_frontend(b: &Arc<Build>, frontend: &str, attrs: &BTreeMap<String, String>) -> Result<FrontendResult> {
    if frontend != "dockerfile.v0" {
        bail!("frontend {:?} is not supported by fast-docker", frontend);
    }
    for k in attrs.keys() {
        if k.starts_with("input-metadata:") {
            bail!("frontend option {} is not supported by fast-docker", k);
        }
    }
    let conn = sessions().wait(&b.session, Duration::from_secs(30)).ok_or_else(|| anyhow!("no active session for {}: context deadline exceeded", b.session))?;
    let dfname = attrs.get("filename").filter(|f| !f.is_empty()).cloned().unwrap_or_else(|| "Dockerfile".into());
    let dfdir = TempPath::new()?;
    let ctxdir = TempPath::new()?;
    fs::create_dir_all(dfdir.path())?;
    fs::create_dir_all(ctxdir.path())?;
    let specific_ignore = format!("{}.dockerignore", dfname);
    b.start(&format!("[internal] load build definition from {}", dfname));
    let n = sync_dir(&conn, "dockerfile", dfdir.path(), &[dfname.clone(), specific_ignore.clone()], &[])?;
    b.status("transferring dockerfile:", n);
    let df_path = dfdir.path().join(&dfname);
    if !df_path.is_file() {
        bail!("failed to read dockerfile: open {}: no such file or directory", dfname);
    }
    let src = fs::read_to_string(&df_path)?;
    if let Some(req) = attrs.get("requestid").filter(|r| !r.is_empty()) {
        b.complete(None);
        return Ok(FrontendResult::Meta(crate::frontend::subrequest(req, &dfname, &src, attrs)?));
    }
    let check = crate::frontend::check_config(&src, attrs)?;
    let warnings = crate::frontend::lint(&src, &check)?;
    for w in &warnings {
        b.warn(w, &dfname, &src);
    }
    if check.error && !warnings.is_empty() {
        let rules: BTreeSet<&str> = warnings.iter().map(|w| w.rule).collect();
        bail!("lint violation found for rules: {}", rules.into_iter().collect::<Vec<_>>().join(", "));
    }
    b.start("[internal] load .dockerignore");
    let ignore_text = match fs::read_to_string(dfdir.path().join(&specific_ignore)) {
        Ok(t) => {
            fs::write(ctxdir.path().join(&specific_ignore), &t)?;
            t
        }
        Err(_) => {
            sync_dir(&conn, "context", ctxdir.path(), &[".dockerignore".into()], &[])?;
            fs::read_to_string(ctxdir.path().join(".dockerignore")).unwrap_or_default()
        }
    };
    b.status("transferring context:", ignore_text.len() as u64);
    b.start("[internal] load build context");
    let n = sync_dir(&conn, "context", ctxdir.path(), &[], &ignore_patterns(&ignore_text))?;
    b.status("transferring context:", n);
    b.complete(None);
    let mut named_contexts = Vec::new();
    let mut named_dirs = Vec::new();
    for (k, v) in attrs {
        let Some(name) = k.strip_prefix("context:") else { continue };
        let nc = if let Some(r) = v.strip_prefix("docker-image://") {
            build::NamedContext::Image(r.to_string())
        } else if let Some(dir) = v.strip_prefix("local:") {
            b.start(&format!("[context {}] load from client", name));
            let t = TempPath::new()?;
            fs::create_dir_all(t.path())?;
            let n = sync_dir(&conn, dir, t.path(), &[], &[])?;
            b.log(format!("transferring {}: {}B done\n", name, n).as_bytes());
            b.complete(None);
            let p = t.path().to_path_buf();
            named_dirs.push(t);
            build::NamedContext::Dir(p)
        } else {
            bail!("build context {:?} of type {:?} is not supported by fast-docker", name, v.split(':').next().unwrap_or_default());
        };
        named_contexts.push((name.to_string(), nc));
    }
    let get = |k: &str| attrs.get(k).filter(|v| !v.is_empty()).cloned();
    let platforms: Vec<Option<String>> = match get("platform") {
        Some(p) => p.split(',').map(|x| Some(x.trim().to_string())).collect(),
        None => vec![None],
    };
    let multi = platforms.len() > 1;
    let mut images = Vec::new();
    for platform in platforms {
        let prefix = if multi { platform.clone().unwrap_or_default() } else { String::new() };
        match build_platform(b, &conn, attrs, &df_path, ctxdir.path(), platform.clone(), &prefix, &named_contexts) {
            Ok(id) => images.push((if multi { platform } else { None }, id)),
            Err(e) => {
                b.complete(Some(&crate::runtime::error_message(&e)));
                return Err(e);
            }
        }
    }
    drop(named_dirs);
    Ok(FrontendResult::Images(images))
}

#[allow(clippy::too_many_arguments)]
fn build_platform(b: &Arc<Build>, conn: &Arc<Conn>, attrs: &BTreeMap<String, String>, df_path: &Path, ctx: &Path, platform: Option<String>, prefix: &str, named: &[(String, build::NamedContext)]) -> Result<String> {
    let get = |k: &str| attrs.get(k).filter(|v| !v.is_empty()).cloned();
    let named_contexts = named
        .iter()
        .map(|(k, v)| {
            (
                k.clone(),
                match v {
                    build::NamedContext::Image(r) => build::NamedContext::Image(r.clone()),
                    build::NamedContext::Dir(d) => build::NamedContext::Dir(d.clone()),
                },
            )
        })
        .collect();
    let session: Arc<SessionBridge> = Arc::new(SessionBridge { conn: conn.clone(), build: b.clone(), agents: Mutex::new(HashMap::new()), prefix: prefix.to_string() });
    let opts = BuildOpts {
        tags: vec![],
        attest_names: b.export_names.clone(),
        provenance: attrs.get("attest:provenance").map(|v| v.split(',').find_map(|kv| kv.strip_prefix("mode=")).unwrap_or("min").to_string()),
        sbom: attrs.get("attest:sbom").filter(|v| !v.split(',').any(|kv| kv == "disabled=true")).map(|v| v.split(',').find_map(|kv| kv.strip_prefix("generator=")).unwrap_or(crate::sbom::DEFAULT_SCANNER).to_string()),
        dockerfile: Some(df_path.to_string_lossy().to_string()),
        build_args: attrs.iter().filter_map(|(k, v)| k.strip_prefix("build-arg:").map(|k| format!("{}={}", k, v))).collect(),
        no_cache: attrs.contains_key("no-cache"),
        quiet: false,
        target: get("target"),
        labels: attrs.iter().filter_map(|(k, v)| k.strip_prefix("label:").map(|k| format!("{}={}", k, v))).collect(),
        platform,
        pull: get("image-resolve-mode").as_deref() == Some("pull"),
        context: ctx.to_string_lossy().to_string(),
        secrets: vec![],
        ssh: vec![],
        session: Some(session),
        named_contexts,
        extra_hosts: get("add-hosts").map(|h| h.split(',').filter(|x| !x.is_empty()).map(String::from).collect()).unwrap_or_default(),
    };
    let creds = conn.clone();
    let id = crate::registry::with_credentials(Arc::new(move |r: &str| credentials(&creds, r)), || build::build_with_output(&opts, Box::new(LogWriter(b.clone()))))?;
    b.complete(None);
    Ok(id)
}

fn export(b: &Arc<Build>, exporters: &[(String, BTreeMap<String, String>)], images: &[(Option<String>, String)]) -> Result<BTreeMap<String, String>> {
    let host = {
        let (a, v) = image::host_platform();
        format!("linux/{}{}", a, v.map(|v| format!("/{}", v)).unwrap_or_default())
    };
    let default_id = images
        .iter()
        .find(|(_, id)| image::load(id).map(|i| image::platform_matches(&i.config, &host)).unwrap_or(false))
        .or(images.first())
        .map(|(_, id)| id.clone())
        .ok_or_else(|| anyhow!("build produced no image"))?;
    let ids: Vec<String> = images.iter().map(|(_, id)| id.clone()).collect();
    let multi = images.len() > 1;
    let mut resp = BTreeMap::new();
    let shown = image::load(&default_id)?.display_id().to_string();
    resp.insert("containerimage.digest".to_string(), shown.clone());
    if let Ok(bytes) = image::read_blob(&shown) {
        let media_type = serde_json::from_slice::<serde_json::Value>(&bytes).ok().and_then(|v| v["mediaType"].as_str().map(String::from)).unwrap_or_default();
        let descriptor = serde_json::json!({"mediaType": media_type, "digest": shown, "size": bytes.len()});
        resp.insert("containerimage.descriptor".to_string(), base64::Engine::encode(&base64::engine::general_purpose::STANDARD, serde_json::to_vec(&descriptor)?));
    }
    for (index, (kind, attrs)) in exporters.iter().enumerate() {
        let names: Vec<String> = attrs.get("name").map(|n| n.split(',').map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect()).unwrap_or_default();
        match kind.as_str() {
            "moby" | "image" => {
                b.start("exporting to image");
                for id in &ids {
                    b.status(&format!("writing image {}", image::load(id)?.display_id()), 0);
                }
                for n in &names {
                    if multi {
                        let mut v = BTreeMap::new();
                        for id in &ids {
                            v.insert(image::platform_string(&image::load(id)?.config), id.clone());
                        }
                        image::set_variants(n, &default_id, v)?;
                    } else {
                        image::tag(&default_id, n)?;
                    }
                    b.status(&format!("naming to {}", Reference::parse(n)?.full_string()), 0);
                }
                if attrs.get("push").map(|p| p == "true").unwrap_or(false) {
                    for n in &names {
                        b.log(format!("pushing {}\n", n).as_bytes());
                        crate::transfer::push_to(n, false, &mut LogWriter(b.clone()))?;
                    }
                }
                if !names.is_empty() {
                    resp.insert("image.name".to_string(), names.join(","));
                }
                b.complete(None);
            }
            "local" | "tar" => {
                b.start(&format!("exporting to client {}", if kind == "tar" { "tarball" } else { "directory" }));
                let conn = sessions().wait(&b.session, Duration::from_secs(30)).ok_or_else(|| anyhow!("no active session for {}", b.session))?;
                let root = TempPath::new()?;
                for (p, id) in images {
                    let dest = match (multi, p) {
                        (true, Some(p)) => root.path().join(p.replace('/', "_")),
                        _ => root.path().to_path_buf(),
                    };
                    build::flatten_image(id, &dest)?;
                }
                b.log(b"copying files\n");
                let n = if kind == "tar" {
                    let r = root.path().to_path_buf();
                    send_stream(&conn, index, move |out| crate::transfer::write_tree_tar(&r, out, false))?
                } else {
                    send_dir(&conn, index, root.path())?
                };
                b.log(format!("copying files {}B done\n", n).as_bytes());
                b.complete(None);
            }
            "docker" => {
                if multi {
                    bail!("docker exporter does not support exporting manifest lists, use the oci exporter instead");
                }
                b.start("exporting to docker image format");
                let conn = sessions().wait(&b.session, Duration::from_secs(30)).ok_or_else(|| anyhow!("no active session for {}", b.session))?;
                let item = vec![crate::transfer::SaveItem { id: default_id.clone(), tags: names.iter().map(|n| Reference::parse(n).ok().and_then(|r| r.tagged_key()).unwrap_or_else(|| n.clone())).collect(), variants: vec![] }];
                let n = send_stream(&conn, index, move |out| crate::transfer::save_to(out, &item, true))?;
                b.log(format!("sending tarball {}B done\n", n).as_bytes());
                b.complete(None);
            }
            "oci" => {
                b.start("exporting to oci image format");
                let conn = sessions().wait(&b.session, Duration::from_secs(30)).ok_or_else(|| anyhow!("no active session for {}", b.session))?;
                let digest = Arc::new(Mutex::new(String::new()));
                let (d2, ids2, names2) = (digest.clone(), ids.clone(), names.clone());
                let n = send_stream(&conn, index, move |out| {
                    let (out, dg) = crate::transfer::oci_archive(out, &names2, &ids2)?;
                    *d2.lock().unwrap() = dg;
                    Ok(out)
                })?;
                resp.insert("containerimage.digest".to_string(), digest.lock().unwrap().clone());
                b.log(format!("sending tarball {}B done\n", n).as_bytes());
                b.complete(None);
            }
            other => bail!("exporter {:?} is not supported by fast-docker", other),
        }
    }
    Ok(resp)
}

const MODE_DIR: u32 = 1 << 31;
const MODE_SYMLINK: u32 = 1 << 27;
const MODE_TYPE: u32 = (1 << 31) | (1 << 27) | (1 << 26) | (1 << 25) | (1 << 24) | (1 << 21) | (1 << 19);

fn unix_perm(go_mode: u32) -> u32 {
    let mut m = go_mode & 0o777;
    if go_mode & (1 << 23) != 0 {
        m |= 0o4000;
    }
    if go_mode & (1 << 22) != 0 {
        m |= 0o2000;
    }
    if go_mode & (1 << 20) != 0 {
        m |= 0o1000;
    }
    m
}

fn safe_rel(p: &str) -> Result<PathBuf> {
    let path = Path::new(p);
    if p.is_empty() || path.components().any(|c| !matches!(c, Component::Normal(_))) {
        bail!("filesync: invalid path {:?}", p);
    }
    Ok(path.to_path_buf())
}

struct Stat {
    path: String,
    mode: u32,
    mtime: i64,
    linkname: String,
}

fn parse_stat(b: &[u8]) -> Result<Stat> {
    let mut r = Reader::new(b);
    let mut s = Stat { path: String::new(), mode: 0, mtime: 0, linkname: String::new() };
    while let Some((f, v)) = r.next()? {
        match f {
            1 => s.path = v.string(),
            2 => s.mode = v.uint() as u32,
            6 => s.mtime = v.uint() as i64,
            7 => s.linkname = v.string(),
            _ => {}
        }
    }
    Ok(s)
}

const PACKET_STAT: u64 = 0;
const PACKET_REQ: u64 = 1;
const PACKET_DATA: u64 = 2;
const PACKET_FIN: u64 = 3;
const PACKET_ERR: u64 = 4;

type Packet = (u64, Option<Vec<u8>>, u32, Vec<u8>);

fn parse_packet(b: &[u8]) -> Result<Packet> {
    let mut r = Reader::new(b);
    let (mut t, mut stat, mut id, mut data) = (0, None, 0, Vec::new());
    while let Some((f, v)) = r.next()? {
        match f {
            1 => t = v.uint(),
            2 => stat = Some(v.bytes().to_vec()),
            3 => id = v.uint() as u32,
            4 => data = v.bytes().to_vec(),
            _ => {}
        }
    }
    Ok((t, stat, id, data))
}

fn set_mtime(p: &Path, nanos: i64, follow: bool) {
    let ts = libc::timespec { tv_sec: nanos.div_euclid(1_000_000_000), tv_nsec: nanos.rem_euclid(1_000_000_000) };
    let times = [ts, ts];
    let c = util::cpath(p);
    unsafe { libc::utimensat(libc::AT_FDCWD, c.as_ptr(), times.as_ptr(), if follow { 0 } else { libc::AT_SYMLINK_NOFOLLOW }) };
}

/// fsutil's sender (`send.go`) queues 128 requests and reads no further packet
/// while that queue is full.
const MAX_REQUESTS: usize = 64;

fn sync_dir(conn: &Arc<Conn>, name: &str, dest: &Path, includes: &[String], excludes: &[String]) -> Result<u64> {
    let mut md: Vec<(&str, &str)> = vec![("dir-name", name)];
    for i in includes {
        md.push(("include-patterns", i));
    }
    for e in excludes {
        md.push(("exclude-patterns", e));
    }
    let mut s = conn.call("/moby.filesync.v1.FileSync/DiffCopy", &md).with_context(|| format!("transfer {}", name))?;
    let mut files: HashMap<u32, (PathBuf, u32, i64)> = HashMap::new();
    let mut dirs: Vec<(PathBuf, u32, i64)> = Vec::new();
    let mut next_id = 0u32;
    loop {
        let pkt = s.recv()?.ok_or_else(|| anyhow!("filesync: stream ended during stat"))?;
        let (t, stat, _, data) = parse_packet(&pkt)?;
        match t {
            PACKET_STAT => {
                let Some(stat) = stat else { break };
                let id = next_id;
                next_id += 1;
                let st = parse_stat(&stat)?;
                let rel = safe_rel(&st.path)?;
                let p = dest.join(&rel);
                if st.mode & MODE_DIR != 0 {
                    fs::create_dir_all(&p)?;
                    dirs.push((p, unix_perm(st.mode), st.mtime));
                    continue;
                }
                if let Ok(m) = fs::symlink_metadata(&p) {
                    if m.is_dir() {
                        fs::remove_dir_all(&p)?;
                    } else {
                        fs::remove_file(&p)?;
                    }
                }
                if st.mode & MODE_SYMLINK != 0 {
                    symlink(&st.linkname, &p)?;
                    set_mtime(&p, st.mtime, false);
                } else if st.mode & MODE_TYPE != 0 {
                    continue;
                } else if !st.linkname.is_empty() {
                    fs::hard_link(dest.join(safe_rel(&st.linkname)?), &p)?;
                } else {
                    fs::File::create(&p)?;
                    files.insert(id, (p, unix_perm(st.mode), st.mtime));
                }
            }
            PACKET_ERR => bail!("filesync: {}", String::from_utf8_lossy(&data)),
            other => bail!("filesync: unexpected packet type {} during stat", other),
        }
    }
    let mut ids: Vec<u32> = files.keys().copied().collect();
    ids.sort();
    let mut pending = ids.len();
    let mut ids = ids.into_iter();
    let request = |s: &Stream, id: u32| s.send(&Writer::new().uint(1, PACKET_REQ).uint(3, id as u64).done());
    for id in ids.by_ref().take(MAX_REQUESTS) {
        request(&s, id)?;
    }
    let mut total = 0u64;
    let mut open: Option<(u32, fs::File)> = None;
    while pending > 0 {
        let pkt = s.recv()?.ok_or_else(|| anyhow!("filesync: stream ended during data"))?;
        let (t, _, id, data) = parse_packet(&pkt)?;
        match t {
            PACKET_DATA => {
                let (p, perm, mtime) = files.get(&id).cloned().ok_or_else(|| anyhow!("filesync: data for unknown file {}", id))?;
                if data.is_empty() {
                    open = None;
                    fs::set_permissions(&p, fs::Permissions::from_mode(perm))?;
                    set_mtime(&p, mtime, true);
                    pending -= 1;
                    if let Some(id) = ids.next() {
                        request(&s, id)?;
                    }
                    continue;
                }
                if open.as_ref().map(|(i, _)| *i != id).unwrap_or(true) {
                    open = Some((id, fs::OpenOptions::new().append(true).open(&p)?));
                }
                open.as_mut().unwrap().1.write_all(&data)?;
                total += data.len() as u64;
            }
            PACKET_ERR => bail!("filesync: {}", String::from_utf8_lossy(&data)),
            other => bail!("filesync: unexpected packet type {} during data", other),
        }
    }
    s.send(&Writer::new().uint(1, PACKET_FIN).done())?;
    while let Some(pkt) = s.recv()? {
        if parse_packet(&pkt)?.0 == PACKET_FIN {
            break;
        }
    }
    s.close_send()?;
    for (p, perm, mtime) in dirs.iter().rev() {
        fs::set_permissions(p, fs::Permissions::from_mode(*perm))?;
        set_mtime(p, *mtime, true);
    }
    Ok(total)
}

fn go_mode(md: &fs::Metadata) -> u32 {
    use std::os::unix::fs::{FileTypeExt, MetadataExt};
    let m = md.mode();
    let ft = md.file_type();
    let mut g = m & 0o777;
    if m & 0o4000 != 0 {
        g |= 1 << 23;
    }
    if m & 0o2000 != 0 {
        g |= 1 << 22;
    }
    if m & 0o1000 != 0 {
        g |= 1 << 20;
    }
    if ft.is_dir() {
        g |= MODE_DIR;
    } else if ft.is_symlink() {
        g |= MODE_SYMLINK;
    } else if ft.is_fifo() {
        g |= 1 << 25;
    } else if ft.is_socket() {
        g |= 1 << 24;
    } else if ft.is_block_device() {
        g |= 1 << 26;
    } else if ft.is_char_device() {
        g |= (1 << 26) | (1 << 21);
    }
    g
}

fn walk_sorted(root: &Path, rel: &Path, out: &mut Vec<(PathBuf, fs::Metadata)>) -> Result<()> {
    let mut names: Vec<std::ffi::OsString> = fs::read_dir(root.join(rel))?.flatten().map(|e| e.file_name()).collect();
    names.sort_by(|a, b| a.as_encoded_bytes().cmp(b.as_encoded_bytes()));
    for n in names {
        let r = rel.join(&n);
        let md = fs::symlink_metadata(root.join(&r))?;
        let is_dir = md.is_dir();
        out.push((r.clone(), md));
        if is_dir {
            walk_sorted(root, &r, out)?;
        }
    }
    Ok(())
}

fn send_dir(conn: &Arc<Conn>, exporter: usize, root: &Path) -> Result<u64> {
    use std::os::unix::fs::MetadataExt;
    let ex = exporter.to_string();
    let mut s = conn.call("/moby.filesync.v1.FileSend/DiffCopy", &[("buildkit-attachable-exporter-id", &ex)])?;
    let mut entries = Vec::new();
    walk_sorted(root, Path::new(""), &mut entries)?;
    let mut requestable: HashMap<u32, PathBuf> = HashMap::new();
    let mut links: HashMap<(u64, u64), String> = HashMap::new();
    for (i, (rel, md)) in entries.iter().enumerate() {
        let path = rel.to_string_lossy().to_string();
        let mode = go_mode(md);
        let mut linkname = String::new();
        if md.file_type().is_symlink() {
            linkname = fs::read_link(root.join(rel))?.to_string_lossy().to_string();
        } else if md.is_file() && md.nlink() > 1 {
            match links.get(&(md.dev(), md.ino())) {
                Some(first) => linkname = first.clone(),
                None => {
                    links.insert((md.dev(), md.ino()), path.clone());
                }
            }
        }
        if md.is_file() && linkname.is_empty() {
            requestable.insert(i as u32, root.join(rel));
        }
        let rdev = md.rdev();
        let stat = Writer::new()
            .str(1, &path)
            .uint(2, mode as u64)
            .uint(3, md.uid() as u64)
            .uint(4, md.gid() as u64)
            .int(5, if md.is_file() { md.size() as i64 } else { 0 })
            .int(6, md.mtime() * 1_000_000_000 + md.mtime_nsec())
            .str(7, &linkname)
            .int(8, libc::major(rdev) as i64)
            .int(9, libc::minor(rdev) as i64)
            .done();
        s.send(&Writer::new().uint(1, PACKET_STAT).msg(2, &stat).done())?;
    }
    s.send(&[])?;
    let mut total = 0u64;
    let mut buf = vec![0u8; 32 * 1024];
    loop {
        let Some(pkt) = s.recv()? else { break };
        let (t, _, id, data) = parse_packet(&pkt)?;
        match t {
            PACKET_REQ => {
                let p = requestable.remove(&id).ok_or_else(|| anyhow!("filesync: invalid file id {}", id))?;
                let mut f = fs::File::open(&p)?;
                loop {
                    let n = f.read(&mut buf)?;
                    if n == 0 {
                        break;
                    }
                    total += n as u64;
                    s.send(&Writer::new().uint(1, PACKET_DATA).uint(3, id as u64).bytes(4, &buf[..n]).done())?;
                }
                s.send(&Writer::new().uint(1, PACKET_DATA).uint(3, id as u64).done())?;
            }
            PACKET_FIN => {
                s.send(&Writer::new().uint(1, PACKET_FIN).done())?;
                s.close_send()?;
                while s.recv()?.is_some() {}
                break;
            }
            PACKET_ERR => bail!("error from receiver: {}", String::from_utf8_lossy(&data)),
            _ => {}
        }
    }
    Ok(total)
}

struct BytesOut {
    w: h2::StreamWriter,
    n: u64,
}

impl Write for BytesOut {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.w.send(&Writer::new().bytes(1, buf).done()).map_err(|e| std::io::Error::other(e.to_string()))?;
        self.n += buf.len() as u64;
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

type ByteStream = std::io::BufWriter<BytesOut>;

fn send_stream(conn: &Arc<Conn>, exporter: usize, write: impl FnOnce(ByteStream) -> Result<ByteStream>) -> Result<u64> {
    let ex = exporter.to_string();
    let mut s = conn.call("/moby.filesync.v1.FileSend/DiffCopy", &[("buildkit-attachable-exporter-id", &ex)])?;
    let out = std::io::BufWriter::with_capacity(64 * 1024, BytesOut { w: s.writer(), n: 0 });
    let out = write(out)?;
    let out = out.into_inner().map_err(|e| anyhow!(e.to_string()))?;
    s.close_send()?;
    while s.recv()?.is_some() {}
    Ok(out.n)
}

pub fn serve_session(id: &str, r: Box<dyn Read + Send>, w: UnixStream) -> Result<()> {
    if id.is_empty() {
        bail!("session id is required");
    }
    let conn = h2::client(w)?;
    sessions().put(id, conn.clone());
    let res = h2::run_client(&conn, r);
    sessions().remove(id);
    res
}

#[cfg(test)]
mod prune_request_tests {
    use super::*;

    #[test]
    fn conditions_in_one_expression_all_hold() {
        let req = Writer::new().str(1, "description~=compile,description~=release").done();
        let p = prune_request(&req).unwrap();
        let rec = |d: &str| serde_json::json!({"ID": "abc", "Type": "regular", "Description": d, "LastUsedAt": "2026-01-01T00:00:00Z"});
        assert!(p.matches(&rec("compile release build")));
        assert!(!p.matches(&rec("compile debug")));
        assert!(!p.matches(&rec("release only")));
        let req = Writer::new().str(1, "id~=ab,type==regular").done();
        let p = prune_request(&req).unwrap();
        assert!(p.matches(&rec("x")));
        assert!(!prune_request(&Writer::new().str(1, "id~=zz").done()).unwrap().matches(&rec("x")));
        assert!(prune_request(&Writer::new().str(1, "type!=regular").done()).is_err());
    }
}

#[cfg(test)]
#[path = "bug_pbt/buildkit_g6a.rs"]
mod bug_pbt_g6a;

#[cfg(test)]
#[path = "bug_pbt/buildkit_g9.rs"]
mod bug_pbt_g9;
