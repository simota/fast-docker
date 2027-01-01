use crate::image::{self, ParGz};
use crate::util;
use anyhow::{anyhow, bail, Context, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::fs;
use std::io::{self, BufRead, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{sync_channel, Receiver, SyncSender};
use std::sync::{Arc, Mutex};

const CHUNK: usize = 128 << 10;
const QUEUE: usize = 8;
const WRITEBACK: u64 = 8 << 20;
const BEHIND_LARGEST: i32 = 5;

type Pool = Arc<Mutex<Vec<Vec<u8>>>>;

struct Chunk {
    data: Vec<u8>,
    pool: Pool,
}

impl Drop for Chunk {
    fn drop(&mut self) {
        let mut data = std::mem::take(&mut self.data);
        data.clear();
        if let Ok(mut pool) = self.pool.lock() {
            pool.push(data);
        }
    }
}

enum Message {
    Data(Arc<Chunk>),
    End,
    Failed(io::Error),
}
struct Fan {
    stages: Vec<SyncSender<Message>>,
    buf: Vec<u8>,
    pool: Pool,
    refused: bool,
}

impl Fan {
    fn new<const N: usize>() -> (Fan, [Chunks; N]) {
        let mut stages = Vec::with_capacity(N);
        let inputs = std::array::from_fn(|_| {
            let (tx, rx) = sync_channel(QUEUE);
            stages.push(tx);
            Chunks { rx, current: None, at: 0, ended: false }
        });
        (Fan { stages, buf: Vec::with_capacity(CHUNK), pool: Default::default(), refused: false }, inputs)
    }

    fn send(&mut self) -> io::Result<()> {
        if self.buf.is_empty() {
            return Ok(());
        }
        let next = self.pool.lock().ok().and_then(|mut pool| pool.pop()).unwrap_or_else(|| Vec::with_capacity(CHUNK));
        let chunk = Arc::new(Chunk { data: std::mem::replace(&mut self.buf, next), pool: self.pool.clone() });
        for stage in &self.stages {
            if stage.send(Message::Data(chunk.clone())).is_err() {
                self.refused = true;
                return Err(io::ErrorKind::BrokenPipe.into());
            }
        }
        Ok(())
    }

    fn copy_from(&mut self, input: &mut dyn Read) -> io::Result<()> {
        loop {
            let room = (CHUNK - self.buf.len()) as u64;
            let mut part = (&mut *input).take(room);
            let n = part.read_to_end(&mut self.buf)?;
            if self.buf.len() < CHUNK || n == 0 {
                return Ok(());
            }
            self.send()?;
        }
    }

    fn finish(mut self, result: io::Result<()>) {
        let result = result.and_then(|()| self.send());
        for stage in &self.stages {
            let _ = stage.send(match &result {
                Ok(()) => Message::End,
                Err(e) => Message::Failed(io::Error::new(e.kind(), e.to_string())),
            });
        }
    }
}

impl Write for Fan {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        let n = data.len().min(CHUNK - self.buf.len());
        self.buf.extend_from_slice(&data[..n]);
        if self.buf.len() == CHUNK {
            self.send()?;
        }
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
struct Chunks {
    rx: Receiver<Message>,
    current: Option<Arc<Chunk>>,
    at: usize,
    ended: bool,
}

impl Chunks {
    fn drain(&mut self) -> io::Result<()> {
        loop {
            let n = self.fill_buf()?.len();
            if n == 0 {
                return Ok(());
            }
            self.consume(n);
        }
    }
}

impl BufRead for Chunks {
    fn fill_buf(&mut self) -> io::Result<&[u8]> {
        while !self.ended && self.current.as_ref().is_none_or(|c| self.at == c.data.len()) {
            self.current = None;
            self.at = 0;
            match self.rx.recv() {
                Ok(Message::Data(chunk)) => self.current = Some(chunk),
                Ok(Message::End) => self.ended = true,
                Ok(Message::Failed(e)) => return Err(e),
                Err(_) => return Err(io::Error::other("the layer stream stopped before its end")),
            }
        }
        Ok(self.current.as_ref().map_or(&[], |c| &c.data[self.at..]))
    }

    fn consume(&mut self, n: usize) {
        self.at += n;
    }
}

impl Read for Chunks {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let data = self.fill_buf()?;
        let n = data.len().min(buf.len());
        buf[..n].copy_from_slice(&data[..n]);
        self.consume(n);
        Ok(n)
    }
}
struct BlobWriter {
    file: fs::File,
    hasher: Sha256,
    size: u64,
    started: u64,
}

impl BlobWriter {
    fn create(path: &Path) -> Result<BlobWriter> {
        let file = fs::File::create(path).with_context(|| format!("create {}", path.display()))?;
        Ok(BlobWriter { file, hasher: Sha256::new(), size: 0, started: 0 })
    }

    fn info(self, media_type: &str) -> BlobInfo {
        BlobInfo { media_type: media_type.into(), digest: digest_of(self.hasher), size: self.size }
    }
}

impl Write for BlobWriter {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        let n = self.file.write(data)?;
        self.hasher.update(&data[..n]);
        self.size += n as u64;
        if self.size - self.started >= WRITEBACK {
            util::start_writeback(&self.file)?;
            self.started = self.size;
        }
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn digest_of(hasher: Sha256) -> String {
    format!("sha256:{}", hex::encode(hasher.finalize()))
}

fn hash(mut input: Chunks) -> io::Result<String> {
    let mut hasher = Sha256::new();
    loop {
        let data = input.fill_buf()?;
        let n = data.len();
        if n == 0 {
            return Ok(digest_of(hasher));
        }
        hasher.update(data);
        input.consume(n);
    }
}

fn copy_chunks(mut input: Chunks, out: &mut dyn Write) -> io::Result<()> {
    loop {
        let data = input.fill_buf()?;
        let n = data.len();
        if n == 0 {
            return Ok(());
        }
        out.write_all(data)?;
        input.consume(n);
    }
}

fn decode(mut input: Chunks, zstd: bool, out: &mut Fan) -> io::Result<()> {
    if zstd {
        out.copy_from(&mut zstd::stream::read::Decoder::with_buffer(&mut input)?)?;
    } else {
        out.copy_from(&mut flate2::bufread::MultiGzDecoder::new(&mut input))?;
    }
    input.drain()
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct BlobInfo {
    pub media_type: String,
    pub digest: String,
    pub size: u64,
}

fn yield_to_largest() {
    unsafe {
        let nice = libc::getpriority(libc::PRIO_PROCESS, 0);
        libc::setpriority(libc::PRIO_PROCESS, 0, (nice + BEHIND_LARGEST).min(19));
    }
}

pub fn each<W: Send, J: Sync, R: Send>(workers: Vec<W>, jobs: &[J], size: impl Fn(&J) -> u64, run: impl Fn(&mut W, &J) -> R + Sync) -> Result<Vec<R>> {
    let mut order: Vec<usize> = (0..jobs.len()).collect();
    order.sort_by_key(|i| std::cmp::Reverse(size(&jobs[*i])));
    let next = AtomicUsize::new(0);
    let done: Mutex<Vec<(usize, R)>> = Mutex::new(Vec::with_capacity(jobs.len()));
    std::thread::scope(|s| {
        let handles: Vec<_> = workers
            .into_iter()
            .map(|mut worker| {
                let (next, done, run, order) = (&next, &done, &run, &order);
                s.spawn(move || {
                    let mut yielding = false;
                    loop {
                        let turn = next.fetch_add(1, Ordering::Relaxed);
                        let Some(&i) = order.get(turn) else { break };
                        if turn > 0 && !yielding {
                            yield_to_largest();
                            yielding = true;
                        }
                        let result = run(&mut worker, &jobs[i]);
                        done.lock().unwrap_or_else(|e| e.into_inner()).push((i, result));
                    }
                })
            })
            .collect();
        handles.into_iter().try_for_each(joined)
    })?;
    let mut done = done.into_inner().unwrap_or_else(|e| e.into_inner());
    done.sort_by_key(|(i, _)| *i);
    Ok(done.into_iter().map(|(_, result)| result).collect())
}

type TreeWriter<'a> = Box<dyn FnOnce(&mut dyn Write) -> Result<()> + Send + 'a>;

pub enum Source<'a> {
    Stream(Box<dyn Read + Send>),
    Tree(TreeWriter<'a>),
}

pub struct Unpacked {
    pub diff_id: String,
    pub blob: BlobInfo,
}

fn joined<T>(handle: std::thread::ScopedJoinHandle<'_, T>) -> Result<T> {
    handle.join().map_err(|_| anyhow!("a layer worker panicked"))
}

fn cut_short(e: &anyhow::Error) -> bool {
    e.chain().any(|c| c.downcast_ref::<io::Error>().is_some_and(|e| e.kind() == io::ErrorKind::BrokenPipe))
}

fn first_cause(results: Vec<Result<()>>) -> Result<()> {
    let mut errors: Vec<anyhow::Error> = results.into_iter().filter_map(Result::err).collect();
    if errors.is_empty() {
        return Ok(());
    }
    let cause = errors.iter().position(|e| !cut_short(e)).unwrap_or(0);
    Err(errors.swap_remove(cause))
}

pub fn unpack(source: Source, media_type: &str, digest: Option<&str>, expected: Option<&str>, dir: &Path, blob: &Path) -> Result<Unpacked> {
    let mut archive = BlobWriter::create(blob)?;
    let zstd = media_type.contains("zstd");
    let compressed = zstd || media_type.contains("gzip");
    std::thread::scope(|s| {
        let (input, stored, hashed, files) = if compressed {
            let (input, [raw, packed]) = Fan::new();
            let (mut plain, [hashed, files]) = Fan::new();
            let stored = s.spawn(move || -> io::Result<BlobInfo> {
                copy_chunks(raw, &mut archive)?;
                Ok(archive.info(media_type))
            });
            s.spawn(move || {
                let result = decode(packed, zstd, &mut plain);
                plain.finish(result);
            });
            (input, stored, hashed, files)
        } else {
            let (input, [raw, hashed, files]) = Fan::new();
            let stored = s.spawn(move || -> io::Result<BlobInfo> {
                let mut gz = ParGz::new(archive);
                copy_chunks(raw, &mut gz)?;
                Ok(gz.finish()?.info("application/vnd.oci.image.layer.v1.tar+gzip"))
            });
            (input, stored, hashed, files)
        };
        let hashed = s.spawn(move || hash(hashed));
        let producer = produce(s, source, input);
        let unpacked = unpack_private(files, dir);
        let produced = producer.map_or(Ok(Ok(())), joined)?;
        let (stored, hashed) = (joined(stored)?, joined(hashed)?);
        let (mut stored_info, mut plain_info) = (None, None);
        first_cause(vec![
            produced,
            unpacked,
            stored.map(|v| stored_info = Some(v)).map_err(|e| anyhow::Error::new(e).context(format!("write {}", blob.display()))),
            hashed.map(|v| plain_info = Some(v)).map_err(Into::into),
        ])?;
        let (Some(blob), Some(diff_id)) = (stored_info, plain_info) else { bail!("a layer worker stopped without a result") };
        if let Some(want) = expected.filter(|want| *want != diff_id) {
            bail!("layer diff_id mismatch: expected {} got {}", want, diff_id);
        }
        let got = if compressed { &blob.digest } else { &diff_id };
        if let Some(want) = digest.filter(|want| want != got) {
            bail!("layer digest mismatch: expected {} got {}", want, got);
        }
        Ok(Unpacked { diff_id, blob })
    })
}

fn produce<'s>(s: &'s std::thread::Scope<'s, '_>, source: Source<'s>, mut out: Fan) -> Option<std::thread::ScopedJoinHandle<'s, Result<()>>> {
    match source {
        Source::Stream(mut reader) => {
            std::thread::spawn(move || {
                let result = out.copy_from(&mut *reader);
                out.finish(result);
            });
            None
        }
        Source::Tree(write) => Some(s.spawn(move || {
            let result = write(&mut out);
            let refused = out.refused;
            out.finish(result.as_ref().map(|_| ()).map_err(|e| io::Error::other(format!("{:#}", e))));
            if refused { Ok(()) } else { result }
        })),
    }
}

pub struct Parents {
    root: PathBuf,
    real_root: PathBuf,
    inside: HashSet<PathBuf>,
}

impl Parents {
    pub fn new(root: &Path) -> Result<Parents> {
        let real_root = root.canonicalize().with_context(|| format!("canonicalize {}", root.display()))?;
        Ok(Parents { root: root.to_path_buf(), real_root, inside: HashSet::new() })
    }

    fn check(&self, dir: &Path) -> Result<()> {
        let real = dir.canonicalize().with_context(|| format!("canonicalize {}", dir.display()))?;
        if !real.starts_with(&self.real_root) {
            bail!("trying to unpack outside of destination path: {}", self.real_root.display());
        }
        Ok(())
    }

    pub fn ensure(&mut self, parent: &Path) -> Result<()> {
        if self.inside.contains(parent) {
            return Ok(());
        }
        let mut missing = Vec::new();
        let mut at = parent;
        while at != self.root && at.symlink_metadata().is_err() {
            missing.push(at);
            at = at.parent().ok_or_else(|| anyhow!("no parent directory for {}", parent.display()))?;
        }
        for dir in missing.into_iter().rev() {
            if let Some(above) = dir.parent() {
                self.check(above)?;
            }
            fs::create_dir_all(dir).with_context(|| format!("create {}", dir.display()))?;
        }
        self.check(parent)?;
        self.inside.insert(parent.to_path_buf());
        Ok(())
    }
}

fn write_file<R: Read>(entry: &mut tar::Entry<R>, path: &Path, parents: &mut Parents, buf: &mut [u8]) -> Result<()> {
    let open = || fs::OpenOptions::new().write(true).create_new(true).open(path);
    let mut file = match open() {
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
            parents.inside.clear();
            fs::remove_file(path)?;
            open()?
        }
        other => other?,
    };
    let (want, mut size) = (entry.size(), 0u64);
    loop {
        let n = match entry.read(buf) {
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e.into()),
        };
        if n == 0 {
            break;
        }
        file.write_all(&buf[..n])?;
        size += n as u64;
        if size % WRITEBACK < n as u64 {
            util::start_writeback(&file)?;
        }
    }
    if size != want {
        bail!("failed to write entire file");
    }
    let header = entry.header();
    if let Ok(mtime) = header.mtime() {
        let time = libc::timespec { tv_sec: mtime.max(1) as libc::time_t, tv_nsec: 0 };
        util::check(unsafe { libc::futimens(file.as_raw_fd(), [time, time].as_ptr()) }, "set mtime")?;
    }
    let (uid, gid) = (u32::try_from(header.uid()?)?, u32::try_from(header.gid()?)?);
    std::os::unix::fs::fchown(&file, Some(uid), Some(gid)).context("set ownership")?;
    if let Ok(mode) = header.mode() {
        file.set_permissions(fs::Permissions::from_mode(mode)).context("set permissions")?;
    }
    if let Some(extensions) = entry.pax_extensions()? {
        for extension in extensions.flatten() {
            if let Some(name) = extension.key_bytes().strip_prefix(b"SCHILY.xattr.") {
                let name = std::ffi::OsStr::from_bytes(name);
                xattr::set(path, name, extension.value_bytes()).with_context(|| format!("set extended attribute {}", name.to_string_lossy()))?;
            }
        }
    }
    Ok(())
}

fn unpack_private(input: Chunks, dest: &Path) -> Result<()> {
    let mut archive = image::layer_archive(input);
    let mut parents = Parents::new(dest)?;
    let mut buf = vec![0u8; CHUNK];
    for entry in archive.entries()? {
        let mut entry = entry?;
        let path = entry.path()?.into_owned();
        if image::unpack_whiteout(&path, dest, |dir| parents.ensure(dir))? {
            parents.inside.clear();
            continue;
        }
        let kind = entry.header().entry_type();
        if path.components().any(|c| c == Component::ParentDir) || kind.is_hard_link() {
            entry.unpack_in(dest).with_context(|| format!("unpack {}", path.display()))?;
            continue;
        }
        let mut target = dest.to_path_buf();
        target.extend(path.components().filter(|c| matches!(c, Component::Normal(_))));
        if target == dest {
            continue;
        }
        (|| -> Result<()> {
            parents.ensure(target.parent().unwrap_or(dest))?;
            if kind == tar::EntryType::Regular && !entry.path_bytes().ends_with(b"/") {
                return write_file(&mut entry, &target, &mut parents, &mut buf);
            }
            if !kind.is_dir() && target.symlink_metadata().is_ok() {
                parents.inside.clear();
            }
            entry.unpack(&target)?;
            Ok(())
        })()
        .with_context(|| format!("unpack {}", path.display()))?;
    }
    archive.into_inner().drain()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;
    use std::os::unix::fs::MetadataExt;

    struct Scratch(PathBuf);

    impl Scratch {
        fn new() -> Scratch {
            let dir = std::env::temp_dir().join(format!("fast-docker-layer-{}", util::random_id()));
            fs::create_dir_all(dir.join("outside")).unwrap();
            fs::write(dir.join("outside/kept"), b"kept").unwrap();
            Scratch(dir)
        }

        fn unpack(&self, source: Source, media_type: &str, digest: Option<&str>, expected: Option<&str>) -> Result<Unpacked> {
            let dir = self.0.join("new");
            fs::create_dir_all(&dir).unwrap();
            super::unpack(source, media_type, digest, expected, &dir, &self.0.join("blob"))
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = image::remove_tree(&self.0);
        }
    }

    #[derive(Debug, Clone)]
    enum Item {
        Dir(String, u32),
        File(String, u32, usize),
        OldStyleDir(String),
        Attr(String),
        Link(String, String),
        Hard(String, String),
        Fifo(String),
    }

    fn name() -> impl Strategy<Value = String> {
        let part = prop_oneof![8 => "[abc]", 1 => Just(".wh.a".to_string()), 1 => Just(".wh..wh..opq".to_string()), 1 => Just("..".to_string()), 1 => Just(".".to_string())];
        proptest::collection::vec(part, 1..4).prop_map(|parts| parts.join("/"))
    }

    fn item() -> impl Strategy<Value = Item> {
        let target = prop_oneof![name(), Just("OUTSIDE".to_string()), Just("../outside".to_string()), Just("/".to_string())];
        prop_oneof![
            4 => (name(), prop_oneof![Just(0o755u32), Just(0o1777), Just(0o2750)]).prop_map(|(n, m)| Item::Dir(n, m)),
            6 => (name(), prop_oneof![Just(0o644u32), Just(0o4755), Just(0o600)], 0usize..400_000).prop_map(|(n, m, s)| Item::File(n, m, s)),
            1 => name().prop_map(Item::OldStyleDir),
            1 => name().prop_map(Item::Attr),
            4 => (name(), target).prop_map(|(n, t)| Item::Link(n, t)),
            2 => (name(), name()).prop_map(|(n, t)| Item::Hard(n, t)),
            1 => name().prop_map(Item::Fifo),
        ]
    }

    fn raw_header(name: &str, kind: tar::EntryType, mode: u32, size: u64) -> tar::Header {
        let mut h = tar::Header::new_ustar();
        h.as_mut_bytes()[..name.len()].copy_from_slice(name.as_bytes());
        h.set_entry_type(kind);
        h.set_mode(mode);
        h.set_uid(1000);
        h.set_gid(1001);
        h.set_mtime(if mode == 0o600 { 0 } else { 1_600_000_000 });
        h.set_size(size);
        h
    }

    fn archive(items: &[Item], outside: &Path) -> Vec<u8> {
        let mut b = tar::Builder::new(Vec::new());
        let outside = outside.to_str().unwrap();
        for item in items {
            let (mut h, data) = match item {
                Item::Dir(n, mode) => (raw_header(n, tar::EntryType::Directory, *mode, 0), vec![]),
                Item::File(n, mode, size) => (raw_header(n, tar::EntryType::Regular, *mode, *size as u64), (0..*size).map(|i| (i / 7) as u8).collect()),
                Item::OldStyleDir(n) => {
                    let mut h = raw_header(&format!("{}/", n), tar::EntryType::Regular, 0o711, 0);
                    h.as_mut_bytes()[257..265].fill(0);
                    (h, vec![])
                }
                Item::Attr(n) => {
                    b.append_pax_extensions([("SCHILY.xattr.user.layer", b"value".as_slice())]).unwrap();
                    (raw_header(n, tar::EntryType::Regular, 0o640, 3), b"xyz".to_vec())
                }
                Item::Link(n, target) | Item::Hard(n, target) => {
                    let kind = if matches!(item, Item::Link(..)) { tar::EntryType::Symlink } else { tar::EntryType::Link };
                    let mut h = raw_header(n, kind, 0o777, 0);
                    let target = if target == "OUTSIDE" { outside } else { target };
                    h.as_mut_bytes()[157..157 + target.len()].copy_from_slice(target.as_bytes());
                    (h, vec![])
                }
                Item::Fifo(n) => (raw_header(n, tar::EntryType::Fifo, 0o600, 0), vec![]),
            };
            h.set_cksum();
            b.append(&h, &data[..]).unwrap();
        }
        b.into_inner().unwrap()
    }

    type Row = (PathBuf, u32, u32, u32, u64, Option<i64>, Vec<u8>, Vec<(std::ffi::OsString, Vec<u8>)>, PathBuf);

    fn listing(root: &Path) -> Vec<Row> {
        let (mut rows, mut stack, mut inodes) = (Vec::new(), vec![root.to_path_buf()], std::collections::BTreeMap::new());
        while let Some(dir) = stack.pop() {
            let mut entries: Vec<_> = fs::read_dir(&dir).unwrap().map(|e| e.unwrap().path()).collect();
            entries.sort();
            for path in entries {
                let md = fs::symlink_metadata(&path).unwrap();
                let rel = path.strip_prefix(root).unwrap().to_path_buf();
                let content = if md.is_symlink() {
                    fs::read_link(&path).unwrap().into_os_string().into_encoded_bytes()
                } else if md.is_file() {
                    fs::read(&path).unwrap()
                } else {
                    vec![]
                };
                let xattrs = xattr::list(&path).unwrap().map(|k| (k.clone(), xattr::get(&path, &k).unwrap().unwrap_or_default())).collect();
                let first = inodes.entry(md.ino()).or_insert_with(|| rel.clone()).clone();
                let time = (md.is_file() || md.is_symlink()).then(|| md.mtime());
                rows.push((rel, md.mode(), md.uid(), md.gid(), md.rdev(), time, content, xattrs, first));
                if md.is_dir() {
                    stack.push(path);
                }
            }
        }
        rows
    }

    fn digest(data: &[u8]) -> String {
        digest_of(Sha256::new_with_prefix(data))
    }

    fn stream(data: &[u8]) -> Source<'static> {
        Source::Stream(Box::new(io::Cursor::new(data.to_vec())))
    }

    fn gzip(data: &[u8]) -> Vec<u8> {
        let mut e = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        e.write_all(data).unwrap();
        e.finish().unwrap()
    }

    proptest! {
        #![proptest_config(ProptestConfig { cases: 512, ..ProptestConfig::default() })]

        #[test]
        fn layers_unpack_like_the_tar_crate(items in proptest::collection::vec(item(), 1..14)) {
            let s = Scratch::new();
            let data = archive(&items, &s.0.join("outside"));
            fs::create_dir_all(s.0.join("old")).unwrap();
            let old = image::unpack_tar(&data[..], &s.0.join("old"));
            let new = s.unpack(stream(&data), "application/vnd.oci.image.layer.v1.tar", None, None);
            prop_assert_eq!(old.is_ok(), new.is_ok(), "old {:?} new {:?}", old, new.err());
            prop_assert_eq!(listing(&s.0.join("old")), listing(&s.0.join("new")));
            prop_assert_eq!(fs::read_dir(s.0.join("outside")).unwrap().count(), 1);
            prop_assert_eq!(fs::read(s.0.join("outside/kept")).unwrap(), b"kept");
        }
    }

    #[test]
    fn a_replaced_directory_cannot_redirect_a_later_file() {
        let s = Scratch::new();
        let items = [
            Item::Dir("a".into(), 0o755),
            Item::File("a/one".into(), 0o644, 1),
            Item::Dir("b".into(), 0o755),
            Item::Link("b/link".into(), "../a".into()),
            Item::File("b/link/two".into(), 0o644, 1),
            Item::Link("b/link".into(), "OUTSIDE".into()),
            Item::File("b/link/three".into(), 0o644, 1),
        ];
        let data = archive(&items, &s.0.join("outside"));
        assert!(s.unpack(stream(&data), "tar", None, None).is_err());
        assert!(s.0.join("new/a/two").exists());
        assert!(!s.0.join("outside/three").exists());
    }

    #[test]
    fn a_whiteout_cannot_remove_files_outside_the_layer() {
        for name in ["a/.wh.kept", "a/.wh..wh..opq", "a/new/.wh.x"] {
            let s = Scratch::new();
            let data = archive(&[Item::Link("a".into(), "OUTSIDE".into()), Item::File(name.into(), 0o644, 0)], &s.0.join("outside"));
            assert!(s.unpack(stream(&data), "tar", None, None).is_err());
            fs::create_dir_all(s.0.join("copied")).unwrap();
            assert!(image::unpack_tar(&data[..], &s.0.join("copied")).is_err());
            assert_eq!(fs::read_dir(s.0.join("outside")).unwrap().count(), 1);
            assert_eq!(fs::read(s.0.join("outside/kept")).unwrap(), b"kept");
            assert_eq!(xattr::list(s.0.join("outside")).unwrap().count(), 0);
        }
    }

    #[test]
    fn every_encoding_gives_the_same_layer_and_keeps_the_received_blob() {
        let data = archive(&[Item::File("a/b".into(), 0o644, 3_000_000), Item::Link("l".into(), "a".into())], Path::new("/none"));
        let two_members = [gzip(&data[..1000]), gzip(&data[1000..])].concat();
        let zstd = zstd::encode_all(&data[..], 1).unwrap();
        for (media_type, body) in [("tar+gzip", &gzip(&data)), ("tar+gzip", &two_members), ("tar+zstd", &zstd)] {
            let s = Scratch::new();
            let got = s.unpack(stream(body), media_type, Some(&digest(body)), Some(&digest(&data))).unwrap();
            assert_eq!((got.diff_id, got.blob.digest, got.blob.size), (digest(&data), digest(body), body.len() as u64));
            assert_eq!(&fs::read(s.0.join("blob")).unwrap(), body);
            assert_eq!(fs::read(s.0.join("new/a/b")).unwrap().len(), 3_000_000);
        }
        let s = Scratch::new();
        let got = s.unpack(stream(&data), "tar", Some(&digest(&data)), None).unwrap();
        let blob = fs::read(s.0.join("blob")).unwrap();
        assert_eq!((got.diff_id, got.blob.digest), (digest(&data), digest(&blob)));
        let mut plain = Vec::new();
        flate2::read::MultiGzDecoder::new(&blob[..]).read_to_end(&mut plain).unwrap();
        assert_eq!(plain, data);
    }

    #[test]
    fn damaged_or_unexpected_layers_are_refused() {
        let data = archive(&[Item::File("a".into(), 0o644, 3_000_000)], Path::new("/none"));
        let (body, other) = (gzip(&data), digest(b"other"));
        let error = |body: &[u8], digest: Option<&str>, expected: Option<&str>| {
            format!("{:#}", Scratch::new().unpack(stream(body), "tar+gzip", digest, expected).err().unwrap())
        };
        assert!(error(&body, Some(&other), None).starts_with("layer digest mismatch: expected"));
        assert!(error(&body, None, Some(&other)).starts_with("layer diff_id mismatch: expected"));
        assert!(error(&body[..body.len() / 2], None, None).starts_with("unpack a: "));
        let mut flipped = body.clone();
        flipped[body.len() / 2] ^= 0x55;
        error(&flipped, Some(&digest(&body)), Some(&digest(&data)));
        assert!(error(&gzip(&data[..data.len() / 2]), None, None).starts_with("unpack a: "));
    }

    #[test]
    fn a_failed_read_or_write_reports_its_own_cause() {
        struct Broken(io::Cursor<Vec<u8>>);
        impl Read for Broken {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                match self.0.read(buf)? {
                    0 => Err(io::Error::new(io::ErrorKind::ConnectionReset, "connection lost")),
                    n => Ok(n),
                }
            }
        }
        let data = archive(&[Item::File("a".into(), 0o644, 3_000_000)], Path::new("/none"));
        let half = gzip(&data)[..5000].to_vec();
        let e = Scratch::new().unpack(Source::Stream(Box::new(Broken(io::Cursor::new(half)))), "tar+gzip", None, None).err().unwrap();
        assert!(format!("{:#}", e).contains("connection lost"), "{:#}", e);

        let tree = |out: &mut dyn Write| -> Result<()> {
            out.write_all(&data[..700_000])?;
            bail!("source vanished")
        };
        let e = Scratch::new().unpack(Source::Tree(Box::new(tree)), "tar", None, None).err().unwrap();
        assert_eq!(format!("{:#}", e), "source vanished");

        let escaping = archive(&[Item::File("../a".into(), 0o644, 1), Item::File("x/../a/b".into(), 0o644, 9_000_000)], Path::new("/none"));
        let e = Scratch::new().unpack(Source::Tree(Box::new(|out| Ok(out.write_all(&escaping)?))), "tar", None, None).err().unwrap();
        assert!(format!("{:#}", e).starts_with("invalid path in layer: "), "{:#}", e);
    }

    #[test]
    fn jobs_start_with_the_largest_and_report_in_order() {
        let started = Mutex::new(Vec::new());
        let jobs = [3u64, 9, 1, 7];
        let results = each(vec![()], &jobs, |j| *j, |_, j| {
            started.lock().unwrap().push(*j);
            j * 10
        });
        assert_eq!(results.unwrap(), [30, 90, 10, 70]);
        assert_eq!(*started.lock().unwrap(), [9, 7, 3, 1]);
        assert!(each(vec![(); 0], &[] as &[u64], |j| *j, |_, j| *j).unwrap().is_empty());
    }
}

#[cfg(test)]
#[path = "bug_pbt/layer_g9.rs"]
mod bug_pbt_g9;
