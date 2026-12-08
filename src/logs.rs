use crate::util;
use anyhow::Result;
use std::fs;
use std::io::{BufRead, BufReader, Seek, SeekFrom, Write};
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

pub fn read(
    path: &PathBuf,
    opts: &ReadOpts,
    mut alive: impl FnMut() -> bool,
    mut sink: impl FnMut(&Entry, &[u8]) -> bool,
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
    let mut ino = file.metadata().map(|m| m.ino()).unwrap_or(0);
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
                out.extend_from_slice(e.attrs.iter().map(|(k, v)| format!("{}={}", k, v)).collect::<Vec<_>>().join(",").as_bytes());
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
    let mut partial = pending;
    let mut idle_after_dead = 0;
    loop {
        let mut chunk = String::new();
        let n = reader.read_line(&mut chunk)?;
        if n > 0 {
            partial.push_str(&chunk);
            if partial.ends_with('\n') {
                if let Some(e) = parse_line(&partial) {
                    if !emit(&e, &mut sink) {
                        return Ok(());
                    }
                }
                partial.clear();
            }
            continue;
        }
        if !alive() {
            idle_after_dead += 1;
            if idle_after_dead > 2 {
                return Ok(());
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
        if let Ok(md) = fs::metadata(path) {
            if md.ino() != ino {
                if let Ok(f) = fs::File::open(path) {
                    ino = md.ino();
                    reader = BufReader::new(f);
                    partial.clear();
                    continue;
                }
            }
        }
        let pos = reader.stream_position()?;
        reader.seek(SeekFrom::Start(pos))?;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn write_and_read() {
        let dir = std::env::temp_dir().join(format!("fdock-logtest-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let p = dir.join("x.log");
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
        fs::remove_dir_all(&dir).unwrap();
    }
}
