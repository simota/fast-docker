//! Property tests for past bugs in the shim's restart decision (tests/bug_pbt/bugs/F-36.json).
//! The expected decision is Docker's restart-policy rule, written out here.

use super::*;
use proptest::prelude::*;

fn policy() -> impl Strategy<Value = &'static str> {
    prop_oneof![Just(""), Just("no"), Just("always"), Just("unless-stopped"), Just("on-failure")]
}

/// Docker: a container that was asked to stop never restarts; otherwise `always`
/// and `unless-stopped` restart, `on-failure` restarts on a non-zero exit while the
/// retry budget (0 = unlimited) is not used up, and `no` never restarts.
fn docker_restarts(policy: &str, stopping: bool, code: i32, max: i64, restarts: i64) -> bool {
    !stopping
        && match policy {
            "always" | "unless-stopped" => true,
            "on-failure" => code != 0 && (max <= 0 || restarts < max),
            _ => false,
        }
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 512, ..ProptestConfig::default() })]

    /// F-36: the shim's restart decision is a function of the committed state it
    /// holds (`stopping` included), whatever the store currently holds: the record
    /// here has no readable state file (as on a failed read), which must not turn a
    /// stop request into a restart.
    #[test]
    fn f36_prop_restart_decision_uses_committed_state(
        policy in policy(),
        stopping in any::<bool>(),
        code in prop_oneof![Just(0i32), Just(1), Just(137), 0i32..256],
        max in -1i64..4,
        restarts in 0i64..5,
    ) {
        let mut c = Container { id: format!("f36{}", util::random_id()), ..Default::default() };
        c.spec.restart_policy = policy.into();
        c.spec.restart_max = max;
        c.state.stopping = stopping;
        c.state.status = "running".into();
        prop_assert_eq!(restart_wanted(&c, code, restarts), docker_restarts(policy, stopping, code, max, restarts));
    }
}

#[test]
fn f36_example_stop_request_wins_over_always() {
    let mut c = Container { id: util::random_id(), ..Default::default() };
    c.spec.restart_policy = "always".into();
    c.state.stopping = true;
    assert!(!restart_wanted(&c, 0, 0));
}
