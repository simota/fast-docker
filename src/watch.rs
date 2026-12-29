//! `compose watch`: the `develop.watch` rules of a compose service, a file
//! watcher over the paths they name, and the host-to-container file sync.
//!
//! The compose side (`compose.rs`) decides what a batch of changes means for
//! each service (sync, restart, exec, rebuild); this module only knows which
//! host paths changed, which rules they fall under, and how one path is
//! mirrored into a container's root.

use crate::build::Ignore;
use anyhow::{anyhow, bail, Context, Result};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Action {
    Sync,
    SyncRestart,
    SyncExec,
    Restart,
    Rebuild,
}

impl Action {
    fn parse(s: &str) -> Option<Action> {
        Some(match s {
            "sync" => Action::Sync,
            "sync+restart" => Action::SyncRestart,
            "sync+exec" => Action::SyncExec,
            "restart" => Action::Restart,
            "rebuild" => Action::Rebuild,
            _ => return None,
        })
    }

    pub fn name(self) -> &'static str {
        match self {
            Action::Sync => "sync",
            Action::SyncRestart => "sync+restart",
            Action::SyncExec => "sync+exec",
            Action::Restart => "restart",
            Action::Rebuild => "rebuild",
        }
    }

    pub fn syncs(self) -> bool {
        matches!(self, Action::Sync | Action::SyncRestart | Action::SyncExec)
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct ExecSpec {
    pub command: Vec<String>,
    pub user: Option<String>,
    pub workdir: Option<String>,
    pub privileged: bool,
    pub env: Vec<String>,
}

/// One `develop.watch` entry of a service, with its paths resolved.
pub struct Trigger {
    pub service: String,
    pub action: Action,
    /// Absolute host path (file or directory) the rule watches.
    pub path: PathBuf,
    /// Absolute path in the container that mirrors `path` (sync actions).
    pub target: Option<String>,
    pub initial_sync: bool,
    pub exec: Option<ExecSpec>,
    ignore: Ignore,
    include: Option<Ignore>,
    /// The service's build context and its `.dockerignore`, which apply to
    /// every rule of a service that is built, as with docker compose.
    context_ignore: Option<(PathBuf, Ignore)>,
}

/// Names editors and tools write next to the files being edited (swap,
/// backup and probe files) and version-control metadata: changes to them
/// are never synced.
fn ephemeral(name: &str) -> bool {
    name == ".git"
        || name == "4913"
        || name == ".DS_Store"
        || name.ends_with(".swp")
        || name.ends_with(".swx")
        || name.ends_with(".swo")
        || name.ends_with('~')
        || name.starts_with(".#")
        || (name.starts_with('#') && name.ends_with('#') && name.len() > 1)
        || name.ends_with("___jb_tmp___")
        || name.ends_with("___jb_old___")
}

fn rel_str(p: &Path) -> Result<String> {
    p.to_str().map(String::from).ok_or_else(|| anyhow!("path {:?} is not valid UTF-8", p))
}

fn str_list(v: &Value) -> Result<Vec<String>> {
    match v {
        Value::Null => Ok(Vec::new()),
        Value::Array(a) => a.iter().map(|x| x.as_str().map(String::from).ok_or_else(|| anyhow!("expected a list of strings"))).collect(),
        Value::String(s) => Ok(vec![s.clone()]),
        _ => bail!("expected a list of strings"),
    }
}

fn exec_spec(v: &Value) -> Result<ExecSpec> {
    let command = match &v["command"] {
        Value::String(s) => crate::compose::shell_split(s)?,
        Value::Array(_) => str_list(&v["command"])?,
        _ => Vec::new(),
    };
    if command.is_empty() {
        bail!("exec.command is required");
    }
    let env = match &v["environment"] {
        Value::Object(m) => m.iter().map(|(k, x)| match x {
            Value::Null => k.clone(),
            Value::String(s) => format!("{}={}", k, s),
            other => format!("{}={}", k, other),
        }).collect(),
        other => str_list(other).context("exec.environment")?,
    };
    Ok(ExecSpec {
        command,
        user: v["user"].as_str().map(String::from),
        workdir: v["working_dir"].as_str().map(String::from),
        privileged: v["privileged"].as_bool().unwrap_or(false),
        env,
    })
}

/// The `develop.watch` rules of service `name`; `resolve` makes a compose
/// path absolute (relative to the project directory). An empty list when
/// the service has no `develop.watch`. Every rule is checked here, so a
/// misconfigured rule fails before anything is started.
pub fn parse_triggers(name: &str, svc: &Value, resolve: &dyn Fn(&str) -> PathBuf) -> Result<Vec<Trigger>> {
    let rules = match &svc["develop"]["watch"] {
        Value::Null => return Ok(Vec::new()),
        Value::Array(a) => a,
        _ => bail!("service {:?}: develop.watch must be a list", name),
    };
    let context_ignore = match &svc["build"] {
        Value::Null => None,
        b => {
            let (ctx, dockerfile) = match b {
                Value::String(c) => (c.clone(), None),
                o => (o["context"].as_str().unwrap_or(".").to_string(), o["dockerfile"].as_str().map(String::from)),
            };
            let ctx = resolve(&ctx);
            let df_name = dockerfile.as_deref().and_then(|d| Path::new(d).file_name()).map(|n| n.to_string_lossy().to_string()).unwrap_or_else(|| "Dockerfile".into());
            let ig = Ignore::load(&ctx, &df_name);
            (!ig.is_empty()).then_some((ctx, ig))
        }
    };
    let mut out = Vec::new();
    for (i, r) in rules.iter().enumerate() {
        let what = |msg: String| anyhow!("service {:?}: develop.watch[{}]: {}", name, i, msg);
        if !r.is_object() {
            return Err(what("must be a mapping".into()));
        }
        let action_s = r["action"].as_str().ok_or_else(|| what("action is required".into()))?;
        let action = Action::parse(action_s).ok_or_else(|| what(format!("invalid action {:?}: must be one of sync, sync+restart, sync+exec, restart, rebuild", action_s)))?;
        let path_s = r["path"].as_str().filter(|p| !p.is_empty()).ok_or_else(|| what("path is required".into()))?;
        let path = resolve(path_s);
        if fs::symlink_metadata(&path).is_err() {
            return Err(what(format!("path {} does not exist", path.display())));
        }
        let target = match r["target"].as_str().filter(|t| !t.is_empty()) {
            // A relative target is relative to the container's root, as in
            // docker compose, which joins it onto `/` when copying.
            Some(t) => Some(if t.starts_with('/') { t.to_string() } else { format!("/{}", t) }),
            None if action.syncs() => return Err(what(format!("action {} requires a target", action.name()))),
            None => None,
        };
        if action == Action::Rebuild && svc["build"].is_null() {
            return Err(what("action rebuild requires the service to have a build section".into()));
        }
        let exec_v = match &r["exec"] {
            Value::Object(m) if m.values().all(Value::is_null) => &Value::Null,
            e => e,
        };
        let exec = match (exec_v, action) {
            (Value::Null, Action::SyncExec) => return Err(what("action sync+exec requires exec.command".into())),
            (Value::Null, _) => None,
            (e, Action::SyncExec) => Some(exec_spec(e).map_err(|e| what(format!("{:#}", e)))?),
            (_, a) => return Err(what(format!("exec is only valid with action sync+exec, not {}", a.name()))),
        };
        let ignore_l = str_list(&r["ignore"]).map_err(|e| what(format!("ignore: {}", e)))?;
        let include_l = str_list(&r["include"]).map_err(|e| what(format!("include: {}", e)))?;
        out.push(Trigger {
            service: name.to_string(),
            action,
            path,
            target,
            initial_sync: r["initial_sync"].as_bool().unwrap_or(false),
            exec,
            ignore: Ignore::parse(ignore_l.iter().map(String::as_str)),
            include: (!include_l.is_empty()).then(|| Ignore::parse(include_l.iter().map(String::as_str))),
            context_ignore: context_ignore.clone(),
        });
    }
    Ok(out)
}

impl Trigger {
    pub fn selects_files(&self) -> bool {
        self.include.is_some()
    }

    /// Whether a change to `p` concerns this rule: `p` is the watched path or
    /// below it, and neither it nor a directory on the way is ignored.
    pub fn matches(&self, p: &Path) -> bool {
        let Ok(rel) = p.strip_prefix(&self.path) else { return false };
        if rel.components().any(|c| ephemeral(&c.as_os_str().to_string_lossy())) {
            return false;
        }
        if p != self.path && p.file_name().map(|n| ephemeral(&n.to_string_lossy())).unwrap_or(false) {
            return false;
        }
        let rel_s = rel.to_string_lossy();
        if !rel_s.is_empty() {
            if self.ignore.excluded(&rel_s) {
                return false;
            }
            if let Some(inc) = &self.include {
                // An `include` list keeps only matching files; directories
                // stay so their contents can still be reached, and so do
                // paths that no longer exist (a deleted or moved-away
                // directory): `sync_into` removes only included files.
                if fs::symlink_metadata(p).map(|m| !m.is_dir()).unwrap_or(false) && !inc.excluded(&rel_s) {
                    return false;
                }
            }
        }
        if let Some((ctx, ig)) = &self.context_ignore {
            if let Ok(crel) = p.strip_prefix(ctx) {
                let c = crel.to_string_lossy();
                if !c.is_empty() && ig.excluded(&c) {
                    return false;
                }
            }
        }
        true
    }

    /// The container path that mirrors host path `p` (below `self.path`).
    pub fn container_path(&self, p: &Path) -> Result<String> {
        let target = self.target.as_deref().ok_or_else(|| anyhow!("action {} has no target", self.action.name()))?;
        let rel = rel_str(p.strip_prefix(&self.path).map_err(|_| anyhow!("{} is outside {}", p.display(), self.path.display()))?)?;
        Ok(if rel.is_empty() { target.to_string() } else { format!("{}/{}", target.trim_end_matches('/'), rel) })
    }

    /// Mirrors host path `p` (at or below the rule's path) into the container
    /// whose filesystem is at `root`: copies a file, symlink or directory
    /// (with the files under it this rule does not ignore) and removes the
    /// container path when `p` no longer exists on the host. Returns the
    /// number of files written or removed.
    pub fn sync_into(&self, root: &Path, p: &Path) -> Result<usize> {
        let dest = self.container_path(p)?;
        let (parent, base) = split_parent(&dest);
        let dest_path = match base {
            Some(b) => crate::mounts::secure_join(root, parent).join(b),
            None => crate::mounts::secure_join(root, &dest),
        };
        let md = match fs::symlink_metadata(p) {
            Ok(md) => md,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                let removed = match &self.include {
                    Some(inc) => remove_included(&dest_path, &rel_str(p.strip_prefix(&self.path).unwrap_or(Path::new("")))?, inc),
                    None => remove_any(&dest_path).map(|removed| removed as usize),
                };
                return removed.with_context(|| format!("remove {}", dest));
            }
            Err(e) => return Err(e).with_context(|| format!("read {}", p.display())),
        };
        self.ensure_parents(root, p)?;
        if md.is_dir() {
            let mut n = 0;
            copy_dir_meta(&md, &dest_path)?;
            let mut entries: Vec<PathBuf> = fs::read_dir(p)?.filter_map(|e| e.ok()).map(|e| e.path()).collect();
            entries.sort();
            for e in entries {
                if self.matches(&e) {
                    n += self.sync_into(root, &e)?;
                }
            }
            Ok(n)
        } else {
            copy_entry(p, &md, &dest_path).with_context(|| format!("copy {} to {}", p.display(), dest))?;
            Ok(1)
        }
    }

    /// Creates the container directories between the rule's target and the
    /// one holding `p`'s copy, with the mode and owner of their host
    /// counterparts.
    fn ensure_parents(&self, root: &Path, p: &Path) -> Result<()> {
        let target = self.target.as_deref().unwrap_or("/");
        let target_dir = crate::mounts::secure_join(root, target);
        if p == self.path {
            if let Some(parent) = target_dir.parent() {
                fs::create_dir_all(parent).with_context(|| format!("create parent of {}", target))?;
            }
            return Ok(());
        }
        if !target_dir.exists() {
            let md = fs::metadata(&self.path)?;
            fs::create_dir_all(&target_dir).with_context(|| format!("create {}", target))?;
            set_meta(&target_dir, &md);
        }
        let rel = p.strip_prefix(&self.path).unwrap_or(Path::new(""));
        let mut host = self.path.clone();
        let comps: Vec<_> = rel.components().collect();
        for c in comps.iter().take(comps.len().saturating_sub(1)) {
            host.push(c);
            let dest = crate::mounts::secure_join(root, &self.container_path(&host)?);
            if !dest.is_dir() {
                if fs::symlink_metadata(&dest).is_ok() {
                    remove_any(&dest)?;
                }
                fs::create_dir(&dest).with_context(|| format!("create {}", dest.display()))?;
                if let Ok(md) = fs::metadata(&host) {
                    set_meta(&dest, &md);
                }
            }
        }
        Ok(())
    }

    /// Files under the rule's path that differ from their container copies
    /// (missing, other size or other content): what an initial sync writes.
    /// Directories that are missing in the container are listed too.
    pub fn initial_differences(&self, root: &Path) -> Result<Vec<PathBuf>> {
        let mut out = Vec::new();
        let mut stack = vec![self.path.clone()];
        while let Some(p) = stack.pop() {
            if !self.matches(&p) {
                continue;
            }
            let md = fs::symlink_metadata(&p)?;
            let dest = self.container_path(&p)?;
            let (parent, base) = split_parent(&dest);
            let dest_path = match base {
                Some(b) => crate::mounts::secure_join(root, parent).join(b),
                None => crate::mounts::secure_join(root, &dest),
            };
            if md.is_dir() {
                if !dest_path.is_dir() {
                    out.push(p);
                    continue;
                }
                let mut entries: Vec<PathBuf> = fs::read_dir(&p)?.filter_map(|e| e.ok()).map(|e| e.path()).collect();
                entries.sort();
                entries.reverse();
                stack.extend(entries);
            } else if differs(&p, &md, &dest_path) {
                out.push(p);
            }
        }
        out.sort();
        Ok(out)
    }
}

const COMPARE_CHUNK: usize = 64 * 1024;

fn differs(host: &Path, md: &fs::Metadata, dest: &Path) -> bool {
    let Ok(dmd) = fs::symlink_metadata(dest) else { return true };
    if md.file_type().is_symlink() {
        return !dmd.file_type().is_symlink() || fs::read_link(host).ok() != fs::read_link(dest).ok();
    }
    if !dmd.is_file() || dmd.len() != md.len() || (dmd.mode() & 0o7777) != (md.mode() & 0o7777) {
        return true;
    }
    !same_content(host, dest).unwrap_or(false)
}

fn same_content(a: &Path, b: &Path) -> std::io::Result<bool> {
    use std::io::Read;
    let (a, b) = (fs::File::open(a)?, fs::File::open(b)?);
    let (mut x, mut y) = (Vec::with_capacity(COMPARE_CHUNK), Vec::with_capacity(COMPARE_CHUNK));
    loop {
        x.clear();
        y.clear();
        (&a).take(COMPARE_CHUNK as u64).read_to_end(&mut x)?;
        (&b).take(COMPARE_CHUNK as u64).read_to_end(&mut y)?;
        if x != y || x.is_empty() {
            return Ok(x == y);
        }
    }
}

fn split_parent(p: &str) -> (&str, Option<&str>) {
    let t = p.trim_end_matches('/');
    match t.rsplit_once('/') {
        Some((parent, base)) if !base.is_empty() && base != "." && base != ".." => (if parent.is_empty() { "/" } else { parent }, Some(base)),
        _ => (p, None),
    }
}

fn set_meta(dest: &Path, md: &fs::Metadata) {
    let _ = fs::set_permissions(dest, fs::Permissions::from_mode(md.mode() & 0o7777));
    if let Ok(c) = std::ffi::CString::new(dest.as_os_str().as_encoded_bytes()) {
        unsafe {
            libc::lchown(c.as_ptr(), md.uid(), md.gid());
        }
    }
}

fn copy_dir_meta(md: &fs::Metadata, dest: &Path) -> Result<()> {
    if let Ok(d) = fs::symlink_metadata(dest) {
        if d.is_dir() {
            return Ok(());
        }
        remove_any(dest)?;
    }
    fs::create_dir(dest).with_context(|| format!("create {}", dest.display()))?;
    set_meta(dest, md);
    Ok(())
}

/// Writes one file or symlink. A file is written to a temporary name in the
/// destination directory and renamed over the old copy, so processes in the
/// container never read a half-written file; where the rename is refused
/// (the destination is itself a mount point) the file is rewritten in place.
fn copy_entry(src: &Path, md: &fs::Metadata, dest: &Path) -> Result<()> {
    if let Ok(d) = fs::symlink_metadata(dest) {
        if d.is_dir() {
            remove_any(dest)?;
        }
    }
    if md.file_type().is_symlink() {
        return crate::mounts::copy_tree(src, dest);
    }
    if !md.is_file() {
        return Ok(());
    }
    let dir = dest.parent().ok_or_else(|| anyhow!("no parent for {}", dest.display()))?;
    let tmp = dir.join(format!(".fast-docker-sync-{}-{}", std::process::id(), dest.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default()));
    let _ = fs::remove_file(&tmp);
    crate::mounts::copy_tree(src, &tmp)?;
    if let Err(e) = fs::rename(&tmp, dest) {
        let _ = fs::remove_file(&tmp);
        if e.raw_os_error() == Some(libc::EBUSY) || e.raw_os_error() == Some(libc::EXDEV) {
            return crate::mounts::copy_tree(src, dest);
        }
        return Err(e.into());
    }
    Ok(())
}

/// Removes what an `include`-filtered rule synced at `dest` (`rel` below
/// the rule's target): a file only when it is included, a directory's
/// included files (and directories left empty by that).
fn remove_included(dest: &Path, rel: &str, inc: &Ignore) -> Result<usize> {
    let md = match fs::symlink_metadata(dest) {
        Ok(md) => md,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(0),
        Err(e) => return Err(e.into()),
    };
    if !md.is_dir() {
        return Ok(if inc.excluded(rel) { remove_any(dest)? as usize } else { 0 });
    }
    let mut n = 0;
    for e in fs::read_dir(dest)? {
        let e = e?;
        let child = if rel.is_empty() { e.file_name().to_string_lossy().to_string() } else { format!("{}/{}", rel, e.file_name().to_string_lossy()) };
        n += remove_included(&e.path(), &child, inc)?;
    }
    if fs::read_dir(dest)?.next().is_none() {
        fs::remove_dir(dest)?;
    }
    Ok(n)
}

fn remove_any(p: &Path) -> Result<bool> {
    match fs::symlink_metadata(p) {
        Ok(md) if md.is_dir() => fs::remove_dir_all(p).map(|_| true).map_err(Into::into),
        Ok(_) => fs::remove_file(p).map(|_| true).map_err(Into::into),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e.into()),
    }
}

// ---------------------------------------------------------------------------
// Watching

/// How long the tree must be quiet before a batch of changes is handled:
/// editors and tools write in bursts (temp file, rename, chmod), and a
/// checkout touches many files at once.
pub const QUIET: Duration = Duration::from_millis(500);
/// Upper bound on collecting one batch while changes keep arriving.
const MAX_BATCH: Duration = Duration::from_secs(10);
const POLL_EVERY: Duration = Duration::from_millis(500);

/// Watches the paths of a set of rules and returns the host paths that
/// changed, in debounced batches. Uses inotify, and polls instead on
/// filesystems whose changes inotify does not see (FUSE such as virtiofs —
/// the macOS VM's shared home —, NFS, 9p, SMB) or when inotify is
/// unavailable or out of watches. `FAST_DOCKER_WATCH_POLL=1` forces polling.
pub struct Watcher {
    roots: Vec<(PathBuf, Vec<usize>)>,
    inotify: Option<Inotify>,
    poll: Option<Poller>,
    pub mode: &'static str,
}

struct Inotify {
    fd: i32,
    dirs: HashMap<i32, PathBuf>,
    by_path: HashMap<PathBuf, i32>,
    files: HashMap<PathBuf, BTreeSet<std::ffi::OsString>>,
}

struct Poller {
    roots: Vec<PathBuf>,
    snap: BTreeMap<PathBuf, (i64, i64, u64, u32, u64)>,
}

const FUSE_SUPER_MAGIC: i64 = 0x65735546;
const NFS_SUPER_MAGIC: i64 = 0x6969;
const V9FS_MAGIC: i64 = 0x01021997;
const SMB2_MAGIC: i64 = 0xfe534d42u32 as i64;
const CIFS_MAGIC: i64 = 0xff534d42u32 as i64;

fn remote_fs(p: &Path) -> bool {
    let Ok(c) = std::ffi::CString::new(p.as_os_str().as_encoded_bytes()) else { return false };
    let mut st: libc::statfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statfs(c.as_ptr(), &mut st) } != 0 {
        return false;
    }
    #[allow(clippy::unnecessary_cast)]
    let t = st.f_type as i64;
    [FUSE_SUPER_MAGIC, NFS_SUPER_MAGIC, V9FS_MAGIC, SMB2_MAGIC, CIFS_MAGIC].contains(&t)
}

impl Watcher {
    /// Directories every covering rule ignores (such as `node_modules`)
    /// are neither watched nor scanned.
    pub fn new(triggers: &[Trigger]) -> Result<Watcher> {
        let mut roots: Vec<(PathBuf, Vec<usize>)> = Vec::new();
        for (i, t) in triggers.iter().enumerate() {
            match roots.iter_mut().find(|r| r.0 == t.path) {
                Some(r) => r.1.push(i),
                None => roots.push((t.path.clone(), vec![i])),
            }
        }
        let force_poll = std::env::var("FAST_DOCKER_WATCH_POLL").map(|v| v == "1" || v.eq_ignore_ascii_case("true")).unwrap_or(false);
        let use_poll = force_poll || roots.iter().any(|(r, _)| remote_fs(r));
        let mut w = Watcher { roots, inotify: None, poll: None, mode: "inotify" };
        if !use_poll {
            match w.start_inotify(triggers) {
                Ok(()) => return Ok(w),
                Err(e) => eprintln!("WARN watch: inotify unavailable ({:#}); polling for changes every {}ms", e, POLL_EVERY.as_millis()),
            }
        }
        w.inotify = None;
        w.mode = "poll";
        let mut p = Poller { roots: w.roots.iter().map(|r| r.0.clone()).collect(), snap: BTreeMap::new() };
        p.snap = p.scan(triggers);
        w.poll = Some(p);
        Ok(w)
    }

    fn start_inotify(&mut self, triggers: &[Trigger]) -> Result<()> {
        let fd = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
        if fd < 0 {
            bail!("inotify_init1: {}", std::io::Error::last_os_error());
        }
        let mut ino = Inotify { fd, dirs: HashMap::new(), by_path: HashMap::new(), files: HashMap::new() };
        let roots: Vec<PathBuf> = self.roots.iter().map(|r| r.0.clone()).collect();
        for r in roots {
            let md = fs::metadata(&r).with_context(|| format!("watch {}", r.display()))?;
            if md.is_dir() {
                ino.add_tree(&r, triggers)?;
                // And its parent, so a root that is deleted and created again
                // (a checkout, `rm -rf src && cp -r ...`) is seen and watched.
                if let Some(parent) = r.parent() {
                    ino.add(parent)?;
                }
            } else {
                // A single file: watch its directory, so a save that
                // replaces the file (write to a temp name, rename) is seen.
                let parent = r.parent().unwrap_or(Path::new("/")).to_path_buf();
                ino.add(&parent)?;
            }
        }
        self.inotify = Some(ino);
        Ok(())
    }

    /// Waits up to `timeout` (forever when `None`) for changes, then keeps
    /// collecting until the tree has been quiet for [`QUIET`]. Returns the
    /// changed paths (possibly none, on timeout).
    pub fn next_batch(&mut self, triggers: &[Trigger], timeout: Option<Duration>) -> Result<BTreeSet<PathBuf>> {
        let mut changed = BTreeSet::new();
        let start = Instant::now();
        let mut first: Option<Instant> = None;
        loop {
            let wait = match first {
                Some(f) => {
                    if f.elapsed() >= MAX_BATCH {
                        return Ok(changed);
                    }
                    Some(QUIET)
                }
                None => timeout.map(|t| t.saturating_sub(start.elapsed())),
            };
            let got = self.wait_once(triggers, wait, &mut changed)?;
            if got {
                first.get_or_insert_with(Instant::now);
                continue;
            }
            if first.is_some() || timeout.map(|t| start.elapsed() >= t).unwrap_or(false) {
                return Ok(changed);
            }
        }
    }

    /// One wait for events of at most `wait`; true when changes were added.
    fn wait_once(&mut self, triggers: &[Trigger], wait: Option<Duration>, changed: &mut BTreeSet<PathBuf>) -> Result<bool> {
        if let Some(p) = &mut self.poll {
            let step = wait.map(|w| w.min(POLL_EVERY)).unwrap_or(POLL_EVERY);
            std::thread::sleep(step);
            let next = p.scan(triggers);
            let before = changed.len();
            for (k, v) in &next {
                if p.snap.get(k) != Some(v) {
                    changed.insert(k.clone());
                }
            }
            for k in p.snap.keys() {
                if !next.contains_key(k) {
                    changed.insert(k.clone());
                }
            }
            let added = changed.len() > before || next.len() != p.snap.len() || next.iter().zip(p.snap.iter()).any(|(a, b)| a != b);
            p.snap = next;
            return Ok(added);
        }
        let ino = self.inotify.as_mut().expect("watcher without a backend");
        let ms = wait.map(|w| w.as_millis().min(i32::MAX as u128) as i32).unwrap_or(-1);
        let mut pfd = libc::pollfd { fd: ino.fd, events: libc::POLLIN, revents: 0 };
        let r = unsafe { libc::poll(&mut pfd, 1, ms) };
        if r < 0 {
            let e = std::io::Error::last_os_error();
            if e.kind() == std::io::ErrorKind::Interrupted {
                return Ok(false);
            }
            bail!("poll inotify: {}", e);
        }
        if r == 0 {
            return Ok(false);
        }
        let (overflow, events) = ino.read_events(triggers, changed)?;
        if overflow {
            // The kernel dropped events: treat every watched path as changed
            // so the next sync brings the container up to date.
            eprintln!("WARN watch: too many changes at once; resyncing all watched paths");
            for (r, _) in &self.roots {
                changed.insert(r.clone());
            }
            changed.extend(ino.known_files(Path::new("/")));
        }
        // Any event restarts the quiet period, also repeated writes to a
        // path already in the batch: the file may still be being written.
        Ok(events > 0 || overflow)
    }
}

/// Whether some rule covering directory `d` does not ignore it.
fn dir_wanted(triggers: &[Trigger], d: &Path) -> bool {
    triggers.iter().any(|t| d.starts_with(&t.path) && t.matches(d))
}

impl Inotify {
    fn add(&mut self, dir: &Path) -> Result<()> {
        if self.by_path.contains_key(dir) {
            return Ok(());
        }
        let c = std::ffi::CString::new(dir.as_os_str().as_encoded_bytes())?;
        let mask = libc::IN_CREATE | libc::IN_DELETE | libc::IN_MODIFY | libc::IN_CLOSE_WRITE | libc::IN_MOVED_FROM | libc::IN_MOVED_TO | libc::IN_ATTRIB | libc::IN_DELETE_SELF | libc::IN_MOVE_SELF | libc::IN_ONLYDIR;
        let wd = unsafe { libc::inotify_add_watch(self.fd, c.as_ptr(), mask) };
        if wd < 0 {
            let e = std::io::Error::last_os_error();
            if e.raw_os_error() == Some(libc::ENOSPC) {
                bail!("inotify watch limit reached at {} (raise fs.inotify.max_user_watches)", dir.display());
            }
            if e.kind() == std::io::ErrorKind::NotFound {
                return Ok(());
            }
            bail!("watch {}: {}", dir.display(), e);
        }
        self.dirs.insert(wd, dir.to_path_buf());
        self.by_path.insert(dir.to_path_buf(), wd);
        Ok(())
    }

    /// Drops the watches of `dir` and every directory below it. A directory
    /// moved out of the tree keeps its watch on the moved inode, so without
    /// this a directory later created under the same name would be taken as
    /// already watched and its changes never seen.
    /// Returns the files that were known below `dir`.
    fn forget(&mut self, dir: &Path) -> Vec<PathBuf> {
        let files = self.known_files(dir);
        self.files.retain(|d, _| !d.starts_with(dir));
        let gone: Vec<(PathBuf, i32)> = self.by_path.iter().filter(|(p, _)| p.starts_with(dir)).map(|(p, wd)| (p.clone(), *wd)).collect();
        for (p, wd) in gone {
            unsafe { libc::inotify_rm_watch(self.fd, wd) };
            self.by_path.remove(&p);
            self.dirs.remove(&wd);
        }
        files
    }

    fn known_files(&self, dir: &Path) -> Vec<PathBuf> {
        self.files.iter().filter(|(d, _)| d.starts_with(dir)).flat_map(|(d, names)| names.iter().map(|n| d.join(n))).collect()
    }

    fn add_tree(&mut self, dir: &Path, triggers: &[Trigger]) -> Result<()> {
        let mut stack = vec![dir.to_path_buf()];
        while let Some(d) = stack.pop() {
            if !dir_wanted(triggers, &d) {
                continue;
            }
            self.add(&d)?;
            if let Ok(rd) = fs::read_dir(&d) {
                for e in rd.flatten() {
                    if e.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                        stack.push(e.path());
                    } else {
                        self.files.entry(d.clone()).or_default().insert(e.file_name());
                    }
                }
            }
        }
        Ok(())
    }

    /// Reads pending events into `changed`. Returns whether the queue
    /// overflowed and how many events were read.
    fn read_events(&mut self, triggers: &[Trigger], changed: &mut BTreeSet<PathBuf>) -> Result<(bool, usize)> {
        let mut overflow = false;
        let mut events = 0usize;
        let mut buf = vec![0u8; 64 * 1024];
        loop {
            let n = unsafe { libc::read(self.fd, buf.as_mut_ptr() as *mut libc::c_void, buf.len()) };
            if n < 0 {
                let e = std::io::Error::last_os_error();
                if e.kind() == std::io::ErrorKind::WouldBlock || e.kind() == std::io::ErrorKind::Interrupted {
                    break;
                }
                bail!("read inotify: {}", e);
            }
            if n == 0 {
                break;
            }
            let mut off = 0usize;
            let hdr = std::mem::size_of::<libc::inotify_event>();
            while off + hdr <= n as usize {
                let ev: libc::inotify_event = unsafe { std::ptr::read_unaligned(buf[off..].as_ptr() as *const libc::inotify_event) };
                let name_bytes = &buf[off + hdr..off + hdr + ev.len as usize];
                let name_end = name_bytes.iter().position(|b| *b == 0).unwrap_or(name_bytes.len());
                let name = std::ffi::OsStr::from_bytes(&name_bytes[..name_end]);
                off += hdr + ev.len as usize;
                events += 1;
                if ev.mask & libc::IN_Q_OVERFLOW != 0 {
                    overflow = true;
                    continue;
                }
                let Some(dir) = self.dirs.get(&ev.wd).cloned() else { continue };
                if ev.mask & libc::IN_IGNORED != 0 {
                    self.dirs.remove(&ev.wd);
                    self.by_path.remove(&dir);
                    continue;
                }
                let p = if name.is_empty() { dir.clone() } else { dir.join(name) };
                let gone = ev.mask & (libc::IN_DELETE | libc::IN_MOVED_FROM) != 0;
                if ev.mask & libc::IN_ISDIR != 0 && gone {
                    changed.extend(self.forget(&p));
                }
                if ev.mask & libc::IN_ISDIR == 0 && !name.is_empty() {
                    let known = self.files.entry(dir.clone()).or_default();
                    if gone {
                        known.remove(name);
                    } else {
                        known.insert(name.to_os_string());
                    }
                }
                if ev.mask & libc::IN_ISDIR != 0 && ev.mask & (libc::IN_CREATE | libc::IN_MOVED_TO) != 0 {
                    // A new directory: watch it, and treat it as changed so
                    // files created before the watch existed are synced too.
                    self.add_tree(&p, triggers)?;
                }
                if ev.mask & (libc::IN_DELETE_SELF | libc::IN_MOVE_SELF) != 0 {
                    // Its parent's event (or the root's) reports the change.
                    changed.extend(self.forget(&dir));
                    changed.insert(dir);
                    continue;
                }
                changed.insert(p);
            }
        }
        Ok((overflow, events))
    }
}

impl Drop for Inotify {
    fn drop(&mut self) {
        unsafe {
            libc::close(self.fd);
        }
    }
}

impl Poller {
    fn scan(&self, triggers: &[Trigger]) -> BTreeMap<PathBuf, (i64, i64, u64, u32, u64)> {
        let mut out = BTreeMap::new();
        for r in &self.roots {
            let mut stack = vec![r.clone()];
            while let Some(p) = stack.pop() {
                let Ok(md) = fs::symlink_metadata(&p) else { continue };
                if md.is_dir() {
                    if !dir_wanted(triggers, &p) {
                        continue;
                    }
                    if let Ok(rd) = fs::read_dir(&p) {
                        stack.extend(rd.flatten().map(|e| e.path()));
                    }
                }
                // A directory's times change whenever an entry is added or
                // removed; those entries are reported themselves, so a
                // directory only counts as changed when it appears,
                // disappears or changes mode (a sync would copy all of it).
                let v = if md.is_dir() { (0, 0, 0, md.mode(), md.ino()) } else { (md.mtime(), md.mtime_nsec(), md.size(), md.mode(), md.ino()) };
                out.insert(p, v);
            }
        }
        out
    }
}

/// Groups changed host paths by the rules they fall under (rule index →
/// paths), dropping changes no rule cares about. A path that disappeared is
/// kept: its container copy is removed. Existing paths below another changed
/// path of the same rule are dropped, since syncing the directory covers them.
pub fn route(triggers: &[Trigger], changed: &BTreeSet<PathBuf>) -> BTreeMap<usize, BTreeSet<PathBuf>> {
    let mut out: BTreeMap<usize, BTreeSet<PathBuf>> = BTreeMap::new();
    for (i, t) in triggers.iter().enumerate() {
        for p in changed {
            if t.matches(p) {
                out.entry(i).or_default().insert(p.clone());
            }
        }
    }
    for set in out.values_mut() {
        let dirs: Vec<PathBuf> = set.iter().filter(|p| p.is_dir()).cloned().collect();
        set.retain(|p| fs::symlink_metadata(p).is_err() || !dirs.iter().any(|d| p != d && p.starts_with(d)));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn tmpdir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("fast-docker-watch-{}-{}-{}", tag, std::process::id(), std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()));
        fs::create_dir_all(&d).unwrap();
        d
    }

    fn parse(dir: &Path, svc: Value) -> Result<Vec<Trigger>> {
        let d = dir.to_path_buf();
        parse_triggers("web", &svc, &move |p: &str| if Path::new(p).is_absolute() { PathBuf::from(p) } else { d.join(p.trim_start_matches("./")) })
    }

    #[test]
    fn same_content_compares_whole_files_across_chunks() {
        let d = tmpdir("same");
        let (a, b) = (d.join("a"), d.join("b"));
        for len in [0, 1, COMPARE_CHUNK - 1, COMPARE_CHUNK, COMPARE_CHUNK + 1, 3 * COMPARE_CHUNK] {
            let data: Vec<u8> = (0..len).map(|i| (i % 253) as u8).collect();
            fs::write(&a, &data).unwrap();
            fs::write(&b, &data).unwrap();
            assert!(same_content(&a, &b).unwrap(), "{} equal bytes", len);
            for at in [0, len / 2, len.saturating_sub(1)] {
                let mut other = data.clone();
                match other.get_mut(at) {
                    Some(x) => *x ^= 1,
                    None => other.push(0),
                }
                fs::write(&b, &other).unwrap();
                assert!(!same_content(&a, &b).unwrap(), "{} bytes, difference at {}", len, at);
            }
        }
        assert!(same_content(&a, &d.join("missing")).is_err());
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn rules_are_validated_before_anything_starts() {
        let d = tmpdir("rules");
        fs::create_dir_all(d.join("src")).unwrap();
        let err = |svc: Value| format!("{:#}", parse(&d, svc).err().expect("expected an error"));
        assert!(err(json!({"develop": {"watch": [{"action": "copy", "path": "./src", "target": "/app"}]}})).contains("invalid action \"copy\""));
        assert!(err(json!({"develop": {"watch": [{"action": "sync", "path": "./src"}]}})).contains("action sync requires a target"));
        assert!(err(json!({"develop": {"watch": [{"action": "sync", "path": "./missing", "target": "/app"}]}})).contains("does not exist"));
        assert!(err(json!({"image": "x", "develop": {"watch": [{"action": "rebuild", "path": "./src"}]}})).contains("requires the service to have a build section"));
        assert!(err(json!({"develop": {"watch": [{"action": "sync+exec", "path": "./src", "target": "/app"}]}})).contains("requires exec.command"));
        assert!(err(json!({"develop": {"watch": [{"action": "sync", "path": "./src", "target": "/app", "exec": {"command": "x"}}]}})).contains("only valid with action sync+exec"));
        assert!(err(json!({"develop": {"watch": {"action": "sync"}}})).contains("must be a list"));
        assert!(err(json!({"develop": {"watch": [{"path": "./src"}]}})).contains("action is required"));
        assert!(parse(&d, json!({"image": "x"})).unwrap().is_empty());
        let t = parse(&d, json!({"develop": {"watch": [
            {"action": "sync+exec", "path": "./src", "target": "app", "initial_sync": true, "exec": {"command": "touch /x", "user": "1000", "environment": {"A": "1", "B": null}}},
            {"action": "restart", "path": "./src"}
        ]}}))
        .unwrap();
        assert_eq!(t[0].target.as_deref(), Some("/app"));
        assert!(t[0].initial_sync);
        assert_eq!(t[0].exec.as_ref().unwrap().command, vec!["touch", "/x"]);
        assert_eq!(t[0].exec.as_ref().unwrap().env, vec!["A=1", "B"]);
        assert_eq!(t[1].action, Action::Restart);
        assert!(t[1].target.is_none());
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn ignore_include_dockerignore_and_editor_files_filter_changes() {
        let d = tmpdir("match");
        fs::create_dir_all(d.join("src/node_modules/x")).unwrap();
        fs::write(d.join(".dockerignore"), "**/*.log\n").unwrap();
        let t = parse(&d, json!({"build": ".", "develop": {"watch": [
            {"action": "sync", "path": "./src", "target": "/app", "ignore": ["node_modules/"]},
            {"action": "sync", "path": "./src", "target": "/b", "include": ["*.py"]}
        ]}}))
        .unwrap();
        let src = d.join("src");
        assert!(t[0].matches(&src.join("main.js")));
        assert!(t[0].matches(&src.join("lib/a.js")));
        assert!(!t[0].matches(&src.join("node_modules/x/i.js")));
        assert!(!t[0].matches(&src.join("node_modules")));
        assert!(!t[0].matches(&src.join("debug.log")), ".dockerignore of the build context applies");
        assert!(!t[0].matches(&src.join(".main.js.swp")));
        assert!(!t[0].matches(&src.join("main.js~")));
        assert!(!t[0].matches(&src.join(".git/HEAD")));
        assert!(!t[0].matches(&src.join("4913")));
        assert!(!t[0].matches(&d.join("other.js")), "outside the rule's path");
        fs::write(src.join("a.py"), "").unwrap();
        fs::write(src.join("a.js"), "").unwrap();
        assert!(t[1].matches(&src.join("a.py")));
        assert!(!t[1].matches(&src.join("a.js")));
        assert_eq!(t[0].container_path(&src.join("lib/a.js")).unwrap(), "/app/lib/a.js");
        assert_eq!(t[0].container_path(&src).unwrap(), "/app");
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn sync_mirrors_files_directories_and_deletions() {
        let d = tmpdir("sync");
        let host = d.join("host");
        let root = d.join("root");
        fs::create_dir_all(host.join("src/lib")).unwrap();
        fs::create_dir_all(host.join("src/node_modules")).unwrap();
        fs::create_dir_all(root.join("app")).unwrap();
        fs::write(host.join("src/a.txt"), "one").unwrap();
        fs::write(host.join("src/lib/b.txt"), "two").unwrap();
        fs::write(host.join("src/node_modules/big"), "skip").unwrap();
        fs::set_permissions(host.join("src/a.txt"), fs::Permissions::from_mode(0o751)).unwrap();
        std::os::unix::fs::symlink("a.txt", host.join("src/link")).unwrap();
        let t = parse(&host, json!({"develop": {"watch": [{"action": "sync", "path": "./src", "target": "/app/code", "ignore": ["node_modules"]}]}})).unwrap();
        let t = &t[0];
        // Initial differences: the whole missing target.
        assert_eq!(t.initial_differences(&root).unwrap(), vec![host.join("src")]);
        assert_eq!(t.sync_into(&root, &host.join("src")).unwrap(), 3);
        assert_eq!(fs::read_to_string(root.join("app/code/a.txt")).unwrap(), "one");
        assert_eq!(fs::read_to_string(root.join("app/code/lib/b.txt")).unwrap(), "two");
        assert_eq!(fs::read_link(root.join("app/code/link")).unwrap(), PathBuf::from("a.txt"));
        assert_eq!(fs::metadata(root.join("app/code/a.txt")).unwrap().mode() & 0o777, 0o751);
        assert!(!root.join("app/code/node_modules").exists());
        assert!(t.initial_differences(&root).unwrap().is_empty());
        // A modified file and a new nested file.
        fs::write(host.join("src/a.txt"), "uno").unwrap();
        fs::create_dir_all(host.join("src/new/deep")).unwrap();
        fs::write(host.join("src/new/deep/c.txt"), "three").unwrap();
        assert_eq!(t.initial_differences(&root).unwrap(), vec![host.join("src/a.txt"), host.join("src/new")]);
        t.sync_into(&root, &host.join("src/a.txt")).unwrap();
        t.sync_into(&root, &host.join("src/new/deep/c.txt")).unwrap();
        assert_eq!(fs::read_to_string(root.join("app/code/a.txt")).unwrap(), "uno");
        assert_eq!(fs::read_to_string(root.join("app/code/new/deep/c.txt")).unwrap(), "three");
        assert!(fs::read_dir(root.join("app/code")).unwrap().all(|e| !e.unwrap().file_name().to_string_lossy().starts_with(".fast-docker-sync")));
        // Deletions of a file and a directory.
        fs::remove_file(host.join("src/a.txt")).unwrap();
        fs::remove_dir_all(host.join("src/lib")).unwrap();
        assert_eq!(t.sync_into(&root, &host.join("src/a.txt")).unwrap(), 1);
        assert_eq!(t.sync_into(&root, &host.join("src/lib")).unwrap(), 1);
        assert!(!root.join("app/code/a.txt").exists());
        assert!(!root.join("app/code/lib").exists());
        // A deleted path that was never synced is not an error.
        assert_eq!(t.sync_into(&root, &host.join("src/never")).unwrap(), 0);
        // A symlink in the container is replaced, not followed out of root.
        fs::create_dir_all(d.join("outside")).unwrap();
        std::os::unix::fs::symlink(d.join("outside"), root.join("app/code/esc")).unwrap();
        fs::write(host.join("src/esc"), "file").unwrap();
        t.sync_into(&root, &host.join("src/esc")).unwrap();
        assert_eq!(fs::read_to_string(root.join("app/code/esc")).unwrap(), "file");
        assert!(fs::read_dir(d.join("outside")).unwrap().next().is_none());
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn single_file_rule_maps_onto_its_target() {
        let d = tmpdir("file");
        let root = d.join("root");
        fs::create_dir_all(&root).unwrap();
        fs::write(d.join("conf.ini"), "a=1").unwrap();
        let t = parse(&d, json!({"develop": {"watch": [{"action": "sync+restart", "path": "./conf.ini", "target": "/etc/app/app.ini"}]}})).unwrap();
        assert!(t[0].matches(&d.join("conf.ini")));
        assert!(!t[0].matches(&d.join("conf.ini.bak")));
        t[0].sync_into(&root, &d.join("conf.ini")).unwrap();
        assert_eq!(fs::read_to_string(root.join("etc/app/app.ini")).unwrap(), "a=1");
        fs::remove_dir_all(&d).unwrap();
    }

    fn watch_roundtrip(poll: bool) {
        let d = tmpdir(if poll { "poll" } else { "inotify" });
        fs::create_dir_all(d.join("src/node_modules")).unwrap();
        let t = parse(&d, json!({"develop": {"watch": [{"action": "sync", "path": "./src", "target": "/app", "ignore": ["node_modules"]}]}})).unwrap();
        let mut w = Watcher::new(&t).unwrap();
        if poll {
            w.inotify = None;
            w.mode = "poll";
            let mut p = Poller { roots: vec![d.join("src")], snap: BTreeMap::new() };
            p.snap = p.scan(&t);
            w.poll = Some(p);
        }
        assert!(w.next_batch(&t, Some(Duration::from_millis(50))).unwrap().is_empty());
        fs::write(d.join("src/a.js"), "1").unwrap();
        fs::create_dir_all(d.join("src/sub")).unwrap();
        fs::write(d.join("src/sub/b.js"), "2").unwrap();
        fs::write(d.join("src/node_modules/x.js"), "3").unwrap();
        let got = w.next_batch(&t, Some(Duration::from_secs(5))).unwrap();
        let routed = route(&t, &got);
        let paths: Vec<&PathBuf> = routed[&0].iter().collect();
        assert!(paths.contains(&&d.join("src/a.js")), "{:?}", paths);
        assert!(paths.contains(&&d.join("src/sub")) || paths.contains(&&d.join("src/sub/b.js")), "{:?}", paths);
        assert!(!paths.iter().any(|p| p.starts_with(d.join("src/node_modules"))), "{:?}", paths);
        // A file in a directory created after the watch started.
        fs::write(d.join("src/sub/c.js"), "4").unwrap();
        let got = w.next_batch(&t, Some(Duration::from_secs(5))).unwrap();
        assert!(route(&t, &got)[&0].contains(&d.join("src/sub/c.js")), "{:?}", got);
        fs::remove_file(d.join("src/a.js")).unwrap();
        let got = w.next_batch(&t, Some(Duration::from_secs(5))).unwrap();
        assert!(route(&t, &got)[&0].contains(&d.join("src/a.js")), "{:?}", got);
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn repeated_writes_to_one_file_keep_the_batch_open() {
        let d = tmpdir("debounce");
        fs::create_dir_all(d.join("src")).unwrap();
        let t = parse(&d, json!({"develop": {"watch": [{"action": "sync", "path": "./src", "target": "/app"}]}})).unwrap();
        let mut w = Watcher::new(&t).unwrap();
        assert_eq!(w.mode, "inotify");
        let f = d.join("src/a.txt");
        let writer = std::thread::spawn(move || {
            let mut done = Vec::new();
            for i in 0..6 {
                let before = Instant::now();
                fs::write(&f, format!("part {}", i)).unwrap();
                done.push((before, Instant::now()));
                std::thread::sleep(Duration::from_millis(150));
            }
            done
        });
        let got = w.next_batch(&t, Some(Duration::from_secs(5))).unwrap();
        let returned = Instant::now();
        let done = writer.join().unwrap();
        // A loaded machine can delay the writer past QUIET and the batch may
        // then rightly end there: check up to the first gap that may have
        // reached QUIET (each write happened between its two instants).
        let burst = 1 + done.windows(2).take_while(|p| p[1].1 - p[0].0 < QUIET).count();
        assert!(got.contains(&d.join("src/a.txt")));
        assert!(returned >= done[burst - 1].0, "batch ended while the file was still being written");
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn include_rule_removes_included_files_of_a_moved_away_directory() {
        let d = tmpdir("incmove");
        let host = d.join("host");
        let root = d.join("root");
        fs::create_dir_all(host.join("src/sub")).unwrap();
        fs::write(host.join("src/sub/b.py"), "b").unwrap();
        let t = parse(&host, json!({"develop": {"watch": [{"action": "sync", "path": "./src", "target": "/app", "include": ["**/*.py"]}]}})).unwrap();
        let t = &t[0];
        t.sync_into(&root, &host.join("src/sub/b.py")).unwrap();
        // A file the image put there, which the rule never synced.
        fs::write(root.join("app/sub/keep.txt"), "image").unwrap();
        fs::rename(host.join("src/sub"), d.join("moved")).unwrap();
        let changed: BTreeSet<PathBuf> = [host.join("src/sub")].into_iter().collect();
        assert!(route(std::slice::from_ref(t), &changed).contains_key(&0), "the deletion must not be filtered out");
        assert_eq!(t.sync_into(&root, &host.join("src/sub")).unwrap(), 1);
        assert!(!root.join("app/sub/b.py").exists());
        assert_eq!(fs::read_to_string(root.join("app/sub/keep.txt")).unwrap(), "image");
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn recreated_root_directory_is_watched_again() {
        let d = tmpdir("reroot");
        fs::create_dir_all(d.join("src")).unwrap();
        let t = parse(&d, json!({"develop": {"watch": [{"action": "sync", "path": "./src", "target": "/app"}]}})).unwrap();
        let mut w = Watcher::new(&t).unwrap();
        fs::remove_dir_all(d.join("src")).unwrap();
        let got = w.next_batch(&t, Some(Duration::from_secs(5))).unwrap();
        assert!(route(&t, &got).contains_key(&0), "root deletion reported: {:?}", got);
        fs::create_dir_all(d.join("src")).unwrap();
        let got = w.next_batch(&t, Some(Duration::from_secs(5))).unwrap();
        assert!(got.contains(&d.join("src")), "{:?}", got);
        fs::write(d.join("src/a.js"), "1").unwrap();
        let got = w.next_batch(&t, Some(Duration::from_secs(5))).unwrap();
        assert!(route(&t, &got)[&0].contains(&d.join("src/a.js")), "edits under the recreated root: {:?}", got);
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn inotify_watcher_reports_changes_in_new_directories_and_deletions() {
        watch_roundtrip(false);
    }

    #[test]
    fn polling_watcher_reports_the_same_changes() {
        watch_roundtrip(true);
    }
}

#[cfg(test)]
#[path = "bug_pbt/watch_g8.rs"]
mod bug_pbt_g8;
