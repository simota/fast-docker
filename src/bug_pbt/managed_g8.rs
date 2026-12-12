//! Fail-closed property for plugin disable/remove (tests/bug_pbt/bugs/F-31.json),
//! with the store harness of `ops::bug_pbt_g8`. A plugin may be disabled (and its
//! container removed) only when its container is known: read, or known absent.

use super::*;
use crate::ops::bug_pbt_g8::*;
use proptest::prelude::*;

const PLUGIN: &str = "g8-plugin:latest";

fn plugin() -> Plugin {
    Plugin { id: format!("{:064x}", 0xe000), name: PLUGIN.into(), enabled: true, ..Default::default() }
}

#[derive(Debug, Clone, Copy)]
enum PluginCtr {
    Missing,
    Created,
    Exited,
}

#[derive(Debug, Clone)]
enum PFault {
    /// A fault elsewhere in the store.
    Store(Fault),
    Config(Damage),
    State(Damage),
    IdMismatch,
}

fn pfault() -> impl Strategy<Value = PFault> {
    let damage = || prop_oneof![Just(Damage::Corrupt), Just(Damage::Directory)];
    prop_oneof![
        2 => fault().prop_map(PFault::Store),
        2 => damage().prop_map(PFault::Config),
        2 => damage().prop_map(PFault::State),
        1 => Just(PFault::IdMismatch),
    ]
}

/// The plugin, its payload and (unless missing) its container.
fn plugin_setup(ctr: PluginCtr) {
    let p = plugin();
    p.save().unwrap();
    fs::create_dir_all(dir(&p.id).join("payload")).unwrap();
    fs::write(dir(&p.id).join("payload/keep"), b"plugin data").unwrap();
    if let PluginCtr::Missing = ctr {
        return;
    }
    let mut c = Container { id: p.container_id(), name: "fast-docker-plugin-g8".into(), created: 1, ..Default::default() };
    c.create().unwrap();
    let status = if let PluginCtr::Created = ctr { "created" } else { "exited" };
    c.update_state(|s| s.status = status.into()).unwrap();
}

fn inject_plugin(ctr: PluginCtr, f: &PFault) {
    let cdir = container::containers_root().join(plugin().container_id());
    let file = |name: &str| cdir.join(name);
    if matches!(ctr, PluginCtr::Missing) {
        return;
    }
    match f {
        PFault::Store(_) => {}
        PFault::Config(d) | PFault::State(d) => {
            let p = file(if matches!(f, PFault::Config(_)) { "config.json" } else { "state.json" });
            let _ = fs::remove_file(&p);
            match d {
                Damage::Corrupt => fs::write(&p, b"{\"invalid\":").unwrap(),
                Damage::Directory => fs::create_dir_all(p.join("x")).unwrap(),
            }
        }
        PFault::IdMismatch => {
            let p = file("config.json");
            let mut v: serde_json::Value = serde_json::from_slice(&fs::read(&p).unwrap()).unwrap();
            v["id"] = json!(format!("{:064x}", 998));
            fs::write(&p, serde_json::to_vec(&v).unwrap()).unwrap();
        }
    }
}

/// F-31: under a fault in the plugin's container record or elsewhere in the
/// store, `plugin disable` and `plugin rm -f` fail with the store unchanged
/// or behave as on the intact store; on the intact store they disable the
/// plugin (and remove its container, or the plugin itself).
#[test]
fn f31_prop_plugin_disable_and_remove_fail_closed() {
    in_child("managed::bug_pbt_g8::f31_prop_plugin_disable_and_remove_fail_closed", || {
        proptest!(proptest_config(64), |(spec in store_spec(), ctr in prop_oneof![Just(PluginCtr::Missing), Just(PluginCtr::Created), Just(PluginCtr::Exited)], f in pfault(), rm in any::<bool>())| {
            let base = std::path::PathBuf::from(std::env::var_os("FAST_DOCKER_G8_BASE").unwrap());
            // Store faults go through the harness; plugin-container faults
            // are injected by setup on the faulted store (built first) only.
            let store_fault = if let PFault::Store(sf) = &f { sf.clone() } else { Fault::Nothing };
            let injected = std::cell::Cell::new(false);
            let f2 = f.clone();
            let setup = move |_: &StoreSpec| {
                plugin_setup(ctr);
                if !injected.replace(true) {
                    inject_plugin(ctr, &f2);
                }
            };
            let op = |_: &[Container]| -> Result<bool> {
                if rm { remove(PLUGIN, true).map(|_| false) } else { disable(PLUGIN, false).map(|p| p.enabled) }
            };
            let clean = fail_closed(&base, &spec, &store_fault, &setup, &op)?;
            prop_assert_eq!(&clean.result, &Ok(false));
            let p = plugin();
            let cdir = std::path::PathBuf::from("containers").join(p.container_id());
            prop_assert_eq!(clean.delta.get(&cdir).map(String::as_str), (!matches!(ctr, PluginCtr::Missing)).then_some("removed"));
            prop_assert_eq!(clean.delta.get(&std::path::PathBuf::from("plugins").join(&p.id)).map(String::as_str), rm.then_some("removed"));
        });
    });
}
