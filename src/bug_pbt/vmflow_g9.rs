//! Past-bug properties of the flow control between the macOS machine and its
//! guest (tests/bug_pbt/bugs/G-64.json).

use super::*;
use proptest::prelude::*;
use std::time::Duration;

fn sizes() -> impl Strategy<Value = Vec<usize>> {
    proptest::collection::vec(prop_oneof![1usize..2000, CHUNK - 2..CHUNK + 3, WINDOW / 2..WINDOW + 3], 0..8)
}

fn content(sizes: &[usize], seed: u8) -> Vec<u8> {
    (0..sizes.iter().sum::<usize>()).map(|i| (i % 251) as u8 ^ seed).collect()
}

fn write(mut to: UnixStream, sizes: Vec<usize>, seed: u8) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        let data = content(&sizes, seed);
        let mut at = 0;
        for n in sizes {
            to.write_all(&data[at..at + n]).unwrap();
            at += n;
        }
        to.shutdown(Shutdown::Write).unwrap();
    })
}

fn read(mut from: PolledStream) -> std::thread::JoinHandle<Vec<u8>> {
    std::thread::spawn(move || {
        let mut got = Vec::new();
        from.read_to_end(&mut got).unwrap();
        got
    })
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 24, failure_persistence: None, ..ProptestConfig::default() })]

    /// G-64: both directions carry their bytes unchanged and end on their own,
    /// whatever the sizes of the writes.
    #[test]
    fn g64_prop_both_directions_arrive_whole(up in sizes(), down in sizes()) {
        let (a, b) = UnixStream::pair().unwrap();
        let (guest, host) = (controlled(a).unwrap(), controlled(b).unwrap());
        let writers = [write(guest.try_clone().unwrap(), up.clone(), 0), write(host.try_clone().unwrap(), down.clone(), 7)];
        let (at_host, at_guest) = (read(host.into()), read(guest.into()));
        prop_assert!(at_host.join().unwrap() == content(&up, 0));
        prop_assert!(at_guest.join().unwrap() == content(&down, 7));
        for w in writers {
            w.join().unwrap();
        }
    }

    /// G-64: whatever part of the data the other end has taken, no more than one
    /// window of it is outstanding on the connection.
    #[test]
    fn g64_prop_no_more_than_a_window_is_outstanding(taken in proptest::collection::vec(0usize..WINDOW, 1..5)) {
        let (guest, mut vsock) = UnixStream::pair().unwrap();
        let mut guest = controlled(guest).unwrap();
        vsock.set_read_timeout(Some(Duration::from_millis(150))).unwrap();
        let writer = std::thread::spawn(move || while guest.write_all(&[7; CHUNK]).is_ok() {});
        let (mut sent, mut consumed) = (0, 0);
        for take in std::iter::once(0).chain(taken) {
            let take = take.min(sent - consumed);
            if take > 0 {
                vsock.write_all(&[&[CONSUMED][..], &(take as u32).to_be_bytes()].concat()).unwrap();
                consumed += take;
            }
            let mut head = [0u8; 5];
            while sent - consumed <= WINDOW && vsock.read_exact(&mut head).is_ok() {
                prop_assert_eq!(head[0], DATA);
                let len = u32::from_be_bytes([head[1], head[2], head[3], head[4]]) as usize;
                vsock.read_exact(&mut vec![0u8; len]).unwrap();
                sent += len;
            }
            prop_assert_eq!(sent - consumed, WINDOW);
        }
        drop(vsock);
        writer.join().unwrap();
    }
}
