use crate::hpack::{self, Header};
use anyhow::{anyhow, bail, Result};
use std::collections::HashMap;
use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Condvar, Mutex};

pub const PREFACE: &[u8] = b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n";

const DATA: u8 = 0;
const HEADERS: u8 = 1;
const RST_STREAM: u8 = 3;
const SETTINGS: u8 = 4;
const PING: u8 = 6;
const GOAWAY: u8 = 7;
const WINDOW_UPDATE: u8 = 8;
const CONTINUATION: u8 = 9;

const END_STREAM: u8 = 0x1;
const ACK: u8 = 0x1;
const END_HEADERS: u8 = 0x4;
const PADDED: u8 = 0x8;
const PRIORITY: u8 = 0x20;

const RECV_WINDOW: u32 = 4 << 20;
const MAX_FRAME_LIMIT: usize = 1 << 24;

pub const UNKNOWN: u32 = 2;
pub const NOT_FOUND: u32 = 5;
pub const UNIMPLEMENTED: u32 = 12;
pub const UNAVAILABLE: u32 = 14;

#[derive(Debug)]
pub struct Status {
    pub code: u32,
    pub message: String,
}

impl std::fmt::Display for Status {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        write!(f, "rpc error: code = {} desc = {}", self.code, self.message)
    }
}

impl std::error::Error for Status {}

pub fn status_code(e: &anyhow::Error) -> Option<u32> {
    e.downcast_ref::<Status>().map(|s| s.code)
}

enum Event {
    Headers(Vec<Header>, bool),
    Data(Vec<u8>, bool, u32),
    Reset(u32),
}

struct Windows {
    conn: i64,
    streams: HashMap<u32, i64>,
    initial: i64,
}

pub struct Conn {
    w: Mutex<UnixStream>,
    win: Mutex<Windows>,
    cv: Condvar,
    streams: Mutex<HashMap<u32, Sender<Event>>>,
    next_id: Mutex<u32>,
    max_frame: AtomicUsize,
    closed: AtomicBool,
}

pub struct Stream {
    pub id: u32,
    conn: Arc<Conn>,
    rx: Receiver<Event>,
    buf: Vec<u8>,
    unacked: u32,
    remote_closed: bool,
    server: bool,
    sent_headers: AtomicBool,
    pub headers: Vec<Header>,
    trailers: Vec<Header>,
}

fn write_frame(w: &mut UnixStream, kind: u8, flags: u8, id: u32, payload: &[u8]) -> Result<()> {
    let n = payload.len();
    let mut f = Vec::with_capacity(9 + n);
    f.extend_from_slice(&[(n >> 16) as u8, (n >> 8) as u8, n as u8, kind, flags]);
    f.extend_from_slice(&(id & 0x7fff_ffff).to_be_bytes());
    f.extend_from_slice(payload);
    w.write_all(&f)?;
    Ok(())
}

fn read_frame(r: &mut dyn Read) -> Result<(u8, u8, u32, Vec<u8>)> {
    let mut h = [0u8; 9];
    r.read_exact(&mut h)?;
    let len = ((h[0] as usize) << 16) | ((h[1] as usize) << 8) | h[2] as usize;
    if len > MAX_FRAME_LIMIT {
        bail!("http2: frame of {} bytes exceeds limit", len);
    }
    let id = u32::from_be_bytes([h[5], h[6], h[7], h[8]]) & 0x7fff_ffff;
    let mut p = vec![0u8; len];
    r.read_exact(&mut p)?;
    Ok((h[3], h[4], id, p))
}

fn strip_padding(flags: u8, p: &mut Vec<u8>) -> Result<()> {
    if flags & PADDED != 0 {
        let pad = *p.first().ok_or_else(|| anyhow!("http2: bad padding"))? as usize;
        if pad + 1 > p.len() {
            bail!("http2: bad padding");
        }
        p.truncate(p.len() - pad);
        p.remove(0);
    }
    Ok(())
}

fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            let digit = |c: u8| (c as char).to_digit(16);
            if let (Some(high), Some(low)) = (digit(b[i + 1]), digit(b[i + 2])) {
                out.push((high << 4 | low) as u8);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).to_string()
}

fn percent_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for &c in s.as_bytes() {
        if (0x20..0x7f).contains(&c) && c != b'%' {
            out.push(c as char);
        } else {
            out.push_str(&format!("%{:02X}", c));
        }
    }
    out
}

impl Conn {
    fn new(w: UnixStream, first_id: u32) -> Arc<Conn> {
        Arc::new(Conn {
            w: Mutex::new(w),
            win: Mutex::new(Windows { conn: 65535, streams: HashMap::new(), initial: 65535 }),
            cv: Condvar::new(),
            streams: Mutex::new(HashMap::new()),
            next_id: Mutex::new(first_id),
            max_frame: AtomicUsize::new(16384),
            closed: AtomicBool::new(false),
        })
    }

    fn frame(&self, kind: u8, flags: u8, id: u32, payload: &[u8]) -> Result<()> {
        if self.closed.load(Ordering::SeqCst) {
            bail!("http2: connection closed");
        }
        let mut w = self.w.lock().unwrap();
        write_frame(&mut w, kind, flags, id, payload)
    }

    fn send_settings(&self) -> Result<()> {
        let mut s = Vec::new();
        s.extend_from_slice(&4u16.to_be_bytes());
        s.extend_from_slice(&RECV_WINDOW.to_be_bytes());
        self.frame(SETTINGS, 0, 0, &s)?;
        self.frame(WINDOW_UPDATE, 0, 0, &(RECV_WINDOW - 65535).to_be_bytes())
    }

    fn send_headers(&self, id: u32, headers: &[(&str, &str)], end: bool) -> Result<()> {
        let block = hpack::encode(headers);
        let max = self.max_frame.load(Ordering::SeqCst);
        if self.closed.load(Ordering::SeqCst) {
            bail!("http2: connection closed");
        }
        let mut w = self.w.lock().unwrap();
        let chunks: Vec<&[u8]> = if block.is_empty() { vec![&block[..]] } else { block.chunks(max).collect() };
        for (i, c) in chunks.iter().enumerate() {
            let last = i + 1 == chunks.len();
            let mut flags = if last { END_HEADERS } else { 0 };
            if i == 0 && end {
                flags |= END_STREAM;
            }
            write_frame(&mut w, if i == 0 { HEADERS } else { CONTINUATION }, flags, id, c)?;
        }
        Ok(())
    }

    fn send_data(&self, id: u32, data: &[u8], end: bool) -> Result<()> {
        let mut sent = 0;
        while sent < data.len() {
            let n = {
                let mut win = self.win.lock().unwrap();
                loop {
                    if self.closed.load(Ordering::SeqCst) {
                        bail!("http2: connection closed");
                    }
                    let Some(&sw) = win.streams.get(&id) else {
                        bail!("http2: stream {} is closed", id);
                    };
                    let avail = win.conn.min(sw).min(self.max_frame.load(Ordering::SeqCst) as i64).min((data.len() - sent) as i64);
                    if avail > 0 {
                        win.conn -= avail;
                        *win.streams.get_mut(&id).unwrap() -= avail;
                        break avail as usize;
                    }
                    win = self.cv.wait(win).unwrap();
                }
            };
            let last = sent + n == data.len();
            self.frame(DATA, if end && last { END_STREAM } else { 0 }, id, &data[sent..sent + n])?;
            sent += n;
        }
        if data.is_empty() && end {
            self.frame(DATA, END_STREAM, id, &[])?;
        }
        Ok(())
    }

    fn register(&self, id: u32) -> Receiver<Event> {
        let (tx, rx) = mpsc::channel();
        self.streams.lock().unwrap().insert(id, tx);
        let mut win = self.win.lock().unwrap();
        let initial = win.initial;
        win.streams.insert(id, initial);
        rx
    }

    fn forget(&self, id: u32) {
        self.streams.lock().unwrap().remove(&id);
        self.win.lock().unwrap().streams.remove(&id);
    }

    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst)
    }

    fn close(&self) {
        self.closed.store(true, Ordering::SeqCst);
        self.streams.lock().unwrap().clear();
        let _ = self.w.lock().unwrap().shutdown(std::net::Shutdown::Both);
        let _guard = self.win.lock().unwrap();
        self.cv.notify_all();
    }

    fn deliver(&self, id: u32, ev: Event) {
        let tx = self.streams.lock().unwrap().get(&id).cloned();
        if let Some(tx) = tx {
            let _ = tx.send(ev);
        }
    }

    fn run(self: &Arc<Self>, r: &mut dyn Read, accept: Option<&(dyn Fn(Stream) + Sync)>) -> Result<()> {
        let mut dec = hpack::Decoder::default();
        let mut partial: Option<(u32, u8, Vec<u8>)> = None;
        let mut last_accepted = 0u32;
        loop {
            let (kind, flags, id, mut p) = read_frame(r)?;
            if let Some((pid, _, _)) = &partial {
                if kind != CONTINUATION || id != *pid {
                    bail!("http2: expected CONTINUATION");
                }
            }
            match kind {
                DATA => {
                    let n = p.len() as u32;
                    strip_padding(flags, &mut p)?;
                    let end = flags & END_STREAM != 0;
                    if n > 0 {
                        self.frame(WINDOW_UPDATE, 0, 0, &n.to_be_bytes())?;
                    }
                    self.deliver(id, Event::Data(p, end, n));
                }
                HEADERS | CONTINUATION => {
                    let (sid, hflags, mut block) = match partial.take() {
                        Some((sid, f, mut b)) => {
                            b.extend_from_slice(&p);
                            (sid, f, b)
                        }
                        None => {
                            strip_padding(flags, &mut p)?;
                            if flags & PRIORITY != 0 {
                                if p.len() < 5 {
                                    bail!("http2: bad priority");
                                }
                                p.drain(..5);
                            }
                            (id, flags, p)
                        }
                    };
                    if flags & END_HEADERS == 0 {
                        partial = Some((sid, hflags, std::mem::take(&mut block)));
                        continue;
                    }
                    let headers = dec.decode(&block)?;
                    let end = hflags & END_STREAM != 0;
                    let known = self.streams.lock().unwrap().contains_key(&sid);
                    match accept {
                        Some(f) if !known && sid % 2 == 1 && sid > last_accepted => {
                            last_accepted = sid;
                            let rx = self.register(sid);
                            let s = Stream {
                                id: sid,
                                conn: self.clone(),
                                rx,
                                buf: Vec::new(),
                                unacked: 0,
                                remote_closed: end,
                                server: true,
                                sent_headers: AtomicBool::new(false),
                                headers,
                                trailers: Vec::new(),
                            };
                            f(s);
                        }
                        _ => self.deliver(sid, Event::Headers(headers, end)),
                    }
                }
                RST_STREAM => {
                    let code = if p.len() >= 4 { u32::from_be_bytes([p[0], p[1], p[2], p[3]]) } else { 0 };
                    self.deliver(id, Event::Reset(code));
                    self.forget(id);
                    self.cv.notify_all();
                }
                SETTINGS if flags & ACK == 0 => {
                    for s in p.chunks(6) {
                        if s.len() < 6 {
                            break;
                        }
                        let v = u32::from_be_bytes([s[2], s[3], s[4], s[5]]);
                        match u16::from_be_bytes([s[0], s[1]]) {
                            4 => {
                                let mut win = self.win.lock().unwrap();
                                let delta = v as i64 - win.initial;
                                win.initial = v as i64;
                                for w in win.streams.values_mut() {
                                    *w += delta;
                                }
                                self.cv.notify_all();
                            }
                            5 => self.max_frame.store((v as usize).clamp(16384, MAX_FRAME_LIMIT), Ordering::SeqCst),
                            _ => {}
                        }
                    }
                    self.frame(SETTINGS, ACK, 0, &[])?;
                }
                PING if flags & ACK == 0 => self.frame(PING, ACK, 0, &p)?,
                GOAWAY => return Ok(()),
                WINDOW_UPDATE if p.len() >= 4 => {
                    let inc = (u32::from_be_bytes([p[0], p[1], p[2], p[3]]) & 0x7fff_ffff) as i64;
                    let mut win = self.win.lock().unwrap();
                    if id == 0 {
                        win.conn += inc;
                    } else if let Some(w) = win.streams.get_mut(&id) {
                        *w += inc;
                    }
                    self.cv.notify_all();
                }
                _ => {}
            }
        }
    }

    pub fn call(self: &Arc<Self>, path: &str, metadata: &[(&str, &str)]) -> Result<Stream> {
        let id = {
            let mut n = self.next_id.lock().unwrap();
            let id = *n;
            *n += 2;
            id
        };
        let rx = self.register(id);
        let mut h: Vec<(&str, &str)> = vec![(":method", "POST"), (":scheme", "http"), (":path", path), (":authority", "localhost"), ("content-type", "application/grpc"), ("te", "trailers"), ("user-agent", "grpc-fast-docker")];
        h.extend_from_slice(metadata);
        let s = Stream { id, conn: self.clone(), rx, buf: Vec::new(), unacked: 0, remote_closed: false, server: false, sent_headers: AtomicBool::new(true), headers: Vec::new(), trailers: Vec::new() };
        self.send_headers(id, &h, false)?;
        Ok(s)
    }

    pub fn unary(self: &Arc<Self>, path: &str, metadata: &[(&str, &str)], req: &[u8]) -> Result<Vec<u8>> {
        let mut s = self.call(path, metadata)?;
        s.send(req)?;
        s.close_send()?;
        let resp = s.recv()?.ok_or_else(|| anyhow!("{}: empty response", path))?;
        while s.recv()?.is_some() {}
        Ok(resp)
    }
}

impl Stream {
    pub fn path(&self) -> &str {
        self.header(":path").unwrap_or("")
    }

    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(k, _)| k == name).map(|(_, v)| v.as_str())
    }

    pub fn recv(&mut self) -> Result<Option<Vec<u8>>> {
        loop {
            if self.buf.len() >= 5 {
                let n = u32::from_be_bytes([self.buf[1], self.buf[2], self.buf[3], self.buf[4]]) as usize;
                if self.buf.len() >= 5 + n {
                    if self.buf[0] != 0 {
                        bail!("grpc: compressed messages are not supported");
                    }
                    let msg = self.buf[5..5 + n].to_vec();
                    self.buf.drain(..5 + n);
                    return Ok(Some(msg));
                }
            }
            if self.remote_closed {
                if !self.buf.is_empty() {
                    bail!("grpc: truncated message");
                }
                if !self.server {
                    let get = |k: &str| self.trailers.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone());
                    let code: u32 = get("grpc-status").and_then(|c| c.parse().ok()).ok_or_else(|| anyhow!("grpc: stream ended without status"))?;
                    if code != 0 {
                        return Err(Status { code, message: percent_decode(&get("grpc-message").unwrap_or_default()) }.into());
                    }
                }
                return Ok(None);
            }
            match self.rx.recv() {
                Ok(Event::Data(d, end, n)) => {
                    self.buf.extend_from_slice(&d);
                    self.remote_closed = end;
                    self.unacked += n;
                    if !end && self.unacked >= RECV_WINDOW / 4 {
                        let _ = self.conn.frame(WINDOW_UPDATE, 0, self.id, &self.unacked.to_be_bytes());
                        self.unacked = 0;
                    }
                }
                Ok(Event::Headers(h, end)) => {
                    if end {
                        if self.headers.is_empty() {
                            self.headers = h.clone();
                        }
                        self.trailers = h;
                    } else {
                        self.headers = h;
                    }
                    self.remote_closed = end;
                }
                Ok(Event::Reset(code)) => return Err(Status { code: if code == 8 { 1 } else { UNAVAILABLE }, message: format!("stream reset with code {}", code) }.into()),
                Err(_) => return Err(Status { code: UNAVAILABLE, message: "connection closed".into() }.into()),
            }
        }
    }

    fn ensure_headers(&self) -> Result<()> {
        if self.server && !self.sent_headers.swap(true, Ordering::SeqCst) {
            self.conn.send_headers(self.id, &[(":status", "200"), ("content-type", "application/grpc")], false)?;
        }
        Ok(())
    }

    pub fn send(&self, msg: &[u8]) -> Result<()> {
        self.ensure_headers()?;
        let mut b = Vec::with_capacity(5 + msg.len());
        b.push(0);
        b.extend_from_slice(&(msg.len() as u32).to_be_bytes());
        b.extend_from_slice(msg);
        self.conn.send_data(self.id, &b, false)
    }

    pub fn close_send(&self) -> Result<()> {
        self.conn.send_data(self.id, &[], true)
    }

    pub fn finish(&self, code: u32, message: &str) -> Result<()> {
        let code_s = code.to_string();
        let msg = percent_encode(message);
        let mut h: Vec<(&str, &str)> = Vec::new();
        if !self.sent_headers.swap(true, Ordering::SeqCst) {
            h.push((":status", "200"));
            h.push(("content-type", "application/grpc"));
        }
        h.push(("grpc-status", &code_s));
        if !message.is_empty() {
            h.push(("grpc-message", &msg));
        }
        self.conn.send_headers(self.id, &h, true)
    }

    pub fn is_closed(&self) -> bool {
        self.conn.is_closed()
    }

    pub fn writer(&self) -> StreamWriter {
        StreamWriter { id: self.id, conn: self.conn.clone() }
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        if !self.remote_closed && !self.conn.is_closed() {
            let _ = self.conn.frame(RST_STREAM, 0, self.id, &8u32.to_be_bytes());
        }
        self.conn.forget(self.id);
    }
}

#[derive(Clone)]
pub struct StreamWriter {
    id: u32,
    conn: Arc<Conn>,
}

impl StreamWriter {
    pub fn send(&self, msg: &[u8]) -> Result<()> {
        let mut b = Vec::with_capacity(5 + msg.len());
        b.push(0);
        b.extend_from_slice(&(msg.len() as u32).to_be_bytes());
        b.extend_from_slice(msg);
        self.conn.send_data(self.id, &b, false)
    }

    pub fn close_send(&self) -> Result<()> {
        self.conn.send_data(self.id, &[], true)
    }
}

pub fn serve(mut r: Box<dyn Read + Send>, w: UnixStream, handler: Arc<dyn Fn(Stream) + Send + Sync>) -> Result<()> {
    let mut pre = [0u8; 24];
    r.read_exact(&mut pre)?;
    if pre != PREFACE {
        bail!("http2: bad client preface");
    }
    let conn = Conn::new(w, 2);
    conn.send_settings()?;
    let accept = move |s: Stream| {
        let h = handler.clone();
        std::thread::spawn(move || h(s));
    };
    let res = conn.run(&mut *r, Some(&accept));
    conn.close();
    res
}

pub fn client(w: UnixStream) -> Result<Arc<Conn>> {
    let conn = Conn::new(w, 1);
    conn.w.lock().unwrap().write_all(PREFACE)?;
    conn.send_settings()?;
    Ok(conn)
}

pub fn run_client(conn: &Arc<Conn>, mut r: Box<dyn Read + Send>) -> Result<()> {
    let res = conn.run(&mut *r, None);
    conn.close();
    res
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    #[test]
    fn unread_stream_data_is_bounded_by_the_window() {
        const MESSAGE: usize = 32 * 1024;
        const MESSAGES: usize = 640;
        let (server_end, client_end) = UnixStream::pair().unwrap();
        let (go_tx, go_rx) = mpsc::channel::<()>();
        let go = Mutex::new(go_rx);
        let handler = move |mut s: Stream| {
            if s.path() == "/slow" {
                go.lock().unwrap().recv().unwrap();
            }
            let mut sum = Sha256Sum::default();
            while let Some(m) = s.recv().unwrap() {
                sum.add(&m);
            }
            s.send(&sum.done()).unwrap();
            s.finish(0, "").unwrap();
        };
        let r = Box::new(server_end.try_clone().unwrap());
        std::thread::spawn(move || {
            let mut r = r;
            r.read_exact(&mut [0u8; PREFACE.len()]).unwrap();
            let conn = Conn::new(server_end, 2);
            conn.send_settings().unwrap();
            let handler = Arc::new(handler);
            let accept = move |s: Stream| {
                let h = handler.clone();
                std::thread::spawn(move || h(s));
            };
            let _ = conn.run(&mut *r, Some(&accept));
        });
        let conn = client(client_end.try_clone().unwrap()).unwrap();
        let running = conn.clone();
        std::thread::spawn(move || run_client(&running, Box::new(client_end)));

        let mut slow = conn.call("/slow", &[]).unwrap();
        let w = slow.writer();
        let sent = Arc::new(AtomicUsize::new(0));
        let progress = sent.clone();
        let sender = std::thread::spawn(move || {
            let mut sum = Sha256Sum::default();
            for i in 0..MESSAGES {
                let m: Vec<u8> = (0..MESSAGE).map(|j| (i * 31 + j) as u8).collect();
                w.send(&m).unwrap();
                sum.add(&m);
                progress.fetch_add(MESSAGE, Ordering::SeqCst);
            }
            w.close_send().unwrap();
            sum.done()
        });
        let deadline = Instant::now() + Duration::from_secs(20);
        let mut last = usize::MAX;
        while last != sent.load(Ordering::SeqCst) || last == 0 {
            assert!(Instant::now() < deadline, "sender neither stalled nor finished");
            last = sent.load(Ordering::SeqCst);
            std::thread::sleep(Duration::from_millis(300));
        }
        assert!(last <= RECV_WINDOW as usize, "{} bytes accepted for a stream nobody reads", last);

        let mut one = Sha256Sum::default();
        one.add(b"other stream");
        assert_eq!(conn.unary("/fast", &[], b"other stream").unwrap(), one.done());

        go_tx.send(()).unwrap();
        assert_eq!(slow.recv().unwrap().unwrap(), sender.join().unwrap());
        assert_eq!(sent.load(Ordering::SeqCst), MESSAGE * MESSAGES);
    }

    #[derive(Default)]
    struct Sha256Sum(sha2::Sha256);

    impl Sha256Sum {
        fn add(&mut self, m: &[u8]) {
            use sha2::Digest;
            self.0.update((m.len() as u64).to_le_bytes());
            self.0.update(m);
        }
        fn done(self) -> Vec<u8> {
            use sha2::Digest;
            self.0.finalize().to_vec()
        }
    }
}

#[cfg(test)]
#[path = "bug_pbt/h2_g9.rs"]
pub(crate) mod bug_pbt_g9;

#[cfg(test)]
#[path = "bug_pbt/h2_wire.rs"]
mod bug_pbt_wire;
