//! Past-bug properties for the image store (tests/bug_pbt/bugs/{A-24,A-49}.json).
//! A-24 drives the real `pull` against an in-test registry with injected
//! faults; A-49 checks `overlay_lowers` against a small model.

use super::*;
use crate::transfer::bug_pbt_g6b::support::*;
use proptest::prelude::*;
use proptest::test_runner::TestCaseError;

fn image_with(diff_ids: Vec<String>) -> Image {
    let mut config = ImageConfig::default();
    config.rootfs.diff_ids = diff_ids;
    Image { id: "sha256:x".into(), config, meta: Default::default(), tags: vec![], variant_of: vec![], index_id: None, ref_key: None }
}

proptest! {
    #![proptest_config(proptest::test_runner::Config { cases: 512, failure_persistence: None, ..Default::default() })]

    /// A-49: the overlay lowerdir list of an image whose layers repeat (legal
    /// in OCI: identical empty RUN layers) names every layer directory once,
    /// topmost first: it is reverse(diff_ids) with the `sha256:` prefix
    /// dropped, keeping only the first (topmost) occurrence of each layer;
    /// `sha256:abc` and `abc` are the same layer.
    #[test]
    fn a49_prop_overlay_lowers_list_each_layer_once_topmost_first(
        picks in proptest::collection::vec((0usize..4, any::<bool>()), 0..9),
    ) {
        let pool = ["5f70bf18a086007016e948b04aed3b82103a36bea41755b6cddfaf10ace3c6ef", "a3ed95caeb02ffe68cdd9fd84406680ae93d633cb16422d00e8a7c22955b46d4", "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855", "0123"];
        let diff_ids: Vec<String> = picks.iter().map(|(i, p)| format!("{}{}", if *p { "sha256:" } else { "" }, pool[*i])).collect();
        let mut want: Vec<String> = Vec::new();
        for (i, _) in picks.iter().rev() {
            if !want.iter().any(|w| w == pool[*i]) {
                want.push(pool[*i].to_string());
            }
        }
        prop_assert_eq!(image_with(diff_ids.clone()).overlay_lowers(), want, "diff_ids {:?}", diff_ids);
    }
}

/// A-49: the commit's case: two identical empty layers around another one.
#[test]
fn a49_example_repeated_empty_layers() {
    let e = "sha256:5f70bf18a086007016e948b04aed3b82103a36bea41755b6cddfaf10ace3c6ef".to_string();
    let x = "sha256:a3ed95caeb02ffe68cdd9fd84406680ae93d633cb16422d00e8a7c22955b46d4".to_string();
    let lowers = image_with(vec![e.clone(), x.clone(), e.clone()]).overlay_lowers();
    assert_eq!(lowers, vec![e.trim_start_matches("sha256:").to_string(), x.trim_start_matches("sha256:").to_string()]);
}

const T: &str = "image::bug_pbt_g6b::";

/// Registry answers to the manifest request of a pull.
fn fault() -> impl Strategy<Value = Option<Fault>> {
    prop_oneof![
        Just(None),
        Just(Some(Fault::Unauthorized)),
        prop_oneof![Just(400u16), Just(403), Just(404), Just(405), Just(429), Just(500), Just(502), Just(503)].prop_map(|c| Some(Fault::Status(c))),
    ]
}

fn denied_text(familiar: &str) -> String {
    format!("pull access denied for {}, repository does not exist or may require 'docker login'", familiar)
}

/// A-24: a pull whose manifest request is refused for authorization (401
/// after the token dance, or 403) fails with exactly Docker's "pull access
/// denied" error (a `PullDenied`, without an appended cause); any other
/// failure (404 manifest unknown, 4xx/5xx) is reported as itself and is not
/// called access-denied; no progress line is printed before the manifest
/// resolves, while a successful pull starts with "<tag>: Pulling from <repo>".
#[test]
fn a24_prop_pull_errors_are_classified_and_print_nothing_first() {
    isolated(&format!("{}a24_prop_pull_errors_are_classified_and_print_nothing_first", T), || {
        let strat = (fault(), image_spec(registry_comp().boxed(), 0), prop_oneof![Just("app"), Just("team/app"), Just("a/b/c")], prop_oneof![Just("v1"), Just("latest")]);
        runner(48).run(&strat, |(fault, spec, repo, tag)| {
            reset_store();
            let reg = MiniRegistry::start();
            reg.publish(repo, tag, &Top::Single(gen_image(&spec)));
            reg.state.lock().unwrap().manifest_fault = fault;
            let name = format!("{}/{}:{}", reg.host, repo, tag);
            let mut out = Vec::new();
            let res = pull(&name, None, &mut PullOutput { out: &mut out, quiet: false });
            let out = String::from_utf8_lossy(&out).to_string();
            match fault {
                None => {
                    prop_assert!(res.is_ok(), "pull failed: {:?}", res.err());
                    prop_assert_eq!(out.lines().next().map(String::from), Some(format!("{}: Pulling from {}", tag, repo)));
                }
                Some(f) => {
                    let e = res.err().ok_or_else(|| TestCaseError::fail("pull succeeded against a failing registry"))?;
                    prop_assert_eq!(out.as_str(), "", "output before the failure");
                    let denied = matches!(f, Fault::Unauthorized | Fault::Status(403));
                    prop_assert_eq!(e.downcast_ref::<PullDenied>().is_some(), denied, "{:?}: {:#}", f, e);
                    if denied {
                        prop_assert_eq!(format!("{:#}", e), denied_text(&format!("{}/{}", reg.host, repo)));
                    } else {
                        let msg = format!("{:#}", e);
                        prop_assert!(!msg.contains("pull access denied"), "{:?} reported as access denied: {}", f, msg);
                        match f {
                            Fault::Status(404) => prop_assert!(msg.contains("manifest unknown"), "{}", msg),
                            Fault::Status(c) => prop_assert!(msg.contains(&format!("injected fault {}", c)), "{}", msg),
                            Fault::Unauthorized => unreachable!(),
                        }
                    }
                }
            }
            Ok(())
        }).unwrap();
    });
}

/// A-24: a registry that fails with 500 is not "pull access denied".
#[test]
fn a24_example_server_error_is_not_access_denied() {
    isolated(&format!("{}a24_example_server_error_is_not_access_denied", T), || {
        reset_store();
        let reg = MiniRegistry::start();
        reg.state.lock().unwrap().manifest_fault = Some(Fault::Status(500));
        let mut out = Vec::new();
        let e = pull(&format!("{}/app:1", reg.host), None, &mut PullOutput { out: &mut out, quiet: false }).unwrap_err();
        assert!(e.downcast_ref::<PullDenied>().is_none());
        assert!(out.is_empty());
    });
}
