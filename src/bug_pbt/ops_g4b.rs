//! Property tests for past bugs in ops (tests/bug_pbt/bugs/{A-45,F-32,F-33}.json).
//! Expected values come from reference models written from dockerd's behaviour
//! (`merge(userConf, imageConf)`) and from the store's fault classes (absent record
//! vs unreadable record), not from the functions under test.

use super::*;
use proptest::prelude::*;
#[allow(clippy::duplicate_mod)]
#[path = "store_faults_g4b.rs"]
mod faults;
use faults::*;

// ---------------------------------------------------------------------------------
// A-45: env merge order.

const SET_KEY: &str = "FAST_DOCKER_PBT_A45_SET";
const UNSET_KEY: &str = "FAST_DOCKER_PBT_A45_UNSET";

fn ensure_env() {
    // Unique names: no other test reads or writes them.
    std::env::set_var(SET_KEY, "from=process");
    std::env::remove_var(UNSET_KEY);
}

fn key() -> impl Strategy<Value = String> {
    prop_oneof![Just("A"), Just("B"), Just("C"), Just("PATH"), Just("HOME"), Just("a_b")].prop_map(String::from)
}

fn value() -> impl Strategy<Value = String> {
    prop_oneof![Just(String::new()), "[a-z0-9]{1,4}", "[a-z]{1,3}=[a-z]{0,3}", Just("/usr/bin:/bin".to_string())]
}

/// Image env: unique keys (an image config's Env), in any order.
fn base_env() -> impl Strategy<Value = Vec<String>> {
    proptest::collection::vec((key(), value()), 0..6).prop_map(|kv| {
        let mut seen = std::collections::BTreeSet::new();
        kv.into_iter().filter(|(k, _)| seen.insert(k.clone())).map(|(k, v)| format!("{}={}", k, v)).collect()
    })
}

/// User env: `K=V`, `K=`, and bare `K` (set or unset in the client's environment);
/// keys may repeat.
fn override_env() -> impl Strategy<Value = Vec<String>> {
    proptest::collection::vec(
        prop_oneof![
            4 => (key(), value()).prop_map(|(k, v)| format!("{}={}", k, v)),
            1 => Just(SET_KEY.to_string()),
            1 => Just(UNSET_KEY.to_string()),
            1 => Just(format!("{}=explicit", SET_KEY)),
        ],
        0..6,
    )
}

fn key_of(e: &str) -> &str {
    e.split('=').next().unwrap_or_default()
}

/// dockerd: the user's Env (bare keys resolved by the client, unset ones dropped),
/// followed by every image Env entry whose key the user did not set.
fn model_merge(base: &[String], overrides: &[String]) -> (Vec<String>, BTreeMap<String, String>) {
    let mut user: Vec<(String, String)> = Vec::new();
    for o in overrides {
        match o.find('=') {
            Some(i) => user.push((o[..i].to_string(), o[i + 1..].to_string())),
            None if o == SET_KEY => user.push((o.clone(), "from=process".into())),
            None => {}
        }
    }
    let mut order: Vec<String> = Vec::new();
    let mut value: BTreeMap<String, String> = BTreeMap::new();
    for (k, v) in &user {
        if !order.contains(k) {
            order.push(k.clone());
        }
        value.insert(k.clone(), v.clone());
    }
    for b in base {
        let (k, v) = b.split_once('=').unwrap();
        if !user.iter().any(|(uk, _)| uk == k) {
            order.push(k.to_string());
            value.insert(k.to_string(), v.to_string());
        }
    }
    (order, value)
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 512, ..ProptestConfig::default() })]

    /// A-45: user env comes first (in the user's order), then the image env entries
    /// the user did not override, in image order. The effective value of a key is the
    /// user's last value, else the image's. Image entries for overridden keys are gone.
    #[test]
    fn a45_prop_user_env_first_then_unoverridden_image_env(base in base_env(), overrides in override_env()) {
        ensure_env();
        let got = merge_env(&base, &overrides);
        let (order, value) = model_merge(&base, &overrides);
        let mut first: Vec<String> = Vec::new();
        for e in &got {
            prop_assert!(e.contains('='), "entry without value: {:?}", e);
            if !first.iter().any(|k| k == key_of(e)) {
                first.push(key_of(e).to_string());
            }
        }
        prop_assert_eq!(&first, &order, "key order of {:?}", got);
        for k in &order {
            let last = got.iter().rev().find(|e| key_of(e) == k).unwrap();
            prop_assert_eq!(&last[k.len() + 1..], value[k].as_str(), "value of {} in {:?}", k, got);
        }
    }
}

#[test]
fn a45_example_override_moves_to_front() {
    let base = vec!["PATH=/usr/bin".to_string(), "A=1".to_string()];
    let over = vec!["B=2".to_string(), "A=3".to_string()];
    assert_eq!(merge_env(&base, &over), ["B=2", "A=3", "PATH=/usr/bin"]);
}

// ---------------------------------------------------------------------------------
// F-32 / F-33: waits must tell "record gone" apart from "record unreadable".

/// F-32: `wait_stopped` reports Err for an unreadable record and "gone" (None)
/// only for an absent one; a readable stopped record is returned.
#[test]
fn f32_prop_wait_stopped_separates_gone_from_unreadable() {
    isolated_store_case("ops::bug_pbt_g4b::f32_prop_wait_stopped_separates_gone_from_unreadable", || {
        let n = std::cell::Cell::new(0usize);
        store_runner(96)
            .run(&(fault(), 0i32..256), |(f, stale)| {
                n.set(n.get() + 1);
                let h = faulted_record(n.get(), &f, stale);
                let got = match wait_stopped(&h.id, Duration::ZERO) {
                    Ok(Some(c)) => Seen::Exit(c.state.exit_code),
                    Ok(None) => Seen::Gone,
                    Err(_) => Seen::Error,
                };
                prop_assert_eq!(got, model(&f, false), "fault {:?}", f);
                Ok(())
            })
            .unwrap();
    });
}

/// F-33: `docker wait` (`wait_exit`) prints an exit code only for a readable exited
/// record (the recorded one) or for a record that is gone (the last code seen);
/// an unreadable or replaced record is an error, never a stale code.
#[test]
fn f33_prop_wait_exit_never_reports_a_code_for_an_unreadable_record() {
    isolated_store_case("ops::bug_pbt_g4b::f33_prop_wait_exit_never_reports_a_code_for_an_unreadable_record", || {
        let n = std::cell::Cell::new(0usize);
        store_runner(96)
            .run(&(fault(), 0i32..256), |(f, stale)| {
                n.set(n.get() + 1);
                let h = faulted_record(n.get(), &f, stale);
                let got = match wait_exit(&h) {
                    Ok(code) => Seen::Exit(code),
                    Err(_) => Seen::Error,
                };
                let want = match model(&f, true) {
                    Seen::Gone => Seen::Exit(stale),
                    s => s,
                };
                prop_assert_eq!(got, want, "fault {:?}", f);
                Ok(())
            })
            .unwrap();
    });
}

#[test]
fn f33_example_corrupt_state_is_an_error() {
    isolated_store_case("ops::bug_pbt_g4b::f33_example_corrupt_state_is_an_error", || {
        let h = faulted_record(1, &Fault::StateCorrupt(b"{broken"), 9);
        assert!(wait_exit(&h).is_err());
        assert!(wait_stopped(&h.id, Duration::ZERO).is_err());
    });
}
