//! Past-bug properties of `system prune` and of client variables
//! (tests/bug_pbt/bugs: G-15, G-72, G-82).

use super::*;
use proptest::prelude::*;

proptest! {
    #![proptest_config(ProptestConfig { failure_persistence: None, ..ProptestConfig::default() })]

    /// G-15: docker/cli refuses `until` exactly when `--volumes` is given; label
    /// filters never conflict with it.
    #[test]
    fn g15_prop_until_with_volumes_is_refused(
        volumes in any::<bool>(),
        untils in proptest::collection::vec("[1-9][0-9]?(h|m|s)|20[0-9]{2}-0[1-9]-1[0-9]", 0..3),
        labels in proptest::collection::vec("label!?=[a-z]{1,5}(=[a-z]{1,5})?", 0..3),
        until_first in any::<bool>(),
    ) {
        let untils: Vec<String> = untils.iter().map(|u| format!("until={u}")).collect();
        let given: Vec<String> = if until_first { untils.iter().chain(&labels).cloned().collect() } else { labels.iter().chain(&untils).cloned().collect() };
        let filters = crate::filters::Filters::from_cli(&given).unwrap();
        prop_assert_eq!(check_system_prune(volumes, &filters).is_err(), volumes && !untils.is_empty());
    }
}

/// G-72: `exec -e NAME` passes the client's value. A name the client has not set
/// stays a bare name, which tells the engine to drop the variable, and is skipped
/// in an env file, as docker/cli's `ReadKVEnvStrings` does.
#[test]
fn g72_prop_exec_names_take_the_value_of_the_client() {
    crate::ops::bug_pbt_g8::isolated("cli::bug_pbt_g9::g72_prop_exec_names_take_the_value_of_the_client", || {
        let config = ProptestConfig { cases: 64, failure_persistence: None, ..ProptestConfig::default() };
        proptest!(config, |(set in proptest::collection::btree_map("G72_[A-C]", "[a-z =]{0,6}", 0..4), given in proptest::collection::vec(("G72_[A-D]", proptest::option::of("[a-z=]{0,4}")), 0..5), from_file in any::<bool>())| {
            for name in ["G72_A", "G72_B", "G72_C", "G72_D"] {
                std::env::remove_var(name);
            }
            set.iter().for_each(|(k, v)| std::env::set_var(k, v));
            let args: Vec<String> = given.iter().map(|(k, v)| v.as_ref().map_or(k.clone(), |v| format!("{k}={v}"))).collect();
            let want: Vec<String> = given.iter().filter_map(|(k, v)| v.as_ref().or(set.get(k)).map(|v| format!("{k}={v}")).or((!from_file).then(|| k.clone()))).collect();
            let file = util::root().join("env-file");
            std::fs::write(&file, args.join("\n")).unwrap();
            let got = if from_file { remote::client_env(&[], &[file.to_str().unwrap().to_string()]) } else { remote::client_env(&args, &[]) };
            prop_assert_eq!(got.unwrap(), want);
        });
    });
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 96, failure_persistence: None, ..ProptestConfig::default() })]

    /// G-82: an env file keeps each value as written, trailing whitespace and quotes
    /// included, looks names without a value up, leaves unknown ones out and refuses
    /// names that are empty or contain whitespace.
    #[test]
    fn g82_prop_env_files_are_read_like_docker(
        lines in proptest::collection::vec((prop_oneof![Just(""), Just("  "), Just("\t")], "[A-C]", proptest::option::of("[a-z \"'=#\t]{0,8}"), prop_oneof![6 => Just(0u8), 1 => Just(1), 1 => Just(2)]), 0..6),
        bom in any::<bool>(),
        crlf in any::<bool>(),
        bad in proptest::option::weighted(0.2, prop_oneof![Just("=x"), Just("a b=x"), Just("a =x"), Just("a b")]),
    ) {
        let mut text = vec![];
        let mut want = vec![];
        for (indent, name, value, kind) in &lines {
            text.push(match (kind, value) {
                (1, _) => format!("{indent}#{name}=1"),
                (2, _) => indent.to_string(),
                (_, Some(v)) => format!("{indent}{name}={v}"),
                (_, None) => format!("{indent}{name}"),
            });
            if *kind == 0 {
                want.extend(value.clone().or((name == "A").then(|| "looked up".into())).map(|v| format!("{name}={v}")));
            }
        }
        text.extend(bad.map(String::from));
        let path = std::env::temp_dir().join(format!("fast-docker-g9-env-{}", util::random_id()));
        std::fs::write(&path, format!("{}{}", if bom { "\u{feff}" } else { "" }, text.join(if crlf { "\r\n" } else { "\n" }))).unwrap();
        let got = read_kv_file(path.to_str().unwrap(), |k| (k == "A").then(|| "looked up".into()));
        std::fs::remove_file(&path).unwrap();
        match bad {
            Some(_) => prop_assert!(got.is_err(), "{:?}", text),
            None => prop_assert_eq!(got.unwrap(), want, "{:?}", text),
        }
    }
}
