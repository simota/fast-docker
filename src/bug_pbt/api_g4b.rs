//! Property tests for past bugs in the Engine API wait route (tests/bug_pbt/bugs/F-34.json).
//! Expected outcomes come from the store's fault classes (see store_faults_g4b.rs).

use super::*;
use proptest::prelude::*;

#[allow(clippy::duplicate_mod)]
#[path = "store_faults_g4b.rs"]
mod faults;
use faults::*;

/// The response body the wait route streams for a `wait_condition` result.
fn body(r: Result<i32>) -> Value {
    match r {
        Ok(code) => json!({"StatusCode": code, "Error": null}),
        Err(e) => json!({"StatusCode": -1, "Error": {"Message": runtime::error_message(&e)}}),
    }
}

/// F-34: `POST /containers/{id}/wait` reports `Error` (StatusCode -1) when the
/// record cannot be read; a record that is gone reports the recorded exit code (0
/// when none was recorded); a readable exited record reports its own code.
#[test]
fn f34_prop_api_wait_reports_store_failures_as_errors() {
    isolated_store_case("api::bug_pbt_g4b::f34_prop_api_wait_reports_store_failures_as_errors", || {
        // A connected peer that stays open: the waiter must not see a hang-up.
        let (client, server) = UnixStream::pair().unwrap();
        let n = std::cell::Cell::new(0usize);
        store_runner(96)
            .run(&(fault(), 0i32..256, proptest::option::of(0i32..256), prop_oneof![Just("not-running"), Just("next-exit")]), |(f, stale, recorded, cond)| {
                n.set(n.get() + 1);
                let h = faulted_record(n.get(), &f, stale);
                if let Some(code) = recorded {
                    ops::record_exit(&h.id, code);
                }
                let v = body(wait_condition(&h, cond, 0, server.as_raw_fd()));
                let want = match model(&f, true) {
                    Seen::Exit(code) => json!({"StatusCode": code, "Error": null}),
                    Seen::Gone => json!({"StatusCode": recorded.unwrap_or(0), "Error": null}),
                    Seen::Error => {
                        prop_assert_eq!(&v["StatusCode"], &json!(-1), "fault {:?}: {}", f, v);
                        prop_assert!(v["Error"]["Message"].as_str().is_some_and(|m| !m.is_empty()), "fault {:?}: {}", f, v);
                        return Ok(());
                    }
                };
                prop_assert_eq!(&v, &want, "fault {:?}", f);
                Ok(())
            })
            .unwrap();
        drop(client);
    });
}

#[test]
fn f34_example_corrupt_state_streams_an_error() {
    isolated_store_case("api::bug_pbt_g4b::f34_example_corrupt_state_streams_an_error", || {
        let (_client, server) = UnixStream::pair().unwrap();
        let h = faulted_record(1, &Fault::StateCorrupt(b"{broken"), 0);
        let v = body(wait_condition(&h, "not-running", 0, server.as_raw_fd()));
        assert_eq!(v["StatusCode"], -1, "{}", v);
    });
}
