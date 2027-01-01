use anyhow::{Context, Result};
use std::fs;
use std::io::{Read, Write};
use std::os::unix::io::{AsRawFd, RawFd};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

pub fn root() -> PathBuf {
    std::env::var_os("FAST_DOCKER_ROOT")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/var/lib/fast-docker"))
}

pub fn random_id() -> String {
    let mut buf = [0u8; 32];
    fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut buf))
        .expect("read /dev/urandom");
    hex::encode(buf)
}

pub fn random_id_stable(a: &str, b: &str) -> String {
    use sha2::{Digest, Sha256};
    hex::encode(Sha256::digest(format!("{}/{}", a, b).as_bytes()))
}

pub fn now_nanos() -> i128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as i128)
        .unwrap_or(0)
}

fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = (z - era * 146097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = (y - era * 400) as u64;
    let mp = if m > 2 { m - 3 } else { m + 9 } as u64;
    let doy = (153 * mp + 2) / 5 + d as u64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe as i64 - 719468
}

pub fn rfc3339(nanos: i128) -> String {
    if nanos == 0 {
        return "0001-01-01T00:00:00Z".into();
    }
    let secs = nanos.div_euclid(1_000_000_000) as i64;
    let frac = nanos.rem_euclid(1_000_000_000);
    let (y, mo, d) = civil_from_days(secs.div_euclid(86400));
    let rem = secs.rem_euclid(86400);
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}.{:09}Z",
        y,
        mo,
        d,
        rem / 3600,
        (rem % 3600) / 60,
        rem % 60,
        frac
    )
}

pub fn parse_rfc3339(s: &str) -> Option<i128> {
    let b = s.as_bytes();
    if b.len() < 19 {
        return None;
    }
    let num = |a: usize, l: usize| s.get(a..a + l)?.parse::<i64>().ok();
    let (y, mo, d) = (num(0, 4)?, num(5, 2)?, num(8, 2)?);
    let (h, mi, se) = (num(11, 2)?, num(14, 2)?, num(17, 2)?);
    let mut nanos: i128 = 0;
    let mut idx = 19;
    if b.get(idx) == Some(&b'.') {
        idx += 1;
        let start = idx;
        while idx < b.len() && b[idx].is_ascii_digit() {
            idx += 1;
        }
        let digits = &s[start..idx];
        let mut v: i128 = digits.get(..digits.len().min(9))?.parse().ok()?;
        for _ in digits.len().min(9)..9 {
            v *= 10;
        }
        nanos = v;
    }
    let mut offset = 0i64;
    if let Some(&c) = b.get(idx) {
        if c == b'+' || c == b'-' {
            let oh = num(idx + 1, 2)?;
            let om = num(idx + 4, 2)?;
            offset = (oh * 3600 + om * 60) * if c == b'+' { 1 } else { -1 };
        }
    }
    let days = days_from_civil(y, mo as u32, d as u32);
    let secs = days * 86400 + h * 3600 + mi * 60 + se - offset;
    Some(secs as i128 * 1_000_000_000 + nanos)
}

pub fn human_duration(secs: i64) -> String {
    let secs = secs.max(0);
    if secs < 1 {
        "Less than a second".into()
    } else if secs == 1 {
        "1 second".into()
    } else if secs < 60 {
        format!("{} seconds", secs)
    } else if secs < 120 {
        "About a minute".into()
    } else if secs < 3600 {
        format!("{} minutes", secs / 60)
    } else if secs < 7200 {
        "About an hour".into()
    } else if secs < 3600 * 48 {
        format!("{} hours", secs / 3600)
    } else if secs < 86400 * 14 {
        format!("{} days", secs / 86400)
    } else if secs < 86400 * 60 {
        format!("{} weeks", secs / (86400 * 7))
    } else if secs < 86400 * 365 * 2 {
        format!("{} months", secs / (86400 * 30))
    } else {
        format!("{} years", secs / (86400 * 365))
    }
}

pub fn ago(nanos: i128) -> String {
    let secs = ((now_nanos() - nanos) / 1_000_000_000) as i64;
    format!("{} ago", human_duration(secs))
}

pub fn human_size(bytes: u64) -> String {
    let units = ["B", "kB", "MB", "GB", "TB", "PB"];
    let mut v = bytes as f64;
    let mut i = 0;
    while v >= 1000.0 && i < units.len() - 1 {
        v /= 1000.0;
        i += 1;
    }
    let s = if v >= 100.0 {
        format!("{:.0}", v)
    } else if v >= 10.0 {
        format!("{:.1}", v)
    } else {
        format!("{:.2}", v)
    };
    let s = if s.contains('.') { s.trim_end_matches('0').trim_end_matches('.').to_string() } else { s };
    format!("{}{}", s, units[i])
}

/// Decimal size with `prec` significant digits, formatted like Go's
/// `go-units.HumanSizeWithPrecision` (`%.*g`): the docker CLI prints summary
/// sizes with 4 digits (`3.984MB`) and table cells with 3 (`3.98MB`).
pub fn human_size_prec(bytes: u64, prec: usize) -> String {
    let units = ["B", "kB", "MB", "GB", "TB", "PB", "EB"];
    let mut v = bytes as f64;
    let mut i = 0;
    while v >= 1000.0 && i < units.len() - 1 {
        v /= 1000.0;
        i += 1;
    }
    format!("{}{}", go_g(v, prec.max(1)), units[i])
}

/// Go's `%.*g` for non-negative values: shortest of fixed and exponent form
/// with `prec` significant digits and trailing zeros removed.
fn go_g(v: f64, prec: usize) -> String {
    if v == 0.0 {
        return "0".into();
    }
    // Round to `prec` significant digits first: rounding can carry into a new
    // decade (999.6 -> 1e+03 at 3 digits), which picks the exponent form.
    let e = format!("{:.*e}", prec - 1, v);
    let (mantissa, exp) = e.split_once('e').unwrap_or((&e, "0"));
    let exp: i32 = exp.parse().unwrap_or(0);
    if exp < -4 || exp >= prec as i32 {
        let m = if mantissa.contains('.') { mantissa.trim_end_matches('0').trim_end_matches('.') } else { mantissa };
        return format!("{}e{}{:02}", m, if exp < 0 { '-' } else { '+' }, exp.abs());
    }
    let decimals = (prec as i32 - 1 - exp).max(0) as usize;
    let s = format!("{:.*}", decimals, v);
    if s.contains('.') {
        s.trim_end_matches('0').trim_end_matches('.').to_string()
    } else {
        s
    }
}

pub fn human_bytes_binary(bytes: u64) -> String {
    let units = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut v = bytes as f64;
    let mut i = 0;
    while v >= 1024.0 && i < units.len() - 1 {
        v /= 1024.0;
        i += 1;
    }
    if i == 0 {
        return format!("{}B", bytes);
    }
    let s = format!("{:.4}", v);
    format!("{}{}", s.trim_end_matches('0').trim_end_matches('.'), units[i])
}

pub fn parse_bytes(s: &str) -> Result<i64> {
    let s = s.trim().to_ascii_lowercase();
    let (num, mult) = match s.trim_end_matches('b').chars().last() {
        Some('k') => (&s[..s.find('k').unwrap()], 1024i64),
        Some('m') => (&s[..s.find('m').unwrap()], 1024 * 1024),
        Some('g') => (&s[..s.find('g').unwrap()], 1024 * 1024 * 1024),
        Some('t') => (&s[..s.find('t').unwrap()], 1024i64.pow(4)),
        _ => (s.trim_end_matches('b'), 1),
    };
    let v: f64 = num.parse().with_context(|| format!("invalid size: {}", s))?;
    Ok((v * mult as f64) as i64)
}

pub fn sync_filesystem(dir: &Path) -> Result<()> {
    let handle = fs::File::open(dir).with_context(|| format!("open {}", dir.display()))?;
    match unsafe { libc::syncfs(handle.as_raw_fd()) } {
        0 => Ok(()),
        _ => Err(std::io::Error::last_os_error()).with_context(|| format!("sync the file system of {}", dir.display())),
    }
}

pub fn start_writeback(file: &fs::File) -> std::io::Result<()> {
    match unsafe { libc::sync_file_range(file.as_raw_fd(), 0, 0, libc::SYNC_FILE_RANGE_WRITE) } {
        0 => Ok(()),
        _ => Err(std::io::Error::last_os_error()),
    }
}

pub fn write_atomic(path: &Path, data: &[u8]) -> Result<()> {
    static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);

    // A process can have many writers, including writers for paths with the
    // same stem. Reserve a separate sibling for each operation. create_new
    // also handles leftovers from a previous process with a reused PID.
    let (tmp, mut file) = loop {
        let sequence = NEXT_TEMP.fetch_add(1, Ordering::Relaxed);
        let tmp = path.with_file_name(format!(".fast-docker-tmp-{}-{:016x}", std::process::id(), sequence));
        if tmp.file_name() == path.file_name() {
            continue;
        }
        match fs::OpenOptions::new().write(true).create_new(true).open(&tmp) {
            Ok(file) => break (tmp, file),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error).with_context(|| format!("create {}", tmp.display())),
        }
    };
    let result: Result<()> = (|| {
        file.write_all(data).with_context(|| format!("write {}", tmp.display()))?;
        start_writeback(&file).with_context(|| format!("write back {}", tmp.display()))?;
        drop(file);
        fs::rename(&tmp, path).with_context(|| format!("rename to {}", path.display()))
    })();
    if let Err(error) = result {
        return match fs::remove_file(&tmp) {
            Ok(()) => Err(error),
            Err(cleanup) if cleanup.kind() == std::io::ErrorKind::NotFound => Err(error),
            Err(cleanup) => Err(error.context(format!("also failed to remove temporary file {}: {}", tmp.display(), cleanup))),
        };
    }
    Ok(())
}

pub fn write_json<T: serde::Serialize>(path: &Path, v: &T) -> Result<()> {
    write_atomic(path, &serde_json::to_vec_pretty(v)?)
}

pub fn read_json<T: serde::de::DeserializeOwned>(path: &Path) -> Result<T> {
    let data = fs::read(path).with_context(|| crate::errdefs::StoreReadError(format!("read {}", path.display())))?;
    serde_json::from_slice(&data).with_context(|| crate::errdefs::StoreReadError(format!("parse {}", path.display())))
}

/// Missing optional data is distinct from unreadable or malformed data.
pub fn read_json_optional<T: serde::de::DeserializeOwned>(path: &Path) -> Result<Option<T>> {
    let data = match fs::read(path) {
        Ok(data) => data,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error).with_context(|| crate::errdefs::StoreReadError(format!("read {}", path.display()))),
    };
    serde_json::from_slice(&data).map(Some).with_context(|| crate::errdefs::StoreReadError(format!("parse {}", path.display())))
}

pub struct FileLock {
    _file: fs::File,
}

pub fn lock_file(path: &Path) -> Result<FileLock> {
    if let Some(p) = path.parent() {
        fs::create_dir_all(p)?;
    }
    let file = fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(path)
        .with_context(|| format!("open lock {}", path.display()))?;
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) } != 0 {
        return Err(std::io::Error::last_os_error()).context("flock");
    }
    Ok(FileLock { _file: file })
}

pub fn errno() -> std::io::Error {
    std::io::Error::last_os_error()
}

pub fn check(ret: libc::c_int, what: &str) -> Result<libc::c_int> {
    if ret < 0 {
        Err(anyhow::anyhow!("{}: {}", what, errno()))
    } else {
        Ok(ret)
    }
}

pub fn cstr(s: &str) -> std::ffi::CString {
    std::ffi::CString::new(s).expect("string contains NUL")
}

pub fn cpath(p: &Path) -> std::ffi::CString {
    use std::os::unix::ffi::OsStrExt;
    std::ffi::CString::new(p.as_os_str().as_bytes()).expect("path contains NUL")
}

pub fn pipe_cloexec() -> Result<(RawFd, RawFd)> {
    let mut fds = [0; 2];
    check(unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) }, "pipe2")?;
    Ok((fds[0], fds[1]))
}

pub fn write_all_fd(fd: RawFd, mut data: &[u8]) -> std::io::Result<()> {
    while !data.is_empty() {
        let n = unsafe { libc::write(fd, data.as_ptr() as *const _, data.len()) };
        if n < 0 {
            let e = errno();
            if e.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return Err(e);
        }
        data = &data[n as usize..];
    }
    Ok(())
}

pub fn read_fd(fd: RawFd, buf: &mut [u8]) -> std::io::Result<usize> {
    loop {
        let n = unsafe { libc::read(fd, buf.as_mut_ptr() as *mut _, buf.len()) };
        if n < 0 {
            let e = errno();
            if e.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return Err(e);
        }
        return Ok(n as usize);
    }
}

pub fn read_to_end_fd(fd: RawFd) -> Vec<u8> {
    let mut out = Vec::new();
    let mut buf = [0u8; 4096];
    while let Ok(n) = read_fd(fd, &mut buf) {
        if n == 0 {
            break;
        }
        out.extend_from_slice(&buf[..n]);
    }
    out
}

pub fn close(fd: RawFd) {
    unsafe {
        libc::close(fd);
    }
}

pub fn process_start_time(pid: i32) -> Option<u64> {
    let stat = fs::read_to_string(format!("/proc/{}/stat", pid)).ok()?;
    let rest = &stat[stat.rfind(')')? + 2..];
    rest.split_whitespace().nth(19)?.parse().ok()
}

pub fn filter_regex_match(pattern: &str, value: &str) -> bool {
    regex::Regex::new(pattern).is_ok_and(|r| r.is_match(value))
}

pub fn process_live(pid: i32) -> bool {
    fs::read_to_string(format!("/proc/{}/stat", pid)).ok().and_then(|st| st.rfind(')').map(|i| !st[i + 1..].trim_start().starts_with('Z'))).unwrap_or(false)
}

pub fn kernel_at_least(major: u32, minor: u32) -> bool {
    let rel = fs::read_to_string("/proc/sys/kernel/osrelease").unwrap_or_default();
    let mut it = rel.trim().split(|c: char| !c.is_ascii_digit()).filter_map(|x| x.parse::<u32>().ok());
    let (a, b) = (it.next().unwrap_or(0), it.next().unwrap_or(0));
    (a, b) >= (major, minor)
}

pub fn dir_size(path: &Path) -> u64 {
    let mut total = 0;
    let mut stack = vec![path.to_path_buf()];
    while let Some(p) = stack.pop() {
        if let Ok(rd) = fs::read_dir(&p) {
            for e in rd.flatten() {
                if let Ok(md) = e.metadata() {
                    use std::os::unix::fs::MetadataExt;
                    if md.is_dir() {
                        stack.push(e.path());
                    } else if md.nlink() <= 1 || md.is_file() {
                        total += md.len();
                    }
                }
            }
        }
    }
    total
}

/// Whether `list` is a cpuset list: numbers and ascending `a-b` ranges joined by commas.
pub fn valid_cpu_list(list: &str) -> bool {
    list.split(',').all(|part| match part.split_once('-') {
        Some((a, b)) => matches!((a.parse::<u32>(), b.parse::<u32>()), (Ok(a), Ok(b)) if a <= b),
        None => part.parse::<u32>().is_ok(),
    })
}

pub fn parse_cpu_list(list: &str) -> Vec<u32> {
    let mut out = Vec::new();
    for part in list.split(',').map(str::trim).filter(|p| !p.is_empty()) {
        match part.split_once('-') {
            Some((a, b)) => {
                if let (Ok(a), Ok(b)) = (a.parse::<u32>(), b.parse::<u32>()) {
                    out.extend(a..=b);
                }
            }
            None => out.extend(part.parse::<u32>().ok()),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TestDir(PathBuf);

    impl TestDir {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!("fast-docker-util-{}-{}", std::process::id(), random_id()));
            fs::create_dir(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn atomic_payload(tag: u8) -> Vec<u8> {
        vec![tag; 32 * 1024 + usize::from(tag)]
    }

    fn assert_atomic_payload(path: &Path, allowed: impl Fn(u8) -> bool) {
        let content = fs::read(path).unwrap();
        let tag = *content.first().expect("a complete payload is never empty");
        assert!(allowed(tag), "unexpected writer's payload at {}", path.display());
        assert_eq!(content, atomic_payload(tag), "partial or mixed payload at {}", path.display());
    }

    fn assert_directory_entries(root: &Path, expected: &[&Path]) {
        let mut actual: Vec<_> = fs::read_dir(root).unwrap().map(|entry| entry.unwrap().path()).collect();
        let mut expected: Vec<_> = expected.iter().map(|path| path.to_path_buf()).collect();
        actual.sort();
        expected.sort();
        assert_eq!(actual, expected, "unexpected files remain after replacement");
    }

    #[test]
    fn atomic_replacements_are_complete_across_threads_and_equal_stems() {
        let root = TestDir::new();
        let paths = [root.0.join("config.json"), root.0.join("config.backup")];
        for (index, path) in paths.iter().enumerate() {
            fs::write(path, atomic_payload(240 + index as u8)).unwrap();
        }
        let barrier = std::sync::Barrier::new(9);
        std::thread::scope(|scope| {
            let writers: Vec<_> = (0..8).map(|worker| {
                let path = &paths[worker / 4];
                let barrier = &barrier;
                scope.spawn(move || {
                    barrier.wait();
                    for round in 0..16 {
                        let tag = (1 + worker * 16 + round) as u8;
                        write_atomic(path, &atomic_payload(tag)).unwrap();
                    }
                })
            }).collect();
            barrier.wait();
            loop {
                for (index, path) in paths.iter().enumerate() {
                    assert_atomic_payload(path, |tag| tag == 240 + index as u8
                        || (1 + index * 64..=64 + index * 64).contains(&usize::from(tag)));
                }
                if writers.iter().all(|writer| writer.is_finished()) {
                    break;
                }
            }
            for writer in writers {
                writer.join().unwrap();
            }
        });
        assert_directory_entries(&root.0, &[&paths[0], &paths[1]]);
    }

    #[test]
    fn atomic_replacements_are_complete_across_processes() {
        const CHILD_ROOT: &str = "FAST_DOCKER_UTIL_ATOMIC_CHILD_ROOT";
        const CHILD_ID: &str = "FAST_DOCKER_UTIL_ATOMIC_CHILD_ID";
        if let Some(root) = std::env::var_os(CHILD_ROOT) {
            let root = PathBuf::from(root);
            let worker: u8 = std::env::var(CHILD_ID).unwrap().parse().unwrap();
            // Simulate a temporary left by a process whose PID was reused.
            // The operation must not truncate, rename or clean up this file.
            let occupied = root.join(format!(".fast-docker-tmp-{}-0000000000000000", std::process::id()));
            fs::write(&occupied, b"unrelated previous operation").unwrap();
            fs::write(root.join(format!("ready-{}", worker)), b"").unwrap();
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
            while !root.join("start").exists() {
                assert!(std::time::Instant::now() < deadline, "parent did not release writer");
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
            for round in 0..32 {
                write_atomic(&root.join("state.json"), &atomic_payload(1 + worker * 32 + round)).unwrap();
            }
            assert_eq!(fs::read(&occupied).unwrap(), b"unrelated previous operation");
            fs::remove_file(occupied).unwrap();
            return;
        }

        let root = TestDir::new();
        let path = root.0.join("state.json");
        fs::write(&path, atomic_payload(0)).unwrap();
        let mut children: Vec<_> = (0..4).map(|worker| {
            std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "util::tests::atomic_replacements_are_complete_across_processes", "--nocapture"])
                .env(CHILD_ROOT, &root.0).env(CHILD_ID, worker.to_string())
                .stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped())
                .spawn().unwrap()
        }).collect();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
        while !(0..4).all(|worker| root.0.join(format!("ready-{}", worker)).exists()) {
            assert!(std::time::Instant::now() < deadline, "child writers did not become ready");
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        fs::write(root.0.join("start"), b"").unwrap();
        loop {
            assert_atomic_payload(&path, |tag| tag <= 128);
            if children.iter_mut().all(|child| child.try_wait().unwrap().is_some()) {
                break;
            }
        }
        for child in children {
            let output = child.wait_with_output().unwrap();
            assert!(output.status.success(), "child writer failed: {}{}",
                String::from_utf8_lossy(&output.stdout), String::from_utf8_lossy(&output.stderr));
        }
        let markers: Vec<_> = (0..4).map(|worker| root.0.join(format!("ready-{}", worker)))
            .chain([path, root.0.join("start")]).collect();
        assert_directory_entries(&root.0, &markers.iter().map(PathBuf::as_path).collect::<Vec<_>>());
    }

    #[test]
    fn atomic_rename_failure_preserves_target_and_removes_temporary() {
        let root = TestDir::new();
        let path = root.0.join("target");
        fs::create_dir(&path).unwrap();
        fs::write(path.join("existing"), b"committed").unwrap();
        assert!(write_atomic(&path, b"replacement").is_err());
        assert_eq!(fs::read(path.join("existing")).unwrap(), b"committed");
        assert_directory_entries(&root.0, &[&path]);
    }

    #[test]
    fn atomic_partial_write_failure_preserves_target_and_removes_temporary() {
        const CHILD_ROOT: &str = "FAST_DOCKER_UTIL_ATOMIC_LIMIT_ROOT";
        if let Some(root) = std::env::var_os(CHILD_ROOT) {
            let root = PathBuf::from(root);
            let path = root.join("state.json");
            // The file-size limit applies only to this child process. Force a
            // real partial write followed by EFBIG without exhausting storage.
            let limit = libc::rlimit { rlim_cur: 4096, rlim_max: 4096 };
            assert_eq!(unsafe { libc::setrlimit(libc::RLIMIT_FSIZE, &limit) }, 0);
            assert_ne!(unsafe { libc::signal(libc::SIGXFSZ, libc::SIG_IGN) }, libc::SIG_ERR);
            let error = write_atomic(&path, &atomic_payload(1)).unwrap_err();
            assert!(error.chain().any(|cause| cause.downcast_ref::<std::io::Error>()
                .is_some_and(|error| error.raw_os_error() == Some(libc::EFBIG))), "{:#}", error);
            assert_eq!(fs::read(&path).unwrap(), b"committed");
            assert_directory_entries(&root, &[&path]);
            return;
        }
        let root = TestDir::new();
        fs::write(root.0.join("state.json"), b"committed").unwrap();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "util::tests::atomic_partial_write_failure_preserves_target_and_removes_temporary", "--nocapture"])
            .env(CHILD_ROOT, &root.0).output().unwrap();
        assert!(output.status.success(), "write-failure child failed: {}{}",
            String::from_utf8_lossy(&output.stdout), String::from_utf8_lossy(&output.stderr));
        assert_eq!(fs::read(root.0.join("state.json")).unwrap(), b"committed");
        assert_directory_entries(&root.0, &[&root.0.join("state.json")]);
    }

    #[test]
    fn atomic_replacement_accepts_long_and_non_utf8_names_with_default_permissions() {
        use std::os::unix::ffi::OsStringExt;
        use std::os::unix::fs::PermissionsExt;
        let root = TestDir::new();
        let reference = root.0.join("reference");
        fs::write(&reference, b"same default mode").unwrap();
        let paths = [root.0.join(format!("{}.json", "x".repeat(240))),
            root.0.join(std::ffi::OsString::from_vec(b"state-\xff.json".to_vec()))];
        for path in &paths {
            write_atomic(path, b"complete").unwrap();
            assert_eq!(fs::read(path).unwrap(), b"complete");
            assert_eq!(fs::metadata(path).unwrap().permissions().mode(),
                fs::metadata(&reference).unwrap().permissions().mode());
        }
        assert_directory_entries(&root.0, &[&reference, &paths[0], &paths[1]]);
    }

    #[test]
    fn optional_json_only_treats_not_found_as_absence() {
        let root = TestDir::new();
        let path = root.0.join("state.json");
        assert_eq!(read_json_optional::<serde_json::Value>(&path).unwrap(), None);
        fs::write(&path, br#"{"status":"running"}"#).unwrap();
        assert_eq!(read_json_optional::<serde_json::Value>(&path).unwrap(),
            Some(serde_json::json!({"status": "running"})));
        fs::write(&path, b"{truncated").unwrap();
        let malformed = read_json_optional::<serde_json::Value>(&path).unwrap_err();
        assert!(malformed.downcast_ref::<crate::errdefs::StoreReadError>().is_some());
        assert_eq!(malformed.to_string(), format!("parse {}", path.display()));
        let unreadable = read_json_optional::<serde_json::Value>(&root.0).unwrap_err();
        assert!(unreadable.downcast_ref::<crate::errdefs::StoreReadError>().is_some());
        let required = read_json::<serde_json::Value>(&root.0.join("missing")).unwrap_err();
        assert!(required.downcast_ref::<crate::errdefs::StoreReadError>().is_some());
    }

    #[test]
    fn rfc3339_roundtrip() {
        let n = 1_700_000_000_123_456_789i128;
        let s = rfc3339(n);
        assert_eq!(s, "2023-11-14T22:13:20.123456789Z");
        assert_eq!(parse_rfc3339(&s), Some(n));
        assert_eq!(
            parse_rfc3339("2023-11-14T23:13:20+01:00"),
            Some(1_700_000_000_000_000_000)
        );
    }

    #[test]
    fn sizes() {
        assert_eq!(human_size(7_800_000), "7.8MB");
        assert_eq!(human_size(512), "512B");
        assert_eq!(human_size(123_456_789), "123MB");
        assert_eq!(parse_bytes("512m").unwrap(), 512 * 1024 * 1024);
        assert_eq!(parse_bytes("1g").unwrap(), 1024 * 1024 * 1024);
        assert_eq!(parse_bytes("1024").unwrap(), 1024);
        assert_eq!(human_bytes_binary(1536 * 1024), "1.5MiB");
    }

    #[test]
    fn go_precision_sizes() {
        // Values observed from the docker CLI (`go-units`) for the same byte counts.
        assert_eq!(human_size_prec(3_984_080, 4), "3.984MB");
        assert_eq!(human_size_prec(3_984_080, 3), "3.98MB");
        assert_eq!(human_size_prec(40_960, 4), "40.96kB");
        assert_eq!(human_size_prec(16_384, 3), "16.4kB");
        assert_eq!(human_size_prec(0, 4), "0B");
        assert_eq!(human_size_prec(512, 3), "512B");
        assert_eq!(human_size_prec(1_000_000, 4), "1MB");
        assert_eq!(human_size_prec(999_600, 3), "1e+03kB");
        assert_eq!(human_size_prec(123_456_789, 4), "123.5MB");
    }

    #[test]
    fn durations() {
        assert_eq!(human_duration(5), "5 seconds");
        assert_eq!(human_duration(90), "About a minute");
        assert_eq!(human_duration(7200), "2 hours");
    }
}

#[cfg(test)]
#[path = "bug_pbt/util_atomic.rs"]
mod bug_pbt_atomic;

#[cfg(test)]
#[path = "bug_pbt/util_g9.rs"]
pub(crate) mod bug_pbt_g9;
