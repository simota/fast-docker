//! Past-bug properties for the registry client (tests/bug_pbt/bugs/B-28.json).

use super::*;
use proptest::prelude::*;

/// A loopback port nothing listens on (bound, then released).
fn closed_port() -> u16 {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    l.local_addr().unwrap().port()
}

proptest! {
    #![proptest_config(proptest::test_runner::Config { cases: 32, failure_persistence: None, ..Default::default() })]

    /// B-28: `docker login` to a registry port where nothing listens fails
    /// with Docker's text `Get "<url>": dial tcp <host>: connect: connection
    /// refused`, for any loopback host form, port and repository, with or
    /// without credentials.
    #[test]
    fn b28_prop_login_to_closed_port_reports_docker_dial_error(
        host_kind in 0usize..3,
        last_octet in 1u8..9,
        user in proptest::option::of("[a-z]{1,8}"),
    ) {
        let port = closed_port();
        let host = match host_kind {
            0 => format!("127.0.0.1:{}", port),
            1 => format!("127.0.0.{}:{}", last_octet, port),
            _ => format!("localhost:{}", port),
        };
        let mut reg = Registry::new(&Reference::parse(&format!("{}/library/probe", host)).unwrap());
        reg.set_basic(user.map(|u| encode_basic(&u, "pw")));
        let err = reg.check_login(&host).expect_err("login to a closed port succeeded");
        prop_assert_eq!(format!("{:#}", err), format!("Get \"http://{}/v2/\": dial tcp {}: connect: connection refused", host, host));
    }
}

/// B-28: the reported case: `docker login localhost:<closed>`.
#[test]
fn b28_example_localhost_closed_port() {
    let port = closed_port();
    let host = format!("localhost:{}", port);
    let mut reg = Registry::new(&Reference::parse(&format!("{}/library/probe", host)).unwrap());
    let err = reg.check_login(&host).unwrap_err();
    assert_eq!(err.to_string(), format!("Get \"http://{}/v2/\": dial tcp {}: connect: connection refused", host, host));
}
