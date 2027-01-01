//! Past-bug property of receiving a build context (tests/bug_pbt/bugs/G-52.json),
//! against a sender written from fsutil's protocol.

use super::*;
use proptest::prelude::*;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

proptest! {
    #![proptest_config(ProptestConfig { cases: 12, failure_persistence: None, ..ProptestConfig::default() })]

    /// G-52: every file arrives with its content, and the number of files asked for
    /// and not yet received stays below the 128 fsutil's sender can queue.
    #[test]
    fn g52_prop_context_files_are_requested_in_bounded_numbers(files in 1usize..400, chunks in 0usize..3, pause in 0u64..30) {
        let most = Arc::new(AtomicUsize::new(0));
        let seen = most.clone();
        let content = move |id: usize| format!("content of {id};").repeat(chunks);
        let conn = crate::h2::bug_pbt_g9::connected(move |mut s: Stream| {
            for i in 0..files {
                let stat = Writer::new().str(1, &format!("f{i:04}")).uint(2, 0o644).done();
                s.send(&Writer::new().uint(1, PACKET_STAT).bytes(2, &stat).done()).unwrap();
            }
            s.send(&Writer::new().uint(1, PACKET_STAT).done()).unwrap();
            let waiting = Arc::new(AtomicUsize::new(0));
            let (ask, asked) = std::sync::mpsc::channel::<u32>();
            let w = s.writer();
            let sender = std::thread::spawn({
                let waiting = waiting.clone();
                move || {
                    std::thread::sleep(Duration::from_millis(pause));
                    for id in asked {
                        let data = content(id as usize);
                        if !data.is_empty() {
                            w.send(&Writer::new().uint(1, PACKET_DATA).uint(3, id as u64).bytes(4, data.as_bytes()).done()).unwrap();
                        }
                        waiting.fetch_sub(1, Ordering::SeqCst);
                        w.send(&Writer::new().uint(1, PACKET_DATA).uint(3, id as u64).done()).unwrap();
                    }
                }
            });
            while let Some(packet) = s.recv().unwrap() {
                let (kind, _, id, _) = parse_packet(&packet).unwrap();
                if kind == PACKET_FIN {
                    break;
                }
                seen.fetch_max(waiting.fetch_add(1, Ordering::SeqCst) + 1, Ordering::SeqCst);
                ask.send(id).unwrap();
            }
            drop(ask);
            sender.join().unwrap();
            s.send(&Writer::new().uint(1, PACKET_FIN).done()).unwrap();
            s.finish(0, "").unwrap();
        });
        let dest = std::env::temp_dir().join(format!("fast-docker-g9-sync-{}", util::random_id()));
        fs::create_dir_all(&dest).unwrap();
        let total = sync_dir(&conn, "context", &dest, &[], &[]).unwrap();
        let mut sum = 0;
        for i in 0..files {
            let want = format!("content of {i};").repeat(chunks);
            sum += want.len() as u64;
            prop_assert_eq!(fs::read_to_string(dest.join(format!("f{i:04}"))).unwrap(), want);
        }
        fs::remove_dir_all(&dest).unwrap();
        prop_assert_eq!(total, sum);
        prop_assert!(most.load(Ordering::SeqCst) < 128, "{} files asked for at once", most.load(Ordering::SeqCst));
    }
}
