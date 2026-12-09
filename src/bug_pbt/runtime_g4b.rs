//! Property tests for past bugs in container start errors (tests/bug_pbt/bugs/A-41.json).
//! The expected message is Docker 29's text for an entrypoint that cannot be executed,
//! written out here, not taken from `start_error`.

use super::*;
use proptest::prelude::*;

const OCI_PREFIX: &str = "failed to create task for container: failed to create shim task: OCI runtime create failed: runc create failed: unable to start container process: error during container init: ";

/// Texts the init child reports, plus texts that already carry Docker's prefix (or a
/// part of it) and arbitrary text.
fn text() -> impl Strategy<Value = String> {
    prop_oneof![
        "[a-z]{1,8}".prop_map(|c| format!("exec: \"{}\": executable file not found in $PATH", c)),
        "/[a-z]{1,8}".prop_map(|c| format!("exec: \"{}\": permission denied", c)),
        "[ -~]{0,30}".prop_map(|s| format!("failed to create task{}", s)),
        "[ -~]{0,30}".prop_map(|s| format!("failed to create{}", s)),
        "[ -~]{0,40}",
    ]
}

fn code() -> impl Strategy<Value = i32> {
    prop_oneof![Just(125), Just(126), Just(127), Just(128), Just(0), Just(1), 0i32..256]
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 512, ..ProptestConfig::default() })]

    /// A-41: a start failure keeps its exit code; for 126/127 (cannot execute / not
    /// found) the message carries Docker's OCI runtime prefix exactly once, otherwise
    /// it is the reported text unchanged.
    #[test]
    fn a41_prop_unexecutable_entrypoint_has_oci_prefix(code in code(), text in text()) {
        let e = start_error(code, &text);
        prop_assert_eq!(exit_code_of(&e), code);
        let msg = error_message(&e);
        let expected = if (code == 126 || code == 127) && !text.starts_with("failed to create task") {
            format!("{}{}", OCI_PREFIX, text)
        } else {
            text.clone()
        };
        prop_assert_eq!(&msg, &expected);
    }
}

#[test]
fn a41_example_missing_command() {
    let e = start_error(127, "exec: \"nosuch\": executable file not found in $PATH");
    assert_eq!(exit_code_of(&e), 127);
    assert_eq!(
        error_message(&e),
        "failed to create task for container: failed to create shim task: OCI runtime create failed: runc create failed: unable to start container process: error during container init: exec: \"nosuch\": executable file not found in $PATH"
    );
}
