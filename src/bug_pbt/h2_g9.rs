//! Past-bug property of HTTP/2 flow control (tests/bug_pbt/bugs/G-52.json): credit
//! returns as messages are consumed (RFC 9113 section 5.2), so a slow consumer
//! bounds what a peer can queue.

use super::*;
use proptest::prelude::*;
use std::time::{Duration, Instant};

/// A client connection whose calls are answered by `handler`, one thread each.
pub(crate) fn connected(handler: impl Fn(Stream) + Send + Sync + 'static) -> Arc<Conn> {
    let (server_end, client_end) = UnixStream::pair().unwrap();
    let mut r: Box<dyn Read + Send> = Box::new(server_end.try_clone().unwrap());
    std::thread::spawn(move || {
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
    conn
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 6, failure_persistence: None, ..ProptestConfig::default() })]

    /// G-52: while a stream is not read, no more than its window is accepted,
    /// whatever the size of the messages and however many were read before; then
    /// everything arrives.
    #[test]
    fn g52_prop_unread_data_stays_within_the_window(message in 20_000usize..200_000, read_first in 0usize..30) {
        let count = 3 * RECV_WINDOW as usize / message + read_first;
        let (go, wait) = mpsc::channel::<()>();
        let wait = Mutex::new(wait);
        let conn = connected(move |mut s: Stream| {
            let mut lengths = Vec::new();
            for _ in 0..read_first {
                lengths.push(s.recv().unwrap().unwrap().len());
            }
            wait.lock().unwrap().recv().unwrap();
            while let Some(m) = s.recv().unwrap() {
                lengths.push(m.len());
            }
            s.send(format!("{} {}", lengths.len(), lengths.iter().sum::<usize>()).as_bytes()).unwrap();
            s.finish(0, "").unwrap();
        });
        let mut call = conn.call("/slow", &[]).unwrap();
        let w = call.writer();
        let sent = Arc::new(AtomicUsize::new(0));
        let progress = sent.clone();
        let sender = std::thread::spawn(move || {
            let data = vec![7u8; message];
            for _ in 0..count {
                w.send(&data).unwrap();
                progress.fetch_add(1, Ordering::SeqCst);
            }
            w.close_send().unwrap();
        });
        let deadline = Instant::now() + Duration::from_secs(20);
        let mut last = usize::MAX;
        while last != sent.load(Ordering::SeqCst) || last <= read_first {
            prop_assert!(Instant::now() < deadline);
            last = sent.load(Ordering::SeqCst);
            std::thread::sleep(Duration::from_millis(200));
        }
        prop_assert!((last - read_first) * message <= RECV_WINDOW as usize, "{} unread messages of {} bytes accepted", last - read_first, message);
        go.send(()).unwrap();
        let answer = String::from_utf8(call.recv().unwrap().unwrap()).unwrap();
        sender.join().unwrap();
        prop_assert_eq!(answer, format!("{} {}", count, count * message));
    }
}
