use crate::container::{self, Container};
use crate::format;
use crate::image::{self, History, ImageConfig};
use crate::layer::{self, Source};
use crate::mounts;
use crate::reference::Reference;
use crate::registry::{self, Registry};
use crate::util::{self, check, cpath, cstr};
use anyhow::{anyhow, bail, Context, Result};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::io::{self, Read, Write};
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::path::{Path, PathBuf};

struct HashWriter<W: Write> {
    inner: W,
    hasher: Sha256,
    size: u64,
}

impl<W: Write> Write for HashWriter<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let n = self.inner.write(buf)?;
        self.hasher.update(&buf[..n]);
        self.size += n as u64;
        Ok(n)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

fn get_xattr(p: &Path, name: &str) -> Option<Vec<u8>> {
    let c = cpath(p);
    let n = cstr(name);
    let mut buf = vec![0u8; 256];
    let r = unsafe { libc::lgetxattr(c.as_ptr(), n.as_ptr(), buf.as_mut_ptr() as *mut _, buf.len()) };
    if r < 0 {
        return None;
    }
    buf.truncate(r as usize);
    Some(buf)
}

fn header_for(md: &fs::Metadata, kind: tar::EntryType) -> tar::Header {
    let mut h = tar::Header::new_gnu();
    h.set_entry_type(kind);
    h.set_mode(md.mode() & 0o7777);
    h.set_uid(md.uid() as u64);
    h.set_gid(md.gid() as u64);
    h.set_mtime(md.mtime().max(0) as u64);
    h.set_size(0);
    h
}

const INIT_PATHS: [&str; 5] = ["etc/resolv.conf", "etc/hostname", "etc/hosts", "sbin/docker-init", ".dockerenv"];
const EXPORT_INIT_FILES: [&str; 4] = [".dockerenv", "etc/hostname", "etc/hosts", "etc/resolv.conf"];

pub fn rw_disk_usage(upper: &Path) -> u64 {
    use std::os::unix::fs::MetadataExt;
    let Ok(md) = fs::symlink_metadata(upper) else { return 0 };
    let mut seen = std::collections::HashSet::new();
    let mut total = md.blocks() * 512;
    let mut stack = vec![PathBuf::new()];
    while let Some(rel) = stack.pop() {
        let Ok(rd) = fs::read_dir(upper.join(&rel)) else { continue };
        for e in rd.flatten() {
            let r = rel.join(e.file_name());
            if init_only(upper, &r) {
                continue;
            }
            let Ok(md) = e.metadata() else { continue };
            if seen.insert((md.dev(), md.ino())) {
                total += md.blocks() * 512;
            }
            if md.is_dir() {
                stack.push(r);
            }
        }
    }
    total
}

pub fn init_only(root: &Path, rel: &Path) -> bool {
    let r = rel.to_string_lossy();
    if INIT_PATHS.contains(&r.as_ref()) {
        return true;
    }
    let prefix = format!("{}/", r);
    if r.is_empty() || !INIT_PATHS.iter().any(|p| p.starts_with(&prefix)) {
        return false;
    }
    match fs::read_dir(root.join(rel)) {
        Ok(rd) => rd.flatten().all(|e| init_only(root, &rel.join(e.file_name()))),
        Err(_) => false,
    }
}

pub fn write_upper_tar<W: Write>(root: &Path, out: W) -> Result<W> {
    write_tar(root, out, true, true, &[], false)
}

pub fn write_tree_tar<W: Write>(root: &Path, out: W, overlay_whiteouts: bool) -> Result<W> {
    write_tar(root, out, overlay_whiteouts, false, &[], false)
}

/// The mount points inside a running container whose root is
/// `/proc/PID/root`, relative to that root (from `/proc/PID/mountinfo`).
/// Empty for any other path: a stopped container's merged rootfs has none.
fn container_mount_points(root: &Path) -> std::collections::HashSet<PathBuf> {
    let mut out = std::collections::HashSet::new();
    let Ok(rest) = root.strip_prefix("/proc") else { return out };
    let mut parts = rest.components();
    let (Some(pid), Some(last), None) = (parts.next(), parts.next(), parts.next()) else { return out };
    if last.as_os_str() != "root" {
        return out;
    }
    let Ok(info) = fs::read_to_string(Path::new("/proc").join(pid.as_os_str()).join("mountinfo")) else { return out };
    for line in info.lines() {
        let Some(mp) = line.split(' ').nth(4) else { continue };
        let rel = unescape_mountinfo(mp.trim_start_matches('/'));
        if !rel.is_empty() {
            out.insert(PathBuf::from(rel));
        }
    }
    out
}

/// Undoes mountinfo's octal escapes (`\040` for space, ...).
fn unescape_mountinfo(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'\\' && i + 3 < b.len() && b[i + 1..i + 4].iter().all(|c| (b'0'..=b'7').contains(c)) {
            out.push((b[i + 1] - b'0') * 64 + (b[i + 2] - b'0') * 8 + (b[i + 3] - b'0'));
            i += 4;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Yields exactly the `len` bytes a tar header announced for a file. A file
/// that grows while it is archived is cut at `len`; one that shrinks is an
/// error. Either way the entry never disagrees with its header, which would
/// shift every later entry and corrupt the rest of the archive (the tar
/// builder copies whatever the reader returns).
pub struct SizedReader<R: Read> {
    inner: io::Take<R>,
    left: u64,
    path: PathBuf,
}

impl<R: Read> SizedReader<R> {
    pub fn new(inner: R, len: u64, path: &Path) -> Self {
        SizedReader { inner: inner.take(len), left: len, path: path.to_path_buf() }
    }
}

impl<R: Read> Read for SizedReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.left == 0 {
            return Ok(0);
        }
        let n = self.inner.read(buf)?;
        if n == 0 {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, format!("{}: file shrank while it was being archived ({} bytes missing)", self.path.display(), self.left)));
        }
        self.left -= n as u64;
        Ok(n)
    }
}

/// `one_fs`: leave out what is mounted into a running container (its root
/// being `/proc/PID/root`), as `export` must: mount points (`/proc`, `/sys`,
/// `/dev`, volumes) become empty directories and bind-mounted files
/// (`/etc/hosts`, ...) empty files, instead of being read through.
fn write_tar<W: Write>(root: &Path, out: W, overlay_whiteouts: bool, skip_init: bool, ensure_files: &[&str], one_fs: bool) -> Result<W> {
    let mounts = if one_fs { container_mount_points(root) } else { Default::default() };
    let mut b = tar::Builder::new(out);
    for p in ensure_files.iter().filter(|p| fs::symlink_metadata(root.join(p)).is_err()) {
        let mut h = tar::Header::new_gnu();
        h.set_entry_type(tar::EntryType::Regular);
        h.set_size(0);
        h.set_mode(if *p == ".dockerenv" { 0o755 } else { 0o644 });
        h.set_uid(0);
        h.set_gid(0);
        h.set_mtime(0);
        b.append_data(&mut h, p, io::empty())?;
    }
    b.mode(tar::HeaderMode::Complete);
    let mut links: HashMap<(u64, u64), PathBuf> = HashMap::new();
    let mut stack: Vec<PathBuf> = vec![PathBuf::new()];
    while let Some(rel) = stack.pop() {
        let dir = root.join(&rel);
        let mut entries: Vec<_> = fs::read_dir(&dir)?.flatten().collect();
        entries.sort_by_key(|e| e.file_name());
        if overlay_whiteouts && !rel.as_os_str().is_empty() && get_xattr(&dir, crate::rootless::opaque_xattr()).as_deref() == Some(b"y") {
            let md = fs::symlink_metadata(&dir)?;
            let mut h = header_for(&md, tar::EntryType::Regular);
            h.set_mode(0o644);
            b.append_data(&mut h, rel.join(".wh..wh..opq"), io::empty())?;
        }
        let mut subdirs = Vec::new();
        for e in entries {
            let name = e.file_name();
            let path = e.path();
            let relp = rel.join(&name);
            if skip_init && init_only(root, &relp) {
                continue;
            }
            let md = fs::symlink_metadata(&path)?;
            let ft = md.file_type();
            if mounts.contains(&relp) {
                if ft.is_dir() || ft.is_file() {
                    let mut h = header_for(&md, if ft.is_dir() { tar::EntryType::Directory } else { tar::EntryType::Regular });
                    b.append_data(&mut h, &relp, io::empty())?;
                }
                continue;
            }
            if ft.is_char_device() && overlay_whiteouts && md.rdev() == 0 {
                let mut h = header_for(&md, tar::EntryType::Regular);
                h.set_mode(0o644);
                let wh = rel.join(format!(".wh.{}", name.to_string_lossy()));
                b.append_data(&mut h, wh, io::empty())?;
                continue;
            }
            if ft.is_dir() {
                let mut h = header_for(&md, tar::EntryType::Directory);
                b.append_data(&mut h, &relp, io::empty())?;
                subdirs.push(relp);
            } else if ft.is_symlink() {
                let target = fs::read_link(&path)?;
                let mut h = header_for(&md, tar::EntryType::Symlink);
                b.append_link(&mut h, &relp, &target)?;
            } else if ft.is_file() {
                if md.nlink() > 1 {
                    let key = (md.dev(), md.ino());
                    if let Some(first) = links.get(&key) {
                        let mut h = header_for(&md, tar::EntryType::Link);
                        b.append_link(&mut h, &relp, first)?;
                        continue;
                    }
                    links.insert(key, relp.clone());
                }
                let mut h = header_for(&md, tar::EntryType::Regular);
                h.set_size(md.len());
                let f = fs::File::open(&path)?;
                b.append_data(&mut h, &relp, SizedReader::new(f, md.len(), &relp))?;
            } else if ft.is_char_device() || ft.is_block_device() || ft.is_fifo() {
                let kind = if ft.is_char_device() {
                    tar::EntryType::Char
                } else if ft.is_block_device() {
                    tar::EntryType::Block
                } else {
                    tar::EntryType::Fifo
                };
                let mut h = header_for(&md, kind);
                let rdev = md.rdev();
                h.set_device_major(libc::major(rdev))?;
                h.set_device_minor(libc::minor(rdev))?;
                b.append_data(&mut h, &relp, io::empty())?;
            }
        }
        subdirs.reverse();
        stack.extend(subdirs);
    }
    Ok(b.into_inner()?)
}

pub struct LayerFile {
    pub path: PathBuf,
    _tmp: Option<tempfile_path::TempPath>,
    pub digest: String,
    pub size: u64,
    pub media_type: String,
}

pub fn layer_to_file(diff_id: &str, compressed: bool) -> Result<LayerFile> {
    let tmp = tempfile_path::TempPath::new()?;
    let _ = image::recover_layer_blob(diff_id);
    if let Some(info) = image::layer_blob_info(diff_id) {
        let blob = image::layer_blob(diff_id);
        if compressed {
            return Ok(LayerFile { path: blob, _tmp: None, digest: info.digest, size: info.size, media_type: info.media_type });
        }
        let f = fs::File::open(&blob)?;
        let mut r: Box<dyn Read> = if info.media_type.contains("zstd") {
            Box::new(zstd::stream::read::Decoder::new(f)?)
        } else if info.media_type.contains("gzip") {
            Box::new(flate2::read::MultiGzDecoder::new(f))
        } else {
            Box::new(f)
        };
        let mut w = HashWriter { inner: fs::File::create(tmp.path())?, hasher: Sha256::new(), size: 0 };
        io::copy(&mut r, &mut w)?;
        let d = format!("sha256:{}", hex::encode(w.hasher.finalize()));
        if d == diff_id {
            return Ok(LayerFile { path: tmp.path().to_path_buf(), _tmp: Some(tmp), digest: d, size: w.size, media_type: "application/vnd.oci.image.layer.v1.tar".into() });
        }
    }
    let f = fs::File::create(tmp.path())?;
    let dir = image::layer_dir(diff_id);
    if compressed {
        let outer = HashWriter { inner: f, hasher: Sha256::new(), size: 0 };
        let enc = image::ParGz::new(outer);
        let inner = HashWriter { inner: enc, hasher: Sha256::new(), size: 0 };
        let inner = write_tree_tar(&dir, inner, true)?;
        let outer = inner.inner.finish()?;
        let digest = format!("sha256:{}", hex::encode(outer.hasher.finalize()));
        Ok(LayerFile { path: tmp.path().to_path_buf(), _tmp: Some(tmp), digest, size: outer.size, media_type: "application/vnd.docker.image.rootfs.diff.tar.gzip".into() })
    } else {
        let w = HashWriter { inner: f, hasher: Sha256::new(), size: 0 };
        let w = write_tree_tar(&dir, w, true)?;
        let d = format!("sha256:{}", hex::encode(w.hasher.finalize()));
        Ok(LayerFile { path: tmp.path().to_path_buf(), _tmp: Some(tmp), digest: d, size: w.size, media_type: "application/vnd.oci.image.layer.v1.tar".into() })
    }
}

pub mod tempfile_path {
    use std::path::{Path, PathBuf};

    pub struct TempPath(PathBuf);

    impl TempPath {
        pub fn new() -> std::io::Result<TempPath> {
            let dir = crate::util::root().join("tmp");
            std::fs::create_dir_all(&dir)?;
            Ok(TempPath(dir.join(crate::util::random_id())))
        }
        pub fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempPath {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
            let _ = crate::image::remove_tree(&self.0);
        }
    }
}

pub fn with_rootfs<F: FnOnce(&Path) -> Result<()>>(c: &Container, f: F) -> Result<()> {
    if c.running() {
        return f(Path::new(&format!("/proc/{}/root", c.state.pid)));
    }
    let img = image::load(&c.spec.image_id)?;
    let lower = img.overlay_lowers();
    let (r, w) = util::pipe_cloexec()?;
    let pid = unsafe { libc::fork() };
    if pid < 0 {
        bail!("fork: {}", util::errno());
    }
    if pid == 0 {
        util::close(r);
        let res = (|| -> Result<()> {
            check(unsafe { libc::unshare(libc::CLONE_NEWNS) }, "unshare mount namespace")?;
            mounts::mount(None, Path::new("/"), None, libc::MS_REC | libc::MS_PRIVATE, None)?;
            for d in [c.upper(), c.work(), c.merged()] {
                fs::create_dir_all(&d)?;
            }
            let lr = cpath(&image::layers_root());
            check(unsafe { libc::chdir(lr.as_ptr()) }, "chdir")?;
            let lowerdirs = if lower.is_empty() { "empty".to_string() } else { lower.join(":") };
            fs::create_dir_all(image::layers_root().join("empty"))?;
            let opts = format!("lowerdir={},upperdir={},workdir={}{}", lowerdirs, c.upper().display(), c.work().display(), crate::rootless::overlay_extra_opts());
            mounts::mount(Some("overlay"), &c.merged(), Some("overlay"), 0, Some(&opts))?;
            f(&c.merged())
        })();
        let code = match res {
            Ok(()) => 0,
            Err(e) => {
                let _ = util::write_all_fd(w, format!("{:#}", e).as_bytes());
                1
            }
        };
        unsafe { libc::_exit(code) };
    }
    util::close(w);
    let msg = util::read_to_end_fd(r);
    util::close(r);
    let mut st = 0;
    unsafe { libc::waitpid(pid, &mut st, 0) };
    if !msg.is_empty() {
        bail!("{}", String::from_utf8_lossy(&msg));
    }
    Ok(())
}

/// Unpacks `tar` into `dst`, below `root` (`/proc/PID/root` of a running
/// container), from a child process whose root directory is `root`, so that
/// paths and symlinks resolve inside the container.
pub fn unpack_in_root(root: &Path, dst: &Path, owner: Option<(u32, u32)>, tar: &mut dyn Read) -> Result<()> {
    let inside = Path::new("/").join(dst.strip_prefix(root)?);
    let croot = cpath(root);
    let (tar_r, tar_w) = util::pipe_cloexec()?;
    let (err_r, err_w) = util::pipe_cloexec()?;
    let pid = unsafe { libc::fork() };
    if pid < 0 {
        bail!("fork: {}", util::errno());
    }
    if pid == 0 {
        util::close(tar_w);
        util::close(err_r);
        let mut input = unsafe { <fs::File as std::os::fd::FromRawFd>::from_raw_fd(tar_r) };
        let res = (|| -> Result<()> {
            check(unsafe { libc::chroot(croot.as_ptr()) }, "chroot")?;
            std::env::set_current_dir("/")?;
            image::unpack_tar_as(&mut input, &inside, owner)
        })();
        if let Err(e) = &res {
            let _ = util::write_all_fd(err_w, format!("{:#}", e).as_bytes());
        }
        let _ = io::copy(&mut input, &mut io::sink());
        unsafe { libc::_exit(res.is_err() as i32) };
    }
    util::close(tar_r);
    util::close(err_w);
    let mut output = unsafe { <fs::File as std::os::fd::FromRawFd>::from_raw_fd(tar_w) };
    let fed = io::copy(tar, &mut output);
    drop(output);
    let msg = util::read_to_end_fd(err_r);
    util::close(err_r);
    let mut st = 0;
    unsafe { libc::waitpid(pid, &mut st, 0) };
    if !msg.is_empty() {
        bail!("{}", String::from_utf8_lossy(&msg));
    }
    fed?;
    if st != 0 {
        bail!("unpacking into {} failed (wait status {})", inside.display(), st);
    }
    Ok(())
}

fn split_container_path(s: &str) -> Option<(&str, &str)> {
    if s.starts_with('/') || s.starts_with('.') {
        return None;
    }
    let (c, p) = s.split_once(':')?;
    Some((c, p))
}

/// Copies `src` into `dst` (into it when it is a directory, as `name`;
/// otherwise onto it). A symlink `src` is copied as a link.
fn copy_into(src: &Path, name: &std::ffi::OsStr, dst: &Path) -> Result<()> {
    let md = fs::symlink_metadata(src).with_context(|| format!("Could not find the file {}", src.display()))?;
    let target = if dst.is_dir() {
        dst.join(name)
    } else {
        if md.is_dir() && dst.exists() {
            bail!("cannot copy a directory to a file");
        }
        dst.to_path_buf()
    };
    mounts::copy_tree(src, &target)
}

/// The final component of a `cp` path argument: what the copy is named. `None`
/// for paths that name a directory's contents (`/`, `dir/.`, `..`).
fn last_component(p: &str) -> Option<&str> {
    let base = p.trim_end_matches('/').rsplit('/').next().unwrap_or_default();
    (!base.is_empty() && base != "." && base != "..").then_some(base)
}

fn names_root(p: &str) -> bool {
    !p.is_empty() && p.trim_start_matches('/').is_empty()
}

fn names_contents(p: &str) -> bool {
    p == "." || p.ends_with("/.") || names_root(p)
}

fn archive_name(p: &str, name: &std::ffi::OsStr) -> String {
    if names_root(p) {
        "/".into()
    } else if names_contents(p) {
        ".".into()
    } else {
        name.to_string_lossy().into_owned()
    }
}

pub fn names_directory(p: &str) -> bool {
    p.ends_with('/') || names_contents(p)
}

pub fn resolve_archive_source(root: &Path, p: &str) -> (PathBuf, String) {
    let (full, name) = resolve_in_root(root, p, names_directory(p));
    (full, archive_name(p, &name))
}

fn append_raw<W: Write>(b: &mut tar::Builder<W>, h: &mut tar::Header, name: &[u8], link: Option<&[u8]>, data: impl Read) -> Result<()> {
    let mut extend = |kind: tar::EntryType, value: &[u8]| -> Result<()> {
        let mut long = tar::Header::new_gnu();
        long.as_gnu_mut().expect("new_gnu makes a GNU header").name[..13].copy_from_slice(b"././@LongLink");
        long.set_entry_type(kind);
        long.set_mode(0o644);
        long.set_uid(0);
        long.set_gid(0);
        long.set_mtime(0);
        long.set_size(value.len() as u64 + 1);
        long.set_cksum();
        Ok(b.append(&long, value.chain(&[0u8][..]))?)
    };
    let fields = h.as_gnu_mut().expect("header_for makes a GNU header");
    for (value, field, kind) in [(Some(name), &mut fields.name, tar::EntryType::GNULongName), (link, &mut fields.linkname, tar::EntryType::GNULongLink)] {
        let Some(value) = value else { continue };
        if value.len() > field.len() {
            extend(kind, value)?;
        }
        let shown = value.len().min(field.len());
        field[..shown].copy_from_slice(&value[..shown]);
    }
    h.set_cksum();
    Ok(b.append(h, data)?)
}

pub fn write_copy_archive(from: &Path, name: &str, out: impl Write) -> Result<()> {
    use std::os::unix::ffi::OsStrExt;
    let mut b = tar::Builder::new(out);
    let mut links: HashMap<(u64, u64), Vec<u8>> = HashMap::new();
    let mut stack: Vec<(PathBuf, Vec<u8>)> = vec![(from.to_path_buf(), name.as_bytes().to_vec())];
    while let Some((path, mut stored)) = stack.pop() {
        let md = fs::symlink_metadata(&path).with_context(|| format!("read {}", path.display()))?;
        let ft = md.file_type();
        if ft.is_dir() {
            if !stored.ends_with(b"/") {
                stored.push(b'/');
            }
            append_raw(&mut b, &mut header_for(&md, tar::EntryType::Directory), &stored, None, io::empty())?;
            let mut names: Vec<_> = fs::read_dir(&path)?.map(|e| e.map(|e| e.file_name())).collect::<io::Result<_>>()?;
            names.sort();
            stack.extend(names.into_iter().rev().map(|n| (path.join(&n), [&stored[..], n.as_bytes()].concat())));
        } else if ft.is_symlink() {
            let target = fs::read_link(&path)?;
            append_raw(&mut b, &mut header_for(&md, tar::EntryType::Symlink), &stored, Some(target.as_os_str().as_bytes()), io::empty())?;
        } else if ft.is_file() {
            if md.nlink() > 1 {
                if let Some(first) = links.get(&(md.dev(), md.ino())) {
                    append_raw(&mut b, &mut header_for(&md, tar::EntryType::Link), &stored, Some(first), io::empty())?;
                    continue;
                }
                links.insert((md.dev(), md.ino()), stored.clone());
            }
            let mut h = header_for(&md, tar::EntryType::Regular);
            h.set_size(md.len());
            let file = fs::File::open(&path).with_context(|| format!("open {}", path.display()))?;
            append_raw(&mut b, &mut h, &stored, None, SizedReader::new(file, md.len(), &path))?;
        } else if ft.is_char_device() || ft.is_block_device() || ft.is_fifo() {
            let kind = if ft.is_char_device() {
                tar::EntryType::Char
            } else if ft.is_block_device() {
                tar::EntryType::Block
            } else {
                tar::EntryType::Fifo
            };
            let mut h = header_for(&md, kind);
            h.set_device_major(libc::major(md.rdev()))?;
            h.set_device_minor(libc::minor(md.rdev()))?;
            append_raw(&mut b, &mut h, &stored, None, io::empty())?;
        }
    }
    Ok(b.finish()?)
}

/// Resolves a path inside a container root the way `docker cp` does: every
/// symlink on the way is followed within `root`, and so is the final
/// component when `follow` (`-L`) is set; otherwise a final symlink is the
/// object copied. Returns the path to read and the name the copy gets.
fn resolve_in_root(root: &Path, p: &str, follow: bool) -> (PathBuf, std::ffi::OsString) {
    match last_component(p) {
        Some(base) if !follow => {
            let parent = &p[..p.trim_end_matches('/').len() - base.len()];
            (mounts::secure_join(root, parent).join(base), base.into())
        }
        Some(base) => (mounts::secure_join(root, p), base.into()),
        None => {
            let full = mounts::secure_join(root, p);
            let name = full.file_name().map(|n| n.to_os_string()).unwrap_or_else(|| "/".into());
            (full, name)
        }
    }
}

/// `docker cp`: between a container (`NAME:PATH`) and the host, or a tar
/// stream (`-`). `follow` is `-L`: copy what a symlink source points to.
pub fn cp_with(src: &str, dst: &str, follow: bool) -> Result<()> {
    cp_with_input(src, dst, follow, None)
}

/// [`cp_with`] where a `-` source reads the tar stream from `input` (a file)
/// instead of stdin, so one archive can be copied into several containers.
pub fn cp_with_input(src: &str, dst: &str, follow: bool, input: Option<&Path>) -> Result<()> {
    if crate::engine::remote().is_some() {
        return cp_remote(src, dst, follow, false, input);
    }
    match (split_container_path(src), split_container_path(dst)) {
        (Some((cname, cpath_s)), None) => {
            let c = container::find(cname)?;
            // Absolute before `with_rootfs`, which may change directory.
            let dst = if dst == "-" { PathBuf::from("-") } else { std::path::absolute(dst)? };
            let cpath_s = cpath_s.to_string();
            with_rootfs(&c, move |root| {
                let (p, name) = resolve_in_root(root, &cpath_s, follow || names_directory(&cpath_s));
                if fs::symlink_metadata(&p).is_err() {
                    bail!("Could not find the file {} in container {}", cpath_s, cname);
                }
                if dst == Path::new("-") {
                    return write_copy_archive(&p, &archive_name(&cpath_s, &name), io::stdout());
                }
                if names_contents(&cpath_s) && dst.is_dir() {
                    return mounts::copy_tree(&p, &dst);
                }
                copy_into(&p, &name, &dst)
            })
        }
        (None, Some((cname, cpath_s))) => {
            let c = container::find(cname)?;
            // Resolve the host side before `with_rootfs`, which may change directory.
            let input = input.map(Path::to_path_buf);
            let source = if src == "-" {
                None
            } else {
                let given = std::path::absolute(src)?;
                let name = last_component(src).map(std::ffi::OsString::from).or_else(|| fs::canonicalize(&given).ok().and_then(|c| c.file_name().map(|n| n.to_os_string()))).ok_or_else(|| anyhow!("invalid source path {:?}", src))?;
                let from = if follow { fs::canonicalize(&given).with_context(|| format!("Could not find the file {}", src))? } else { given };
                Some((from, name))
            };
            let cpath_s = cpath_s.to_string();
            let contents = names_contents(src);
            let running = c.running();
            with_rootfs(&c, move |root| {
                let p = mounts::secure_join(root, &cpath_s);
                match &source {
                    None => {
                        let mut tar: Box<dyn Read> = match &input {
                            Some(f) => Box::new(fs::File::open(f)?),
                            None => Box::new(io::stdin()),
                        };
                        if running {
                            unpack_in_root(root, &p, None, &mut tar)
                        } else {
                            image::unpack_tar(tar, &p)
                        }
                    }
                    Some((from, _)) if contents && p.is_dir() => mounts::copy_tree(from, &p),
                    Some((from, name)) => copy_into(from, name, &p),
                }
            })
        }
        _ => bail!("copying between containers is not supported"),
    }
}

pub fn cp_remote(src: &str, dst: &str, follow: bool, archive: bool, input: Option<&Path>) -> Result<()> {
    match (split_container_path(src), split_container_path(dst)) {
        (Some((name, path)), None) => crate::remote::copy_from(name, path, dst, follow),
        (None, Some((name, path))) => crate::remote::copy_to(src, name, path, follow, archive, input),
        _ => bail!("copying between containers is not supported"),
    }
}

pub fn diff(name: &str) -> Result<()> {
    let c = container::find(name)?;
    let img = image::load(&c.spec.image_id)?;
    let layers = img.layer_dirs();
    let upper = c.upper();
    let mut out: Vec<(String, char)> = Vec::new();
    let mut stack = vec![PathBuf::new()];
    while let Some(rel) = stack.pop() {
        let dir = upper.join(&rel);
        let rd = match fs::read_dir(&dir) {
            Ok(r) => r,
            Err(_) => continue,
        };
        for e in rd.flatten() {
            let relp = rel.join(e.file_name());
            if init_only(&upper, &relp) {
                continue;
            }
            let md = match fs::symlink_metadata(e.path()) {
                Ok(m) => m,
                Err(_) => continue,
            };
            let disp = format!("/{}", relp.display());
            if md.file_type().is_char_device() && md.rdev() == 0 {
                out.push((disp, 'D'));
                continue;
            }
            let in_lower = layers.iter().any(|l| fs::symlink_metadata(l.join(&relp)).is_ok());
            out.push((disp, if in_lower { 'C' } else { 'A' }));
            if md.is_dir() {
                stack.push(relp);
            }
        }
    }
    out.sort();
    for (p, k) in out {
        println!("{} {}", k, p);
    }
    Ok(())
}

pub fn store_tree(root: &Path) -> Result<String> {
    image::new_layer(Source::Tree(Box::new(|out| write_tree_tar(root, out, false).map(|_| ()))))
}

pub fn store_upper(root: &Path) -> Result<String> {
    image::new_layer(Source::Tree(Box::new(|out| write_upper_tar(root, out).map(|_| ()))))
}

/// Dockerfile instructions `commit` and `import` accept as `--change`
/// (moby's `validCommitCommands`).
const CHANGE_COMMANDS: [&str; 11] = ["cmd", "entrypoint", "healthcheck", "env", "expose", "label", "onbuild", "stopsignal", "user", "volume", "workdir"];

pub fn apply_changes(cfg: &mut ImageConfig, changes: &[String]) -> Result<()> {
    for ch in changes {
        let (instr, rest) = ch.trim().split_once(char::is_whitespace).unwrap_or((ch.trim(), ""));
        let lower = instr.to_ascii_lowercase();
        if !CHANGE_COMMANDS.contains(&lower.as_str()) {
            return Err(crate::errdefs::invalid_parameter(format!("{} is not a valid change command", lower)));
        }
        crate::build::apply_config_instruction(cfg, &instr.to_ascii_uppercase(), rest.trim(), &HashMap::new())?;
    }
    Ok(())
}

/// `docker commit`: a new image from the container's writable layer.
///
/// With `pause` (docker's default) a running container is frozen while its
/// layer is copied, so files it is writing cannot change under the archive,
/// and thawed afterwards whether or not the commit succeeded. A container the
/// user paused stays paused. The reference and `changes` are checked before
/// the container is touched, so invalid input has no side effects.
pub fn commit(name: &str, repo: Option<&str>, author: Option<String>, message: Option<String>, changes: &[String], pause: bool) -> Result<String> {
    let tag = match repo {
        Some(r) => {
            let parsed = Reference::parse(r)?;
            if parsed.digest.is_some() {
                return Err(crate::errdefs::invalid_parameter("refusing to create a tag with a digest reference"));
            }
            parsed.tagged_key()
        }
        None => None,
    };
    let c = container::find(name)?;
    let base = image::load(&c.spec.image_id)?;
    let mut cfg = base.config.clone();
    cfg.config.cmd = if c.spec.cmd.is_empty() { None } else { Some(c.spec.cmd.clone()) };
    cfg.config.entrypoint = if c.spec.entrypoint.is_empty() { None } else { Some(c.spec.entrypoint.clone()) };
    cfg.config.env = Some(c.spec.env.clone());
    cfg.config.working_dir = c.spec.working_dir.clone();
    cfg.config.user = c.spec.user.clone();
    if !c.spec.labels.is_empty() {
        cfg.config.labels = Some(c.spec.labels.clone());
    }
    apply_changes(&mut cfg, changes)?;
    // Best effort, as in moby: a container that cannot be frozen (rootless
    // mode without a delegated cgroup subtree, or one whose tasks do not stop
    // in time) is copied while it runs, with a warning; the size-checked
    // archive still keeps the layer well-formed.
    let mut paused_here = false;
    if pause && c.running() && !c.state.paused {
        match crate::ops::pause(&c, true) {
            Ok(()) => paused_here = true,
            Err(e) => {
                // A freeze that took effect before a later step failed must
                // not outlive the commit.
                let _ = crate::cgroup::freeze(&c.id, false);
                eprintln!("WARNING: commit: could not pause container {} ({:#}); copying its layer while it runs", c.name, e);
            }
        }
    }
    let layer = fs::create_dir_all(c.upper()).map_err(Into::into).and_then(|()| store_upper(&c.upper()));
    if paused_here {
        let thawed = c.current().and_then(|cur| if cur.state.paused && cur.running() { crate::ops::pause(&cur, false) } else { Ok(()) });
        if let Err(e) = thawed {
            let outcome = match &layer {
                Ok(_) => "the layer was copied".to_string(),
                Err(le) => format!("the commit failed: {:#}", le),
            };
            bail!("container {} could not be unpaused after commit ({}); run `unpause {}`: {:#}", c.name, outcome, c.name, e);
        }
    }
    let diff_id = layer?;
    let now = util::rfc3339(util::now_nanos());
    cfg.created = Some(now.clone());
    if author.is_some() {
        cfg.author = author;
    }
    cfg.rootfs.diff_ids.push(diff_id);
    cfg.history.push(History { created: Some(now), created_by: Some(c.command_line()), comment: message.clone(), empty_layer: false });
    let bytes = serde_json::to_vec(&cfg)?;
    let id = image::register(&bytes, None, tag.as_deref())?;
    image::set_parent(&id, &base.id)?;
    let image_ref = tag.as_deref().and_then(|t| Reference::parse(t).ok()).map(|r| r.familiar_string()).unwrap_or_default();
    crate::events::container("commit", &c, &[("comment", message.as_deref().unwrap_or("")), ("imageID", &id), ("imageRef", &image_ref)]);
    Ok(id)
}

pub fn export(name: &str, output: Option<&str>) -> Result<()> {
    if crate::engine::remote().is_some() {
        return crate::remote::export(name, output);
    }
    let c = container::find(name)?;
    if output.is_none() && crate::tty::is_tty(1) {
        bail!("cowardly refusing to save to a terminal. Use the -o flag or redirect");
    }
    // Absolute before `with_rootfs`, which may change directory.
    let out = output.map(std::path::absolute).transpose()?;
    with_rootfs(&c, move |root| {
        let w: Box<dyn Write> = match &out {
            Some(p) => Box::new(fs::File::create(p)?),
            None => Box::new(io::stdout()),
        };
        let mut w = write_tar(root, w, false, false, &EXPORT_INIT_FILES, true)?;
        w.flush()?;
        Ok(())
    })
}

fn open_maybe_compressed(path: &str) -> Result<Box<dyn Read + Send>> {
    let raw: Box<dyn Read + Send> = if path == "-" { Box::new(io::stdin()) } else { Box::new(fs::File::open(path).with_context(|| format!("open {}", path))?) };
    let mut br = io::BufReader::new(raw);
    let head = {
        use std::io::BufRead;
        br.fill_buf()?.to_vec()
    };
    if head.starts_with(&[0x1f, 0x8b]) {
        Ok(Box::new(flate2::read::MultiGzDecoder::new(br)))
    } else if head.starts_with(&[0x28, 0xb5, 0x2f, 0xfd]) {
        Ok(Box::new(zstd::stream::read::Decoder::new(br)?))
    } else {
        Ok(Box::new(br))
    }
}

pub fn import(file: &str, repo: Option<&str>, changes: &[String], message: Option<String>) -> Result<String> {
    let diff_id = image::new_layer(Source::Stream(open_maybe_compressed(file)?))?;
    let (arch, variant) = image::host_platform();
    let now = util::rfc3339(util::now_nanos());
    let mut cfg = ImageConfig { created: Some(now.clone()), architecture: arch, os: "linux".into(), variant, ..Default::default() };
    cfg.rootfs.kind = "layers".into();
    cfg.rootfs.diff_ids.push(diff_id);
    cfg.history.push(History { created: Some(now), created_by: None, comment: Some(message.unwrap_or_else(|| "Imported from tarball".into())), empty_layer: false });
    apply_changes(&mut cfg, changes)?;
    let tag = match repo {
        Some(r) => Reference::parse(r)?.tagged_key(),
        None => None,
    };
    image::register(&serde_json::to_vec(&cfg)?, None, tag.as_deref())
}

pub fn history(name: &str, no_trunc: bool, quiet: bool, fmt: Option<String>) -> Result<()> {
    let id = image::resolve(name)?.ok_or_else(|| anyhow!("No such image: {}", name))?;
    let img = image::load(&id)?;
    let mut layer_iter = img.config.rootfs.diff_ids.iter();
    let mut rows = Vec::new();
    let hist = img.config.history.clone();
    let mut sizes = Vec::new();
    for h in &hist {
        if h.empty_layer {
            sizes.push(0);
        } else {
            sizes.push(layer_iter.next().map(|d| image::layer_size(d)).unwrap_or(0));
        }
    }
    let n = hist.len();
    for (i, h) in hist.iter().enumerate().rev() {
        let created_by = h.created_by.clone().unwrap_or_default();
        let shown = if !no_trunc && created_by.chars().count() > 45 {
            format!("{}…", created_by.chars().take(44).collect::<String>())
        } else {
            created_by.clone()
        };
        let created = h.created.as_deref().and_then(util::parse_rfc3339).unwrap_or(0);
        rows.push(json!({
            "ID": if i == n - 1 { if no_trunc { img.id.clone() } else { img.short_id().to_string() } } else { "<missing>".to_string() },
            "CreatedSince": util::ago(created),
            "CreatedAt": util::rfc3339(created),
            "CreatedBy": shown,
            "Size": util::human_size(sizes[i]),
            "Comment": h.comment.clone().unwrap_or_default(),
        }));
    }
    show_history(rows, quiet, fmt)
}

pub fn show_history(rows: Vec<Value>, quiet: bool, fmt: Option<String>) -> Result<()> {
    if quiet {
        for r in &rows {
            println!("{}", r["ID"].as_str().unwrap_or_default());
        }
        return Ok(());
    }
    let f = fmt.as_deref().unwrap_or("table {{.ID}}\t{{.CreatedSince}}\t{{.CreatedBy}}\t{{.Size}}\t{{.Comment}}");
    print!(
        "{}",
        format::list_output(f, &rows, &[("ID", "IMAGE"), ("CreatedSince", "CREATED"), ("CreatedAt", "CREATED AT"), ("CreatedBy", "CREATED BY"), ("Size", "SIZE"), ("Comment", "COMMENT")], fmt.is_none().then_some("No image history."))?
    );
    Ok(())
}

fn append_file<W: Write>(b: &mut tar::Builder<W>, name: &str, data: &[u8]) -> Result<()> {
    let mut h = tar::Header::new_gnu();
    h.set_size(data.len() as u64);
    h.set_mode(0o644);
    h.set_mtime(0);
    h.set_entry_type(tar::EntryType::Regular);
    b.append_data(&mut h, name, data)?;
    Ok(())
}

pub fn save(names: &[String], output: Option<&str>) -> Result<()> {
    let w: Box<dyn Write> = match output {
        Some(p) => Box::new(fs::File::create(p)?),
        None => {
            if crate::tty::is_tty(1) {
                bail!("cowardly refusing to save to a terminal. Use the -o flag or redirect");
            }
            Box::new(io::stdout())
        }
    };
    save_to(io::BufWriter::with_capacity(1 << 20, w), &save_items(names)?, true)?.flush()?;
    Ok(())
}

pub fn save_items(names: &[String]) -> Result<Vec<SaveItem>> {
    let mut items = Vec::new();
    for n in names {
        let id = image::resolve(n)?.ok_or_else(|| anyhow!("No such image: {}", n))?;
        let img = image::load(&id)?;
        let tags: Vec<String> = match Reference::parse(n).ok().and_then(|r| r.tagged_key()) {
            Some(t) if img.tags.contains(&t) => vec![t],
            _ => img.tags.clone(),
        };
        let variants: Vec<String> = image::variants(n).into_values().collect();
        items.push(SaveItem { id, tags, variants });
    }
    Ok(items)
}

struct ImageBlobs {
    manifest: Vec<u8>,
    media_type: &'static str,
    cfg_hex: String,
    layer_paths: Vec<String>,
}

pub struct SaveItem {
    pub id: String,
    pub tags: Vec<String>,
    pub variants: Vec<String>,
}

fn append_image_blobs<W: Write>(b: &mut tar::Builder<W>, written: &mut Vec<String>, id: &str, compressed: bool) -> Result<ImageBlobs> {
    let img = image::load(id)?;
    let cfg_bytes = image::read_blob(id)?;
    let cfg_hex = id.trim_start_matches("sha256:").to_string();
    if !written.contains(&cfg_hex) {
        append_file(b, &format!("blobs/sha256/{}", cfg_hex), &cfg_bytes)?;
        written.push(cfg_hex.clone());
    }
    let mut layer_paths = Vec::new();
    let mut layer_descs = Vec::new();
    for d in &img.config.rootfs.diff_ids {
        let lf = layer_to_file(d, compressed)?;
        if !compressed && lf.digest != *d {
            bail!("layer {} cannot be reproduced byte-for-byte (got {})", d, lf.digest);
        }
        let hexd = lf.digest.trim_start_matches("sha256:").to_string();
        let size = lf.size;
        let mt = if lf.media_type.contains("zstd") {
            "application/vnd.oci.image.layer.v1.tar+zstd"
        } else if lf.media_type.contains("gzip") {
            "application/vnd.oci.image.layer.v1.tar+gzip"
        } else {
            "application/vnd.oci.image.layer.v1.tar"
        };
        if !written.contains(&hexd) {
            let mut h = tar::Header::new_gnu();
            h.set_size(size);
            h.set_mode(0o644);
            h.set_entry_type(tar::EntryType::Regular);
            b.append_data(&mut h, format!("blobs/sha256/{}", hexd), fs::File::open(&lf.path)?)?;
            written.push(hexd.clone());
        }
        layer_paths.push(format!("blobs/sha256/{}", hexd));
        layer_descs.push(json!({"mediaType": mt, "digest": lf.digest, "size": size}));
    }
    let (media_type, manifest) = match img.original_manifest().filter(|_| compressed).and_then(|(mt, m)| Some((manifest_media_type(&mt)?, m))) {
        Some(original) => original,
        None => (
            registry::MT_OCI_MANIFEST,
            serde_json::to_vec(&json!({
                "schemaVersion": 2,
                "mediaType": registry::MT_OCI_MANIFEST,
                "config": {"mediaType": "application/vnd.oci.image.config.v1+json", "digest": id, "size": cfg_bytes.len()},
                "layers": layer_descs,
            }))?,
        ),
    };
    let mdigest = hex::encode(Sha256::digest(&manifest));
    if !written.contains(&mdigest) {
        append_file(b, &format!("blobs/sha256/{}", mdigest), &manifest)?;
        written.push(mdigest);
    }
    Ok(ImageBlobs { manifest, media_type, cfg_hex, layer_paths })
}

fn manifest_media_type(mt: &str) -> Option<&'static str> {
    [registry::MT_OCI_MANIFEST, registry::MT_DOCKER_MANIFEST].into_iter().find(|m| *m == mt)
}

fn manifest_desc(ib: &ImageBlobs) -> Value {
    json!({"mediaType": ib.media_type, "digest": format!("sha256:{}", hex::encode(Sha256::digest(&ib.manifest))), "size": ib.manifest.len()})
}

fn name_annotations(t: &str) -> Value {
    let full = Reference::parse(t).map(|r| r.full_string()).unwrap_or_else(|_| t.to_string());
    json!({"io.containerd.image.name": full, "org.opencontainers.image.ref.name": t.rsplit_once(':').map(|x| x.1).unwrap_or("latest")})
}

pub fn save_to<W: Write>(w: W, items: &[SaveItem], compressed: bool) -> Result<W> {
    let mut b = tar::Builder::new(w);
    let mut manifest = Vec::new();
    let mut index = Vec::new();
    let mut written: Vec<String> = Vec::new();
    let mut merged: Vec<SaveItem> = Vec::new();
    for it in items {
        match merged.iter_mut().find(|m| m.id == it.id) {
            Some(m) => m.tags.extend(it.tags.iter().filter(|t| !m.tags.contains(t)).cloned().collect::<Vec<_>>()),
            None => merged.push(SaveItem { id: it.id.clone(), tags: it.tags.clone(), variants: it.variants.clone() }),
        }
    }
    for SaveItem { id, tags, variants } in &merged {
        let ib = append_image_blobs(&mut b, &mut written, id, compressed)?;
        append_attestations(&mut b, &mut written, id)?;
        let mut saved = vec![manifest_desc(&ib)];
        let generated = if variants.len() > 1 {
            saved.clear();
            let mut attested = Vec::new();
            for vid in variants {
                let vb = append_image_blobs(&mut b, &mut written, vid, compressed)?;
                append_attestations(&mut b, &mut written, vid)?;
                attested.extend(attestations_for(vid).into_iter().map(|(d, _)| d));
                let mut d = manifest_desc(&vb);
                d["platform"] = platform_json(&image::load(vid)?.config);
                saved.push(d);
            }
            let listed: Vec<Value> = saved.iter().cloned().chain(attested).collect();
            Some(serde_json::to_vec(&json!({"schemaVersion": 2, "mediaType": registry::MT_OCI_INDEX, "manifests": listed}))?)
        } else {
            None
        };
        let desc = match &generated {
            Some(idx) => json!({"mediaType": registry::MT_OCI_INDEX, "digest": format!("sha256:{}", hex::encode(Sha256::digest(idx))), "size": idx.len()}),
            None => saved[0].clone(),
        };
        let mut add_blob = |b: &mut tar::Builder<W>, bytes: &[u8]| -> Result<()> {
            let h = hex::encode(Sha256::digest(bytes));
            if !written.contains(&h) {
                append_file(b, &format!("blobs/sha256/{}", h), bytes)?;
                written.push(h);
            }
            Ok(())
        };
        let covers = |bytes: &[u8]| {
            let listed: Vec<Value> = serde_json::from_slice::<Value>(bytes).ok().and_then(|v| v["manifests"].as_array().cloned()).unwrap_or_default();
            saved.iter().all(|s| listed.iter().any(|m| m["digest"] == s["digest"]))
        };
        let mut used_generated = tags.is_empty();
        for t in tags {
            let img = image::load(id)?.with_ref(t);
            let mut d = match img.original_index().filter(|(_, bytes)| covers(bytes)) {
                Some((top, bytes)) => {
                    add_blob(&mut b, &bytes)?;
                    json!({"mediaType": top["mediaType"], "digest": top["digest"], "size": top["size"]})
                }
                None => {
                    used_generated = true;
                    desc.clone()
                }
            };
            d["annotations"] = name_annotations(t);
            if let Some(src) = img.meta.repo_digests.first().and_then(|rd| Reference::parse(rd).ok()) {
                d["annotations"][format!("containerd.io/distribution.source.{}", src.registry)] = json!(src.repository);
            }
            for (k, v) in img.descriptor()["annotations"].as_object().into_iter().flatten() {
                if k.starts_with("containerd.io/distribution.source.") {
                    d["annotations"][k] = v.clone();
                }
            }
            index.push(d);
        }
        if let (true, Some(idx)) = (used_generated, &generated) {
            add_blob(&mut b, idx)?;
        }
        if tags.is_empty() {
            index.push(desc);
        }
        manifest.push(json!({"Config": format!("blobs/sha256/{}", ib.cfg_hex), "RepoTags": tags, "Layers": ib.layer_paths}));
    }
    append_file(&mut b, "oci-layout", br#"{"imageLayoutVersion":"1.0.0"}"#)?;
    append_file(&mut b, "index.json", &serde_json::to_vec(&json!({"schemaVersion": 2, "mediaType": registry::MT_OCI_INDEX, "manifests": index}))?)?;
    append_file(&mut b, "manifest.json", &serde_json::to_vec(&manifest)?)?;
    Ok(b.into_inner()?)
}

fn platform_json(cfg: &image::ImageConfig) -> Value {
    let mut p = json!({"architecture": cfg.architecture, "os": if cfg.os.is_empty() { "linux" } else { cfg.os.as_str() }});
    if let Some(v) = &cfg.variant {
        p["variant"] = json!(v);
    }
    p
}

pub fn oci_archive<W: Write>(w: W, names: &[String], ids: &[String]) -> Result<(W, String)> {
    let mut b = tar::Builder::new(w);
    let mut written: Vec<String> = Vec::new();
    let mut descs = Vec::new();
    for id in ids {
        let ib = append_image_blobs(&mut b, &mut written, id, true)?;
        let mut d = manifest_desc(&ib);
        if ids.len() > 1 {
            d["platform"] = platform_json(&image::load(id)?.config);
        }
        descs.push(d);
    }
    let top = if ids.len() > 1 {
        let idx = serde_json::to_vec(&json!({"schemaVersion": 2, "mediaType": registry::MT_OCI_INDEX, "manifests": descs}))?;
        let h = hex::encode(Sha256::digest(&idx));
        append_file(&mut b, &format!("blobs/sha256/{}", h), &idx)?;
        json!({"mediaType": registry::MT_OCI_INDEX, "digest": format!("sha256:{}", h), "size": idx.len()})
    } else {
        descs.pop().ok_or_else(|| anyhow!("no image to export"))?
    };
    let digest = top["digest"].as_str().unwrap_or_default().to_string();
    let mut index = Vec::new();
    for n in names {
        let mut d = top.clone();
        d["annotations"] = name_annotations(n);
        index.push(d);
    }
    if names.is_empty() {
        index.push(top);
    }
    append_file(&mut b, "oci-layout", br#"{"imageLayoutVersion":"1.0.0"}"#)?;
    append_file(&mut b, "index.json", &serde_json::to_vec(&json!({"schemaVersion": 2, "mediaType": registry::MT_OCI_INDEX, "manifests": index}))?)?;
    Ok((b.into_inner()?, digest))
}

const PLAIN_LAYER: &str = "application/vnd.oci.image.layer.v1.tar";
const PLAIN_LAYER_WORKERS: usize = 2;

struct LoadedLayer<'a> {
    path: PathBuf,
    size: u64,
    media_type: &'static str,
    diff_id: &'a str,
}

impl LoadedLayer<'_> {
    fn open(path: PathBuf, diff_id: &str) -> Result<LoadedLayer<'_>> {
        let mut file = fs::File::open(&path)?;
        let mut head = [0u8; 4];
        let n = file.read(&mut head)?;
        let media_type = if n >= 2 && head[..2] == [0x1f, 0x8b] {
            "application/vnd.oci.image.layer.v1.tar+gzip"
        } else if n == 4 && head == [0x28, 0xb5, 0x2f, 0xfd] {
            "application/vnd.oci.image.layer.v1.tar+zstd"
        } else {
            PLAIN_LAYER
        };
        Ok(LoadedLayer { size: file.metadata()?.len(), path, media_type, diff_id })
    }
}

pub fn load(input: Option<&str>, quiet: bool) -> Result<()> {
    let tmp = tempfile_path::TempPath::new()?;
    fs::create_dir_all(tmp.path())?;
    {
        let r = open_maybe_compressed(input.unwrap_or("-"))?;
        let mut ar = tar::Archive::new(r);
        ar.unpack(tmp.path()).context("read image archive")?;
    }
    let dir = tmp.path();
    let manifest: Vec<Value> = util::read_json(&dir.join("manifest.json")).context("archive has no manifest.json")?;
    for m in manifest {
        let cfg_path = m["Config"].as_str().ok_or_else(|| anyhow!("invalid manifest.json"))?;
        let cfg_bytes = fs::read(dir.join(cfg_path))?;
        let cfg: ImageConfig = serde_json::from_slice(&cfg_bytes)?;
        let layers = m["Layers"].as_array().cloned().unwrap_or_default();
        let mut jobs: Vec<LoadedLayer> = Vec::new();
        for (l, diff_id) in layers.iter().zip(cfg.rootfs.diff_ids.iter()) {
            if !image::layer_dir(diff_id).exists() && !jobs.iter().any(|job| job.diff_id == diff_id) {
                jobs.push(LoadedLayer::open(dir.join(l.as_str().unwrap_or_default()), diff_id)?);
            }
        }
        let width = if jobs.iter().any(|job| job.media_type == PLAIN_LAYER) { PLAIN_LAYER_WORKERS } else { image::LAYER_WORKERS };
        let stored = layer::each(vec![(); width.min(jobs.len())], &jobs, |job| job.size, |_, job| {
            image::unpack_layer(Box::new(fs::File::open(&job.path)?), job.media_type, None, job.diff_id)
        })?;
        stored.into_iter().collect::<Result<()>>()?;
        let tags: Vec<String> = m["RepoTags"].as_array().map(|a| a.iter().filter_map(|t| t.as_str().map(String::from)).collect()).unwrap_or_default();
        let id = image::register(&cfg_bytes, None, None)?;
        for t in &tags {
            image::tag(&id, t)?;
            if !quiet {
                println!("Loaded image: {}", Reference::parse(t).map(|r| r.familiar_string()).unwrap_or_else(|_| t.clone()));
            }
        }
        if tags.is_empty() && !quiet {
            println!("Loaded image ID: {}", id);
        }
    }
    load_index_variants(dir)?;
    load_index_descriptors(dir)
}

fn load_index_descriptors(dir: &Path) -> Result<()> {
    let Ok(index) = util::read_json::<Value>(&dir.join("index.json")) else { return Ok(()) };
    let blob = |d: &str| dir.join("blobs/sha256").join(d.trim_start_matches("sha256:"));
    for e in index["manifests"].as_array().cloned().unwrap_or_default() {
        let Some(name) = e["annotations"]["io.containerd.image.name"].as_str() else { continue };
        let Some(id) = image::resolve(name)? else { continue };
        let mut manifest_descriptor = e.clone();
        if e["mediaType"] == registry::MT_OCI_INDEX || e["mediaType"] == registry::MT_DOCKER_LIST {
            let nested_bytes = fs::read(blob(e["digest"].as_str().unwrap_or_default()))?;
            image::store_blob(&nested_bytes)?;
            let nested: Value = serde_json::from_slice(&nested_bytes)?;
            let selected = nested["manifests"].as_array().into_iter().flatten().find(|m| {
                fs::read(blob(m["digest"].as_str().unwrap_or_default()))
                    .ok()
                    .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
                    .is_some_and(|mf| mf["config"]["digest"] == id.as_str())
            });
            if let Some(m) = selected {
                manifest_descriptor = m.clone();
                image::store_blob(&fs::read(blob(m["digest"].as_str().unwrap_or_default()))?)?;
                let attestations = nested["manifests"].as_array().into_iter().flatten().filter(|a| a["annotations"]["vnd.docker.reference.type"] == ATTESTATION_REF_TYPE && a["annotations"]["vnd.docker.reference.digest"] == m["digest"]);
                for a in attestations {
                    let Ok(bytes) = fs::read(blob(a["digest"].as_str().unwrap_or_default())) else { continue };
                    let doc: Value = serde_json::from_slice(&bytes)?;
                    for d in std::iter::once(&doc["config"]).chain(doc["layers"].as_array().into_iter().flatten()) {
                        if let Ok(b) = fs::read(blob(d["digest"].as_str().unwrap_or_default())) {
                            image::store_blob(&b)?;
                        }
                    }
                    image::store_blob(&bytes)?;
                }
            }
        } else {
            image::store_blob(&fs::read(blob(e["digest"].as_str().unwrap_or_default()))?)?;
        }
        let parsed = Reference::parse(name)?;
        for (k, repo) in e["annotations"].as_object().into_iter().flatten() {
            if let (Some(registry), Some(repo)) = (k.strip_prefix("containerd.io/distribution.source."), repo.as_str()) {
                let source = Reference::parse(&format!("{}/{}", registry, repo))?;
                image::register(&image::read_blob(&id)?, Some(format!("{}@{}", source.familiar_name(), e["digest"].as_str().unwrap_or_default())), None)?;
            }
        }
        image::set_descriptors(&id, parsed.tagged_key(), e, manifest_descriptor, image::SameDigest::Replace)?;
    }
    Ok(())
}

fn load_manifest_blob(dir: &Path, digest: &str) -> Result<String> {
    let blob = |d: &str| dir.join("blobs/sha256").join(d.trim_start_matches("sha256:"));
    let m: Value = serde_json::from_slice(&fs::read(blob(digest))?)?;
    let cfg_digest = m["config"]["digest"].as_str().ok_or_else(|| anyhow!("manifest {} has no config", digest))?;
    let cfg_bytes = fs::read(blob(cfg_digest))?;
    let cfg: ImageConfig = serde_json::from_slice(&cfg_bytes)?;
    let layers = m["layers"].as_array().cloned().unwrap_or_default();
    for (l, diff_id) in layers.iter().zip(cfg.rootfs.diff_ids.iter()) {
        if image::layer_dir(diff_id).exists() {
            continue;
        }
        let d = l["digest"].as_str().unwrap_or_default();
        let mt = l["mediaType"].as_str().unwrap_or("application/vnd.oci.image.layer.v1.tar");
        image::unpack_layer(Box::new(fs::File::open(blob(d))?), mt, Some(d), diff_id)?;
    }
    image::register(&cfg_bytes, None, None)
}

fn load_index_variants(dir: &Path) -> Result<()> {
    let Ok(index) = util::read_json::<Value>(&dir.join("index.json")) else { return Ok(()) };
    for e in index["manifests"].as_array().cloned().unwrap_or_default() {
        if e["mediaType"] != registry::MT_OCI_INDEX && e["mediaType"] != registry::MT_DOCKER_LIST {
            continue;
        }
        let Some(name) = e["annotations"]["io.containerd.image.name"].as_str() else { continue };
        let digest = e["digest"].as_str().unwrap_or_default();
        let nested: Value = serde_json::from_slice(&fs::read(dir.join("blobs/sha256").join(digest.trim_start_matches("sha256:")))?)?;
        let mut variants = BTreeMap::new();
        for m in nested["manifests"].as_array().cloned().unwrap_or_default() {
            let md = m["digest"].as_str().unwrap_or_default();
            if m["annotations"]["vnd.docker.reference.type"] == "attestation-manifest" || m["platform"]["os"] == "unknown" {
                continue;
            }
            if !dir.join("blobs/sha256").join(md.trim_start_matches("sha256:")).exists() {
                continue;
            }
            let id = load_manifest_blob(dir, md)?;
            image::store_blob(&fs::read(dir.join("blobs/sha256").join(md.trim_start_matches("sha256:")))?)?;
            image::set_descriptors(&id, None, e.clone(), m.clone(), image::SameDigest::Replace)?;
            variants.insert(image::platform_string(&image::load(&id)?.config), id);
        }
        if variants.len() < 2 {
            continue;
        }
        let default = match image::resolve(name)? {
            Some(id) if variants.values().any(|v| *v == id) => id,
            _ => variants.values().next().cloned().ok_or_else(|| anyhow!("empty image index for {}", name))?,
        };
        image::set_variants(name, &default, variants)?;
    }
    Ok(())
}

pub fn push(name: &str, quiet: bool) -> Result<()> {
    push_to(name, quiet, &mut io::stdout())
}

pub fn push_to(name: &str, quiet: bool, out: &mut dyn Write) -> Result<()> {
    if crate::engine::remote().is_some() {
        return crate::remote::push(name, quiet, out);
    }
    let r = Reference::parse(name)?;
    let id = image::resolve(name)?.ok_or_else(|| anyhow!("An image does not exist locally with the tag: {}", r.familiar_name()))?;
    if !quiet {
        writeln!(out, "The push refers to repository [{}]", r.full_name())?;
    }
    let mut reg = Registry::new(&r);
    let tag = r.tag.clone().unwrap_or_else(|| "latest".into());
    let variants = image::variants(name);
    if variants.len() > 1 && !image::has_named_descriptor(name) {
        let ids: Vec<String> = variants.values().cloned().collect();
        for vid in &ids {
            let (mmt, manifest) = push_manifest(&mut reg, vid, quiet, out)?;
            let mdigest = format!("sha256:{}", hex::encode(Sha256::digest(&manifest)));
            reg.put_manifest(&mdigest, mmt, &manifest)?;
            push_attestations(&mut reg, vid)?;
        }
        let (imt, index) = index_for(&ids)?;
        reg.put_manifest(&tag, imt, &index)?;
        let idigest = format!("sha256:{}", hex::encode(Sha256::digest(&index)));
        if quiet {
            writeln!(out, "{}", r.full_string())?;
        } else {
            writeln!(out, "{}: digest: {} size: {}", tag, idigest, index.len())?;
        }
        return Ok(());
    }
    let (mmt, manifest) = push_manifest(&mut reg, &id, quiet, out)?;
    if let Some(CompleteIndex { top, bytes: index, members }) = complete_index(&image::load(&id)?.with_ref(name)) {
        for m in &members {
            if m.id != id {
                push_manifest(&mut reg, &m.id, quiet, out)?;
            }
            reg.put_manifest(&m.digest, &m.media_type, &m.manifest)?;
            push_attestations(&mut reg, &m.id)?;
        }
        reg.put_manifest(&tag, top["mediaType"].as_str().unwrap_or(registry::MT_OCI_INDEX), &index)?;
        image::register(&image::read_blob(&id)?, Some(format!("{}@{}", r.familiar_name(), top["digest"].as_str().unwrap_or_default())), None)?;
        if quiet {
            writeln!(out, "{}", r.full_string())?;
        } else {
            writeln!(out, "{}: digest: {} size: {}", tag, top["digest"].as_str().unwrap_or_default(), index.len())?;
        }
        return Ok(());
    }
    reg.put_manifest(&tag, mmt, &manifest)?;
    let mdigest = format!("sha256:{}", hex::encode(Sha256::digest(&manifest)));
    let _ = image::register(&image::read_blob(&id)?, Some(format!("{}@{}", r.familiar_name(), mdigest)), None);
    if quiet {
        writeln!(out, "{}", r.full_string())?;
    } else {
        writeln!(out, "{}: digest: {} size: {}", tag, mdigest, manifest.len())?;
    }
    Ok(())
}

pub struct Provenance {
    pub mode: Option<String>,
    pub sbom: Vec<Value>,
    pub args: BTreeMap<String, String>,
    pub names: Vec<String>,
    pub deps: Vec<(String, String)>,
    pub dockerfile: String,
    pub started: i128,
}

pub const ATTESTATION_REF_TYPE: &str = "attestation-manifest";

fn provenance_attestation(p: &Provenance, cfg: &image::ImageConfig, subject: &Value) -> Result<Value> {
    let platform = image::platform_string(cfg);
    let encoded = platform.replace('/', "%2F");
    let digest = json!({"sha256": subject["digest"].as_str().unwrap_or_default().trim_start_matches("sha256:")});
    let subjects: Vec<Value> = if p.names.is_empty() {
        vec![json!({"digest": digest})]
    } else {
        p.names
            .iter()
            .filter_map(|n| Reference::parse(n).ok())
            .map(|r| json!({"name": format!("pkg:docker/{}@{}?platform={}", r.familiar_name(), r.tag.clone().unwrap_or_else(|| "latest".into()), encoded), "digest": digest}))
            .collect()
    };
    let (arch, variant) = image::host_platform();
    let host = match variant.filter(|v| !(arch == "arm64" && v == "v8")) {
        Some(v) => format!("linux/{}/{}", arch, v),
        None => format!("linux/{}", arch),
    };
    let mut request = json!({"frontend": "dockerfile.v0", "locals": [{"name": "context"}, {"name": "dockerfile"}]});
    if p.mode.as_deref() == Some("max") && !p.args.is_empty() {
        request["args"] = json!(p.args);
    }
    let mut layers: Vec<Value> = Vec::new();
    for st in &p.sbom {
        let mut st = st.clone();
        st["subject"] = json!(subjects);
        let bytes = serde_json::to_vec(&st)?;
        layers.push(json!({"mediaType": "application/vnd.in-toto+json", "digest": image::store_blob(&bytes)?, "size": bytes.len(), "annotations": {"in-toto.io/predicate-type": st["predicateType"]}}));
    }
    if p.mode.is_some() {
        let statement = serde_json::to_vec(&json!({
            "_type": "https://in-toto.io/Statement/v1",
            "predicateType": "https://slsa.dev/provenance/v1",
            "subject": subjects,
            "predicate": {
                "buildDefinition": {
                    "buildType": "https://github.com/moby/buildkit/blob/master/docs/attestations/slsa-definitions.md",
                    "resolvedDependencies": p.deps.iter().map(|(uri, d)| json!({"uri": uri, "digest": {"sha256": d}})).collect::<Vec<_>>(),
                    "externalParameters": {
                        "configSource": {"path": p.dockerfile},
                        "request": request,
                    },
                    "internalParameters": {"builderPlatform": host, "targetPlatform": platform},
                },
                "runDetails": {
                    "builder": {"id": ""},
                    "metadata": {
                        "invocationId": util::random_id()[..25].to_string(),
                        "startedOn": util::rfc3339(p.started),
                        "finishedOn": util::rfc3339(util::now_nanos()),
                        "buildkit_metadata": {},
                        "buildkit_completeness": {"request": true, "resolvedDependencies": false},
                    },
                },
            },
        }))?;
        layers.push(json!({"mediaType": "application/vnd.in-toto+json", "digest": image::store_blob(&statement)?, "size": statement.len(), "annotations": {"in-toto.io/predicate-type": "https://slsa.dev/provenance/v1"}}));
    }
    let empty = b"{}";
    let manifest = serde_json::to_vec(&json!({
        "schemaVersion": 2,
        "mediaType": registry::MT_OCI_MANIFEST,
        "artifactType": "application/vnd.docker.attestation.manifest.v1+json",
        "config": {"mediaType": "application/vnd.oci.empty.v1+json", "digest": image::store_blob(empty)?, "size": empty.len(), "data": "e30="},
        "layers": layers,
        "subject": {"mediaType": subject["mediaType"], "digest": subject["digest"], "size": subject["size"]},
    }))?;
    Ok(json!({
        "mediaType": registry::MT_OCI_MANIFEST,
        "digest": image::store_blob(&manifest)?,
        "size": manifest.len(),
        "annotations": {"vnd.docker.reference.digest": subject["digest"], "vnd.docker.reference.type": ATTESTATION_REF_TYPE},
        "platform": {"architecture": "unknown", "os": "unknown"},
    }))
}

pub fn attestations_for(id: &str) -> Vec<(Value, Vec<u8>)> {
    let Ok(img) = image::load(id) else { return Vec::new() };
    let Some((_, index)) = img.original_index() else { return Vec::new() };
    let Ok(index) = serde_json::from_slice::<Value>(&index) else { return Vec::new() };
    let own = img.manifest_descriptor()["digest"].clone();
    index["manifests"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|m| m["annotations"]["vnd.docker.reference.type"] == ATTESTATION_REF_TYPE && m["annotations"]["vnd.docker.reference.digest"] == own)
        .filter_map(|m| {
            let bytes = image::read_blob(m["digest"].as_str()?).ok()?;
            let doc: Value = serde_json::from_slice(&bytes).ok()?;
            let complete = std::iter::once(&doc["config"]).chain(doc["layers"].as_array().into_iter().flatten()).all(|d| d["digest"].as_str().is_some_and(|x| image::read_blob(x).is_ok()));
            complete.then(|| (m.clone(), bytes))
        })
        .collect()
}

fn attestation_blobs(manifest: &[u8]) -> Vec<(String, Vec<u8>)> {
    let Ok(doc) = serde_json::from_slice::<Value>(manifest) else { return Vec::new() };
    std::iter::once(&doc["config"])
        .chain(doc["layers"].as_array().into_iter().flatten())
        .filter_map(|d| {
            let digest = d["digest"].as_str()?.to_string();
            let bytes = image::read_blob(&digest).ok()?;
            Some((digest, bytes))
        })
        .collect()
}

pub fn seal_built_image(id: &str, provenance: Option<&Provenance>) -> Result<String> {
    let img = image::load(id)?;
    for d in &img.config.rootfs.diff_ids {
        let _ = image::recover_layer_blob(d);
        if image::layer_blob_info(d).is_none() {
            let lf = layer_to_file(d, true)?;
            image::adopt_layer_blob(&lf.path, d, &layer::BlobInfo { media_type: "application/vnd.oci.image.layer.v1.tar+gzip".into(), digest: lf.digest.clone(), size: lf.size })?;
        }
    }
    let layers: Vec<Value> = layer_descs(id)?
        .iter()
        .map(|l| json!({"mediaType": if l.zstd { "application/vnd.oci.image.layer.v1.tar+zstd" } else { "application/vnd.oci.image.layer.v1.tar+gzip" }, "digest": l.digest, "size": l.size}))
        .collect();
    let manifest = serde_json::to_vec(&json!({
        "schemaVersion": 2,
        "mediaType": registry::MT_OCI_MANIFEST,
        "config": {"mediaType": "application/vnd.oci.image.config.v1+json", "digest": id, "size": image::read_blob(id)?.len()},
        "layers": layers,
    }))?;
    let mdesc = json!({"mediaType": registry::MT_OCI_MANIFEST, "digest": image::store_blob(&manifest)?, "size": manifest.len(), "platform": platform_json(&img.config)});
    let Some(provenance) = provenance else {
        let top = json!({"mediaType": registry::MT_OCI_MANIFEST, "digest": mdesc["digest"], "size": mdesc["size"]});
        image::set_descriptors(id, None, top, mdesc.clone(), image::SameDigest::Replace)?;
        return Ok(mdesc["digest"].as_str().unwrap_or_default().to_string());
    };
    let attestation = provenance_attestation(provenance, &img.config, &mdesc)?;
    let index = serde_json::to_vec(&json!({"schemaVersion": 2, "mediaType": registry::MT_OCI_INDEX, "manifests": [mdesc.clone(), attestation]}))?;
    let idigest = image::store_blob(&index)?;
    image::set_descriptors(id, None, json!({"mediaType": registry::MT_OCI_INDEX, "digest": idigest, "size": index.len()}), mdesc, image::SameDigest::Replace)?;
    Ok(idigest)
}

struct IndexMember {
    id: String,
    digest: String,
    media_type: String,
    manifest: Vec<u8>,
}

struct CompleteIndex {
    top: Value,
    bytes: Vec<u8>,
    members: Vec<IndexMember>,
}

/// The original index of `img` when each of its entries is in the store: the
/// manifest of `img`, of another platform of the same name, or an attestation.
fn complete_index(img: &image::Image) -> Option<CompleteIndex> {
    let (top, bytes) = img.original_index()?;
    let listed: Vec<Value> = serde_json::from_slice::<Value>(&bytes).ok()?["manifests"].as_array()?.clone();
    let platforms = img.ref_key.as_deref().map(image::variants).unwrap_or_default();
    let others: Vec<image::Image> = platforms.values().filter(|v| **v != img.id).filter_map(|v| image::load(v).ok()).collect();
    let mut members = Vec::new();
    for i in std::iter::once(img).chain(&others) {
        let digest = i.manifest_descriptor()["digest"].as_str().unwrap_or_default().to_string();
        if listed.iter().any(|m| m["digest"] == digest.as_str()) {
            let (media_type, manifest) = i.original_manifest()?;
            members.push(IndexMember { id: i.id.clone(), digest, media_type, manifest });
        }
    }
    let attestations: Vec<Value> = members.iter().flat_map(|m| attestations_for(&m.id)).map(|(a, _)| a).collect();
    let covered = listed.iter().all(|m| members.iter().any(|x| m["digest"] == x.digest.as_str()) || attestations.iter().any(|a| a["digest"] == m["digest"]));
    (covered && members.iter().any(|m| m.id == img.id)).then_some(CompleteIndex { top, bytes, members })
}

fn push_attestations(reg: &mut Registry, id: &str) -> Result<()> {
    for (desc, manifest) in attestations_for(id) {
        for (digest, bytes) in attestation_blobs(&manifest) {
            if !reg.blob_exists(&digest)? {
                reg.upload_blob(&digest, &bytes)?;
            }
        }
        reg.put_manifest(desc["digest"].as_str().unwrap_or_default(), registry::MT_OCI_MANIFEST, &manifest)?;
    }
    Ok(())
}

fn append_attestations<W: Write>(b: &mut tar::Builder<W>, written: &mut Vec<String>, id: &str) -> Result<()> {
    for (desc, manifest) in attestations_for(id) {
        let blobs = attestation_blobs(&manifest).into_iter().chain(std::iter::once((desc["digest"].as_str().unwrap_or_default().to_string(), manifest)));
        for (digest, bytes) in blobs {
            let h = digest.trim_start_matches("sha256:").to_string();
            if !written.contains(&h) {
                append_file(b, &format!("blobs/sha256/{}", h), &bytes)?;
                written.push(h);
            }
        }
    }
    Ok(())
}

pub fn push_index_fallback(name: &str) -> Result<Option<Value>> {
    let Some(id) = image::resolve(name)? else { return Ok(None) };
    let img = image::load(&id)?.with_ref(name);
    let top = img.descriptor();
    if ![registry::MT_OCI_INDEX, registry::MT_DOCKER_LIST].contains(&top["mediaType"].as_str().unwrap_or_default()) || complete_index(&img).is_some() {
        return Ok(None);
    }
    Ok(Some(json!({"manifestPushedInsteadOfIndex": true, "originalIndex": top, "selectedManifest": img.manifest_descriptor()})))
}

struct LayerDesc {
    diff_id: String,
    digest: String,
    size: u64,
    zstd: bool,
}

fn layer_descs(id: &str) -> Result<Vec<LayerDesc>> {
    let img = image::load(id)?;
    let mut out = Vec::new();
    for d in &img.config.rootfs.diff_ids {
        let _ = image::recover_layer_blob(d);
        let (digest, size, mt) = match image::layer_blob_info(d) {
            Some(info) if !info.media_type.ends_with(".tar") => (info.digest, info.size, info.media_type),
            _ => {
                let lf = layer_to_file(d, true)?;
                (lf.digest, lf.size, lf.media_type)
            }
        };
        out.push(LayerDesc { diff_id: d.clone(), digest, size, zstd: mt.contains("zstd") });
    }
    Ok(out)
}

pub fn manifest_for(id: &str) -> Result<(&'static str, Vec<u8>)> {
    if let Some((mt, m)) = image::load(id)?.original_manifest().and_then(|(mt, m)| Some((manifest_media_type(&mt)?, m))) {
        return Ok((mt, m));
    }
    let layers = layer_descs(id)?;
    let oci = layers.iter().any(|l| l.zstd);
    let descs: Vec<Value> = layers
        .iter()
        .map(|l| {
            let mt = if l.zstd {
                "application/vnd.oci.image.layer.v1.tar+zstd"
            } else if oci {
                "application/vnd.oci.image.layer.v1.tar+gzip"
            } else {
                "application/vnd.docker.image.rootfs.diff.tar.gzip"
            };
            json!({"mediaType": mt, "digest": l.digest, "size": l.size})
        })
        .collect();
    let cfg_len = image::read_blob(id)?.len();
    let (mmt, cmt) = if oci {
        (registry::MT_OCI_MANIFEST, "application/vnd.oci.image.config.v1+json")
    } else {
        (registry::MT_DOCKER_MANIFEST, "application/vnd.docker.container.image.v1+json")
    };
    let manifest = serde_json::to_vec(&json!({
        "schemaVersion": 2,
        "mediaType": mmt,
        "config": {"mediaType": cmt, "size": cfg_len, "digest": id},
        "layers": descs,
    }))?;
    Ok((mmt, manifest))
}

pub fn index_for(ids: &[String]) -> Result<(&'static str, Vec<u8>)> {
    let mut descs = Vec::new();
    let mut oci = false;
    for id in ids {
        let (mmt, manifest) = manifest_for(id)?;
        oci |= mmt == registry::MT_OCI_MANIFEST;
        descs.push(json!({"mediaType": mmt, "digest": format!("sha256:{}", hex::encode(Sha256::digest(&manifest))), "size": manifest.len(), "platform": platform_json(&image::load(id)?.config)}));
    }
    if oci {
        descs.extend(ids.iter().flat_map(|id| attestations_for(id)).map(|(d, _)| d));
    }
    let imt = if oci { registry::MT_OCI_INDEX } else { "application/vnd.docker.distribution.manifest.list.v2+json" };
    Ok((imt, serde_json::to_vec(&json!({"schemaVersion": 2, "mediaType": imt, "manifests": descs}))?))
}

fn push_manifest(reg: &mut Registry, id: &str, quiet: bool, out: &mut dyn Write) -> Result<(&'static str, Vec<u8>)> {
    for l in layer_descs(id)?.iter().rev() {
        let short = &l.diff_id.trim_start_matches("sha256:")[..12];
        if reg.blob_exists(&l.digest)? {
            if !quiet {
                writeln!(out, "{}: Layer already exists", short)?;
            }
        } else {
            let lf = layer_to_file(&l.diff_id, true)?;
            if lf.digest != l.digest {
                bail!("layer {} changed while pushing", l.diff_id);
            }
            reg.upload_blob_file(&l.digest, &lf.path)?;
            if !quiet {
                writeln!(out, "{}: Pushed", short)?;
            }
        }
    }
    if !reg.blob_exists(id)? {
        reg.upload_blob(id, &image::read_blob(id)?)?;
    }
    manifest_for(id)
}

fn docker_config_path() -> PathBuf {
    match std::env::var("DOCKER_CONFIG") {
        Ok(d) => PathBuf::from(d).join("config.json"),
        Err(_) => PathBuf::from(std::env::var("HOME").unwrap_or_else(|_| "/root".into())).join(".docker/config.json"),
    }
}

fn auth_key(server: &Option<String>) -> String {
    match server.as_deref() {
        None | Some("docker.io") | Some("index.docker.io") | Some("registry-1.docker.io") => "https://index.docker.io/v1/".into(),
        Some(s) => s.trim_start_matches("https://").trim_start_matches("http://").trim_end_matches('/').to_string(),
    }
}

pub fn login(server: Option<String>, user: Option<String>, pass: Option<String>, pass_stdin: bool) -> Result<()> {
    let read_line = |prompt: &str| -> Result<String> {
        eprint!("{}", prompt);
        let mut s = String::new();
        io::stdin().read_line(&mut s)?;
        Ok(s.trim_end_matches(['\n', '\r']).to_string())
    };
    let user = match user {
        Some(u) => u,
        None => read_line("Username: ")?,
    };
    let pass = match (pass, pass_stdin) {
        (Some(p), _) => p,
        (None, true) => {
            let mut s = String::new();
            io::stdin().read_to_string(&mut s)?;
            s.trim_end_matches(['\n', '\r']).to_string()
        }
        (None, false) => {
            let raw = crate::tty::RawMode::enable(0);
            let p = read_line("Password: ");
            drop(raw);
            eprintln!();
            p?
        }
    };
    let host = match server.as_deref() {
        None => "registry-1.docker.io".to_string(),
        Some(s) => s.trim_start_matches("https://").trim_start_matches("http://").trim_end_matches('/').trim_end_matches("/v1").to_string(),
    };
    let host = if host == "index.docker.io" || host == "docker.io" { "registry-1.docker.io".to_string() } else { host };
    let probe = Reference::parse(&format!("{}/library/probe", if host == "registry-1.docker.io" { "docker.io" } else { &host }))?;
    let mut reg = Registry::new(&probe);
    reg.set_basic(Some(registry::encode_basic(&user, &pass)));
    reg.check_login(&host).context("login failed")?;
    let path = docker_config_path();
    let mut cfg: Value = util::read_json(&path).unwrap_or_else(|_| json!({}));
    if !cfg.get("auths").map(|a| a.is_object()).unwrap_or(false) {
        cfg["auths"] = json!({});
    }
    cfg["auths"][auth_key(&server)] = json!({"auth": registry::encode_basic(&user, &pass)});
    fs::create_dir_all(path.parent().unwrap())?;
    util::write_json(&path, &cfg)?;
    println!("Login Succeeded");
    Ok(())
}

pub fn logout(server: Option<String>) -> Result<()> {
    let path = docker_config_path();
    let mut cfg: Value = util::read_json(&path).unwrap_or_else(|_| json!({}));
    let key = auth_key(&server);
    if let Some(a) = cfg.get_mut("auths").and_then(|a| a.as_object_mut()) {
        a.remove(&key);
    }
    util::write_json(&path, &cfg)?;
    println!("Removing login credentials for {}", key);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sized_reader_keeps_entries_the_length_their_header_announced() {
        let path = Path::new("f");
        let mut grown = Vec::new();
        SizedReader::new(&b"0123456789"[..], 4, path).read_to_end(&mut grown).unwrap();
        assert_eq!(grown, b"0123");
        let mut exact = Vec::new();
        SizedReader::new(&b"abc"[..], 3, path).read_to_end(&mut exact).unwrap();
        assert_eq!(exact, b"abc");
        let mut shrunk = Vec::new();
        let e = SizedReader::new(&b"ab"[..], 5, path).read_to_end(&mut shrunk).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::UnexpectedEof);
        assert!(e.to_string().contains("f: file shrank"), "{}", e);
    }

    #[test]
    fn archive_of_a_file_that_grew_still_parses() {
        // The header says 3 bytes, the reader would yield 8: without the cut
        // the extra bytes land where the next header belongs.
        let mut b = tar::Builder::new(Vec::new());
        let mut h = tar::Header::new_gnu();
        h.set_size(3);
        h.set_mode(0o644);
        h.set_cksum();
        b.append_data(&mut h, "grown", SizedReader::new(&b"abcdefgh"[..], 3, Path::new("grown"))).unwrap();
        let mut h2 = tar::Header::new_gnu();
        h2.set_size(2);
        h2.set_mode(0o644);
        b.append_data(&mut h2, "next", &b"zz"[..]).unwrap();
        let bytes = b.into_inner().unwrap();
        let mut a = tar::Archive::new(&bytes[..]);
        let got: Vec<(String, Vec<u8>)> = a
            .entries()
            .unwrap()
            .map(|e| {
                let mut e = e.unwrap();
                let mut d = Vec::new();
                e.read_to_end(&mut d).unwrap();
                (e.path().unwrap().to_string_lossy().into_owned(), d)
            })
            .collect();
        assert_eq!(got, vec![("grown".to_string(), b"abc".to_vec()), ("next".to_string(), b"zz".to_vec())]);
    }

    #[test]
    fn change_commands_are_limited_to_what_commit_accepts() {
        let mut cfg = ImageConfig::default();
        apply_changes(&mut cfg, &["env A=1".to_string(), "LABEL k=v".to_string(), "Cmd [\"sh\"]".to_string()]).unwrap();
        assert_eq!(cfg.config.env, Some(vec!["A=1".to_string()]));
        assert_eq!(cfg.config.cmd, Some(vec!["sh".to_string()]));
        for bad in ["BOGUS x", "RUN echo", "FROM alpine", "SHELL [\"sh\"]"] {
            let e = apply_changes(&mut ImageConfig::default(), &[bad.to_string()]).unwrap_err();
            let word = bad.split(' ').next().unwrap().to_ascii_lowercase();
            assert_eq!(e.to_string(), format!("{} is not a valid change command", word));
            assert!(e.downcast_ref::<crate::errdefs::InvalidParameter>().is_some(), "{}", bad);
        }
    }

    #[test]
    fn parallel_gzip_round_trips_and_matches_single_member_for_small_input() {
        let big: Vec<u8> = (0..image::GZ_CHUNK * 3 + 12345).map(|i| (i * 31 % 251) as u8).collect();
        let mut w = image::ParGz::new(Vec::new());
        w.write_all(&big).unwrap();
        let gz = w.finish().unwrap();
        let mut back = Vec::new();
        flate2::read::MultiGzDecoder::new(&gz[..]).read_to_end(&mut back).unwrap();
        assert_eq!(back, big);

        let small = b"layer bytes".to_vec();
        let mut w = image::ParGz::new(Vec::new());
        w.write_all(&small).unwrap();
        let mut single = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        single.write_all(&small).unwrap();
        assert_eq!(w.finish().unwrap(), single.finish().unwrap());
    }

    #[test]
    fn copy_archive_names_match_docker() {
        let dir = std::env::temp_dir().join(format!("fast-docker-cp-names-{}", std::process::id()));
        let deep = "n".repeat(120);
        fs::create_dir_all(dir.join("o/d")).unwrap();
        fs::write(dir.join("o/d/f"), "x").unwrap();
        fs::write(dir.join("o").join(&deep), "deep").unwrap();
        fs::write(dir.join("f"), "x").unwrap();
        std::os::unix::fs::symlink(format!("d/{deep}"), dir.join("o/s")).unwrap();
        std::os::unix::fs::symlink("/o", dir.join("l")).unwrap();
        let listed = |p: &str| -> Vec<String> {
            let (from, name) = resolve_archive_source(&dir, p);
            let mut out = Vec::new();
            write_copy_archive(&from, &name, &mut out).unwrap();
            let mut archive = tar::Archive::new(&out[..]);
            archive.entries().unwrap().map(|e| {
                let e = e.unwrap();
                if e.path_bytes().ends_with(b"/s") {
                    assert_eq!(e.link_name_bytes().unwrap(), format!("d/{deep}").as_bytes());
                }
                String::from_utf8(e.path_bytes().into_owned()).unwrap()
            }).collect()
        };
        let tree = |root: &str| vec![root.to_string(), format!("{root}d/"), format!("{root}d/f"), format!("{root}{deep}"), format!("{root}s")];
        assert_eq!(listed("/o/."), tree("./"));
        assert_eq!(listed("/l/."), tree("./"));
        assert_eq!(listed("/o"), tree("o/"));
        assert_eq!(listed("/o/"), tree("o/"));
        assert_eq!(listed("/l/"), tree("l/"));
        assert_eq!(listed("/l"), ["l"]);
        assert_eq!(listed("/f"), ["f"]);
        assert_eq!(listed("/")[..2], ["/", "/f"]);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn cp_path_components() {
        assert_eq!(last_component("/etc/localtime"), Some("localtime"));
        assert_eq!(last_component("dir/"), Some("dir"));
        assert_eq!(last_component("/"), None);
        assert_eq!(last_component("dir/."), None);
        assert_eq!(last_component(".."), None);
    }

    #[test]
    fn cp_copies_links_unless_following() {
        let root = std::env::temp_dir().join(format!("fast-docker-cp-{}", util::random_id()));
        fs::create_dir_all(root.join("etc")).unwrap();
        fs::create_dir_all(root.join("usr/share")).unwrap();
        fs::write(root.join("usr/share/UTC"), "tz").unwrap();
        std::os::unix::fs::symlink("/usr/share/UTC", root.join("etc/localtime")).unwrap();
        std::os::unix::fs::symlink("/usr/share", root.join("share")).unwrap();
        // The link itself, under its own name.
        let (p, name) = resolve_in_root(&root, "/etc/localtime", false);
        assert_eq!((p, name.to_str().unwrap()), (root.join("etc/localtime"), "localtime"));
        // `-L`: the target, still named like the link, resolved inside the root.
        let (p, name) = resolve_in_root(&root, "/etc/localtime", true);
        assert_eq!((p, name.to_str().unwrap()), (root.join("usr/share/UTC"), "localtime"));
        // Links in parent directories are always followed.
        let (p, _) = resolve_in_root(&root, "/share/UTC", false);
        assert_eq!(p, root.join("usr/share/UTC"));
        let out = root.join("out");
        fs::create_dir_all(&out).unwrap();
        let (p, name) = resolve_in_root(&root, "/etc/localtime", false);
        copy_into(&p, &name, &out).unwrap();
        assert_eq!(fs::read_link(out.join("localtime")).unwrap(), Path::new("/usr/share/UTC"));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn mountinfo_paths() {
        assert_eq!(unescape_mountinfo("data/my\\040dir"), "data/my dir");
        assert_eq!(unescape_mountinfo("a\\134b"), "a\\b");
        assert_eq!(unescape_mountinfo("trail\\04"), "trail\\04");
        assert!(container_mount_points(Path::new("/var/lib/fast-docker/merged")).is_empty());
        // This process: its own mounts, relative to "/", never "/" itself.
        let me = container_mount_points(&Path::new("/proc").join(std::process::id().to_string()).join("root"));
        assert!(me.contains(Path::new("proc")));
        assert!(!me.contains(Path::new("")));
    }
}

#[cfg(test)]
#[path = "bug_pbt/transfer_g6b.rs"]
pub(crate) mod bug_pbt_g6b;

#[cfg(test)]
#[path = "bug_pbt/transfer_g4b.rs"]
mod bug_pbt_g4b;

#[cfg(test)]
#[path = "bug_pbt/transfer_g9.rs"]
mod bug_pbt_g9;
