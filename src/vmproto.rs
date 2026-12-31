use crate::context::Endpoint;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::io::{self, Read, Write};

pub const EXEC_PORT: u32 = 1024;
pub const API_PORT: u32 = 1025;
pub const FORWARD_PORT: u32 = 1026;
pub const HOST_CONNECT_PORT: u32 = 1027;
pub const HOST_DNS_PORT: u32 = 1028;
pub const MEMORY_PORT: u32 = 1029;

pub const HOST_SHARES: [(&str, &str); 2] = [("var-folders", "/private/var/folders"), ("tmp", "/private/tmp")];
pub const DNS_OVER_UDP: u8 = b'u';
pub const DNS_OVER_TCP: u8 = b't';

pub const CLIENT_ONLY_ENV: &[&str] = &["PATH", "HOME", "TMPDIR", "SHELL", "PWD", "OLDPWD", "USER", "LOGNAME"];

pub const POWEROFF: &str = "__vmpoweroff";
pub const POWEROFF_IF_IDLE: &str = "__vmpoweroffifidle";
pub const POWERING_OFF: &str = "powering off";
pub const ENDPOINT_COMMAND: &str = "__endpoint";

#[derive(Serialize, Deserialize, Debug, Default)]
pub struct ExecRequest {
    pub args: Vec<String>,
    pub tty: bool,
    pub cwd: String,
    pub env: Vec<String>,
    #[serde(default)]
    pub client_only_env: BTreeMap<String, String>,
    pub rows: u16,
    pub cols: u16,
    #[serde(default)]
    pub endpoint: Option<Endpoint>,
    #[serde(default)]
    pub tunnel: Option<Tunnel>,
}

#[derive(Serialize, Deserialize, Debug)]
pub struct Tunnel {
    pub key: String,
    pub error: Option<String>,
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq)]
pub struct GuestMemory {
    pub available: u64,
    pub ballooned: u64,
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
    Dial(String),
}

const STDIN: u8 = 0;
const STDIN_EOF: u8 = 1;
const STDOUT: u8 = 2;
const STDERR: u8 = 3;
const RESIZE: u8 = 4;
const SIGNAL: u8 = 5;
const EXIT: u8 = 6;
const DIAL: u8 = 7;

pub fn write_frame(w: &mut impl Write, f: &Frame) -> io::Result<()> {
    let (kind, body): (u8, Vec<u8>) = match f {
        Frame::Stdin(b) => (STDIN, b.clone()),
        Frame::StdinEof => (STDIN_EOF, Vec::new()),
        Frame::Stdout(b) => (STDOUT, b.clone()),
        Frame::Stderr(b) => (STDERR, b.clone()),
        Frame::Resize(r, c) => (RESIZE, [r.to_be_bytes(), c.to_be_bytes()].concat()),
        Frame::Signal(s) => (SIGNAL, s.to_be_bytes().to_vec()),
        Frame::Exit(c) => (EXIT, c.to_be_bytes().to_vec()),
        Frame::Dial(key) => (DIAL, key.clone().into_bytes()),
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
        DIAL => Frame::Dial(String::from_utf8(body).map_err(|_| short())?),
        _ => return Err(short()),
    }))
}

pub fn write_message(w: &mut impl Write, message: &[u8]) -> io::Result<()> {
    let len = u16::try_from(message.len()).map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "message over 65535 bytes"))?;
    w.write_all(&[&len.to_be_bytes()[..], message].concat())
}

pub fn read_message(r: &mut impl Read) -> io::Result<Vec<u8>> {
    let mut len = [0u8; 2];
    r.read_exact(&mut len)?;
    let mut message = vec![0u8; u16::from_be_bytes(len) as usize];
    r.read_exact(&mut message)?;
    Ok(message)
}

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


    #[derive(Clone, Copy)]
    enum WriteAction {
        Accept(usize),
        Error(io::ErrorKind),
    }

    #[derive(Clone, Default)]
    struct ScriptedWriter {
        actions: std::collections::VecDeque<WriteAction>,
        output: Vec<u8>,
        requests: Vec<usize>,
        flushes: usize,
        flush_error: Option<io::ErrorKind>,
    }

    impl Write for ScriptedWriter {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.requests.push(buf.len());
            let n = match self.actions.pop_front() {
                Some(WriteAction::Accept(n)) => n.min(buf.len()),
                Some(WriteAction::Error(kind)) => return Err(io::Error::new(kind, "scripted write error")),
                None => buf.len(),
            };
            self.output.extend_from_slice(&buf[..n]);
            Ok(n)
        }

        fn flush(&mut self) -> io::Result<()> {
            self.flushes += 1;
            match self.flush_error {
                Some(kind) => Err(io::Error::new(kind, "scripted flush error")),
                None => Ok(()),
            }
        }
    }

    // Keep the standard library's write_all behavior in ScriptedWriter while
    // recording whether write_frame submits the complete frame in one call.
    #[derive(Clone, Default)]
    struct RecordingWriter {
        inner: ScriptedWriter,
        write_all_lengths: Vec<usize>,
    }

    impl Write for RecordingWriter {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.inner.write(buf)
        }

        fn write_all(&mut self, buf: &[u8]) -> io::Result<()> {
            self.write_all_lengths.push(buf.len());
            self.inner.write_all(buf)
        }

        fn flush(&mut self) -> io::Result<()> {
            self.inner.flush()
        }
    }

    fn assert_frame_write(frame: &Frame, wire: &[u8], actions: &[WriteAction], flush_error: Option<io::ErrorKind>) {
        let mut actual = RecordingWriter {
            inner: ScriptedWriter { actions: actions.iter().copied().collect(), flush_error, ..Default::default() },
            ..Default::default()
        };
        let mut expected = actual.clone();
        let expected_result = expected.write_all(wire).and_then(|()| expected.flush());
        let actual_result = write_frame(&mut actual, frame);
        let result = |r: io::Result<()>| r.map_err(|e| (e.kind(), e.to_string()));
        assert_eq!(result(actual_result), result(expected_result));
        assert_eq!(actual.inner.output, expected.inner.output);
        assert_eq!(actual.inner.requests, expected.inner.requests);
        assert_eq!(actual.write_all_lengths, vec![wire.len()]);
        assert_eq!(actual.inner.flushes, expected.inner.flushes);
    }

    #[test]
    fn frame_control_wire_format_and_integer_boundaries() {
        let cases: Vec<(Frame, Vec<u8>)> = vec![
            (Frame::StdinEof, vec![1, 0, 0, 0, 0]),
            (Frame::Resize(0, 0), vec![4, 0, 0, 0, 4, 0, 0, 0, 0]),
            (Frame::Resize(u16::MAX, u16::MAX), vec![4, 0, 0, 0, 4, 255, 255, 255, 255]),
            (Frame::Resize(0x1234, 0xabcd), vec![4, 0, 0, 0, 4, 0x12, 0x34, 0xab, 0xcd]),
            (Frame::Signal(i32::MIN), vec![5, 0, 0, 0, 4, 128, 0, 0, 0]),
            (Frame::Signal(-1), vec![5, 0, 0, 0, 4, 255, 255, 255, 255]),
            (Frame::Signal(0), vec![5, 0, 0, 0, 4, 0, 0, 0, 0]),
            (Frame::Signal(i32::MAX), vec![5, 0, 0, 0, 4, 127, 255, 255, 255]),
            (Frame::Exit(i32::MIN), vec![6, 0, 0, 0, 4, 128, 0, 0, 0]),
            (Frame::Exit(-1), vec![6, 0, 0, 0, 4, 255, 255, 255, 255]),
            (Frame::Exit(0), vec![6, 0, 0, 0, 4, 0, 0, 0, 0]),
            (Frame::Exit(i32::MAX), vec![6, 0, 0, 0, 4, 127, 255, 255, 255]),
        ];
        for (frame, wire) in cases {
            assert_frame_write(&frame, &wire, &[], None);
        }
    }

    #[test]
    fn frame_data_wire_format_and_length_boundaries() {
        let sizes = [
            (0, [0, 0, 0, 0]),
            (1, [0, 0, 0, 1]),
            (255, [0, 0, 0, 255]),
            (256, [0, 0, 1, 0]),
            (65535, [0, 0, 255, 255]),
            (65536, [0, 1, 0, 0]),
            (1048576, [0, 16, 0, 0]),
        ];
        for (size, length) in sizes {
            let data: Vec<u8> = (0..size).map(|i| (i % 256) as u8).collect();
            for (kind, frame) in [(0, Frame::Stdin(data.clone())), (2, Frame::Stdout(data.clone())), (3, Frame::Stderr(data.clone()))] {
                let mut wire = vec![kind];
                wire.extend_from_slice(&length);
                wire.extend_from_slice(&data);
                assert_frame_write(&frame, &wire, &[], None);
            }
        }
    }

    #[test]
    fn frame_write_handles_partial_writes() {
        let frame = Frame::Stdout(b"test".to_vec());
        let wire = b"\x02\0\0\0\x04test";
        for limit in 1..=wire.len() {
            assert_frame_write(&frame, wire, &vec![WriteAction::Accept(limit); wire.len()], None);
        }
    }

    #[test]
    fn frame_write_retries_interrupted_writes() {
        let actions = [
            WriteAction::Error(io::ErrorKind::Interrupted),
            WriteAction::Accept(2),
            WriteAction::Error(io::ErrorKind::Interrupted),
            WriteAction::Accept(3),
            WriteAction::Error(io::ErrorKind::Interrupted),
        ];
        assert_frame_write(&Frame::Stdout(b"test".to_vec()), b"\x02\0\0\0\x04test", &actions, None);
    }

    #[test]
    fn frame_write_zero_preserves_partial_output_and_skips_flush() {
        let frame = Frame::Stdout(b"test".to_vec());
        let wire = b"\x02\0\0\0\x04test";
        for offset in 0..wire.len() {
            let mut actions = Vec::new();
            if offset > 0 {
                actions.push(WriteAction::Accept(offset));
            }
            actions.push(WriteAction::Accept(0));
            assert_frame_write(&frame, wire, &actions, Some(io::ErrorKind::Other));
        }
    }

    #[test]
    fn frame_write_errors_preserve_partial_output_and_skip_flush() {
        let frame = Frame::Stdout(b"test".to_vec());
        let wire = b"\x02\0\0\0\x04test";
        for kind in [io::ErrorKind::BrokenPipe, io::ErrorKind::WouldBlock, io::ErrorKind::Other] {
            for offset in 0..wire.len() {
                let mut actions = Vec::new();
                if offset > 0 {
                    actions.push(WriteAction::Accept(offset));
                }
                actions.push(WriteAction::Error(kind));
                assert_frame_write(&frame, wire, &actions, Some(io::ErrorKind::InvalidData));
            }
        }
    }

    #[test]
    fn frame_flush_errors_follow_the_complete_frame() {
        for kind in [io::ErrorKind::BrokenPipe, io::ErrorKind::Interrupted, io::ErrorKind::Other] {
            assert_frame_write(&Frame::Exit(-1), b"\x06\0\0\0\x04\xff\xff\xff\xff", &[WriteAction::Accept(2)], Some(kind));
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn header_line_stops_at_newline() {
        let mut r = &b"8080\nrest"[..];
        assert_eq!(read_line(&mut r).unwrap(), "8080");
        assert_eq!(r, b"rest");
    }
}
