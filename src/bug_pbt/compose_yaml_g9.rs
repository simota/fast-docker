//! Past-bug property of YAML scalars (tests/bug_pbt/bugs/G-44.json): yaml.v3
//! resolves plain scalars without a tag and leaves those under a tag it does not
//! know strings.

use super::*;
use proptest::prelude::*;
use serde_json::json;

proptest! {
    #![proptest_config(ProptestConfig { failure_persistence: None, ..ProptestConfig::default() })]

    /// G-44: `!override` and other application tags keep the written text.
    #[test]
    fn g44_prop_scalars_under_application_tags_stay_strings(
        (text, resolved) in prop_oneof![
            any::<i32>().prop_map(|n| (n.to_string(), json!(n))),
            any::<bool>().prop_map(|b| (b.to_string(), json!(b))),
            Just(("null".to_string(), Value::Null)),
            Just(("~".to_string(), Value::Null)),
            (0i32..99).prop_map(|n| (format!("{n}.5"), json!(n as f64 + 0.5))),
            "[g-m][a-z]{2,6}".prop_filter("words", |s| !["inf", "nan", "null"].contains(&s.as_str())).prop_map(|s| (s.clone(), json!(s))),
        ],
        tag in prop_oneof![Just("!override"), Just("!custom"), Just("!x-y")],
    ) {
        let docs = load_documents(format!("plain: {text}\ntagged: {tag} {text}\nlist: [{text}, {tag} {text}]\n").as_bytes()).unwrap();
        prop_assert_eq!(&docs[0].0, &json!({"plain": resolved, "tagged": text, "list": [resolved, text]}));
    }
}
