//! Past-bug properties of the DNS messages a container can send and receive
//! (tests/bug_pbt/bugs/G-89.json, G-90.json), against a decoder written here from
//! RFC 1035 sections 3.1 and 4.1. It shares no code with the module.

use super::*;
use proptest::prelude::*;

/// Labels of the name at `at`, and where it ends: 63 bytes a label, 255 bytes a name.
fn model_name(msg: &[u8], at: usize) -> Option<(Vec<Vec<u8>>, usize)> {
    let (mut labels, mut i) = (Vec::new(), at);
    loop {
        let len = usize::from(*msg.get(i)?);
        let label = msg.get(i + 1..i + 1 + len)?;
        i += 1 + len;
        if len > 63 || i - at > 255 {
            return None;
        }
        if len == 0 {
            return Some((labels, i));
        }
        labels.push(label.to_vec());
    }
}

fn model_question(msg: &[u8]) -> Option<(Vec<Vec<u8>>, usize)> {
    let (labels, end) = msg.get(12..).and_then(|_| model_name(msg, 12))?;
    (msg[4..6] == [0, 1] && end + 4 <= msg.len()).then_some((labels, end + 4))
}

fn message() -> impl Strategy<Value = Vec<u8>> {
    let label = prop_oneof![
        4 => proptest::collection::vec(any::<u8>(), 1..8),
        1 => proptest::collection::vec(any::<u8>(), 60..68),
    ];
    let header = (any::<[u8; 4]>(), prop_oneof![9 => Just(1u8), 1 => any::<u8>()], any::<[u8; 6]>());
    let tail = proptest::collection::vec(any::<u8>(), 0..8);
    (header, proptest::collection::vec(label, 0..6), tail, 0usize..12, prop_oneof![Just(true), Just(false)]).prop_map(|((id, questions, counts), labels, tail, cut, whole)| {
        let mut msg = [&id[..], &[0, questions], &counts[..]].concat();
        for l in labels {
            msg.push(l.len() as u8);
            msg.extend_from_slice(&l);
        }
        msg.push(0);
        msg.extend_from_slice(&tail);
        msg.truncate(msg.len() - if whole { 0 } else { cut });
        msg
    })
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 4096, failure_persistence: None, ..ProptestConfig::default() })]

    /// A question is accepted exactly when it is whole and within the limits, and the
    /// reply to it repeats the question and names each answer.
    #[test]
    fn g89_prop_only_whole_questions_are_answered(msg in message(), rcode in 0u8..6, answers in proptest::collection::vec((any::<u16>(), proptest::collection::vec(any::<u8>(), 0..20)), 0..4)) {
        let model = model_question(&msg);
        let question = parse_question(&msg);
        prop_assert_eq!(question.is_some(), model.is_some());
        let (Some(question), Some((labels, end))) = (question, model) else { return Ok(()) };
        let names: Vec<String> = labels.iter().map(|l| String::from_utf8_lossy(l).to_ascii_lowercase()).collect();
        prop_assert_eq!(&question.name, &names.join("."));
        prop_assert_eq!(question.qtype.to_be_bytes(), [msg[end - 4], msg[end - 3]]);

        let out = reply(&msg, &question, rcode, &answers);
        prop_assert_eq!(&out[..2], &msg[..2]);
        prop_assert_eq!(out[3] & 0x0f, rcode);
        prop_assert_eq!(&out[4..12], &[0, 1, 0, answers.len() as u8, 0, 0, 0, 0]);
        prop_assert_eq!(&out[12..end], &msg[12..end]);
        let mut rest = &out[end..];
        for (ty, data) in &answers {
            prop_assert_eq!(&rest[..2], &[0xc0, 12]);
            prop_assert_eq!(&rest[2..4], &ty.to_be_bytes());
            prop_assert_eq!(&rest[10..12], &(data.len() as u16).to_be_bytes());
            prop_assert_eq!(&rest[12..12 + data.len()], &data[..]);
            rest = &rest[12 + data.len()..];
        }
        prop_assert!(rest.is_empty());
    }

    #[test]
    fn g90_prop_names_encode_within_the_limits_or_not_at_all(labels in proptest::collection::vec(prop_oneof![4 => "[a-z0-9_-]{1,20}", 1 => "[a-z]{60,70}", 1 => "[a-z]{255,260}"], 0..8)) {
        let fits = labels.iter().all(|l| l.len() <= 63) && labels.iter().map(|l| l.len() + 1).sum::<usize>() < 255;
        let wire = encode_name(&labels.join("."));
        prop_assert_eq!(wire.is_some(), fits);
        if let Some(wire) = wire {
            let (got, end) = model_name(&wire, 0).unwrap();
            prop_assert_eq!(end, wire.len());
            prop_assert_eq!(got, labels.iter().map(|l| l.as_bytes().to_vec()).collect::<Vec<_>>());
        }
    }

    /// Only four decimal octets name an IPv4 address (RFC 1035 section 3.5).
    #[test]
    fn g90_prop_a_reverse_name_has_four_octets(labels in proptest::collection::vec(prop_oneof![6 => (0u16..300).prop_map(|n| n.to_string()), 1 => "[a-z+-]{0,3}", 1 => "\\+[0-9]"], 0..7)) {
        let octets: Option<Vec<u8>> = labels.iter().map(|l| l.bytes().all(|b| b.is_ascii_digit()).then(|| l.parse().ok()).flatten()).collect();
        let expected = octets.filter(|o| o.len() == 4).map(|o| format!("{}.{}.{}.{}", o[3], o[2], o[1], o[0]));
        prop_assert_eq!(ptr_target(&format!("{}.in-addr.arpa", labels.join("."))).map(|ip| ip.to_string()), expected);
    }
}

#[test]
fn g89_example_question_without_its_class() {
    let mut msg = vec![0, 1, 1, 0, 0, 1, 0, 0, 0, 0, 0, 0, 1, b'a', 0, 0, 1, 0, 1];
    assert!(parse_question(&msg).is_some());
    for _ in 0..2 {
        msg.pop();
        assert!(parse_question(&msg).is_none());
    }
}

#[test]
fn g90_example_long_container_name_and_extra_reverse_label() {
    assert_eq!(encode_name(&format!("{}.bridge", "c".repeat(200))), None);
    assert_eq!(ptr_target("x.5.0.0.10.in-addr.arpa"), None);
}
