use crate::polled::PolledStream;
use std::io::{self, Read, Write};
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::sync::{mpsc, Arc, Condvar, Mutex};

const WINDOW: usize = 1 << 20;
const CHUNK: usize = 64 << 10;
const DATA: u8 = 0;
const CONSUMED: u8 = 1;
const END: u8 = 2;

struct Credit {
    left: Mutex<Option<usize>>,
    changed: Condvar,
}

impl Credit {
    fn wait(&self) -> Option<usize> {
        let left = self.changed.wait_while(self.left.lock().unwrap(), |left| *left == Some(0)).unwrap();
        *left
    }

    fn spend(&self, n: usize) {
        if let Some(left) = self.left.lock().unwrap().as_mut() {
            *left -= n;
        }
    }

    fn give(&self, n: usize) {
        if let Some(left) = self.left.lock().unwrap().as_mut() {
            *left += n;
        }
        self.changed.notify_all();
    }

    fn close(&self) {
        *self.left.lock().unwrap() = None;
        self.changed.notify_all();
    }
}

fn send(vsock: &Mutex<UnixStream>, kind: u8, len: usize, data: &[u8]) -> io::Result<()> {
    let mut message = Vec::with_capacity(5 + data.len());
    message.push(kind);
    message.extend_from_slice(&(len as u32).to_be_bytes());
    message.extend_from_slice(data);
    vsock.lock().unwrap().write_all(&message)
}

fn receive(vsock: &mut PolledStream, credit: &Credit, received: &mpsc::Sender<Vec<u8>>) -> io::Result<()> {
    loop {
        let mut head = [0u8; 5];
        vsock.read_exact(&mut head)?;
        let len = u32::from_be_bytes([head[1], head[2], head[3], head[4]]) as usize;
        match head[0] {
            DATA if len <= CHUNK => {
                let mut data = vec![0u8; len];
                vsock.read_exact(&mut data)?;
                let _ = received.send(data);
            }
            CONSUMED => credit.give(len),
            END => {
                let _ = received.send(Vec::new());
            }
            other => return Err(io::Error::new(io::ErrorKind::InvalidData, format!("flow control message {other} of {len} bytes"))),
        }
    }
}

fn deliver(received: mpsc::Receiver<Vec<u8>>, mut local: UnixStream, vsock: &Mutex<UnixStream>) {
    for data in received {
        if data.is_empty() {
            let _ = local.shutdown(Shutdown::Write);
            return;
        }
        if local.write_all(&data).is_err() {
            break;
        }
        let _ = send(vsock, CONSUMED, data.len(), &[]);
    }
    let _ = local.shutdown(Shutdown::Both);
    let _ = vsock.lock().unwrap().shutdown(Shutdown::Both);
}

fn collect(mut local: PolledStream, vsock: &Mutex<UnixStream>, credit: &Credit) {
    let mut buf = vec![0u8; CHUNK];
    while let Some(left) = credit.wait() {
        match local.read(&mut buf[..left.min(CHUNK)]) {
            Ok(n) if n > 0 => {
                credit.spend(n);
                if send(vsock, DATA, n, &buf[..n]).is_err() {
                    return;
                }
            }
            _ => {
                let _ = send(vsock, END, 0, &[]);
                return;
            }
        }
    }
}

pub fn controlled(vsock: UnixStream) -> io::Result<UnixStream> {
    let (local, handed_out) = UnixStream::pair()?;
    let credit = Arc::new(Credit { left: Mutex::new(Some(WINDOW)), changed: Condvar::new() });
    let (received_tx, received) = mpsc::channel();
    let mut incoming = PolledStream::from(vsock.try_clone()?);
    let vsock = Arc::new(Mutex::new(vsock));
    let collector = std::thread::spawn({
        let (local, vsock, credit) = (PolledStream::from(local.try_clone()?), vsock.clone(), credit.clone());
        move || collect(local, &vsock, &credit)
    });
    let deliverer = std::thread::spawn({
        let vsock = vsock.clone();
        move || deliver(received, local, &vsock)
    });
    let closer = incoming.try_clone()?;
    std::thread::spawn(move || {
        let _ = receive(&mut incoming, &credit, &received_tx);
        credit.close();
    });
    std::thread::spawn(move || {
        let _ = deliverer.join();
        let _ = collector.join();
        let _ = closer.shutdown(Shutdown::Both);
    });
    Ok(handed_out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn ends() -> (UnixStream, UnixStream) {
        let (guest, host) = UnixStream::pair().unwrap();
        (controlled(guest).unwrap(), controlled(host).unwrap())
    }

    #[test]
    fn both_directions_arrive_whole_and_close_separately() {
        let (guest, host) = ends();
        let (mut guest, mut host) = (PolledStream::from(guest), PolledStream::from(host));
        let sent: Vec<u8> = (0..5 * WINDOW + 7).map(|i| (i % 251) as u8).collect();
        let writer = std::thread::spawn({
            let (sent, mut guest) = (sent.clone(), guest.try_clone().unwrap());
            move || {
                guest.write_all(&sent).unwrap();
                guest.shutdown(Shutdown::Write).unwrap();
            }
        });
        let mut got = Vec::new();
        host.read_to_end(&mut got).unwrap();
        writer.join().unwrap();
        assert!(got == sent);
        host.write_all(b"reply after the end").unwrap();
        drop(host);
        let mut reply = String::new();
        guest.read_to_string(&mut reply).unwrap();
        assert_eq!(reply, "reply after the end");
    }

    #[test]
    fn a_reader_that_stops_leaves_nothing_unread_on_the_vsock() {
        let (guest, mut vsock) = UnixStream::pair().unwrap();
        let mut guest = controlled(guest).unwrap();
        guest.set_write_timeout(Some(Duration::from_millis(300))).unwrap();
        vsock.set_read_timeout(Some(Duration::from_secs(1))).unwrap();
        let writer = std::thread::spawn(move || while guest.write_all(&[7; CHUNK]).is_ok() {});
        let mut data = 0;
        let mut head = [0u8; 5];
        while vsock.read_exact(&mut head).is_ok() {
            let len = u32::from_be_bytes([head[1], head[2], head[3], head[4]]) as usize;
            if head[0] != DATA {
                break;
            }
            vsock.read_exact(&mut vec![0u8; len]).unwrap();
            data += len;
        }
        writer.join().unwrap();
        assert_eq!(data, WINDOW);
    }

    #[test]
    fn dropping_one_end_stops_the_writer_at_the_other() {
        let (mut guest, host) = ends();
        drop(host);
        guest.set_write_timeout(Some(Duration::from_secs(5))).unwrap();
        let error = loop {
            if let Err(e) = guest.write_all(&[0; CHUNK]) {
                break e;
            }
        };
        assert!(matches!(error.kind(), io::ErrorKind::BrokenPipe | io::ErrorKind::ConnectionReset | io::ErrorKind::NotConnected), "{error}");
    }
}

#[cfg(test)]
#[path = "bug_pbt/vmflow_g9.rs"]
mod bug_pbt_g9;
