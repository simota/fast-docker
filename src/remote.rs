use crate::build::{BuildOpts, Ignore};
use crate::cli::client_err;
use crate::engine::{self, demux, enc, json_lines, print_stream, query, Api, Hijacked};
use crate::exec::ExecOpts;
use crate::{format, proto, tty, util};
use anyhow::{anyhow, bail, Context as _, Result};
use base64::Engine as _;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::io::{self, BufReader, IsTerminal, Read, Write};
use std::net::Shutdown;
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

const MODE_DIR: u64 = 1 << 31;
const MODE_SYMLINK: u64 = 1 << 27;
const POLL: Duration = Duration::from_millis(50);

pub fn text(v: &Value) -> &str {
    v.as_str().unwrap_or_default()
}

pub fn list(v: &Value) -> impl Iterator<Item = &Value> {
    v.as_array().into_iter().flatten()
}

pub fn container(id: &str) -> Result<Value> {
    Api.get(&format!("/containers/{}/json", enc(id)))
}

static SIGNALS: AtomicU64 = AtomicU64::new(0);

extern "C" fn note_signal(sig: libc::c_int) {
    SIGNALS.fetch_or(1 << sig, Ordering::SeqCst);
}

fn proxy_signals(id: String) {
    for s in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP, libc::SIGQUIT, libc::SIGUSR1, libc::SIGUSR2] {
        unsafe { libc::signal(s, note_signal as *const () as libc::sighandler_t) };
    }
    std::thread::spawn(move || loop {
        let pending = SIGNALS.swap(0, Ordering::SeqCst);
        for sig in (1..64).filter(|s| pending & (1 << s) != 0) {
            if let Err(e) = Api.post(&format!("/containers/{id}/kill?signal={sig}"), None) {
                eprintln!("forward signal {sig}: {e:#}");
            }
        }
        std::thread::sleep(POLL);
    });
}

fn follow_size(path: String) {
    std::thread::spawn(move || {
        let mut last = None;
        loop {
            let size = format::terminal_size(0).or_else(|| format::terminal_size(1));
            if size != last {
                if let Some((w, h)) = size {
                    if Api.post(&format!("{path}?h={h}&w={w}"), None).is_ok() {
                        last = size;
                    }
                }
            }
            std::thread::sleep(POLL * 4);
        }
    });
}

fn feed_stdin(mut to: std::os::unix::net::UnixStream, detachable: bool, detached: Arc<AtomicBool>) {
    std::thread::spawn(move || {
        let mut buf = [0u8; 16 * 1024];
        let mut held = false;
        while let Ok(n) = io::stdin().read(&mut buf) {
            if n == 0 {
                break;
            }
            if detachable {
                for b in &buf[..n] {
                    if held && *b == 0x11 {
                        detached.store(true, Ordering::SeqCst);
                        let _ = to.shutdown(Shutdown::Both);
                        return;
                    }
                    held = *b == 0x10;
                }
            }
            if to.write_all(&buf[..n]).is_err() {
                return;
            }
        }
        let _ = to.shutdown(Shutdown::Write);
    });
}

struct Conversation {
    raw: Option<tty::RawMode>,
    printer: std::thread::JoinHandle<io::Result<()>>,
    detached: Arc<AtomicBool>,
}

impl Conversation {
    fn begin(stream: Hijacked, stdin: bool, tty: bool) -> Conversation {
        let raw = if tty && stdin { tty::RawMode::enable(0) } else { None };
        let detached = Arc::new(AtomicBool::new(false));
        if stdin {
            feed_stdin(stream.writer, tty, detached.clone());
        }
        let reader = stream.reader;
        Conversation { raw, printer: std::thread::spawn(move || print_stream(reader, tty)), detached }
    }

    fn detached_at_end(self) -> Result<bool> {
        let printed = self.printer.join().map_err(|_| anyhow!("output worker panicked"))?;
        drop(self.raw);
        let detached = self.detached.load(Ordering::SeqCst);
        if !detached {
            printed?;
        }
        Ok(detached)
    }
}

fn open_attach(id: &str, stdin: bool) -> Result<Hijacked> {
    Api.hijack(&format!("/containers/{id}/attach?stream=1&stdout=1&stderr=1&stdin={}", u8::from(stdin)), None)
}

pub fn run_attached(id: &str, stdin: bool, sig_proxy: bool) -> Result<i32> {
    let c = container(id)?;
    let id = text(&c["Id"]).to_string();
    let tty = c["Config"]["Tty"] == true;
    let stream = open_attach(&id, stdin)?;
    let condition = if c["HostConfig"]["AutoRemove"] == true { "removed" } else { "next-exit" };
    let exit = Api.send("POST", &format!("/containers/{id}/wait?condition={condition}"), None)?.checked()?;
    let conversation = Conversation::begin(stream, stdin, tty);
    Api.post(&format!("/containers/{id}/start"), None)?;
    if tty {
        follow_size(format!("/containers/{id}/resize"));
    } else if sig_proxy {
        proxy_signals(id.clone());
    }
    if conversation.detached_at_end()? {
        return Ok(0);
    }
    exit_status(&Api::decode(exit)?)
}

pub fn exit_status(v: &Value) -> Result<i32> {
    if let Some(e) = v["Error"]["Message"].as_str().filter(|m| !m.is_empty()) {
        bail!("{e}");
    }
    v["StatusCode"].as_i64().map(|c| c as i32).ok_or_else(|| anyhow!("the engine reported no exit status"))
}

pub fn attach(name: &str, no_stdin: bool, sig_proxy: bool) -> Result<i32> {
    let c = container(name)?;
    if c["State"]["Running"] != true {
        return Err(client_err("cannot attach to a stopped container, start it first"));
    }
    let id = text(&c["Id"]).to_string();
    let tty = c["Config"]["Tty"] == true;
    let stdin = !no_stdin && c["Config"]["OpenStdin"] == true;
    let exit = Api.send("POST", &format!("/containers/{id}/wait"), None)?.checked()?;
    let stream = open_attach(&id, stdin)?;
    let conversation = Conversation::begin(stream, stdin, tty);
    if tty {
        follow_size(format!("/containers/{id}/resize"));
    } else if sig_proxy {
        proxy_signals(id.clone());
    }
    if conversation.detached_at_end()? {
        return Ok(0);
    }
    exit_status(&Api::decode(exit)?)
}

fn exec_body(o: &ExecOpts) -> Value {
    json!({
        "AttachStdin": o.interactive && !o.detach, "AttachStdout": !o.detach, "AttachStderr": !o.detach,
        "Tty": o.tty, "Cmd": o.cmd, "Env": o.env, "User": o.user.as_deref().unwrap_or_default(),
        "WorkingDir": o.workdir.as_deref().unwrap_or_default(), "Privileged": o.privileged, "ConsoleSize": o.console_size,
    })
}

pub fn exec_exit(id: &str) -> Result<i32> {
    Ok(Api.get(&format!("/exec/{id}/json"))?["ExitCode"].as_i64().unwrap_or(0) as i32)
}

pub fn exec(name: &str, o: &ExecOpts) -> Result<i32> {
    let created = Api.post(&format!("/containers/{}/exec", enc(name)), Some(&exec_body(o)))?;
    let id = text(&created["Id"]).to_string();
    let start = json!({"Detach": o.detach, "Tty": o.tty});
    if o.detach {
        Api.post(&format!("/exec/{id}/start"), Some(&start))?;
        return Ok(0);
    }
    let stream = Api.hijack(&format!("/exec/{id}/start"), Some(&start))?;
    let conversation = Conversation::begin(stream, o.interactive, o.tty);
    if o.tty {
        follow_size(format!("/exec/{id}/resize"));
    }
    if conversation.detached_at_end()? {
        return Ok(0);
    }
    exec_exit(&id)
}

pub fn exec_output(name: &str, o: &ExecOpts, sink: impl FnMut(u8, &[u8]) -> io::Result<()>) -> Result<i32> {
    let created = Api.post(&format!("/containers/{}/exec", enc(name)), Some(&exec_body(o)))?;
    let id = text(&created["Id"]).to_string();
    let stream = Api.hijack(&format!("/exec/{id}/start"), Some(&json!({"Detach": false, "Tty": false})))?;
    demux(stream.reader, sink)?;
    exec_exit(&id)
}

pub fn unix_time(nanos: Option<i128>) -> String {
    nanos.map(|n| format!("{}.{:09}", n.div_euclid(1_000_000_000), n.rem_euclid(1_000_000_000))).unwrap_or_default()
}

pub struct LogQuery<'a> {
    pub follow: bool,
    pub tail: Option<&'a str>,
    pub timestamps: bool,
    pub details: bool,
    pub since: Option<i128>,
    pub until: Option<i128>,
}

pub fn logs(name: &str, q: &LogQuery) -> Result<(Box<dyn io::BufRead + Send>, bool)> {
    let c = container(name)?;
    let flag = |on: bool| if on { "1" } else { "" };
    let (since, until) = (unix_time(q.since), unix_time(q.until));
    let path = format!(
        "/containers/{}/logs{}",
        text(&c["Id"]),
        query(&[("stdout", "1"), ("stderr", "1"), ("follow", flag(q.follow)), ("timestamps", flag(q.timestamps)), ("details", flag(q.details)), ("tail", q.tail.unwrap_or("all")), ("since", &since), ("until", &until)])
    );
    Ok((Api.send("GET", &path, None)?.checked()?.body, c["Config"]["Tty"] == true))
}

struct PathStat {
    mode: u64,
    link: String,
}

impl PathStat {
    fn is_dir(&self) -> bool {
        self.mode & MODE_DIR != 0
    }
}

fn archive_path(name: &str, path: &str) -> String {
    format!("/containers/{}/archive{}", enc(name), query(&[("path", path)]))
}

fn decode_stat(header: Option<&str>) -> Result<PathStat> {
    let raw = base64::engine::general_purpose::STANDARD.decode(header.ok_or_else(|| anyhow!("the engine sent no path information"))?)?;
    let v: Value = serde_json::from_slice(&raw)?;
    Ok(PathStat { mode: v["mode"].as_u64().unwrap_or(0), link: text(&v["linkTarget"]).to_string() })
}

fn stat(name: &str, path: &str) -> Result<Option<PathStat>> {
    let resp = Api.send("HEAD", &archive_path(name, path), None)?;
    match resp.status {
        404 => {
            container(name)?;
            Ok(None)
        }
        s if s >= 400 => bail!("cannot read {path} in container {name}: the engine answered {s}"),
        _ => decode_stat(resp.header("X-Docker-Container-Path-Stat")).map(Some),
    }
}

fn normal(path: &str) -> String {
    let mut parts: Vec<&str> = Vec::new();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            p => parts.push(p),
        }
    }
    format!("/{}", parts.join("/"))
}

fn follow_link(path: &str, stat: &PathStat) -> String {
    if stat.link.starts_with('/') {
        return stat.link.clone();
    }
    let parent = normal(path).rsplit_once('/').map(|(p, _)| p.to_string()).unwrap_or_default();
    normal(&format!("{parent}/{}", stat.link))
}

fn split_target(path: &str) -> (String, String) {
    let path = normal(path);
    let (dir, base) = path.rsplit_once('/').unwrap_or(("", &path));
    (if dir.is_empty() { "/".into() } else { dir.to_string() }, base.to_string())
}

fn names_contents(path: &str) -> bool {
    path == "." || path.ends_with("/.")
}

pub fn copy_from(name: &str, path: &str, dst: &str, follow: bool) -> Result<()> {
    let absolute = if path.starts_with('/') { path.to_string() } else { format!("/{path}") };
    let missing = || client_err(format!("Could not find the file {path} in container {name}"));
    let found = stat(name, &absolute)?.ok_or_else(missing)?;
    let base = split_target(&absolute).1;
    let source = if follow && found.mode & MODE_SYMLINK != 0 { follow_link(&absolute, &found) } else { absolute };
    let resp = Api.send("GET", &archive_path(name, &source), None)?.checked()?;
    let mut body = resp.body;
    if dst == "-" {
        if io::stdout().is_terminal() {
            return Err(client_err("refusing to write the archive to a terminal, redirect stdout"));
        }
        io::copy(&mut body, &mut io::stdout().lock())?;
        return Ok(());
    }
    let dst_path = Path::new(dst);
    let target = if dst_path.is_dir() {
        if names_contents(path) || base.is_empty() { dst_path.to_path_buf() } else { dst_path.join(&base) }
    } else {
        if dst.ends_with('/') && !found.is_dir() {
            return Err(client_err(format!("destination directory {dst} does not exist")));
        }
        if dst_path.exists() && found.is_dir() {
            return Err(client_err("cannot copy a directory to a file"));
        }
        dst_path.to_path_buf()
    };
    unpack(&mut tar::Archive::new(body), &target)
}

fn renamed(path: &Path, target: &Path) -> Option<PathBuf> {
    let mut parts = path.components().filter(|c| !matches!(c, Component::RootDir));
    let first = parts.next();
    let rest: PathBuf = if first == Some(Component::CurDir) { parts.collect() } else { parts.filter(|c| *c != Component::CurDir).collect() };
    let safe = rest.components().all(|c| matches!(c, Component::Normal(_)));
    safe.then(|| if rest.as_os_str().is_empty() { target.to_path_buf() } else { target.join(rest) })
}

fn unpack(archive: &mut tar::Archive<impl Read>, target: &Path) -> Result<()> {
    archive.set_preserve_permissions(true);
    let mut dirs: Vec<(PathBuf, u32)> = Vec::new();
    for entry in archive.entries()? {
        let mut entry = entry?;
        let path = entry.path()?.into_owned();
        let to = renamed(&path, target).ok_or_else(|| anyhow!("unsafe path {} in the archive", path.display()))?;
        if to != target {
            let parent = to.parent().unwrap_or(target);
            if !fs::canonicalize(parent)?.starts_with(fs::canonicalize(target)?) {
                bail!("{} leaves the destination directory", path.display());
            }
        }
        match entry.header().entry_type() {
            tar::EntryType::Directory => {
                fs::create_dir_all(&to).with_context(|| format!("create {}", to.display()))?;
                dirs.push((to, entry.header().mode()?));
            }
            tar::EntryType::Link => {
                let link = entry.link_name()?.ok_or_else(|| anyhow!("hard link without a target"))?.into_owned();
                let from = renamed(&link, target).ok_or_else(|| anyhow!("unsafe link {} in the archive", link.display()))?;
                fs::hard_link(&from, &to).with_context(|| format!("link {}", to.display()))?;
            }
            _ => {
                if fs::symlink_metadata(&to).is_ok_and(|m| !m.is_dir()) {
                    fs::remove_file(&to)?;
                }
                entry.unpack(&to).with_context(|| format!("write {}", to.display()))?;
            }
        }
    }
    for (dir, mode) in dirs.into_iter().rev() {
        fs::set_permissions(&dir, std::os::unix::fs::PermissionsExt::from_mode(mode))?;
    }
    Ok(())
}

fn tar_header(md: &fs::Metadata, owner: Option<(u64, u64)>) -> tar::Header {
    let mut h = tar::Header::new_gnu();
    h.set_metadata(md);
    let (uid, gid) = owner.unwrap_or((md.uid() as u64, md.gid() as u64));
    h.set_uid(uid);
    h.set_gid(gid);
    h
}

fn add_tree(b: &mut tar::Builder<&mut dyn Write>, from: &Path, name: &Path, owner: Option<(u64, u64)>, skip: &dyn Fn(&Path, bool) -> bool) -> Result<()> {
    let mut stack = vec![PathBuf::new()];
    while let Some(rel) = stack.pop() {
        let at = |base: &Path| if rel.as_os_str().is_empty() { base.to_path_buf() } else { base.join(&rel) };
        let (path, stored) = (at(from), at(name));
        let md = fs::symlink_metadata(&path).with_context(|| format!("read {}", path.display()))?;
        let mut h = tar_header(&md, owner);
        let kind = md.file_type();
        let dropped = !rel.as_os_str().is_empty() && skip(&rel, md.is_dir());
        if md.is_dir() {
            if !dropped && !stored.as_os_str().is_empty() {
                h.set_size(0);
                b.append_data(&mut h, &stored, io::empty())?;
            }
            let mut names: Vec<_> = fs::read_dir(&path)?.map(|e| e.map(|e| rel.join(e.file_name()))).collect::<io::Result<_>>()?;
            names.sort();
            stack.extend(names.into_iter().rev());
        } else if dropped {
            continue;
        } else if kind.is_symlink() {
            h.set_size(0);
            b.append_link(&mut h, &stored, fs::read_link(&path)?)?;
        } else if kind.is_file() {
            let file = fs::File::open(&path).with_context(|| format!("open {}", path.display()))?;
            b.append_data(&mut h, &stored, crate::transfer::SizedReader::new(file, md.len(), &stored))?;
        } else if !kind.is_socket() {
            h.set_size(0);
            b.append_data(&mut h, &stored, io::empty())?;
        }
    }
    Ok(())
}

pub fn put(name: &str, dir: &str, owner: bool, write: impl FnOnce(&mut dyn Write) -> Result<()>) -> Result<()> {
    let path = format!("/containers/{}/archive{}", enc(name), query(&[("path", dir), ("noOverwriteDirNonDir", "true"), ("copyUIDGID", if owner { "true" } else { "" })]));
    engine::Api::decode(Api.upload("PUT", &path, &[], write)?).map(drop)
}

pub fn copy_to(src: &str, name: &str, path: &str, follow: bool, archive: bool, input: Option<&Path>) -> Result<()> {
    let absolute = if path.starts_with('/') { path.to_string() } else { format!("/{path}") };
    let mut target = absolute.clone();
    let mut found = stat(name, &target)?;
    if let Some(s) = found.as_ref().filter(|s| s.mode & MODE_SYMLINK != 0) {
        target = follow_link(&target, s);
        found = stat(name, &target)?;
    }
    let into_dir = found.as_ref().is_some_and(PathStat::is_dir);
    if src == "-" {
        if !into_dir {
            return Err(client_err(format!("destination \"{name}:{path}\" must be a directory")));
        }
        return put(name, &target, archive, |out| {
            match input {
                Some(f) => io::copy(&mut fs::File::open(f)?, out)?,
                None => io::copy(&mut io::stdin().lock(), out)?,
            };
            Ok(())
        });
    }
    let given = std::path::absolute(src)?;
    let md = fs::symlink_metadata(&given).map_err(|e| client_err(format!("{src}: {e}")))?;
    let from = if follow || (md.is_symlink() && src.ends_with('/')) { fs::canonicalize(&given)? } else { given.clone() };
    let is_dir = fs::symlink_metadata(&from)?.is_dir();
    let (dir, stored) = if into_dir {
        let own = fs::canonicalize(&given).ok().and_then(|c| c.file_name().map(PathBuf::from));
        let stored = if is_dir && names_contents(src) { PathBuf::new() } else { given.file_name().map(PathBuf::from).or(own).unwrap_or_default() };
        (target, stored)
    } else {
        if found.is_some() && is_dir {
            return Err(client_err("cannot copy a directory to a file"));
        }
        if found.is_none() && absolute.ends_with('/') && !is_dir {
            return Err(client_err(format!("destination directory \"{name}:{path}\" must exist")));
        }
        let (dir, base) = split_target(&target);
        (dir, PathBuf::from(base))
    };
    put(name, &dir, archive, |out| {
        let mut b = tar::Builder::new(out);
        b.follow_symlinks(false);
        add_tree(&mut b, &from, &stored, None, &|_, _| false)?;
        b.finish()?;
        Ok(())
    })
}

pub fn sync(name: &str, trigger: &crate::watch::Trigger, path: &Path) -> Result<usize> {
    let dest = trigger.container_path(path)?;
    if fs::symlink_metadata(path).is_err_and(|e| e.kind() == io::ErrorKind::NotFound) {
        let flags = if trigger.selects_files() { "-f" } else { "-rf" };
        let o = ExecOpts { cmd: ["rm", flags, "--", &dest].map(String::from).to_vec(), tty: false, interactive: false, detach: false, env: Vec::new(), user: Some("0".into()), workdir: None, ..Default::default() };
        let mut said = Vec::new();
        let code = exec_output(name, &o, |_, data| said.write_all(data))?;
        if code != 0 {
            bail!("remove {dest}: {}", String::from_utf8_lossy(&said).trim());
        }
        return Ok(1);
    }
    let staging = std::env::temp_dir().join(format!("fast-docker-sync-{}", util::random_id()));
    fs::create_dir(&staging)?;
    let copied = trigger.sync_into(&staging, path).and_then(|n| {
        let relative = dest.trim_start_matches('/');
        put(name, "/", true, |out| {
            let mut b = tar::Builder::new(out);
            b.follow_symlinks(false);
            add_tree(&mut b, &staging.join(relative), Path::new(relative), None, &|_, _| false)?;
            b.finish()?;
            Ok(())
        })?;
        Ok(n)
    });
    fs::remove_dir_all(&staging).with_context(|| format!("remove {}", staging.display()))?;
    copied
}

pub fn export(name: &str, output: Option<&str>) -> Result<()> {
    download(&format!("/containers/{}/export", enc(name)), output)
}

pub fn download(path: &str, output: Option<&str>) -> Result<()> {
    if output.is_none() && io::stdout().is_terminal() {
        return Err(client_err("cowardly refusing to save to a terminal. Use the -o flag or redirect"));
    }
    let mut resp = Api.send("GET", path, None)?.checked()?;
    match output {
        Some(file) => io::copy(&mut resp.body, &mut fs::File::create(file).with_context(|| format!("create {file}"))?)?,
        None => io::copy(&mut resp.body, &mut io::stdout().lock())?,
    };
    Ok(())
}

pub fn progress(body: impl io::BufRead, out: &mut dyn Write) -> Result<()> {
    json_lines(body, |v| {
        if let Some(s) = v["stream"].as_str() {
            write!(out, "{s}")?;
        } else if v["progressDetail"]["current"].is_null() {
            match (v["id"].as_str(), v["status"].as_str()) {
                (Some(id), Some(status)) => writeln!(out, "{id}: {status}")?,
                (None, Some(status)) => writeln!(out, "{status}")?,
                _ => {}
            }
        }
        out.flush()?;
        Ok(())
    })
}

pub fn pull(image: &str, platform: Option<&str>, all_tags: bool, out: &mut dyn Write) -> Result<()> {
    let r = crate::reference::Reference::parse(image)?;
    let suffix = r.digest.clone().or_else(|| r.tag.clone()).unwrap_or_else(|| "latest".into());
    let name = image.split('@').next().unwrap_or(image);
    let name = name.rsplit_once(':').filter(|(_, t)| !t.contains('/')).map_or(name, |(n, _)| n);
    let path = format!("/images/create{}", query(&[("fromImage", name), ("tag", if all_tags { "" } else { &suffix }), ("platform", platform.unwrap_or_default())]));
    let (key, auth) = engine::registry_auth(image)?;
    progress(Api.send_with("POST", &path, &[(key, &auth)], None)?.checked()?.body, out)
}

pub fn push(image: &str, quiet: bool, out: &mut dyn Write) -> Result<()> {
    let name = image.rsplit_once(':').filter(|(_, t)| !t.contains('/')).unwrap_or((image, "latest"));
    let (key, auth) = engine::registry_auth(image)?;
    let resp = Api.send_with("POST", &format!("/images/{}/push{}", enc(name.0), query(&[("tag", name.1)])), &[(key, &auth)], None)?.checked()?;
    if quiet {
        return progress(resp.body, &mut io::sink());
    }
    progress(resp.body, out)
}

fn build_registries(dockerfile: &str) -> Vec<String> {
    let mut found: Vec<String> = vec![crate::reference::DEFAULT_REGISTRY.into()];
    for line in dockerfile.lines() {
        let mut words = line.split_whitespace().filter(|w| !w.starts_with("--"));
        if words.next().is_some_and(|w| w.eq_ignore_ascii_case("from")) {
            if let Some(r) = words.next().and_then(|i| crate::reference::Reference::parse(i).ok()) {
                if !found.contains(&r.registry) {
                    found.push(r.registry);
                }
            }
        }
    }
    found
}

enum Context {
    Url(String),
    Stdin,
    Dir { dir: PathBuf, ignore: Ignore, dockerfile: String, extra: Option<(String, String)> },
}

fn build_context(o: &BuildOpts) -> Result<(Context, String, Vec<String>)> {
    let named = o.dockerfile.clone().unwrap_or_else(|| "Dockerfile".into());
    let url = ["http://", "https://", "git://", "github.com/", "git@"].iter().any(|p| o.context.starts_with(p));
    if url || o.context == "-" {
        let context = if url { Context::Url(o.context.clone()) } else { Context::Stdin };
        return Ok((context, named, build_registries("")));
    }
    let dir = fs::canonicalize(&o.context).map_err(|_| client_err(format!("path {:?} not found", o.context)))?;
    if !dir.is_dir() {
        return Err(client_err(format!("path {:?} is not a directory", o.context)));
    }
    let (inside, content) = if named == "-" {
        let mut s = String::new();
        io::stdin().read_to_string(&mut s)?;
        (None, s)
    } else {
        let path = if o.dockerfile.is_some() { std::path::absolute(&named)? } else { dir.join(&named) };
        let path = fs::canonicalize(&path).map_err(|_| client_err(format!("failed to read dockerfile: open {named}: no such file or directory")))?;
        let content = fs::read_to_string(&path).with_context(|| format!("read {}", path.display()))?;
        (path.strip_prefix(&dir).ok().map(|p| p.to_string_lossy().to_string()), content)
    };
    let registries = build_registries(&content);
    let ignore = Ignore::load(&dir, inside.as_deref().unwrap_or("Dockerfile"));
    let (dockerfile, extra) = match inside {
        Some(p) => (p, None),
        None => {
            let name = format!(".dockerfile.{}", &util::random_id()[..20]);
            (name.clone(), Some((name, content)))
        }
    };
    Ok((Context::Dir { dir, ignore, dockerfile: dockerfile.clone(), extra }, dockerfile, registries))
}

fn write_context(context: &Context, out: &mut dyn Write) -> Result<()> {
    match context {
        Context::Url(_) => Ok(()),
        Context::Stdin => {
            let mut input = io::stdin().lock();
            let mut head = vec![0u8; 512];
            let mut n = 0;
            while n < head.len() {
                match input.read(&mut head[n..])? {
                    0 => break,
                    k => n += k,
                }
            }
            head.truncate(n);
            let archive = head.get(257..262) == Some(b"ustar") || head.starts_with(&[0x1f, 0x8b]) || head.starts_with(b"BZh") || head.starts_with(&[0x28, 0xb5, 0x2f, 0xfd]) || head.starts_with(&[0xfd, b'7', b'z']);
            if archive {
                out.write_all(&head)?;
                io::copy(&mut input, out)?;
                return Ok(());
            }
            input.read_to_end(&mut head)?;
            let mut b = tar::Builder::new(out);
            append_text(&mut b, "Dockerfile", &head)?;
            b.finish()?;
            Ok(())
        }
        Context::Dir { dir, ignore, dockerfile, extra } => {
            let mut b = tar::Builder::new(out);
            b.follow_symlinks(false);
            let keep = |rel: &Path| rel == Path::new(dockerfile) || rel == Path::new(".dockerignore");
            add_tree(&mut b, dir, Path::new(""), Some((0, 0)), &|rel, _| !ignore.is_empty() && !keep(rel) && ignore.excluded(&rel.to_string_lossy()))?;
            if let Some((name, content)) = extra {
                append_text(&mut b, name, content.as_bytes())?;
            }
            b.finish()?;
            Ok(())
        }
    }
}

fn append_text(b: &mut tar::Builder<&mut dyn Write>, name: &str, data: &[u8]) -> Result<()> {
    let mut h = tar::Header::new_gnu();
    h.set_size(data.len() as u64);
    h.set_mode(0o644);
    b.append_data(&mut h, name, data)?;
    Ok(())
}

pub fn build(o: &BuildOpts, out: &mut dyn Write) -> Result<String> {
    for (flag, used) in [("--secret", !o.secrets.is_empty()), ("--ssh", !o.ssh.is_empty()), ("--build-context", !o.named_contexts.is_empty())] {
        if used {
            return Err(client_err(format!("{flag} needs a BuildKit session, which fast-docker opens only for its own engine; remove {flag} or build with --context default")));
        }
    }
    let ping = Api.send("GET", "/_ping", None)?.checked()?;
    let buildkit = ping.header("Builder-Version").is_none_or(|v| v == "2");
    let (context, dockerfile, registries) = build_context(o)?;
    let pairs = |list: &[String], from_env: bool| -> Map<String, Value> {
        list.iter()
            .filter_map(|kv| match kv.split_once('=') {
                Some((k, v)) => Some((k.to_string(), json!(v))),
                None if from_env => Some((kv.clone(), json!(std::env::var(kv).ok()?))),
                None => Some((kv.clone(), json!(""))),
            })
            .collect()
    };
    let (args, labels) = (Value::Object(pairs(&o.build_args, true)).to_string(), Value::Object(pairs(&o.labels, false)).to_string());
    let flag = |on: bool| if on { "1" } else { "" };
    let mut params = vec![("version", if buildkit { "2" } else { "1" }), ("dockerfile", dockerfile.as_str()), ("buildargs", &args), ("labels", &labels), ("rm", "1"), ("nocache", flag(o.no_cache)), ("pull", flag(o.pull))];
    params.extend(o.tags.iter().map(|t| ("t", t.as_str())));
    params.push(("target", o.target.as_deref().unwrap_or_default()));
    params.push(("platform", o.platform.as_deref().unwrap_or_default()));
    let hosts: Vec<String> = o.extra_hosts.iter().map(|h| h.replacen('=', ":", 1)).collect();
    params.extend(hosts.iter().map(|h| ("extrahosts", h.as_str())));
    if let Context::Url(url) = &context {
        params.push(("remote", url));
    }
    let (key, auth) = engine::registry_config(&registries);
    let path = format!("/build{}", query(&params));
    let resp = Api.upload("POST", &path, &[(key, &auth)], |w| write_context(&context, w))?.checked()?;
    let mut trace = Trace::default();
    let mut id = String::new();
    let mut transcript = Vec::new();
    let result = json_lines(resp.body, |v| {
        let sink: &mut dyn Write = if o.quiet { &mut transcript } else { &mut *out };
        if v["id"] == "moby.buildkit.trace" {
            trace.show(&base64::engine::general_purpose::STANDARD.decode(text(&v["aux"]))?, sink)?;
        } else if let Some(found) = v["aux"]["ID"].as_str() {
            id = found.to_string();
        } else if let Some(s) = v["stream"].as_str() {
            write!(sink, "{s}")?;
        }
        sink.flush()?;
        Ok(())
    });
    if result.is_err() && o.quiet {
        out.write_all(&transcript)?;
    }
    result?;
    Ok(id)
}

#[derive(Default)]
struct Trace {
    steps: HashMap<String, Step>,
}

#[derive(Default)]
struct Step {
    number: usize,
    announced: bool,
    closed: bool,
    partial: Vec<u8>,
}

impl Trace {
    fn step(&mut self, digest: &str) -> &mut Step {
        let next = self.steps.len() + 1;
        self.steps.entry(digest.to_string()).or_insert_with(|| Step { number: next, ..Default::default() })
    }

    fn show(&mut self, status: &[u8], out: &mut dyn Write) -> Result<()> {
        let mut r = proto::Reader::new(status);
        while let Some((field, v)) = r.next()? {
            match field {
                1 => self.vertex(v.bytes(), out)?,
                3 => self.log(v.bytes(), out)?,
                _ => {}
            }
        }
        Ok(())
    }

    fn vertex(&mut self, message: &[u8], out: &mut dyn Write) -> Result<()> {
        let (mut digest, mut name, mut error) = (String::new(), String::new(), String::new());
        let (mut cached, mut started, mut completed) = (false, None, None);
        let mut r = proto::Reader::new(message);
        while let Some((field, v)) = r.next()? {
            match field {
                1 => digest = v.string(),
                3 => name = v.string(),
                4 => cached = v.uint() != 0,
                5 => started = Some(timestamp(v.bytes())?),
                6 => completed = Some(timestamp(v.bytes())?),
                7 => error = v.string(),
                _ => {}
            }
        }
        let Some(start) = started else { return Ok(()) };
        let step = self.step(&digest);
        let n = step.number;
        if !step.announced {
            step.announced = true;
            writeln!(out, "#{n} {name}")?;
        }
        if let Some(end) = completed.filter(|_| !step.closed) {
            step.closed = true;
            if !step.partial.is_empty() {
                writeln!(out, "#{n} {}", String::from_utf8_lossy(&step.partial))?;
            }
            match (error.is_empty(), cached) {
                (false, _) => writeln!(out, "#{n} ERROR: {error}\n")?,
                (_, true) => writeln!(out, "#{n} CACHED\n")?,
                _ => writeln!(out, "#{n} DONE {:.1}s\n", (end - start).max(0) as f64 / 1e9)?,
            }
        }
        Ok(())
    }

    fn log(&mut self, message: &[u8], out: &mut dyn Write) -> Result<()> {
        let (mut digest, mut data) = (String::new(), Vec::new());
        let mut r = proto::Reader::new(message);
        while let Some((field, v)) = r.next()? {
            match field {
                1 => digest = v.string(),
                4 => data = v.bytes().to_vec(),
                _ => {}
            }
        }
        let step = self.step(&digest);
        step.partial.extend(data);
        while let Some(i) = step.partial.iter().position(|b| *b == b'\n') {
            let line: Vec<u8> = step.partial.drain(..=i).collect();
            write!(out, "#{} {}", step.number, String::from_utf8_lossy(&line))?;
        }
        Ok(())
    }
}

fn timestamp(message: &[u8]) -> Result<i128> {
    let (mut secs, mut nanos) = (0, 0);
    let mut r = proto::Reader::new(message);
    while let Some((field, v)) = r.next()? {
        match field {
            1 => secs = v.uint() as i128,
            2 => nanos = v.uint() as i128,
            _ => {}
        }
    }
    Ok(secs * 1_000_000_000 + nanos)
}

fn stats_row(s: &Value, name: &str, id: &str, no_trunc: bool) -> Value {
    let n = |v: &Value| v.as_u64().unwrap_or(0);
    let (cpu, before) = (&s["cpu_stats"], &s["precpu_stats"]);
    let used = n(&cpu["cpu_usage"]["total_usage"]).saturating_sub(n(&before["cpu_usage"]["total_usage"])) as f64;
    let system = n(&cpu["system_cpu_usage"]).saturating_sub(n(&before["system_cpu_usage"])) as f64;
    let percent = if system > 0.0 { used / system * n(&cpu["online_cpus"]).max(1) as f64 * 100.0 } else { 0.0 };
    let memory = &s["memory_stats"];
    let usage = n(&memory["usage"]).saturating_sub(n(&memory["stats"]["inactive_file"]));
    let limit = n(&memory["limit"]);
    let networks: Vec<&Value> = s["networks"].as_object().map(|m| m.values().collect()).unwrap_or_default();
    let net = |k: &str| networks.iter().map(|v| n(&v[k])).sum::<u64>();
    let block = |op: &str| list(&s["blkio_stats"]["io_service_bytes_recursive"]).filter(|e| text(&e["op"]).eq_ignore_ascii_case(op)).map(|e| n(&e["value"])).sum::<u64>();
    let id = if no_trunc { id } else { &id[..id.len().min(12)] };
    json!({
        "Container": id, "ID": id, "Name": name,
        "CPUPerc": format!("{percent:.2}%"),
        "MemUsage": format!("{} / {}", util::human_bytes_binary(usage), util::human_bytes_binary(limit)),
        "MemPerc": format!("{:.2}%", if limit > 0 { usage as f64 / limit as f64 * 100.0 } else { 0.0 }),
        "NetIO": format!("{} / {}", util::human_size(net("rx_bytes")), util::human_size(net("tx_bytes"))),
        "BlockIO": format!("{} / {}", util::human_size(block("read")), util::human_size(block("write"))),
        "PIDs": n(&s["pids_stats"]["current"]).to_string(),
    })
}

pub fn stats(pick: impl Fn() -> Result<Vec<(String, String)>>, no_stream: bool, no_trunc: bool, fmt: Option<String>) -> Result<i32> {
    loop {
        let picked = pick()?;
        let rows = std::thread::scope(|sc| {
            let jobs: Vec<_> = picked.iter().map(|(id, name)| (id, name, sc.spawn(move || Api.get(&format!("/containers/{id}/stats?stream=false"))))).collect();
            jobs.into_iter().map(|(id, name, job)| job.join().map_err(|_| anyhow!("stats worker panicked"))?.map(|s| stats_row(&s, name, id, no_trunc))).collect::<Vec<Result<Value>>>()
        });
        let rows: Vec<Value> = rows.into_iter().filter(|r| no_stream || !r.as_ref().is_err_and(engine::not_found)).collect::<Result<_>>()?;
        if !crate::cli::show_stats(&rows, no_stream, fmt.as_deref())? {
            return Ok(0);
        }
        if rows.is_empty() {
            std::thread::sleep(Duration::from_secs(1));
        }
    }
}

pub fn events(since: Option<i128>, until: Option<i128>, filters: &str, mut sink: impl FnMut(&Value) -> bool) -> Result<()> {
    let (since, until) = (unix_time(since), unix_time(until));
    let resp = Api.send("GET", &format!("/events{}", query(&[("since", &since), ("until", &until), ("filters", filters)])), None)?.checked()?;
    for ev in serde_json::Deserializer::from_reader(BufReader::new(resp.body)).into_iter::<Value>() {
        if !sink(&ev?) {
            return Ok(());
        }
    }
    Ok(())
}

pub fn label_text(labels: &Value) -> String {
    let sorted: BTreeMap<&String, &Value> = labels.as_object().into_iter().flatten().collect();
    sorted.iter().map(|(k, v)| format!("{k}={}", text(v))).collect::<Vec<_>>().join(",")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn container_paths() {
        assert_eq!(split_target("/a/b/"), ("/a".into(), "b".into()));
        assert_eq!(split_target("/x"), ("/".into(), "x".into()));
        assert_eq!(split_target("/"), ("/".into(), String::new()));
        assert_eq!(normal("/a/../b/./c"), "/b/c");
        let link = |target: &str| PathStat { mode: MODE_SYMLINK, link: target.into() };
        assert_eq!(follow_link("/a/l", &link("../t")), "/t");
        assert_eq!(follow_link("/a/l", &link("/abs")), "/abs");
        assert!(names_contents("d/.") && names_contents(".") && !names_contents("d."));
    }

    #[test]
    fn archives_cannot_leave_the_destination() {
        let to = |p: &str| renamed(Path::new(p), Path::new("/d"));
        assert_eq!(to("src/a/b"), Some("/d/a/b".into()));
        assert_eq!(to("src"), Some("/d".into()));
        assert_eq!(to("./f"), Some("/d/f".into()));
        assert_eq!(to("src/../../etc"), None);

        let base = std::env::temp_dir().join(format!("fast-docker-unpack-{}", util::random_id()));
        fs::create_dir_all(base.join("out")).unwrap();
        let mut b = tar::Builder::new(Vec::new());
        let mut h = tar::Header::new_gnu();
        h.set_entry_type(tar::EntryType::Directory);
        h.set_mode(0o755);
        h.set_size(0);
        b.append_data(&mut h, "s", io::empty()).unwrap();
        let mut h = tar::Header::new_gnu();
        h.set_entry_type(tar::EntryType::Symlink);
        h.set_size(0);
        b.append_link(&mut h, "s/l", "../..").unwrap();
        let mut h = tar::Header::new_gnu();
        h.set_mode(0o644);
        h.set_size(1);
        b.append_data(&mut h, "s/l/escaped", &b"x"[..]).unwrap();
        let data = b.into_inner().unwrap();
        assert!(unpack(&mut tar::Archive::new(&data[..]), &base.join("out/s")).is_err());
        assert!(!base.join("escaped").exists());
        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn build_progress_reads_like_buildkit() {
        let vertex = |done: bool| {
            let mut w = proto::Writer::new();
            w.str(1, "sha256:a").str(3, "[1/1] RUN x").msg(5, &proto::timestamp(1_000_000_000));
            if done {
                w.msg(6, &proto::timestamp(2_500_000_000));
            }
            w.done()
        };
        let log = proto::Writer::new().str(1, "sha256:a").uint(3, 1).bytes(4, b"one\ntwo").done();
        let mut out = Vec::new();
        let mut t = Trace::default();
        for (field, m) in [(1, vertex(false)), (3, log), (1, vertex(true)), (1, vertex(true))] {
            t.show(&proto::Writer::new().msg(field, &m).done(), &mut out).unwrap();
        }
        assert_eq!(String::from_utf8(out).unwrap(), "#1 [1/1] RUN x\n#1 one\n#1 two\n#1 DONE 1.5s\n\n");
    }

    #[test]
    fn cpu_and_memory_figures() {
        let s = json!({
            "cpu_stats": {"cpu_usage": {"total_usage": 300}, "system_cpu_usage": 2000, "online_cpus": 4},
            "precpu_stats": {"cpu_usage": {"total_usage": 100}, "system_cpu_usage": 1000},
            "memory_stats": {"usage": 3072, "limit": 4096, "stats": {"inactive_file": 1024}},
            "networks": {"eth0": {"rx_bytes": 1000, "tx_bytes": 5}}, "pids_stats": {"current": 3}
        });
        let r = stats_row(&s, "n", "0123456789abcdef", false);
        assert_eq!((text(&r["CPUPerc"]), text(&r["MemPerc"]), text(&r["ID"]), text(&r["PIDs"])), ("80.00%", "50.00%", "0123456789ab", "3"));
        assert_eq!(text(&r["NetIO"]), "1kB / 5B");
    }
}
