//! Property tests for past bugs in list/prune filters (tests/bug_pbt/bugs/*.json).
//! Expected results come from small reference models written from moby's
//! `filters.Args` semantics, not from this module's matchers.

use super::*;
use proptest::prelude::*;

fn ctr_at(i: usize, created: i128) -> Container {
    let mut c = Container { id: format!("{:064x}", i + 1), name: format!("c{}", i), created, ..Default::default() };
    c.state.status = "exited".into();
    c
}

/// Reference times near each other and near the candidates (ties, ±1).
fn time() -> impl Strategy<Value = i128> {
    (0i128..6).prop_map(|t| 1000 + t)
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 512, ..ProptestConfig::default() })]

    /// D-34: every `before` / `since` reference constrains the result (all must
    /// hold), so the result is the same for any order of the values.
    #[test]
    fn d34_prop_every_time_reference_applies_in_any_order(
        created in proptest::collection::vec(time(), 1..6),
        before in proptest::collection::vec(time(), 0..4),
        since in proptest::collection::vec(time(), 0..4),
        rot in 0usize..4,
    ) {
        let cs: Vec<Container> = created.iter().enumerate().map(|(i, t)| ctr_at(i, *t)).collect();
        let refs: BTreeMap<String, i128> = before.iter().chain(since.iter()).map(|t| (format!("r{}", t), *t)).collect();
        let lookup = |r: &str| refs.get(r).copied().ok_or_else(|| anyhow!("No such container: {}", r));
        let model = |c: &Container| before.iter().all(|t| c.created < *t) && since.iter().all(|t| c.created > *t);
        for order in 0..2 {
            let mut f = Filters::default();
            let (mut b, mut s) = (before.clone(), since.clone());
            if order == 1 { b.reverse(); s.reverse(); let n = b.len().max(1); b.rotate_left(rot % n); }
            b.iter().for_each(|t| f.add("before", &format!("r{}", t)));
            s.iter().for_each(|t| f.add("since", &format!("r{}", t)));
            let cf = ContainerFilter::compile_with(f.clone(), lookup, |_| None).unwrap();
            for c in &cs {
                prop_assert_eq!(cf.matches(c), model(c), "container created {} before {:?} since {:?}", c.created, b, s);
            }
            let imf = ImageFilter::compile_with(f, lookup).unwrap();
            for c in &cs {
                let mut config = crate::image::ImageConfig::default();
                config.created = Some(crate::util::rfc3339(c.created));
                let img = Image { id: "sha256:x".into(), config, meta: Default::default(), tags: vec!["x:1".into()], variant_of: vec![], index_id: None, ref_key: None };
                prop_assert_eq!(imf.matches(&img), model(c), "image created {} before {:?} since {:?}", c.created, b, s);
            }
        }
    }
}

/// D-34: the PR #1 review case: before=[older, newer] must exclude what lies
/// between the two references.
#[test]
fn d34_example_pr1_review_before_older_and_newer() {
    let at = |r: &str| Ok(if r == "older" { 10 } else { 20 });
    let mut f = Filters::default();
    f.add("before", "older");
    f.add("before", "newer");
    let cf = ContainerFilter::compile_with(f, at, |_| None).unwrap();
    assert!(!cf.matches(&ctr_at(0, 15)));
    assert!(cf.matches(&ctr_at(0, 5)));
}
