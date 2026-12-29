use std::io::{self, Read, Write};
use std::net::Shutdown;
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::net::UnixStream;

pub struct PolledStream(UnixStream);

impl From<UnixStream> for PolledStream {
    fn from(stream: UnixStream) -> Self {
        PolledStream(stream)
    }
}

impl PolledStream {
    pub fn try_clone(&self) -> io::Result<PolledStream> {
        self.0.try_clone().map(PolledStream)
    }

    pub fn shutdown(&self, how: Shutdown) -> io::Result<()> {
        self.0.shutdown(how)
    }
}

impl AsRawFd for PolledStream {
    fn as_raw_fd(&self) -> RawFd {
        self.0.as_raw_fd()
    }
}

impl Read for PolledStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let mut readable = libc::pollfd { fd: self.0.as_raw_fd(), events: libc::POLLIN, revents: 0 };
        while unsafe { libc::poll(&mut readable, 1, -1) } < 0 {
            let error = io::Error::last_os_error();
            if error.kind() != io::ErrorKind::Interrupted {
                return Err(error);
            }
        }
        self.0.read(buf)
    }
}

impl Write for PolledStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.0.flush()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;
    use std::time::Duration;

    #[test]
    fn a_half_close_always_wakes_a_waiting_reader() {
        let (finished, wait) = mpsc::channel();
        for _ in 0..2 {
            let finished = finished.clone();
            std::thread::spawn(move || {
                for _ in 0..50_000 {
                    let (mut writer, reader) = UnixStream::pair().unwrap();
                    let writing = std::thread::spawn(move || {
                        writer.write_all(b"exit").unwrap();
                        writer.shutdown(Shutdown::Write).unwrap();
                        writer
                    });
                    let mut got = Vec::new();
                    PolledStream::from(reader).read_to_end(&mut got).unwrap();
                    assert_eq!(got, b"exit");
                    writing.join().unwrap();
                }
                finished.send(()).unwrap();
            });
        }
        for _ in 0..2 {
            wait.recv_timeout(Duration::from_secs(60)).expect("a reader never saw the end of the stream");
        }
    }
}
