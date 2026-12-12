//! Fail-closed properties for image untag/delete (tests/bug_pbt/bugs/{F-28,F-29}.json),
//! with the store harness of `ops::bug_pbt_g8`. The expected removals come from a
//! model of Docker's reference rules: an image's files go only when no tag,
//! platform variant or container references it.

use super::*;
use crate::ops::bug_pbt_g8::*;
use proptest::prelude::*;
use std::cell::RefCell;
use std::collections::BTreeSet;

#[derive(Debug, Clone)]
enum ImgOp {
    Untag(usize),
    Delete(usize),
}

fn img_op() -> impl Strategy<Value = ImgOp> {
    prop_oneof![(0usize..4).prop_map(ImgOp::Untag), (0..IMAGES).prop_map(ImgOp::Delete)]
}

/// Runs the operation through `untag_in`/`delete_in` with an event
/// collector; a failure must not have emitted any event.
fn run_op(op: &ImgOp) -> Result<(bool, Vec<(String, String)>)> {
    let events = RefCell::new(Vec::new());
    let emit = |action: &str, id: &str, _: &[(&str, &str)]| events.borrow_mut().push((action.to_string(), id.to_string()));
    let r = match op {
        ImgOp::Untag(k) => untag_in(&util::root(), &crate::ops::bug_pbt_g8::tag_key(*k), emit),
        ImgOp::Delete(i) => delete_in(&util::root(), &image_id(*i), emit).map(|_| true),
    };
    let events = events.into_inner();
    match r {
        Ok(v) => Ok((v, events)),
        Err(e) => {
            assert!(events.is_empty(), "failed ({:#}) after emitting {:?}", e, events);
            Err(e)
        }
    }
}

/// Model: the image indices whose meta and blob the operation removes.
fn model_removed(r: &ReposSpec, s: &StoreSpec, op: &ImgOp) -> BTreeSet<usize> {
    let used: BTreeSet<usize> = s.containers.iter().map(|c| c.image).collect();
    // (tag, variants) per key after the operation, and the candidates.
    let mut keys: Vec<(Option<usize>, Vec<usize>)> = r.tags.iter().zip(&r.variants).map(|(t, v)| (*t, if t.is_some() && !v.is_empty() { let mut all = vec![t.unwrap()]; all.extend(v); all } else { vec![] })).collect();
    let (candidates, deleted): (Vec<usize>, Option<usize>) = match op {
        ImgOp::Untag(k) => {
            let Some((tag, vars)) = keys.get_mut(*k) else { return BTreeSet::new() };
            let removed = tag.take();
            let children = std::mem::take(vars);
            (children.into_iter().filter(|c| Some(*c) != removed).collect(), None)
        }
        ImgOp::Delete(i) => {
            let mut children = Vec::new();
            for (tag, vars) in keys.iter_mut() {
                if *tag == Some(*i) {
                    children.extend(vars.iter().copied().filter(|c| c != i));
                    *tag = None;
                }
                vars.retain(|v| v != i);
                if tag.is_none() {
                    vars.clear();
                }
            }
            (children, Some(*i))
        }
    };
    let referenced = |c: usize| keys.iter().any(|(t, v)| *t == Some(c) || v.contains(&c));
    let mut out: BTreeSet<usize> = candidates.into_iter().filter(|c| !referenced(*c) && !used.contains(c)).collect();
    out.extend(deleted);
    out
}

fn removed_images(delta: &BTreeMap<PathBuf, String>) -> BTreeSet<usize> {
    (0..IMAGES).filter(|i| {
        let hex = image_id(*i).trim_start_matches("sha256:").to_string();
        let gone = |dir: &str| delta.get(&PathBuf::from("image").join(dir).join(&hex)).is_some_and(|d| d == "removed");
        assert_eq!(gone("meta"), gone("blobs/sha256"), "image {} half removed: {:?}", i, delta);
        gone("meta")
    }).collect()
}

fn case(spec: StoreSpec, repos: ReposSpec, f: Fault, op: ImgOp) -> std::result::Result<(), TestCaseError> {
    let base = PathBuf::from(std::env::var_os("FAST_DOCKER_G8_BASE").unwrap());
    let r2 = repos.clone();
    let clean = fail_closed(&base, &spec, &f, &move |_| image_setup(&r2), &|_| run_op(&op))?;
    prop_assert!(clean.result.is_ok(), "fault-free {:?} failed: {:?}", op, clean.result);
    prop_assert_eq!(removed_images(&clean.delta), model_removed(&repos, &spec, &op), "{:?} on {:?} with containers using {:?}", op, repos, spec.containers.iter().map(|c| c.image).collect::<Vec<_>>());
    Ok(())
}

/// F-28: whatever happens to repositories.json (corrupt, a directory) or to
/// the container records, untag/delete either fail with the store unchanged
/// and no event, or behave as on the intact store; the intact store removes
/// exactly the images the reference model says are unreferenced.
#[test]
fn f28_prop_untag_and_delete_never_rebuild_repositories_from_a_failed_read() {
    in_child("image::bug_pbt_g8::f28_prop_untag_and_delete_never_rebuild_repositories_from_a_failed_read", || {
        proptest!(proptest_config(96), |(spec in store_spec(), repos in repos_spec(), damage in prop_oneof![Just(Damage::Corrupt), Just(Damage::Directory)], op in img_op())| {
            case(spec, repos, Fault::Repositories(damage), op)?;
        });
    });
}

/// F-29: under any container-store fault, the variant garbage collection of
/// untag/delete never removes an image a container uses: the operation fails
/// with the store unchanged or behaves as on the intact store.
#[test]
fn f29_prop_variant_gc_fails_closed_on_container_read_errors() {
    in_child("image::bug_pbt_g8::f29_prop_variant_gc_fails_closed_on_container_read_errors", || {
        proptest!(proptest_config(128), |(spec in store_spec(), repos in repos_spec(), f in image_fault(), op in img_op())| {
            case(spec, repos, f, op)?;
        });
    });
}
