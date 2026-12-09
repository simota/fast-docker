//! Property tests for past bugs in healthcheck configs (tests/bug_pbt/bugs/C-11.json, C-12.json).
//! Expected values come from Docker's `container.HealthConfig` JSON contract
//! (five `time.Duration`/int fields with `omitempty`), written out here as a
//! table, not from `to_json` / `from_json`.

use super::*;
use proptest::prelude::*;

/// Docker's duration keys and the matching field of a config.
const DURATIONS: [&str; 5] = ["Interval", "Timeout", "StartPeriod", "StartInterval", "Retries"];

fn field(h: &HealthConfig, k: &str) -> i64 {
    match k {
        "Interval" => h.interval,
        "Timeout" => h.timeout,
        "StartPeriod" => h.start_period,
        "StartInterval" => h.start_interval,
        "Retries" => h.retries,
        _ => unreachable!(),
    }
}

fn test_cmd() -> impl Strategy<Value = Vec<String>> {
    prop_oneof![
        Just(vec![]),
        Just(vec!["NONE".to_string()]),
        proptest::collection::vec("[a-z ]{0,6}", 0..3).prop_map(|a| std::iter::once("CMD".to_string()).chain(a).collect()),
        "[a-z ;|]{0,10}".prop_map(|s| vec!["CMD-SHELL".to_string(), s]),
    ]
}

/// Durations around 0 and the extremes, with negatives (a JSON body can carry them).
fn duration(nonneg: bool) -> BoxedStrategy<i64> {
    let s = prop_oneof![Just(0i64), Just(1), Just(1_000_000_000), Just(i64::MAX), 0i64..10_000_000_000];
    if nonneg { s.boxed() } else { prop_oneof![s, Just(-1i64), Just(i64::MIN), -10_000i64..0].boxed() }
}

fn config(nonneg: bool) -> impl Strategy<Value = HealthConfig> {
    (test_cmd(), duration(nonneg), duration(nonneg), duration(nonneg), duration(nonneg), duration(nonneg)).prop_map(|(test, interval, timeout, retries, start_period, start_interval)| HealthConfig { test, interval, timeout, retries, start_period, start_interval })
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 512, ..ProptestConfig::default() })]

    /// C-11: every field, StartInterval included, survives the JSON round trip
    /// (API body -> spec -> inspect) and the user-over-image merge keeps the
    /// user's positive value or falls back to the image's, field by field.
    #[test]
    fn c11_prop_start_interval_round_trips_and_merges(h in config(true), user in config(true), base in proptest::option::of(config(true))) {
        // Round trip through Docker's JSON shape.
        let back = HealthConfig::from_json(&h.to_json()).expect("an object is a config");
        prop_assert_eq!(&back, &h);
        // A Docker body written by hand (not by to_json) is read field by field.
        let mut body = serde_json::Map::new();
        body.insert("Test".into(), json!(h.test));
        for k in DURATIONS {
            body.insert(k.into(), json!(field(&h, k)));
        }
        prop_assert_eq!(HealthConfig::from_json(&Value::Object(body)).unwrap(), h.clone());
        // Merge: per field, user > 0 wins, else the image's value (0 without an image).
        let m = user.merged_over(base.as_ref());
        for k in DURATIONS {
            let b = base.as_ref().map(|b| field(b, k)).unwrap_or(0);
            let want = if field(&user, k) > 0 { field(&user, k) } else { b };
            prop_assert_eq!(field(&m, k), want, "merged {}", k);
        }
        let want_test = if user.test.is_empty() { base.as_ref().map(|b| b.test.clone()).unwrap_or_default() } else { user.test.clone() };
        prop_assert_eq!(&m.test, &want_test);
    }

    /// C-12: `Config.Healthcheck` has "Test" plus exactly the non-zero
    /// durations (Docker's omitempty), each with its value.
    #[test]
    fn c12_prop_to_json_omits_exactly_the_zero_durations(h in config(false)) {
        let v = h.to_json();
        let o = v.as_object().expect("object");
        let want: std::collections::BTreeSet<&str> = std::iter::once("Test").chain(DURATIONS.into_iter().filter(|k| field(&h, k) != 0)).collect();
        let got: std::collections::BTreeSet<&str> = o.keys().map(String::as_str).collect();
        prop_assert_eq!(got, want);
        prop_assert_eq!(&o["Test"], &json!(h.test));
        for k in DURATIONS.into_iter().filter(|k| field(&h, k) != 0) {
            prop_assert_eq!(o[k].as_i64(), Some(field(&h, k)), "{}", k);
        }
    }
}

/// C-11: `{"StartInterval": 5000000000}` from a create body reaches inspect.
#[test]
fn c11_example_start_interval_kept() {
    let h = HealthConfig::from_json(&json!({"Test": ["CMD", "true"], "StartInterval": 5_000_000_000i64})).unwrap();
    assert_eq!(h.start_interval, 5_000_000_000);
    assert_eq!(h.to_json()["StartInterval"], 5_000_000_000i64);
    assert_eq!(HealthConfig::default().merged_over(Some(&h)).start_interval, 5_000_000_000);
}

/// C-12: a check with only a test has no zero durations in its JSON.
#[test]
fn c12_example_no_zero_durations() {
    let h = HealthConfig { test: vec!["CMD".into(), "true".into()], ..Default::default() };
    assert_eq!(h.to_json(), json!({"Test": ["CMD", "true"]}));
}
