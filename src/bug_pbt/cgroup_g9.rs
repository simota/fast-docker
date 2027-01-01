//! Past-bug property of freezing a container (tests/bug_pbt/bugs/G-31.json).
//! cgroup v2 freezing is asynchronous: `cgroup.events` reports `frozen 1` once
//! every task has stopped (kernel Documentation/admin-guide/cgroup-v2.rst).

use super::*;
use proptest::prelude::*;
use std::time::Duration;

proptest! {
    #![proptest_config(ProptestConfig { cases: 24, failure_persistence: None, ..ProptestConfig::default() })]

    /// G-31: freezing succeeds only once the cgroup reports itself frozen;
    /// otherwise it fails and the cgroup is thawed.
    #[test]
    fn g31_prop_freeze_returns_only_when_frozen(delay in prop_oneof![Just(None), (0u64..40).prop_map(Some)], populated in any::<bool>()) {
        let d = std::env::temp_dir().join(format!("fast-docker-g9-freeze-{}", crate::util::random_id()));
        fs::create_dir_all(&d).unwrap();
        let events = d.join("cgroup.events");
        let report = |frozen: u8| format!("populated {}\nfrozen {frozen}\n", u8::from(populated));
        fs::write(&events, report(0)).unwrap();
        let (timeout, kernel) = match delay {
            None => (Duration::from_millis(30), None),
            Some(ms) => {
                let (staged, events, text) = (d.join("staged"), events.clone(), report(1));
                (Duration::from_secs(20), Some(std::thread::spawn(move || {
                    std::thread::sleep(Duration::from_millis(ms));
                    fs::write(&staged, text).unwrap();
                    fs::rename(&staged, &events).unwrap();
                })))
            }
        };
        let result = freeze_dir(&d, true, timeout);
        let reported = fs::read_to_string(&events).unwrap();
        let requested = fs::read_to_string(d.join("cgroup.freeze")).unwrap();
        if let Some(k) = kernel {
            k.join().unwrap();
        }
        fs::remove_dir_all(&d).unwrap();
        prop_assert_eq!(result.is_ok(), delay.is_some(), "{:?}", result);
        prop_assert_eq!(result.is_ok(), reported.contains("frozen 1"), "returned while tasks still ran");
        prop_assert_eq!(requested, if delay.is_some() { "1" } else { "0" });
    }
}
