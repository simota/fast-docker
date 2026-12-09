//! Fail-closed property for reporting paths (tests/bug_pbt/bugs/F-42.json), with
//! the store harness of `ops::bug_pbt_g8`: `docker info` container counts,
//! `network inspect` endpoints and `images --tree` (manifest summaries) container
//! users. Under a store fault each query fails or answers as on the intact store,
//! which answers as the model (counts and users from the generated containers).

use super::*;
use crate::ops::bug_pbt_g8::*;
use proptest::prelude::*;
use std::collections::BTreeSet;

type Report = (Vec<i64>, Vec<BTreeSet<String>>, Vec<BTreeSet<String>>);

fn report() -> Result<Report> {
    let info = crate::cli::info_json()?;
    let counts = ["Containers", "ContainersRunning", "ContainersPaused", "ContainersStopped"].iter().map(|k| info[*k].as_i64().unwrap()).collect();
    let mut nets = Vec::new();
    for n in 0..NETWORKS {
        let net = crate::network::Network { id: format!("{:064x}", 0xd000 + n), name: net_name(n), driver: "bridge".into(), ..Default::default() };
        let v = crate::inspect::network(&net)?;
        nets.push(v["Containers"].as_object().unwrap().keys().cloned().collect());
    }
    let mut users = Vec::new();
    for i in 0..IMAGES {
        let mut u = BTreeSet::new();
        for m in manifest_summaries(&image::load(&image_id(i))?)? {
            for c in m["ImageData"]["Containers"].as_array().cloned().unwrap_or_default() {
                u.insert(c.as_str().unwrap().to_string());
            }
        }
        users.push(u);
    }
    Ok((counts, nets, users))
}

/// F-42: under any store fault, `docker info`, `network inspect` and the
/// manifest summaries fail or report exactly what the intact store reports;
/// the intact store reports the model's counts, endpoints and users.
#[test]
fn f42_prop_reports_never_hide_container_read_errors() {
    crate::ops::bug_pbt_g8::in_child("api::bug_pbt_g8::f42_prop_reports_never_hide_container_read_errors", || {
        proptest!(proptest_config(96), |(spec in store_spec(), f in fault())| {
            let base = std::path::PathBuf::from(std::env::var_os("FDOCK_G8_BASE").unwrap());
            let none = ReposSpec { tags: vec![], variants: vec![] };
            let clean = fail_closed(&base, &spec, &f, &move |_| image_setup(&none), &|_| report())?;
            let cs = &spec.containers;
            let running = cs.iter().filter(|c| c.running && !c.paused).count() as i64;
            let paused = cs.iter().filter(|c| c.paused).count() as i64;
            let n = cs.len() as i64;
            let nets: Vec<BTreeSet<String>> = (0..NETWORKS).map(|k| cs.iter().enumerate().filter(|(_, c)| c.running && c.network == k).map(|(i, _)| ctr_id(i)).collect()).collect();
            let users: Vec<BTreeSet<String>> = (0..IMAGES).map(|k| cs.iter().enumerate().filter(|(_, c)| c.image == k).map(|(i, _)| ctr_id(i)).collect()).collect();
            prop_assert_eq!(clean.result, Ok((vec![n, running, paused, n - running - paused], nets, users)));
        });
    });
}
