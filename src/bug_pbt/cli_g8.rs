//! Fail-closed property for `docker rmi` (tests/bug_pbt/bugs/F-30.json), with the
//! store harness of `ops::bug_pbt_g8`. Expected outcomes come from Docker's rmi
//! rules: removing a tag of a multi-tag image only untags it; otherwise an image a
//! container uses is a conflict without `-f`; an unused one is deleted.

use super::*;
use crate::ops::bug_pbt_g8::*;
use proptest::prelude::*;

fn rmi(k: usize) -> Result<()> {
    match cmd_rmi(vec![format!("img{}:latest", k)], false)? {
        0 => Ok(()),
        code => Err(anyhow!("rmi exited {}", code)),
    }
}

/// F-30: under any store fault, `rmi IMAGE` (no -f) fails with the store
/// unchanged or behaves as on the intact store, which follows the model.
#[test]
fn f30_prop_rmi_fails_closed_on_container_read_errors() {
    crate::ops::bug_pbt_g8::in_child("cli::bug_pbt_g8::f30_prop_rmi_fails_closed_on_container_read_errors", || {
        proptest!(proptest_config(128), |(spec in store_spec(), repos in repos_spec(), f in image_fault(), k in 0usize..4)| {
            let base = std::path::PathBuf::from(std::env::var_os("FAST_DOCKER_G8_BASE").unwrap());
            let r2 = repos.clone();
            let clean = fail_closed(&base, &spec, &f, &move |_| image_setup(&r2), &|_| rmi(k))?;
            // Model of the intact store.
            let target = repos.tags.get(k).copied().flatten();
            let removed = |i: usize| clean.delta.get(&std::path::PathBuf::from("image/meta").join(image_id(i).trim_start_matches("sha256:"))).is_some_and(|d| d == "removed");
            match target {
                None => prop_assert!(clean.result.is_err() && clean.delta.is_empty(), "no such image: {:?} {:?}", clean.result, clean.delta),
                Some(i) => {
                    let tags = repos.tags.iter().filter(|t| **t == Some(i)).count();
                    let used = spec.containers.iter().any(|c| c.image == i);
                    if tags > 1 {
                        prop_assert!(clean.result.is_ok() && !removed(i), "untag only: {:?} {:?}", clean.result, clean.delta);
                    } else if used {
                        prop_assert!(clean.result.is_err() && clean.delta.is_empty(), "in use: {:?} {:?}", clean.result, clean.delta);
                    } else {
                        prop_assert!(clean.result.is_ok() && removed(i), "unused: {:?} {:?}", clean.result, clean.delta);
                    }
                }
            }
        });
    });
}

/// F-30: the reproduction: the only user of an image cannot be read.
#[test]
fn f30_example_rmi_with_unreadable_user() {
    crate::ops::bug_pbt_g8::in_child("cli::bug_pbt_g8::f30_example_rmi_with_unreadable_user", || {
        let spec = StoreSpec { volumes: vec![false], containers: vec![CtrSpec { mounts: vec![], image: 0, running: false, paused: false, network: 0 }], warm: true };
        fresh_root(&util::root(), "ex");
        build_store(&spec);
        image_setup(&ReposSpec { tags: vec![Some(0)], variants: vec![vec![]] });
        inject(&spec, &Fault::State(0, Damage::Corrupt));
        assert!(rmi(0).is_err());
        assert!(util::root().join("image/meta").join(image_id(0).trim_start_matches("sha256:")).exists());
    });
}
