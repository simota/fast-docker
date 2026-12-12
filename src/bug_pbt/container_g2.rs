//! Property tests for past bugs in container name validation
//! (tests/bug_pbt/bugs/A-40.json). The validity model is Docker's
//! `^[a-zA-Z0-9][a-zA-Z0-9_.-]+$`, written out here.

use super::*;
use proptest::prelude::*;

/// Docker's rule for names of two or more characters (fast-docker also accepts a
/// single alphanumeric character, which this model does not decide).
fn docker_valid(n: &str) -> bool {
    let mut cs = n.chars();
    match cs.next() {
        Some(c) if c.is_ascii_alphanumeric() => cs.all(|c| c.is_ascii_alphanumeric() || "_.-".contains(c)),
        _ => false,
    }
}

fn any_name() -> impl Strategy<Value = String> {
    prop_oneof![
        "[a-zA-Z0-9][a-zA-Z0-9_.-]{1,10}",
        "[a-zA-Z0-9_. /:@é!-]{0,8}",
        Just(String::new()),
    ]
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 512, ..ProptestConfig::default() })]

    /// A-40: a rejected name gets Docker 29's text
    /// "invalid container name (<n>): only [a-zA-Z0-9][a-zA-Z0-9_.-] are allowed";
    /// names of two or more characters are accepted iff Docker's pattern matches.
    #[test]
    fn a40_prop_invalid_name_message_matches_docker(n in any_name()) {
        let r = validate_name(&n);
        if n.chars().count() >= 2 || n.is_empty() {
            prop_assert_eq!(r.is_ok(), docker_valid(&n), "{:?}", n);
        }
        if let Err(e) = r {
            prop_assert_eq!(e.to_string(), format!("invalid container name ({}): only [a-zA-Z0-9][a-zA-Z0-9_.-] are allowed", n));
        }
    }
}

/// A-40: the commit's case.
#[test]
fn a40_example_space_in_name() {
    assert_eq!(validate_name("a b").unwrap_err().to_string(), "invalid container name (a b): only [a-zA-Z0-9][a-zA-Z0-9_.-] are allowed");
}
