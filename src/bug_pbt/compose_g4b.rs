//! Property tests for past bugs in compose's attach-mode wait (tests/bug_pbt/bugs/F-35.json).
//! Expected outcomes come from the store's fault classes (see store_faults_g4b.rs).

use super::*;

#[allow(clippy::duplicate_mod)]
#[path = "store_faults_g4b.rs"]
mod faults;
use faults::*;

/// F-35: `compose up` (attach mode) waits on each service container with
/// `ops_wait`: an unreadable record is an error (it must not count as exit 0 for
/// `--exit-code-from` / `--abort-on-container-exit`); a record that is gone counts
/// as 0; a readable exited record reports its code.
#[test]
fn f35_prop_compose_wait_reports_store_failures_as_errors() {
    isolated_store_case("compose::bug_pbt_g4b::f35_prop_compose_wait_reports_store_failures_as_errors", || {
        let n = std::cell::Cell::new(0usize);
        store_runner(96)
            .run(&(fault(), 0i32..256), |(f, stale)| {
                n.set(n.get() + 1);
                let h = faulted_record(n.get(), &f, stale);
                let got = match ops_wait(&h) {
                    Ok(code) => Seen::Exit(code as i32),
                    Err(_) => Seen::Error,
                };
                let want = match model(&f, true) {
                    Seen::Gone => Seen::Exit(0),
                    s => s,
                };
                proptest::prop_assert_eq!(got, want, "fault {:?}", f);
                Ok(())
            })
            .unwrap();
    });
}

#[test]
fn f35_example_corrupt_state_is_not_exit_0() {
    isolated_store_case("compose::bug_pbt_g4b::f35_example_corrupt_state_is_not_exit_0", || {
        let h = faulted_record(1, &Fault::StateCorrupt(b"{broken"), 0);
        assert!(ops_wait(&h).is_err());
    });
}
