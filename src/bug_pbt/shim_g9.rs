//! Past-bug property of the attach socket (tests/bug_pbt/bugs/G-56.json).

use super::*;
use proptest::prelude::*;

proptest! {
    #![proptest_config(ProptestConfig { cases: 32, failure_persistence: None, ..ProptestConfig::default() })]

    /// G-56: clients reach the attach socket of a container directory of any path
    /// length, also below and above the 108 bytes of `sun_path` (unix(7)), and a
    /// second listener replaces the first.
    #[test]
    fn g56_prop_attach_socket_works_at_any_path_length(parts in proptest::collection::vec("[a-z]{1,120}", 1..4), message in proptest::collection::vec(any::<u8>(), 1..200)) {
        let root = std::env::temp_dir().join(format!("fast-docker-g9-attach-{}", util::random_id()));
        let dir = parts.iter().fold(root.clone(), |d, p| d.join(p));
        std::fs::create_dir_all(&dir).unwrap();
        for _ in 0..2 {
            let listener = listen_for_clients(&dir);
            prop_assert!(listener.is_ok(), "{} bytes: {:?}", dir.as_os_str().len(), listener);
            let listener = listener.unwrap();
            let mut client = connect_client(&dir).unwrap();
            std::io::Write::write_all(&mut client, &message).unwrap();
            drop(client);
            let mut got = Vec::new();
            std::io::Read::read_to_end(&mut listener.accept().unwrap().0, &mut got).unwrap();
            prop_assert_eq!(&got, &message);
        }
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// G-56: what keeps the socket from being created is reported, not dropped.
    #[test]
    fn g56_prop_failing_to_listen_is_an_error(missing in "[a-z]{1,150}", occupied in any::<bool>()) {
        let root = std::env::temp_dir().join(format!("fast-docker-g9-attach-{}", util::random_id()));
        std::fs::create_dir_all(root.join(ATTACH_SOCKET).join("x")).unwrap();
        let dir = if occupied { root.clone() } else { root.join(missing) };
        prop_assert!(listen_for_clients(&dir).is_err());
        std::fs::remove_dir_all(&root).unwrap();
    }
}
