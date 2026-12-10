//! Past-bug properties for CLI image commands (tests/bug_pbt/bugs/C-19.json).

use super::*;
use crate::api::bug_pbt_g6b::{c19_case, c19_check};
use crate::transfer::bug_pbt_g6b::support::{isolated, runner};
use proptest::test_runner::TestCaseError;

/// C-19 (CLI): after `docker tag SRC DST`, DST shows the same image ID and
/// Descriptor as SRC (same generated cases as the API property).
#[test]
fn c19_prop_cli_tag_copies_the_source_descriptor() {
    isolated("cli::bug_pbt_g6b::c19_prop_cli_tag_copies_the_source_descriptor", || {
        runner(16)
            .run(&c19_case(), |case| {
                c19_check(&case, |src, repo, tag| {
                    dispatch(Cmd::Tag { source: src.to_string(), target: format!("{}:{}", repo, tag) })
                        .map(|_| ())
                        .map_err(|e| TestCaseError::fail(format!("tag: {:#}", e)))
                })
            })
            .unwrap();
    });
}
