//! Support for the memory properties (tests/bug_pbt/bugs/G-53.json): large
//! objects that cost no disk space, and the peak resident memory of a call.

use super::*;
use sha2::{Digest, Sha256};
use std::io::{Read, Seek, SeekFrom, Write};

pub(crate) fn digest(r: &mut impl Read) -> String {
    let mut h = Sha256::new();
    let mut buf = vec![0u8; 1 << 16];
    loop {
        match r.read(&mut buf).unwrap() {
            0 => return hex::encode(h.finalize()),
            n => h.update(&buf[..n]),
        }
    }
}

/// A file of `len` bytes, holes but for a marked tail; returns its digest.
pub(crate) fn sparse_file(path: &Path, len: u64, seed: u8) -> String {
    let mut f = fs::File::create(path).unwrap();
    f.set_len(len).unwrap();
    let tail: Vec<u8> = (0..len.min(1000)).map(|i| seed ^ i as u8).collect();
    f.seek(SeekFrom::Start(len - tail.len() as u64)).unwrap();
    f.write_all(&tail).unwrap();
    digest(&mut fs::File::open(path).unwrap())
}

fn status(field: &str) -> u64 {
    let text = fs::read_to_string("/proc/self/status").unwrap();
    let line = text.lines().find_map(|l| l.strip_prefix(field)).unwrap();
    line.split_whitespace().next().unwrap().parse::<u64>().unwrap() << 10
}

/// How far `body` raises this process's resident memory above its value before
/// the call (proc(5): writing 5 to clear_refs resets VmHWM).
pub(crate) fn peak_growth(body: impl FnOnce()) -> u64 {
    fs::write("/proc/self/clear_refs", "5").unwrap();
    let before = status("VmRSS:");
    body();
    status("VmHWM:").saturating_sub(before)
}
