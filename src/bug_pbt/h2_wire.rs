//! Past-bug properties of HTTP/2 (tests/bug_pbt/bugs/G-87.json, G-88.json): a status
//! message of any text decodes without a panic (gRPC over HTTP/2, "Responses":
//! invalid percent encodings are kept), and a stream the peer resets wakes its sender
//! (RFC 9113 section 5.4.2).

use super::bug_pbt_g9::connected;
use super::*;
use proptest::prelude::*;
use std::time::Duration;

/// The decoder by its definition, over the bytes: `%XY` with two hexadecimal digits is
/// one byte, every other byte is itself.
fn model_decode(s: &[u8]) -> Vec<u8> {
    match s {
        [] => Vec::new(),
        [b'%', high, low, rest @ ..] if high.is_ascii_hexdigit() && low.is_ascii_hexdigit() => {
            let byte = u8::from_str_radix(std::str::from_utf8(&[*high, *low]).unwrap(), 16).unwrap();
            [vec![byte], model_decode(rest)].concat()
        }
        [first, rest @ ..] => [vec![*first], model_decode(rest)].concat(),
    }
}

fn piece() -> impl Strategy<Value = String> {
    prop_oneof![
        Just("%".to_string()),
        "%[0-9a-fA-F+ -]{1,2}",
        "%[0-9a-f]é",
        "%é",
        any::<char>().prop_map(String::from),
        "[ -~]{0,4}",
    ]
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 2048, failure_persistence: None, ..ProptestConfig::default() })]

    #[test]
    fn g87_prop_any_status_message_decodes_as_the_model(pieces in proptest::collection::vec(piece(), 0..8)) {
        let text = pieces.concat();
        prop_assert_eq!(percent_decode(&text), String::from_utf8_lossy(&model_decode(text.as_bytes())).into_owned());
        prop_assert_eq!(percent_decode(&percent_encode(&text)), text);
    }
}

#[test]
fn g87_example_percent_before_a_two_byte_character() {
    assert_eq!(percent_decode("100%aé"), "100%aé");
    assert_eq!(percent_decode("%+1"), "%+1");
}

/// The result of sending `size` bytes to a peer that resets the stream after `after`
/// bytes and never gives more credit; `None` when the sender still waits.
fn sent_to_a_resetting_peer(size: usize, after: usize) -> Option<bool> {
    let (mut peer, ours) = UnixStream::pair().unwrap();
    peer.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
    let conn = client(ours.try_clone().unwrap()).unwrap();
    let running = conn.clone();
    std::thread::spawn(move || run_client(&running, Box::new(ours)));
    let call = conn.call("/reset", &[]).unwrap();
    let writer = call.writer();
    let (done, result) = mpsc::channel();
    std::thread::spawn(move || done.send(writer.send(&vec![1u8; size]).is_ok()));
    peer.read_exact(&mut [0u8; PREFACE.len()]).unwrap();
    let mut got = 0;
    while got < after {
        let mut head = [0u8; 9];
        peer.read_exact(&mut head).unwrap();
        let len = u32::from_be_bytes([0, head[0], head[1], head[2]]) as usize;
        peer.read_exact(&mut vec![0u8; len]).unwrap();
        got += if head[3] == DATA { len } else { 0 };
    }
    std::thread::sleep(Duration::from_millis(20));
    let id = 1u32.to_be_bytes();
    peer.write_all(&[&[0, 0, 4, RST_STREAM, 0], &id[..], &8u32.to_be_bytes()[..]].concat()).unwrap();
    let sent = result.recv_timeout(Duration::from_secs(5)).ok();
    conn.close();
    sent
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 12, failure_persistence: None, ..ProptestConfig::default() })]

    /// The initial window of a stream is 65535 bytes (RFC 9113 section 6.5.2), so a
    /// longer message waits for credit when the reset arrives.
    #[test]
    fn g88_prop_a_reset_ends_a_waiting_send(size in 65_536usize..300_000) {
        prop_assert_eq!(sent_to_a_resetting_peer(size, 65_530), Some(false));
    }
}

#[test]
fn g88_example_other_streams_go_on_after_a_reset() {
    let conn = connected(|mut s: Stream| {
        let body = s.recv().unwrap().unwrap();
        s.send(&body).unwrap();
        s.finish(0, "").unwrap();
    });
    assert_eq!(conn.unary("/one", &[], b"1").unwrap(), b"1");
    conn.forget(3);
    assert_eq!(conn.unary("/two", &[], b"2").unwrap(), b"2");
    assert_eq!(sent_to_a_resetting_peer(70_000, 65_530), Some(false));
}
