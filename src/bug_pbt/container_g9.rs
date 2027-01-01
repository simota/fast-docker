//! Past-bug property of containers that end with the machine
//! (tests/bug_pbt/bugs/G-65.json).

use super::*;
use proptest::prelude::*;

proptest! {
    #![proptest_config(ProptestConfig { failure_persistence: None, ..ProptestConfig::default() })]

    /// G-65: a container killed with the machine shows exit code 137 and the time
    /// it ended; an end already recorded for this start is kept, one that belongs
    /// to an earlier start is not.
    #[test]
    fn g65_prop_interrupted_containers_show_how_they_ended(started in 1i128..1_000_000, finished in 0i128..1_000_000, code in 0i32..256) {
        let before = util::now_nanos();
        let mut s = State { status: "running".into(), started_at: started, finished_at: finished, exit_code: code, ..Default::default() };
        s.interrupt();
        prop_assert_eq!(&s.status, "exited");
        if finished >= started {
            prop_assert_eq!((s.finished_at, s.exit_code), (finished, code));
        } else {
            prop_assert_eq!(s.exit_code, 137);
            prop_assert!(s.finished_at >= before && s.finished_at <= util::now_nanos());
        }
    }

    /// G-65: a container without a finish time shows none.
    #[test]
    fn g65_prop_no_finish_time_shows_no_time(code in 0i32..256, status in prop_oneof![Just("exited"), Just("dead")], ended in any::<bool>()) {
        let c = Container { state: State { status: status.into(), exit_code: code, finished_at: if ended { util::now_nanos() - 3_000_000_000 } else { 0 }, ..Default::default() }, ..Container::default() };
        let shown = c.status_string();
        prop_assert_eq!(shown.ends_with(" ago"), ended && status == "exited", "{}", shown);
        prop_assert!(!shown.contains("years"), "{}", shown);
    }
}
