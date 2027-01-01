//! Past-bug properties of checking a compose file against the specification's
//! schema (tests/bug_pbt/bugs: G-43), from rules the schema states for the
//! generated fields, not from this module's reading of it.

use super::*;
use proptest::prelude::*;

fn service(field: &str, v: Value) -> Value {
    json!({"services": {"a": {"image": "x", field: v}}})
}

proptest! {
    #![proptest_config(ProptestConfig { failure_persistence: None, ..ProptestConfig::default() })]

    /// G-43: lists of unique strings refuse exactly the lists with a repeated item.
    #[test]
    fn g43_prop_repeated_items_are_refused(field in proptest::sample::select(vec!["cap_add", "cap_drop", "security_opt", "dns_opt", "external_links", "links", "volumes_from", "group_add", "expose", "ports", "volumes"]), items in proptest::collection::vec("[a-d]", 0..5)) {
        let unique = items.iter().collect::<std::collections::BTreeSet<_>>().len() == items.len();
        prop_assert_eq!(validate(&service(field, json!(items))).is_ok(), unique, "{} {:?}", field, items);
    }

    /// G-43: a value of a type the field does not have, a number out of its range
    /// and an unknown field are refused; `x-` fields are not.
    #[test]
    fn g43_prop_wrong_types_ranges_and_names_are_refused(
        (field, kinds) in proptest::sample::select(vec![("user", "s"), ("container_name", "s"), ("hostname", "s"), ("privileged", "bs"), ("read_only", "bs"), ("tty", "bs"), ("cap_add", "a"), ("volumes", "a"), ("healthcheck", "o"), ("working_dir", "s")]),
        (kind, value) in prop_oneof![Just(('s', json!("v"))), any::<bool>().prop_map(|b| ('b', json!(b))), (0i64..99).prop_map(|n| ('n', json!(n))), Just(('a', json!(["v"]))), Just(('o', json!({})))],
        score in -2000i64..2000,
        unknown in "[a-z]{3}_zz",
    ) {
        let verdict = validate(&service(field, value.clone()));
        prop_assert_eq!(verdict.is_ok(), kinds.contains(kind), "{}: {}", field, value);
        prop_assert_eq!(validate(&service("oom_score_adj", json!(score))).is_ok(), (-1000..=1000).contains(&score));
        prop_assert!(validate(&service(&unknown, json!(1))).is_err());
        let extension = format!("x-{unknown}");
        prop_assert!(validate(&service(&extension, json!(1))).is_ok());
    }
}
