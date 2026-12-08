use serde::{Deserialize, Serialize};
use std::io::{self, Read, Write};

pub const EXEC_PORT: u32 = 1024;
pub const API_PORT: u32 = 1025;
pub const FORWARD_PORT: u32 = 1026;

pub const POWEROFF: &str = "__vmpoweroff";

#[derive(Serialize, Deserialize, Debug, Default)]
pub struct ExecRequest {
    pub args: Vec<String>,
    pub tty: bool,
    pub cwd: String,
    pub env: Vec<String>,
    pub rows: u16,
    pub cols: u16,
}

#[derive(Debug, PartialEq)]
pub enum Frame {
    Stdin(Vec<u8>),
    StdinEof,
    Stdout(Vec<u8>),
    Stderr(Vec<u8>),
    Resize(u16, u16),
    Signal(i32),
    Exit(i32),
}

const STDIN: u8 = 0;
const STDIN_EOF: u8 = 1;
const STDOUT: u8 = 2;
const STDERR: u8 = 3;
const RESIZE: u8 = 4;
const SIGNAL: u8 = 5;
const EXIT: u8 = 6;

pub fn write_frame(w: &mut impl Write, f: &Frame) -> io::Result<()> {
    let (kind, body): (u8, Vec<u8>) = match f {
        Frame::Stdin(b) => (STDIN, b.clone()),
        Frame::StdinEof => (STDIN_EOF, Vec::new()),
        Frame::Stdout(b) => (STDOUT, b.clone()),
        Frame::Stderr(b) => (STDERR, b.clone()),
        Frame::Resize(r, c) => (RESIZE, [r.to_be_bytes(), c.to_be_bytes()].concat()),
        Frame::Signal(s) => (SIGNAL, s.to_be_bytes().to_vec()),
        Frame::Exit(c) => (EXIT, c.to_be_bytes().to_vec()),
    };
    let mut buf = Vec::with_capacity(5 + body.len());
    buf.push(kind);
    buf.extend_from_slice(&(body.len() as u32).to_be_bytes());
    buf.extend_from_slice(&body);
    w.write_all(&buf)?;
    w.flush()
}

pub fn read_frame(r: &mut impl Read) -> io::Result<Option<Frame>> {
    let mut head = [0u8; 5];
    match r.read_exact(&mut head) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e),
    }
    let len = u32::from_be_bytes([head[1], head[2], head[3], head[4]]) as usize;
    let mut body = vec![0u8; len];
    r.read_exact(&mut body)?;
    let short = || io::Error::new(io::ErrorKind::InvalidData, "short frame");
    let int = |b: &[u8]| -> io::Result<i32> { Ok(i32::from_be_bytes(b.try_into().map_err(|_| short())?)) };
    Ok(Some(match head[0] {
        STDIN => Frame::Stdin(body),
        STDIN_EOF => Frame::StdinEof,
        STDOUT => Frame::Stdout(body),
        STDERR => Frame::Stderr(body),
        RESIZE if len == 4 => Frame::Resize(u16::from_be_bytes([body[0], body[1]]), u16::from_be_bytes([body[2], body[3]])),
        SIGNAL => Frame::Signal(int(&body)?),
        EXIT => Frame::Exit(int(&body)?),
        _ => return Err(short()),
    }))
}

#[cfg(target_os = "linux")]
pub fn read_line(r: &mut impl Read) -> io::Result<String> {
    let mut out = Vec::new();
    let mut b = [0u8; 1];
    loop {
        if r.read(&mut b)? == 0 {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "connection closed before header"));
        }
        if b[0] == b'\n' {
            return String::from_utf8(out).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e));
        }
        out.push(b[0]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frames_round_trip() {
        let frames = vec![
            Frame::Stdin(b"in".to_vec()),
            Frame::StdinEof,
            Frame::Stdout(b"out".to_vec()),
            Frame::Stderr(Vec::new()),
            Frame::Resize(24, 80),
            Frame::Signal(2),
            Frame::Exit(-1),
        ];
        let mut buf = Vec::new();
        for f in &frames {
            write_frame(&mut buf, f).unwrap();
        }
        let mut r = &buf[..];
        let mut got = Vec::new();
        while let Some(f) = read_frame(&mut r).unwrap() {
            got.push(f);
        }
        assert_eq!(got, frames);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn header_line_stops_at_newline() {
        let mut r = &b"8080\nrest"[..];
        assert_eq!(read_line(&mut r).unwrap(), "8080");
        assert_eq!(r, b"rest");
    }
}
