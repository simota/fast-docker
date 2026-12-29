use crate::util;
use anyhow::Result;
use std::fs;
use std::collections::VecDeque;
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

const MAX_LINE: usize = 16 * 1024;

pub struct LogWriter {
    sink: Option<Box<dyn crate::logdrivers::Sink>>,
    file: Option<fs::File>,
    partial: [Vec<u8>; 2],
    path: PathBuf,
    max_size: u64,
    max_file: u32,
    written: u64,
    attrs: String,
}

fn json_escape(data: &[u8]) -> String {
    serde_json::to_string(&String::from_utf8_lossy(data)).unwrap_or_else(|_| "\"\"".into())
}

const ACCESS_ACL: &str = "system.posix_acl_access";
type LogXattrs = std::collections::BTreeMap<std::ffi::OsString, Vec<u8>>;

fn log_xattrs(file: &impl xattr::FileExt) -> io::Result<LogXattrs> {
    let mut attributes = LogXattrs::new();
    let names = match file.list_xattr() {
        Ok(names) => names,
        Err(e) if e.raw_os_error() == Some(libc::EOPNOTSUPP) => return Ok(attributes),
        Err(e) => return Err(e),
    };
    for name in names {
        let value = file.get_xattr(&name)?.ok_or_else(|| io::Error::other("log attributes changed during rotation"))?;
        attributes.insert(name, value);
    }
    Ok(attributes)
}

fn log_access_acl(file: &impl xattr::FileExt) -> io::Result<Option<Vec<u8>>> {
    match file.get_xattr(ACCESS_ACL) {
        // Filesystems without ACL/xattr support cannot inherit a named ACL.
        Err(e) if e.raw_os_error() == Some(libc::EOPNOTSUPP) => Ok(None),
        result => result,
    }
}

fn restore_log_xattrs(attributes: &LogXattrs, file: &impl xattr::FileExt) -> io::Result<()> {
    let current = log_xattrs(file)?;
    for name in current.keys().filter(|name| !attributes.contains_key(*name)) {
        file.remove_xattr(name)?;
    }
    // Apply the access ACL before security attributes that can cover metadata.
    // Do not rewrite identical LSM labels: setting an unchanged security.*
    // attribute can require permissions that ordinary log rotation does not.
    let access_acl = std::ffi::OsStr::new(ACCESS_ACL);
    let ordered = attributes.iter().filter(|(name, _)| name.as_os_str() == access_acl)
        .chain(attributes.iter().filter(|(name, _)| name.as_os_str() != access_acl));
    for (name, value) in ordered {
        if current.get(name) != Some(value) {
            file.set_xattr(name, value)?;
        }
    }
    Ok(())
}

fn replace_log_file(path: &Path, previous: &fs::File) -> io::Result<fs::File> {
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    use std::sync::atomic::{AtomicU64, Ordering};
    use xattr::FileExt;
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let metadata = previous.metadata()?;
    // Preserve every attribute visible through the descriptor, including ACLs,
    // security labels and trusted attributes. Never publish a replacement if
    // reading or reproducing this metadata is denied or otherwise fails.
    let attributes = log_xattrs(previous)?;
    let (temporary, file) = loop {
        let mut name = path.as_os_str().to_os_string();
        name.push(format!(".rotate-{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed)));
        let temporary = PathBuf::from(name);
        match fs::OpenOptions::new().create_new(true).write(true).mode(0o600).open(&temporary) {
            Ok(file) => break (temporary, file),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    };
    let result = (|| {
        let created = file.metadata()?;
        if (created.uid(), created.gid()) != (metadata.uid(), metadata.gid()) {
            let rc = unsafe { libc::fchown(file.as_raw_fd(), metadata.uid(), metadata.gid()) };
            if rc != 0 {
                return Err(io::Error::last_os_error());
            }
        }
        // chmod would widen the mask of an inherited default ACL. Remove that
        // ACL while the temporary file is still private, then restore the old
        // mode and exact ACL instead of granting a newly inherited named user.
        if log_access_acl(&file)?.is_some() {
            file.remove_xattr(ACCESS_ACL)?;
        }
        if let Some(acl) = attributes.get(std::ffi::OsStr::new(ACCESS_ACL)) {
            // Install the old ACL before chmod: its group-object permissions
            // can be narrower than the group-class mask stored in st_mode.
            file.set_xattr(ACCESS_ACL, acl)?;
        }
        file.set_permissions(metadata.permissions())?;
        restore_log_xattrs(&attributes, &file)?;
        fs::rename(&temporary, path)?;
        Ok(file)
    })();
    if result.is_err() {
        let _ = fs::remove_file(temporary);
    }
    result
}

impl LogWriter {
    pub fn open_rotating(path: &Path, enabled: bool, max_size: u64, max_file: u32) -> LogWriter {
        let file = if enabled {
            fs::OpenOptions::new().create(true).append(true).open(path).ok()
        } else {
            None
        };
        let written = fs::metadata(path).map(|m| m.len()).unwrap_or(0);
        LogWriter { sink: None, file, partial: [Vec::new(), Vec::new()], path: path.to_path_buf(), max_size, max_file: max_file.max(1), written, attrs: String::new() }
    }

    pub fn with_sink(mut self, sink: Option<Box<dyn crate::logdrivers::Sink>>) -> LogWriter {
        self.sink = sink;
        self
    }

    pub fn with_attrs(mut self, attrs: &std::collections::BTreeMap<String, String>) -> LogWriter {
        if !attrs.is_empty() {
            self.attrs = format!(",\"attrs\":{}", serde_json::to_string(attrs).unwrap_or_default());
        }
        self
    }

    fn rotate(&mut self) {
        if self.max_file == 1 {
            // Do not truncate an inode that a history reader is replaying.
            // Prepare the replacement before publishing it, without a missing
            // path window or changing the original file's mode/ownership.
            if let Some(previous) = &self.file {
                if let Ok(file) = replace_log_file(&self.path, previous) {
                    self.file = Some(file);
                    self.written = 0;
                }
            }
            return;
        }
        self.file = None;
        if self.max_file > 1 {
            for i in (1..self.max_file - 1).rev() {
                let _ = fs::rename(rotated(&self.path, i), rotated(&self.path, i + 1));
            }
            let _ = fs::rename(&self.path, rotated(&self.path, 1));
        }
        self.file = fs::OpenOptions::new().create(true).write(true).truncate(true).open(&self.path).ok();
        self.written = 0;
    }

    fn emit(&mut self, stream: usize, line: &[u8]) {
        if let Some(sink) = &mut self.sink {
            sink.send(stream, line, util::now_nanos());
        }
        if let Some(f) = &mut self.file {
            let name = if stream == 0 { "stdout" } else { "stderr" };
            let rec = format!(
                "{{\"log\":{},\"stream\":\"{}\"{},\"time\":\"{}\"}}\n",
                json_escape(line),
                name,
                self.attrs,
                util::rfc3339(util::now_nanos())
            );
            let _ = f.write_all(rec.as_bytes());
            self.written += rec.len() as u64;
        }
        if self.max_size > 0 && self.written >= self.max_size {
            self.rotate();
        }
    }

    pub fn write(&mut self, stream: usize, data: &[u8]) {
        if self.file.is_none() {
            return;
        }
        let mut buf = std::mem::take(&mut self.partial[stream]);
        buf.extend_from_slice(data);
        let mut start = 0;
        while let Some(pos) = buf[start..].iter().position(|b| *b == b'\n') {
            let end = start + pos + 1;
            let line = buf[start..end].to_vec();
            self.emit(stream, &line);
            start = end;
        }
        let mut rest = buf[start..].to_vec();
        while rest.len() >= MAX_LINE {
            let chunk: Vec<u8> = rest.drain(..MAX_LINE).collect();
            self.emit(stream, &chunk);
        }
        self.partial[stream] = rest;
    }

    pub fn flush(&mut self) {
        for s in 0..2 {
            let rest = std::mem::take(&mut self.partial[s]);
            if !rest.is_empty() {
                self.emit(s, &rest);
            }
        }
    }
}

pub fn rotated(path: &Path, i: u32) -> PathBuf {
    let mut s = path.as_os_str().to_os_string();
    s.push(format!(".{}", i));
    PathBuf::from(s)
}

pub struct Entry {
    pub stream: String,
    pub log: Vec<u8>,
    pub time: i128,
    pub attrs: std::collections::BTreeMap<String, String>,
}

fn parse_line(line: &str) -> Option<Entry> {
    #[derive(serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Record {
        stream: String,
        log: String,
        #[serde(default)]
        time: String,
        #[serde(default)]
        attrs: std::collections::BTreeMap<String, String>,
    }

    if line.trim_start().starts_with('{') {
        if let Ok(record) = serde_json::from_str::<Record>(line) {
            return Some(Entry {
                stream: record.stream,
                log: record.log.into_bytes(),
                time: util::parse_rfc3339(&record.time).unwrap_or(0),
                attrs: record.attrs,
            });
        }
    }
    parse_value(line)
}

fn parse_value(line: &str) -> Option<Entry> {
    let v: serde_json::Value = serde_json::from_str(line).ok()?;
    Some(Entry {
        stream: v.get("stream")?.as_str()?.to_string(),
        log: v.get("log")?.as_str()?.as_bytes().to_vec(),
        time: v.get("time").and_then(|t| t.as_str()).and_then(util::parse_rfc3339).unwrap_or(0),
        attrs: v.get("attrs").and_then(|a| a.as_object()).map(|a| a.iter().map(|(k, v)| (k.clone(), v.as_str().unwrap_or_default().to_string())).collect()).unwrap_or_default(),
    })
}

pub struct ReadOpts {
    pub follow: bool,
    pub tail: Option<usize>,
    pub since: Option<i128>,
    pub until: Option<i128>,
    pub timestamps: bool,
    pub details: bool,
}

const READ_BUFFER: usize = 64 * 1024;

// Keep the descriptor, not the log contents: a rotation can rename this file
// while its history is being replayed. `complete` excludes the active file's
// unfinished record, which must remain available to follow.
struct Snapshot {
    file: fs::File,
    len: u64,
    complete: u64,
    lines: usize,
}

impl Snapshot {
    fn scan(mut file: fs::File, rotated: bool, count_through: usize) -> io::Result<Self> {
        let mut buf = vec![0u8; READ_BUFFER + 3];
        let (mut len, mut complete, mut lines, mut carry) = (0u64, 0u64, 0usize, 0usize);
        let invalid_utf8 = || io::Error::new(io::ErrorKind::InvalidData, "stream did not contain valid UTF-8");
        loop {
            let n = match file.read(&mut buf[carry..READ_BUFFER + carry]) {
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                result => result?,
            };
            if n == 0 {
                if carry != 0 {
                    return Err(invalid_utf8());
                }
                break;
            }
            let fresh = &buf[carry..carry + n];
            if lines <= count_through {
                lines += fresh.iter().filter(|&&b| b == b'\n').count();
            }
            if let Some(last) = fresh.iter().rposition(|&b| b == b'\n') {
                complete = len + last as u64 + 1;
            }
            len += n as u64;
            let end = carry + n;
            // Preserve UTF-8 validation even outside a requested tail. At most
            // three bytes can belong to a code point split across reads.
            carry = match std::str::from_utf8(&buf[..end]) {
                Ok(_) => 0,
                Err(e) if e.error_len().is_none() => {
                    let start = e.valid_up_to();
                    buf.copy_within(start..end, 0);
                    end - start
                }
                Err(_) => return Err(invalid_utf8()),
            };
        }
        if rotated && complete < len {
            lines += 1;
            complete = len;
        }
        Ok(Self { file, len, complete, lines })
    }

    fn tail_start(&mut self, keep: usize) -> io::Result<u64> {
        if keep == 0 {
            return Ok(self.complete);
        }
        if keep >= self.lines {
            return Ok(0);
        }
        let mut buf = vec![0u8; READ_BUFFER];
        let mut end = self.complete;
        let mut remaining = keep;
        while end > 0 {
            let start = end.saturating_sub(READ_BUFFER as u64);
            let size = (end - start) as usize;
            self.file.seek(SeekFrom::Start(start))?;
            self.file.read_exact(&mut buf[..size])?;
            for i in (0..size).rev() {
                let after = start + i as u64 + 1;
                if buf[i] == b'\n' && after != self.complete {
                    remaining -= 1;
                    if remaining == 0 {
                        return Ok(after);
                    }
                }
            }
            end = start;
        }
        Ok(0)
    }
}

fn trim_snapshots(history: &mut VecDeque<Snapshot>, lines: &mut usize, keep: usize) {
    while let Some(first) = history.front() {
        if first.lines > lines.saturating_sub(keep) {
            break;
        }
        *lines -= history.pop_front().unwrap().lines;
    }
}

fn descriptor_exhausted(error: &io::Error) -> bool {
    matches!(error.raw_os_error(), Some(libc::EMFILE) | Some(libc::ENFILE))
}

// Reserve before opening snapshots so concurrent history requests do not use
// the entire process descriptor table and interfere with unrelated API work.
// Without a reservation a request falls back to `read_buffered` instead of
// dropping logs.
static SNAPSHOT_HANDLES: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

struct SnapshotReservation(usize);

impl SnapshotReservation {
    fn new(count: usize) -> Option<Self> {
        use std::sync::atomic::Ordering;
        let mut limit: libc::rlimit = unsafe { std::mem::zeroed() };
        if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) } != 0 {
            return None;
        }
        let budget = (usize::try_from(limit.rlim_cur).unwrap_or(usize::MAX) / 4).min(1024);
        let mut used = SNAPSHOT_HANDLES.load(Ordering::Relaxed);
        loop {
            let next = used.checked_add(count).filter(|&n| n <= budget)?;
            match SNAPSHOT_HANDLES.compare_exchange_weak(used, next, Ordering::Relaxed, Ordering::Relaxed) {
                Ok(_) => return Some(Self(count)),
                Err(actual) => used = actual,
            }
        }
    }

    fn shrink(&mut self, count: usize) {
        debug_assert!(count <= self.0);
        SNAPSHOT_HANDLES.fetch_sub(self.0 - count, std::sync::atomic::Ordering::Relaxed);
        self.0 = count;
    }
}

impl Drop for SnapshotReservation {
    fn drop(&mut self) {
        SNAPSHOT_HANDLES.fetch_sub(self.0, std::sync::atomic::Ordering::Relaxed);
    }
}

pub fn read(
    path: &PathBuf,
    opts: &ReadOpts,
    alive: impl FnMut() -> bool,
    sink: impl FnMut(&Entry, &[u8]) -> bool,
) -> Result<()> {
    read_opening(path, opts, alive, sink, |p: &Path| fs::File::open(p))
}

/// The follow loop's rotation check: the file now at `path` when it is
/// another inode than the one being followed (`ino`, then updated).
/// Rotation can happen again between the path stat and the open, so the
/// inode recorded is the opened file's own, never the stat's. `open` is
/// `File::open` (a parameter so tests can interleave rotations with it).
fn reopen_rotated(path: &Path, ino: &mut u64, open: &mut impl FnMut(&Path) -> io::Result<fs::File>) -> Option<fs::File> {
    use std::os::unix::fs::MetadataExt;
    let md = fs::metadata(path).ok()?;
    if md.ino() == *ino {
        return None;
    }
    let f = open(path).ok()?;
    // Follow the opened inode without rewinding the current one.
    let opened = f.metadata().ok()?;
    if opened.ino() == *ino {
        return None;
    }
    *ino = opened.ino();
    Some(f)
}

/// The files rotated away from `path` after inode `from` and before inode
/// `to`, oldest first.
fn rotated_between(path: &Path, from: u64, to: u64) -> Vec<fs::File> {
    use std::os::unix::fs::MetadataExt;
    let mut newer: Vec<(u64, fs::File)> = Vec::new();
    for i in 1..100 {
        let Ok(f) = fs::File::open(rotated(path, i)) else { break };
        let Ok(ino) = f.metadata().map(|m| m.ino()) else { break };
        if ino == from {
            break;
        }
        if ino == to {
            newer.clear();
        } else if !newer.iter().any(|(n, _)| *n == ino) {
            newer.push((ino, f));
        }
    }
    newer.into_iter().rev().map(|(_, f)| f).collect()
}

/// Passes each complete line up to the end of the file to `emit`, keeping an
/// unfinished one in `partial`; false when `emit` stopped the replay.
fn emit_lines(reader: &mut impl BufRead, partial: &mut String, emit: &mut impl FnMut(&str) -> bool) -> io::Result<bool> {
    while reader.read_line(partial)? > 0 {
        if partial.ends_with('\n') {
            if !emit(partial) {
                return Ok(false);
            }
            partial.clear();
        }
    }
    Ok(true)
}

fn follow(
    path: &Path,
    mut reader: BufReader<fs::File>,
    mut ino: u64,
    mut partial: String,
    mut alive: impl FnMut() -> bool,
    mut emit: impl FnMut(&str) -> bool,
    mut open: impl FnMut(&Path) -> io::Result<fs::File>,
) -> Result<()> {
    let mut idle_after_dead = 0;
    loop {
        if !emit_lines(&mut reader, &mut partial, &mut emit)? {
            return Ok(());
        }
        if !alive() {
            idle_after_dead += 1;
            if idle_after_dead > 2 {
                return Ok(());
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
        let from = ino;
        if let Some(f) = reopen_rotated(path, &mut ino, &mut open) {
            let had_log = reader.get_ref().metadata()?.is_file();
            let missed = if had_log { rotated_between(path, from, ino) } else { Vec::new() };
            if !emit_lines(&mut reader, &mut partial, &mut emit)? {
                return Ok(());
            }
            for m in missed {
                partial.clear();
                if !emit_lines(&mut BufReader::new(m), &mut partial, &mut emit)? {
                    return Ok(());
                }
            }
            partial.clear();
            reader = BufReader::new(f);
            continue;
        }
        let pos = reader.stream_position()?;
        reader.seek(SeekFrom::Start(pos))?;
    }
}

/// The `--details` column: `k=v` pairs, each side escaped as Go's
/// `url.QueryEscape` does.
fn details(e: &Entry) -> String {
    let escape = |s: &str| crate::engine::enc(s).replace("%20", "+");
    e.attrs.iter().map(|(k, v)| format!("{}={}", escape(k), escape(v))).collect::<Vec<_>>().join(",")
}

/// [`read`] with the follow loop's reopen done by `open`.
fn read_opening(
    path: &PathBuf,
    opts: &ReadOpts,
    alive: impl FnMut() -> bool,
    mut sink: impl FnMut(&Entry, &[u8]) -> bool,
    open: impl FnMut(&Path) -> io::Result<fs::File>,
) -> Result<()> {
    use std::os::unix::fs::MetadataExt;
    let mut old: Vec<PathBuf> = (1..100).map(|i| rotated(path, i)).take_while(|p| p.exists()).collect();
    old.reverse();
    let needed = opts.tail.map(|n| n.saturating_add(1).min(old.len() + 1)).unwrap_or(old.len() + 1);
    let needed = if opts.follow { needed.max(2) } else { needed };
    let Some(mut reservation) = SnapshotReservation::new(needed) else {
        return read_buffered(path, opts, alive, sink, open);
    };
    let count_through = opts.tail.unwrap_or(0);
    let mut history = VecDeque::new();
    let mut old_lines = 0;
    let mut had_old_lines = false;
    for p in old {
        // An unreadable or invalid-UTF-8 rotation is skipped in its
        // entirety. Validate it before any records can reach the consumer.
        let file = match fs::File::open(&p) {
            Ok(file) => file,
            Err(e) if descriptor_exhausted(&e) => {
                // No payload has been emitted. Release our retained handles
                // and fall back to `read_buffered` under a low descriptor
                // limit, rather than silently omitting readable rotations.
                drop(history);
                drop(reservation);
                return read_buffered(path, opts, alive, sink, open);
            }
            Err(_) => continue,
        };
        if let Ok(snapshot) = Snapshot::scan(file, true, count_through) {
            if snapshot.lines == 0 {
                continue;
            }
            had_old_lines |= snapshot.lines > 0;
            old_lines += snapshot.lines;
            history.push_back(snapshot);
            if let Some(keep) = opts.tail {
                trim_snapshots(&mut history, &mut old_lines, keep);
            }
        }
    }
    let file = match fs::File::open(path) {
        Ok(f) => f,
        Err(e) if descriptor_exhausted(&e) => {
            drop(history);
            drop(reservation);
            return read_buffered(path, opts, alive, sink, open);
        }
        Err(_) if !had_old_lines => return Ok(()),
        Err(_) => fs::File::open("/dev/null")?,
    };
    let ino = file.metadata().map(|m| m.ino()).unwrap_or(0);
    // A current-file error must fail before emitting even the older history.
    // The validation pass avoids retaining one allocation per historical line.
    let mut current = Snapshot::scan(file, false, count_through)?;
    let old_keep = opts.tail.map(|n| n.saturating_sub(current.lines)).unwrap_or(old_lines);
    trim_snapshots(&mut history, &mut old_lines, old_keep);
    let mut skip = old_lines.saturating_sub(old_keep);
    let current_start = current.tail_start(opts.tail.unwrap_or(current.lines))?;
    current.file.seek(SeekFrom::Start(current_start))?;
    let mut reader = BufReader::with_capacity(READ_BUFFER, current.file);
    let current_len = current.len - current_start;
    let emit = |e: &Entry, sink: &mut dyn FnMut(&Entry, &[u8]) -> bool| -> bool {
        if opts.since.map(|s| e.time < s).unwrap_or(false) || opts.until.map(|u| e.time > u).unwrap_or(false) {
            return true;
        }
        if opts.timestamps || opts.details {
            let mut out = Vec::new();
            if opts.timestamps {
                out.extend_from_slice(util::rfc3339(e.time).as_bytes());
                out.push(b' ');
            }
            if opts.details {
                out.extend_from_slice(details(e).as_bytes());
                out.push(b' ');
            }
            out.extend_from_slice(&e.log);
            sink(e, &out)
        } else {
            sink(e, &e.log)
        }
    };
    let mut buf = String::new();
    for mut snapshot in history {
        let start = snapshot.tail_start(snapshot.lines - skip)?;
        skip = 0;
        snapshot.file.seek(SeekFrom::Start(start))?;
        let mut past = BufReader::with_capacity(READ_BUFFER, snapshot.file).take(snapshot.len - start);
        while past.read_line(&mut buf)? > 0 {
            if let Some(e) = parse_line(&buf) {
                if !emit(&e, &mut sink) {
                    return Ok(());
                }
            }
            buf.clear();
        }
        if past.limit() != 0 {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "log history was truncated during replay").into());
        }
    }
    {
        // Limit replay to the validated snapshot. Keep the same reader (and
        // any prefetched appended bytes) for follow after the initial history.
        let mut initial = (&mut reader).take(current_len);
        while initial.read_line(&mut buf)? > 0 {
            if !buf.ends_with('\n') {
                break;
            }
            if let Some(e) = parse_line(&buf) {
                if !emit(&e, &mut sink) {
                    return Ok(());
                }
            }
            buf.clear();
        }
        if initial.limit() != 0 {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "log history was truncated during replay").into());
        }
    }
    if !opts.follow {
        return Ok(());
    }
    // History descriptors have gone. A long-running follower only needs its
    // current file and a replacement while switching to a new inode.
    reservation.shrink(2);
    follow(path, reader, ino, buf, alive, |line| parse_line(line).is_none_or(|e| emit(&e, &mut sink)), open)
}

// Fallback for EMFILE/ENFILE before the first payload: buffers each file and
// releases it promptly, at a higher memory cost.
// Normal requests use snapshots; descriptor pressure must not lose log records.
fn read_buffered(
    path: &PathBuf,
    opts: &ReadOpts,
    alive: impl FnMut() -> bool,
    mut sink: impl FnMut(&Entry, &[u8]) -> bool,
    open: impl FnMut(&Path) -> io::Result<fs::File>,
) -> Result<()> {
    use std::os::unix::fs::MetadataExt;
    let mut lines: Vec<String> = Vec::new();
    let mut old: Vec<PathBuf> = (1..100).map(|i| rotated(path, i)).take_while(|p| p.exists()).collect();
    old.reverse();
    for p in old {
        if let Ok(s) = fs::read_to_string(&p) {
            lines.extend(s.lines().map(|l| format!("{}\n", l)));
        }
    }
    let file = match fs::File::open(path) {
        Ok(f) => f,
        Err(_) if lines.is_empty() => return Ok(()),
        Err(_) => fs::File::open("/dev/null")?,
    };
    let ino = file.metadata().map(|m| m.ino()).unwrap_or(0);
    let mut reader = BufReader::new(file);
    let mut buf = String::new();
    while reader.read_line(&mut buf)? > 0 {
        if buf.ends_with('\n') {
            lines.push(std::mem::take(&mut buf));
        } else {
            break;
        }
    }
    let pending = std::mem::take(&mut buf);
    let start = match opts.tail {
        Some(n) => lines.len().saturating_sub(n),
        None => 0,
    };
    let emit = |e: &Entry, sink: &mut dyn FnMut(&Entry, &[u8]) -> bool| -> bool {
        if opts.since.map(|s| e.time < s).unwrap_or(false) || opts.until.map(|u| e.time > u).unwrap_or(false) {
            return true;
        }
        if opts.timestamps || opts.details {
            let mut out = Vec::new();
            if opts.timestamps {
                out.extend_from_slice(util::rfc3339(e.time).as_bytes());
                out.push(b' ');
            }
            if opts.details {
                out.extend_from_slice(details(e).as_bytes());
                out.push(b' ');
            }
            out.extend_from_slice(&e.log);
            sink(e, &out)
        } else {
            sink(e, &e.log)
        }
    };
    for l in &lines[start..] {
        if let Some(e) = parse_line(l) {
            if !emit(&e, &mut sink) {
                return Ok(());
            }
        }
    }
    if !opts.follow {
        return Ok(());
    }
    follow(path, reader, ino, pending, alive, |line| parse_line(line).is_none_or(|e| emit(&e, &mut sink)), open)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    use std::sync::atomic::{AtomicU64, Ordering};

    struct Fixture {
        dir: PathBuf,
        path: PathBuf,
    }

    impl Fixture {
        fn new() -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            loop {
                let dir = std::env::temp_dir().join(format!("fast-docker-logtest-{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed)));
                match fs::create_dir(&dir) {
                    Ok(()) => return Self { path: dir.join("container-json.log"), dir },
                    Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                    Err(e) => panic!("create log fixture: {e}"),
                }
            }
        }

        fn write(&self, rotation: u32, data: impl AsRef<[u8]>) {
            let path = if rotation == 0 { self.path.clone() } else { rotated(&self.path, rotation) };
            fs::write(path, data).unwrap();
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.dir);
        }
    }

    fn record(log: &str) -> String {
        format!("{}\n", serde_json::json!({"log": log, "stream": "stdout", "time": "2024-01-01T00:00:00.000000000Z"}))
    }

    #[test]
    fn direct_log_decode_matches_value_semantics() {
        for line in [
            r#" {"log":"雪\n","stream":"stderr","time":"2025-12-31T23:59:59.12Z","attrs":{"b":"2","a":"1"}}"#,
            r#"{"stream":"stdout","log":"a\u0000b"}"#,
            r#"{"stream":"stdout","log":"x","time":null,"attrs":{"a":1}}"#,
            r#"{"stream":"stdout","log":"x","log":"y","time":"bad"}"#,
            r#"{"stream":"stderr","log":"x","extra":[1,2]}"#,
            r#"{"stream":"stderr","log":"x","extra":1e999}"#,
            r#"{"stream":"stderr","log":null}"#,
            r#"["stderr","x","",{}]"#,
            r#"{"log":"incomplete""#,
        ] {
            let fields = |e: Entry| (e.stream, e.log, e.time, e.attrs);
            assert_eq!(parse_line(line).map(fields), parse_value(line).map(fields), "{line}");
        }
    }

    fn read_opts(tail: Option<usize>) -> ReadOpts {
        ReadOpts { follow: false, tail, since: None, until: None, timestamps: false, details: false }
    }

    fn messages(fixture: &Fixture, opts: &ReadOpts) -> Vec<String> {
        let mut got = Vec::new();
        read(&fixture.path, opts, || false, |_, data| {
            got.push(String::from_utf8(data.to_vec()).unwrap());
            true
        })
        .unwrap();
        got
    }

    #[test]
    fn write_and_read() {
        let fixture = Fixture::new();
        let p = fixture.path.clone();
        let mut w = LogWriter::open_rotating(&p, true, 0, 1);
        w.write(0, b"hel");
        w.write(0, b"lo\nwor");
        w.write(1, b"err\n");
        w.flush();
        let mut got = Vec::new();
        let opts = ReadOpts { follow: false, tail: None, since: None, until: None, timestamps: false, details: false };
        read(&p, &opts, || false, |e, d| {
            got.push((e.stream.clone(), String::from_utf8_lossy(d).to_string()));
            true
        })
        .unwrap();
        assert_eq!(
            got,
            vec![
                ("stdout".into(), "hello\n".into()),
                ("stderr".into(), "err\n".into()),
                ("stdout".into(), "wor".into())
            ]
        );
        let mut tail = Vec::new();
        let opts = ReadOpts { follow: false, tail: Some(1), since: None, until: None, timestamps: false, details: false };
        read(&p, &opts, || false, |_, d| {
            tail.push(String::from_utf8_lossy(d).to_string());
            true
        })
        .unwrap();
        assert_eq!(tail, vec!["wor".to_string()]);
    }

    #[test]
    fn tail_counts_raw_records_across_rotations() {
        let f = Fixture::new();
        f.write(2, format!("{}{}", record("old-1\n"), record("old-2\n")));
        f.write(1, format!("{}not-json\n{}", record("middle-1\n"), record("middle-2\n")));
        f.write(0, format!("{}{}", record("new-1\n"), record("new-2\n")));
        let all = vec!["old-1\n", "old-2\n", "middle-1\n", "middle-2\n", "new-1\n", "new-2\n"];
        assert_eq!(messages(&f, &read_opts(None)), all);
        assert!(messages(&f, &read_opts(Some(0))).is_empty());
        assert_eq!(messages(&f, &read_opts(Some(1))), vec!["new-2\n"]);
        assert_eq!(messages(&f, &read_opts(Some(3))), vec!["middle-2\n", "new-1\n", "new-2\n"]);
        // The malformed record consumes a tail slot even though it cannot be emitted.
        assert_eq!(messages(&f, &read_opts(Some(4))), vec!["middle-2\n", "new-1\n", "new-2\n"]);
        assert_eq!(messages(&f, &read_opts(Some(6))), all[1..]);
        assert_eq!(messages(&f, &read_opts(Some(7))), all);
        assert_eq!(messages(&f, &read_opts(Some(usize::MAX))), all);
    }

    #[test]
    fn tail_keeps_validating_after_enough_lines_across_blocks() {
        let f = Fixture::new();
        let prefix = record("old\n").repeat(3000);
        assert!(prefix.len() > READ_BUFFER * 2);
        f.write(1, format!("{prefix}{}", record("rotated\n")));
        f.write(0, record("current\n"));
        assert_eq!(messages(&f, &read_opts(Some(2))), ["rotated\n", "current\n"]);
        assert_eq!(messages(&f, &read_opts(None)).len(), 3002);
        let mut bytes = prefix.into_bytes();
        bytes.push(0xff);
        bytes.extend_from_slice(record("current\n").as_bytes());
        f.write(0, bytes);
        assert!(read(&f.path, &read_opts(Some(1)), || false, |_, _| panic!("invalid history")).is_err());
    }

    #[test]
    fn unicode_and_multiline_payloads_remain_single_log_records() {
        let f = Fixture::new();
        let long = format!("{}\n", "日本語🙂é".repeat(5000));
        let multiline = "first\nsecond\r\nthird\n";
        f.write(1, record("previous-🙂\n"));
        f.write(0, format!("{}{}", record(multiline), record(&long)));
        assert_eq!(messages(&f, &read_opts(Some(1))), vec![long.clone()]);
        assert_eq!(messages(&f, &read_opts(Some(2))), vec![multiline.to_string(), long]);
    }

    #[test]
    fn rotation_discovery_stops_at_first_gap() {
        let f = Fixture::new();
        f.write(3, record("beyond-gap\n"));
        f.write(1, record("previous\n"));
        f.write(0, record("current\n"));
        assert_eq!(messages(&f, &read_opts(None)), vec!["previous\n", "current\n"]);
    }

    #[test]
    fn rotation_discovery_includes_99_but_not_100() {
        let f = Fixture::new();
        for i in 1..=100 {
            f.write(i, record(&format!("rotation-{i}\n")));
        }
        f.write(0, record("current\n"));
        let mut expected: Vec<String> = (1..=99).rev().map(|i| format!("rotation-{i}\n")).collect();
        expected.push("current\n".into());
        assert_eq!(messages(&f, &read_opts(Some(usize::MAX))), expected);
    }

    #[test]
    fn rotated_final_record_does_not_require_a_newline() {
        let f = Fixture::new();
        f.write(1, record("rotated\n").trim_end_matches('\n'));
        f.write(0, b"");
        assert_eq!(messages(&f, &read_opts(Some(1))), vec!["rotated\n"]);
    }

    #[test]
    fn missing_current_file_still_replays_rotations() {
        let f = Fixture::new();
        assert!(messages(&f, &read_opts(None)).is_empty());
        f.write(1, record("previous\n"));
        assert_eq!(messages(&f, &read_opts(None)), vec!["previous\n"]);
    }

    #[test]
    fn invalid_utf8_in_current_prefix_fails_before_any_output() {
        let f = Fixture::new();
        f.write(1, record("previous\n"));
        let mut bytes = record("valid-prefix\n").into_bytes();
        bytes.extend_from_slice(b"\xff\n");
        bytes.extend_from_slice(record("valid-tail\n").as_bytes());
        f.write(0, bytes);
        for tail in [None, Some(0), Some(1), Some(usize::MAX)] {
            let mut got = Vec::new();
            let error = read(&f.path, &read_opts(tail), || false, |_, data| {
                got.extend_from_slice(data);
                true
            })
            .unwrap_err();
            assert_eq!(error.downcast_ref::<std::io::Error>().unwrap().kind(), std::io::ErrorKind::InvalidData);
            assert!(got.is_empty(), "tail={tail:?} emitted data before detecting invalid UTF-8");
        }
    }

    #[test]
    fn invalid_utf8_rotation_is_skipped_as_a_whole() {
        let f = Fixture::new();
        f.write(2, record("old-valid\n"));
        let mut bytes = record("discard-prefix\n").into_bytes();
        bytes.extend_from_slice(b"\xff\n");
        bytes.extend_from_slice(record("discard-suffix\n").as_bytes());
        f.write(1, bytes);
        f.write(0, record("current\n"));
        assert_eq!(messages(&f, &read_opts(None)), vec!["old-valid\n", "current\n"]);
        assert_eq!(messages(&f, &read_opts(Some(2))), vec!["old-valid\n", "current\n"]);
        assert_eq!(messages(&f, &read_opts(Some(1))), vec!["current\n"]);
    }

    #[test]
    fn current_read_errors_are_not_hidden_by_tail_zero() {
        let f = Fixture::new();
        f.write(1, record("previous\n"));
        fs::create_dir(&f.path).unwrap();
        let mut got = Vec::new();
        assert!(read(&f.path, &read_opts(Some(0)), || false, |_, data| {
            got.extend_from_slice(data);
            true
        })
        .is_err());
        assert!(got.is_empty());
    }

    #[test]
    fn current_partial_record_is_not_emitted_without_follow() {
        let f = Fixture::new();
        let partial = record("pending\n");
        f.write(0, format!("{}{}", record("complete\n"), partial.trim_end_matches('\n')));
        assert_eq!(messages(&f, &read_opts(None)), vec!["complete\n"]);
        assert_eq!(messages(&f, &read_opts(Some(1))), vec!["complete\n"]);
        assert!(messages(&f, &read_opts(Some(0))).is_empty());
        f.write(0, partial.trim_end_matches('\n'));
        assert!(messages(&f, &read_opts(None)).is_empty());
    }

    #[test]
    fn follow_tail_zero_completes_pending_record_once() {
        let f = Fixture::new();
        let partial = record("pending\n");
        f.write(0, format!("{}{}", record("old\n"), partial.trim_end_matches('\n')));
        let mut opts = read_opts(Some(0));
        opts.follow = true;
        let appended = Cell::new(false);
        let mut got = Vec::new();
        read(
            &f.path,
            &opts,
            || {
                // The reader has reached EOF and retained the partial record before
                // asking about liveness, so no timing-dependent writer thread is needed.
                if !appended.replace(true) {
                    fs::OpenOptions::new().append(true).open(&f.path).unwrap().write_all(b"\n").unwrap();
                }
                false
            },
            |_, data| {
                got.push(String::from_utf8(data.to_vec()).unwrap());
                false
            },
        )
        .unwrap();
        assert!(appended.get());
        assert_eq!(got, vec!["pending\n"]);
    }

    #[test]
    fn follow_switches_to_new_inode_without_replaying_history() {
        let f = Fixture::new();
        f.write(0, record("before-rotation\n"));
        let mut opts = read_opts(Some(1));
        opts.follow = true;
        let mut got = Vec::new();
        read(&f.path, &opts, || false, |_, data| {
            got.push(String::from_utf8(data.to_vec()).unwrap());
            if got.len() == 1 {
                // Rotate only after the original descriptor's record was delivered.
                fs::rename(&f.path, rotated(&f.path, 1)).unwrap();
                f.write(0, record("after-rotation\n"));
                true
            } else {
                false
            }
        })
        .unwrap();
        assert_eq!(got, vec!["before-rotation\n", "after-rotation\n"]);
    }

    #[test]
    fn tail_precedes_time_filters_and_preserves_details_and_streams() {
        let f = Fixture::new();
        let t = |second: i128| util::rfc3339(second * 1_000_000_000);
        let records = [
            serde_json::json!({"log": "eligible-but-outside-tail\n", "stream": "stdout", "time": t(20)}),
            serde_json::json!({"log": "too-early\n", "stream": "stdout", "time": t(5)}),
            serde_json::json!({"log": "at-since\n", "stream": "stdout", "time": t(20), "attrs": {"z": "last", "a": "first"}}),
            serde_json::json!({"log": "at-until\n", "stream": "stderr", "time": t(30)}),
            serde_json::json!({"log": "too-late\n", "stream": "stdout", "time": t(50)}),
        ];
        f.write(0, records.into_iter().map(|v| format!("{v}\n")).collect::<String>());
        let mut opts = read_opts(Some(3));
        opts.since = Some(20_000_000_000);
        opts.until = Some(30_000_000_000);
        opts.timestamps = true;
        opts.details = true;
        let mut got = Vec::new();
        read(&f.path, &opts, || false, |entry, data| {
            got.push((entry.stream.clone(), String::from_utf8(data.to_vec()).unwrap()));
            true
        })
        .unwrap();
        assert_eq!(got, vec![
            ("stdout".to_string(), format!("{} a=first,z=last at-since\n", t(20))),
            ("stderr".to_string(), format!("{}  at-until\n", t(30))),
        ]);
    }

    #[test]
    fn sink_cancellation_stops_before_follow_or_more_entries() {
        let f = Fixture::new();
        f.write(0, format!("{}{}", record("first\n"), record("second\n")));
        let mut opts = read_opts(None);
        opts.follow = true;
        let liveness_calls = Cell::new(0);
        let mut got = Vec::new();
        read(
            &f.path,
            &opts,
            || {
                liveness_calls.set(liveness_calls.get() + 1);
                false
            },
            |_, data| {
                got.push(String::from_utf8(data.to_vec()).unwrap());
                false
            },
        )
        .unwrap();
        assert_eq!(got, vec!["first\n"]);
        assert_eq!(liveness_calls.get(), 0);
    }

    #[test]
    fn initial_replay_survives_single_file_writer_rotation() {
        let f = Fixture::new();
        f.write(1, record("history\n"));
        f.write(0, format!("{}{}", record("current-1\n"), record("current-2\n")));
        let mut writer = LogWriter::open_rotating(&f.path, true, 1, 1);
        let mut got = Vec::new();
        read(&f.path, &read_opts(None), || false, |_, data| {
            got.push(String::from_utf8(data.to_vec()).unwrap());
            if got.len() == 1 {
                // Initial current-file validation has completed, but current-file
                // replay has not started. Rotation must not erase that snapshot.
                writer.write(0, b"written-during-replay\n");
            }
            true
        })
        .unwrap();
        assert_eq!(got, vec!["history\n", "current-1\n", "current-2\n"]);
    }

    #[test]
    fn truncated_snapshot_replay_reports_unexpected_eof() {
        for truncated_rotation in [0, 1] {
            let f = Fixture::new();
            f.write(truncated_rotation + 1, record("trigger\n"));
            f.write(truncated_rotation, format!("{}{}", record("must-not-disappear-1\n"), record("must-not-disappear-2\n")));
            if truncated_rotation != 0 {
                f.write(0, record("current\n"));
            }
            let mut got = Vec::new();
            let error = read(&f.path, &read_opts(None), || false, |_, data| {
                got.push(String::from_utf8(data.to_vec()).unwrap());
                if got.len() == 1 {
                    // Unlike the engine's own rotation, an external copytruncate
                    // can mutate an already validated inode. A short replay must
                    // be an error, not a successful but incomplete response.
                    f.write(truncated_rotation, b"");
                }
                true
            })
            .unwrap_err();
            assert_eq!(error.downcast_ref::<std::io::Error>().unwrap().kind(), std::io::ErrorKind::UnexpectedEof);
            assert_eq!(got, vec!["trigger\n"], "rotation={truncated_rotation}");
        }
    }

    #[test]
    fn utf8_characters_split_across_validation_blocks_are_preserved() {
        const BOUNDARY: usize = 64 * 1024;
        let prefix = "{\"log\":\"";
        let suffix = "\",\"stream\":\"stdout\",\"time\":\"2024-01-01T00:00:00.000000000Z\"}\n";
        for character in ["é", "日", "🙂"] {
            for before_boundary in 1..character.len() {
                let f = Fixture::new();
                let padding = "a".repeat(BOUNDARY - before_boundary - prefix.len());
                let log = format!("{padding}{character}");
                let bytes = format!("{prefix}{log}{suffix}");
                f.write(1, record("previous\n"));
                f.write(0, &bytes);
                assert_eq!(messages(&f, &read_opts(Some(1))), vec![log.clone()]);
                // Rotated files must apply the same cross-block UTF-8 validation.
                f.write(1, &bytes);
                f.write(0, b"");
                assert_eq!(messages(&f, &read_opts(Some(1))), vec![log]);
            }
        }
    }

    #[test]
    fn invalid_or_unfinished_cross_block_utf8_is_not_hidden_by_tail() {
        const BOUNDARY: usize = 64 * 1024;
        let prefix = b"{\"log\":\"";
        let character = "🙂".as_bytes();
        for before_boundary in 1..character.len() {
            let mut first_block = prefix.to_vec();
            first_block.resize(BOUNDARY - before_boundary, b'a');
            first_block.extend_from_slice(&character[..before_boundary]);
            assert_eq!(first_block.len(), BOUNDARY);
            for unfinished in [false, true] {
                let f = Fixture::new();
                let mut bytes = first_block.clone();
                if !unfinished {
                    bytes.extend_from_slice(b"X\n");
                    bytes.extend_from_slice(record("otherwise-valid-tail\n").as_bytes());
                }
                f.write(1, record("previous\n"));
                f.write(0, &bytes);
                for tail in [Some(0), Some(1)] {
                    let mut got = Vec::new();
                    let error = read(&f.path, &read_opts(tail), || false, |_, data| {
                        got.extend_from_slice(data);
                        true
                    })
                    .unwrap_err();
                    assert_eq!(error.downcast_ref::<std::io::Error>().unwrap().kind(), std::io::ErrorKind::InvalidData);
                    assert!(got.is_empty(), "partial_bytes={before_boundary}, unfinished={unfinished}, tail={tail:?}");
                }
                f.write(1, &bytes);
                f.write(0, record("current\n"));
                assert_eq!(messages(&f, &read_opts(None)), vec!["current\n"]);
            }
        }
    }

    #[test]
    fn tail_seeks_to_unterminated_final_record_in_rotation() {
        let f = Fixture::new();
        f.write(1, format!("{}{}", record("first\n"), record("last\n").trim_end_matches('\n')));
        f.write(0, b"");
        assert_eq!(messages(&f, &read_opts(Some(1))), vec!["last\n"]);
        assert_eq!(messages(&f, &read_opts(Some(2))), vec!["first\n", "last\n"]);
    }

    #[test]
    fn follow_releases_history_reservations() {
        const CHILD: &str = "FAST_DOCKER_TEST_FOLLOW_RESERVATION";
        if std::env::var_os(CHILD).is_none() {
            // Isolate the process-wide budget from other parallel unit tests.
            let status = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "logs::tests::follow_releases_history_reservations", "--nocapture"])
                .env(CHILD, "1")
                .status()
                .unwrap();
            assert!(status.success());
            return;
        }
        // A 100-file history, then a nested 100-file reader alongside the
        // follower's two slots, needs a reservation budget of at least 102.
        // Change only this isolated child's soft limit, within its hard limit.
        // The separate low-limit API stress matrix verifies buffering fallback.
        const REQUIRED_NOFILE: libc::rlim_t = 408;
        let mut limit: libc::rlimit = unsafe { std::mem::zeroed() };
        assert_eq!(unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) }, 0, "read descriptor-limit test precondition");
        if limit.rlim_max < REQUIRED_NOFILE {
            eprintln!(
                "SKIP high-descriptor reservation test: hard RLIMIT_NOFILE={} is below {}; low-limit fallback is covered by the API stress matrix",
                limit.rlim_max, REQUIRED_NOFILE
            );
            return;
        }
        if limit.rlim_cur < REQUIRED_NOFILE {
            limit.rlim_cur = REQUIRED_NOFILE;
            assert_eq!(unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &limit) }, 0, "set isolated child's soft descriptor limit");
        }
        use std::sync::atomic::Ordering;
        let f = Fixture::new();
        for i in 0..100 {
            f.write(i, record("line\n"));
        }
        let mut opts = read_opts(None);
        opts.follow = true;
        let checked = Cell::new(false);
        read(&f.path, &opts, || {
            assert_eq!(SNAPSHOT_HANDLES.load(Ordering::Relaxed), 2);
            if !checked.replace(true) {
                let mut count = 0;
                read(&f.path, &read_opts(None), || false, |_, _| {
                    assert_eq!(SNAPSHOT_HANDLES.load(Ordering::Relaxed), 102);
                    count += 1;
                    true
                })
                .unwrap();
                assert_eq!(count, 100);
                assert_eq!(SNAPSHOT_HANDLES.load(Ordering::Relaxed), 2);
            }
            false
        }, |_, _| true)
        .unwrap();
        assert!(checked.get());
        assert_eq!(SNAPSHOT_HANDLES.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn single_file_rotation_does_not_inherit_new_named_user_access() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        use xattr::FileExt;

        let f = Fixture::new();
        f.write(0, record("before\n"));
        fs::set_permissions(&f.path, fs::Permissions::from_mode(0o640)).unwrap();
        let old = fs::File::open(&f.path).unwrap();
        assert!(old.get_xattr(ACCESS_ACL).unwrap().is_none());
        let directory = fs::File::open(&f.dir).unwrap();
        let user = mapped_acl_user(old.metadata().unwrap().uid());
        directory.set_xattr("system.posix_acl_default", &named_user_acl(user, 4)).unwrap();
        // Check that this fixture really creates an inherited access ACL.
        let probe = fs::File::create(f.dir.join("inherited-probe")).unwrap();
        assert!(probe.get_xattr(ACCESS_ACL).unwrap().is_some());

        let replacement = replace_log_file(&f.path, &old).unwrap();
        assert!(replacement.get_xattr(ACCESS_ACL).unwrap().is_none());
        assert_eq!(replacement.metadata().unwrap().mode() & 0o7777, 0o640);
        assert!(old.get_xattr(ACCESS_ACL).unwrap().is_none());
    }

    #[test]
    fn single_file_rotation_preserves_named_acl_and_binary_xattrs() {
        use std::os::unix::fs::MetadataExt;
        use xattr::FileExt;

        let f = Fixture::new();
        f.write(0, record("before\n"));
        let old = fs::File::open(&f.path).unwrap();
        let user = mapped_acl_user(old.metadata().unwrap().uid());
        // The old file denies the named user, while the parent's new default
        // ACL would grant read access if only the mode bits were restored.
        old.set_xattr(ACCESS_ACL, &named_user_acl(user, 0)).unwrap();
        old.set_xattr("user.fast-docker.binary", &[0, 255, b'\n', 1]).unwrap();
        old.set_xattr("user.fast-docker.empty", b"").unwrap();
        let expected = log_xattrs(&old).unwrap();
        let metadata = old.metadata().unwrap();
        fs::File::open(&f.dir).unwrap().set_xattr("system.posix_acl_default", &named_user_acl(user, 4)).unwrap();

        let replacement = replace_log_file(&f.path, &old).unwrap();
        assert_eq!(log_xattrs(&replacement).unwrap(), expected);
        assert_eq!(log_xattrs(&old).unwrap(), expected);
        let actual = replacement.metadata().unwrap();
        assert_eq!(actual.mode() & 0o7777, metadata.mode() & 0o7777);
        assert_eq!((actual.uid(), actual.gid()), (metadata.uid(), metadata.gid()));
        assert_ne!(actual.ino(), metadata.ino());
    }

    fn mapped_acl_user(owner: u32) -> u32 {
        // An unmapped ID is rejected by the kernel before rotation is tested.
        // Prefer a distinct user when the namespace provides one. A single-ID
        // namespace still exercises ACL byte preservation using a named owner
        // entry, but cannot test another user's effective access.
        let ranges: Vec<(u64, u64)> = fs::read_to_string("/proc/self/uid_map").unwrap_or_default().lines()
            .filter_map(|line| {
                let fields: Vec<u64> = line.split_whitespace().filter_map(|field| field.parse().ok()).collect();
                (fields.len() == 3).then(|| (fields[0], fields[2]))
            })
            .collect();
        let next = u64::from(owner) + 1;
        if next < u64::from(u32::MAX) && ranges.iter().any(|&(start, count)| next >= start && next - start < count) {
            return next as u32;
        }
        for (start, count) in ranges {
            let candidate = start + u64::from(start == u64::from(owner));
            if candidate < u64::from(u32::MAX) && candidate - start < count {
                return candidate as u32;
            }
        }
        owner
    }

    // Linux's POSIX ACL xattr format: a little-endian version followed by
    // (tag, permissions, ID) entries. No external setfacl command is needed.
    fn named_user_acl(user: u32, permissions: u16) -> Vec<u8> {
        let mut acl = 2u32.to_le_bytes().to_vec();
        for (tag, perm, id) in [
            (0x01u16, 6u16, u32::MAX), // ACL_USER_OBJ
            (0x02, permissions, user), // ACL_USER
            (0x04, 0, u32::MAX),       // ACL_GROUP_OBJ
            (0x10, 4, u32::MAX),       // ACL_MASK
            (0x20, 0, u32::MAX),       // ACL_OTHER
        ] {
            acl.extend_from_slice(&tag.to_le_bytes());
            acl.extend_from_slice(&perm.to_le_bytes());
            acl.extend_from_slice(&id.to_le_bytes());
        }
        acl
    }

    #[test]
    fn unchanged_xattrs_do_not_require_write_permission_and_changes_fail_closed() {
        use std::ffi::OsStr;
        use std::os::fd::{AsRawFd, RawFd};
        use xattr::FileExt;

        struct ReadOnlyAttrs<'a>(&'a fs::File);
        impl AsRawFd for ReadOnlyAttrs<'_> {
            fn as_raw_fd(&self) -> RawFd { self.0.as_raw_fd() }
        }
        impl FileExt for ReadOnlyAttrs<'_> {
            fn set_xattr<N: AsRef<OsStr>>(&self, _: N, _: &[u8]) -> io::Result<()> {
                Err(io::ErrorKind::PermissionDenied.into())
            }
            fn remove_xattr<N: AsRef<OsStr>>(&self, _: N) -> io::Result<()> {
                Err(io::ErrorKind::PermissionDenied.into())
            }
        }

        let f = Fixture::new();
        f.write(0, b"");
        let file = fs::File::open(&f.path).unwrap();
        file.set_xattr("user.fast-docker.test", b"unchanged").unwrap();
        let expected = log_xattrs(&file).unwrap();
        let target = ReadOnlyAttrs(&file);
        // A matching security label must work even if changing it is forbidden.
        restore_log_xattrs(&expected, &target).unwrap();
        let mut changed = expected.clone();
        changed.insert("user.fast-docker.test".into(), b"changed".to_vec());
        assert_eq!(restore_log_xattrs(&changed, &target).unwrap_err().kind(), io::ErrorKind::PermissionDenied);
        let mut removed = expected.clone();
        removed.remove(OsStr::new("user.fast-docker.test"));
        assert_eq!(restore_log_xattrs(&removed, &target).unwrap_err().kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(log_xattrs(&file).unwrap(), expected);
    }

    #[test]
    fn unsupported_xattrs_are_absent_but_other_errors_are_not_ignored() {
        use std::ffi::OsStr;
        use std::os::fd::{AsRawFd, RawFd};
        use xattr::FileExt;

        struct AttributeError<'a>(&'a fs::File, i32);
        impl AsRawFd for AttributeError<'_> {
            fn as_raw_fd(&self) -> RawFd { self.0.as_raw_fd() }
        }
        impl FileExt for AttributeError<'_> {
            fn list_xattr(&self) -> io::Result<xattr::XAttrs> {
                Err(io::Error::from_raw_os_error(self.1))
            }
            fn get_xattr<N: AsRef<OsStr>>(&self, _: N) -> io::Result<Option<Vec<u8>>> {
                Err(io::Error::from_raw_os_error(self.1))
            }
            fn set_xattr<N: AsRef<OsStr>>(&self, _: N, _: &[u8]) -> io::Result<()> {
                Err(io::Error::from_raw_os_error(self.1))
            }
        }

        let f = Fixture::new();
        f.write(0, b"");
        let file = fs::File::open(&f.path).unwrap();
        let unsupported = AttributeError(&file, libc::EOPNOTSUPP);
        let attributes = log_xattrs(&unsupported).unwrap();
        assert!(attributes.is_empty());
        assert!(log_access_acl(&unsupported).unwrap().is_none());
        restore_log_xattrs(&attributes, &unsupported).unwrap();
        let mut required = LogXattrs::new();
        required.insert("user.fast-docker.required".into(), b"value".to_vec());
        assert_eq!(restore_log_xattrs(&required, &unsupported).unwrap_err().raw_os_error(), Some(libc::EOPNOTSUPP));
        for errno in [libc::EACCES, libc::EPERM, libc::EIO] {
            let denied = AttributeError(&file, errno);
            assert_eq!(log_xattrs(&denied).unwrap_err().raw_os_error(), Some(errno));
            assert_eq!(log_access_acl(&denied).unwrap_err().raw_os_error(), Some(errno));
            assert_eq!(restore_log_xattrs(&LogXattrs::new(), &denied).unwrap_err().raw_os_error(), Some(errno));
        }
    }

    #[test]
    fn failed_replacement_keeps_the_old_writer_and_cleans_temporary_files() {
        use std::os::unix::fs::MetadataExt;

        let f = Fixture::new();
        f.write(0, record("before\n"));
        let mut writer = LogWriter::open_rotating(&f.path, true, 0, 1);
        let inode = writer.file.as_ref().unwrap().metadata().unwrap().ino();
        let written = writer.written;
        // Force a failure after the replacement's metadata has been prepared.
        let blocked = f.dir.join("blocked");
        fs::create_dir(&blocked).unwrap();
        writer.path = blocked;
        writer.rotate();
        assert_eq!(writer.file.as_ref().unwrap().metadata().unwrap().ino(), inode);
        assert_eq!(writer.written, written);
        writer.write(0, b"still-writable\n");
        assert_eq!(messages(&f, &read_opts(None)), vec!["before\n", "still-writable\n"]);
        for entry in fs::read_dir(&f.dir).unwrap() {
            assert!(!entry.unwrap().file_name().to_string_lossy().contains(".rotate-"));
        }
    }

    #[test]
    fn single_file_rotation_preserves_attributes_old_readers_and_follow() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};

        let f = Fixture::new();
        f.write(0, record("before\n"));
        fs::set_permissions(&f.path, fs::Permissions::from_mode(0o600)).unwrap();
        let mut old_reader = fs::File::open(&f.path).unwrap();
        let old_metadata = old_reader.metadata().unwrap();
        let mut writer = LogWriter::open_rotating(&f.path, true, 1, 1);
        writer.write(0, b"rotate\n");
        let metadata = fs::metadata(&f.path).unwrap();
        // In-place truncation breaks snapshot replay and the inode-based follow
        // protocol, so rotation must replace the inode.
        assert_ne!((metadata.dev(), metadata.ino()), (old_metadata.dev(), old_metadata.ino()));
        assert_eq!(metadata.mode() & 0o7777, 0o600);
        assert_eq!((metadata.uid(), metadata.gid()), (old_metadata.uid(), old_metadata.gid()));
        assert_eq!(metadata.len(), 0);
        assert!(!rotated(&f.path, 1).exists());
        let mut old_contents = String::new();
        std::io::Read::read_to_string(&mut old_reader, &mut old_contents).unwrap();
        let old_messages: Vec<String> = old_contents.lines().filter_map(parse_line).map(|entry| String::from_utf8(entry.log).unwrap()).collect();
        assert_eq!(old_messages, vec!["before\n", "rotate\n"]);

        let f = Fixture::new();
        f.write(0, record("before-follow\n"));
        let mut writer = LogWriter::open_rotating(&f.path, true, 256, 1);
        let mut opts = read_opts(Some(1));
        opts.follow = true;
        let mut got = Vec::new();
        read(&f.path, &opts, || false, |_, data| {
            got.push(String::from_utf8(data.to_vec()).unwrap());
            if got.len() == 1 {
                writer.rotate();
                writer.write(0, b"after-follow\n");
                true
            } else {
                false
            }
        })
        .unwrap();
        assert_eq!(got, vec!["before-follow\n", "after-follow\n"]);
    }

    #[test]
    #[ignore = "stdin-driven LogWriter benchmark; used by scripts/bench_log_writer.py"]
    fn writer_benchmark() {
        let Ok(path) = std::env::var("FAST_DOCKER_BENCH_WRITER_PATH") else {
            return;
        };
        let rows: u64 = std::env::var("FAST_DOCKER_BENCH_WRITER_ROWS").expect("writer rows").parse().expect("numeric writer rows");
        let max_size: u64 = std::env::var("FAST_DOCKER_BENCH_WRITER_MAX_SIZE").expect("writer max size").parse().expect("numeric writer max size");
        let max_file: u32 = std::env::var("FAST_DOCKER_BENCH_WRITER_MAX_FILE").expect("writer max files").parse().expect("numeric writer max files");
        assert!(max_file > 0, "at least one retained log file");
        let io_before = fs::read_to_string("/proc/self/io").ok();
        let started = std::time::Instant::now();
        let mut writer = LogWriter::open_rotating(Path::new(&path), true, max_size, max_file);
        let stdin = std::io::stdin();
        let mut input = stdin.lock();
        let mut buffer = [0u8; 64 * 1024];
        let mut input_bytes = 0u64;
        let mut input_rows = 0u64;
        loop {
            // Keep writer call boundaries identical even when pipe reads split
            // differently between runs. This is bounded to one 64 KiB buffer.
            let mut filled = 0;
            while filled < buffer.len() {
                let count = std::io::Read::read(&mut input, &mut buffer[filled..]).expect("benchmark stdin");
                if count == 0 {
                    break;
                }
                filled += count;
            }
            if filled == 0 {
                break;
            }
            input_bytes += filled as u64;
            input_rows += buffer[..filled].iter().filter(|&&byte| byte == b'\n').count() as u64;
            writer.write(0, &buffer[..filled]);
        }
        writer.flush();
        drop(writer);
        let elapsed_ns = started.elapsed().as_nanos();
        let io_after = fs::read_to_string("/proc/self/io").ok();
        let status_after = fs::read_to_string("/proc/self/status").ok();
        assert_eq!(input_rows, rows, "complete benchmark input");
        println!("FAST_DOCKER_WRITER_RESULT {}", serde_json::json!({
            "input_rows": input_rows, "input_bytes": input_bytes,
            "writer_elapsed_ns": elapsed_ns, "io_before": io_before, "io_after": io_after,
            "status_after": status_after,
        }));
    }
}

#[cfg(test)]
#[path = "bug_pbt/logs_g8.rs"]
mod bug_pbt_g8;
