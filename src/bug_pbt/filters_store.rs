//! Store-level properties for past filter/prune bugs (A-06, A-08, A-23, A-46,
//! C-25, D-20): real stores under a private FAST_DOCKER_ROOT and the real Engine API
//! routes, driven in-process through `api::connect_in_process`. Each test runs
//! its cases in one child process of the test binary (FAST_DOCKER_ROOT is per
//! process; tests run in parallel), wiping the store between cases.

use super::model;
use super::{cases, labels, label_filter, pair, sel, single, time_str, SEC};
use crate::container::{Container, Mount};
use crate::filters::Filters;
use crate::util;
use proptest::prelude::*;
use proptest::test_runner::{TestCaseError, TestRunner};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::io::{Read, Write};

/// `ops::tests::isolated_store_case`: runs `body` in a child of the test
/// binary with its own FAST_DOCKER_ROOT.
fn isolated_store_case(test: &str, body: impl FnOnce()) {
    if std::env::var("FAST_DOCKER_G1_STORE_TEST").as_deref() == Ok(test) {
        body();
        return;
    }
    let root = std::env::temp_dir().join(format!("fast-docker-g1-store-{}", util::random_id()));
    std::fs::create_dir_all(&root).unwrap();
    let result = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", test, "--nocapture", "--test-threads=1"])
        .env("FAST_DOCKER_G1_STORE_TEST", test)
        .env("FAST_DOCKER_ROOT", &root)
        .output()
        .unwrap();
    let _ = std::fs::remove_dir_all(&root);
    let out = String::from_utf8_lossy(&result.stdout);
    assert!(result.status.success() && out.contains("1 passed"), "child case failed: {}\n{}", out, String::from_utf8_lossy(&result.stderr));
}

fn isolated_store_case_wiped(test: &str, body: impl FnOnce()) {
    isolated_store_case(test, || {
        wipe();
        body()
    })
}

/// Runs a property in the isolated store, starting every case from an empty store.
fn store_property<S: Strategy>(test: &str, n: u32, strategy: S, check: impl Fn(S::Value) -> Result<(), TestCaseError>) {
    isolated_store_case(test, || {
        let mut runner = TestRunner::new(cases(n));
        let r = runner.run(&strategy, |v| {
            wipe();
            check(v)
        });
        if let Err(e) = r {
            panic!("{}", e);
        }
    });
}

fn wipe() {
    if let Ok(rd) = std::fs::read_dir(util::root()) {
        for e in rd.flatten() {
            let _ = std::fs::remove_dir_all(e.path());
            let _ = std::fs::remove_file(e.path());
        }
    }
    crate::image::init_dirs().unwrap();
}

fn pct(s: &str) -> String {
    s.bytes().map(|b| if b.is_ascii_alphanumeric() { (b as char).to_string() } else { format!("%{:02X}", b) }).collect()
}

/// One request to the in-process Engine API; returns (status, JSON body).
fn api(method: &str, path: &str) -> (u16, Value) {
    let mut s = crate::api::connect_in_process().unwrap();
    write!(s, "{} {} HTTP/1.1\r\nHost: docker\r\nContent-Length: 0\r\nConnection: close\r\n\r\n", method, path).unwrap();
    s.shutdown(std::net::Shutdown::Write).unwrap();
    let mut raw = Vec::new();
    s.read_to_end(&mut raw).unwrap();
    let text = String::from_utf8_lossy(&raw).to_string();
    let (head, rest) = text.split_once("\r\n\r\n").unwrap_or((&text, ""));
    let status = head.split_whitespace().nth(1).and_then(|x| x.parse().ok()).unwrap_or(0);
    let body = if head.to_ascii_lowercase().contains("transfer-encoding: chunked") {
        let mut out = String::new();
        let mut r = rest;
        while let Some((len, after)) = r.split_once("\r\n") {
            let n = usize::from_str_radix(len.trim(), 16).unwrap_or(0);
            if n == 0 || after.len() < n {
                break;
            }
            out.push_str(&after[..n]);
            r = after[n..].trim_start_matches("\r\n");
        }
        out
    } else {
        rest.to_string()
    };
    (status, serde_json::from_str(&body).unwrap_or(Value::String(body)))
}

fn filters_param(pairs: &[(String, String)]) -> String {
    format!("filters={}", pct(&super::query_of(pairs)))
}

fn strs(v: &Value) -> BTreeSet<String> {
    v.as_array().map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect()).unwrap_or_default()
}

// ---------------------------------------------------------------- store writers

fn add_container(i: usize, labels: &BTreeMap<String, String>, created: i128, running: bool, image_id: &str, volume: Option<&str>) -> Container {
    let mut c = Container { id: format!("{:064x}", i + 1), name: format!("c{}", i), created, ..Default::default() };
    c.spec.labels = labels.clone();
    c.spec.image_id = image_id.into();
    if let Some(v) = volume {
        c.spec.mounts.push(Mount { kind: "volume".into(), name: v.into(), destination: "/data".into(), ..Default::default() });
    }
    c.create().unwrap();
    let me = std::process::id() as i32;
    let start = util::process_start_time(me).unwrap();
    c.update_state(|s| {
        if running {
            s.status = "running".into();
            s.pid = me;
            s.pid_start = start;
        } else {
            s.status = "exited".into();
        }
    })
    .unwrap();
    c
}

/// Registers an image (no layers) and tags it; returns its ID.
fn add_image(i: usize, created: i128, labels: &BTreeMap<String, String>, tags: &[String]) -> String {
    let mut cfg = crate::image::ImageConfig { created: Some(util::rfc3339(created)), architecture: "amd64".into(), os: "linux".into(), ..Default::default() };
    cfg.config.labels = Some(labels.clone());
    cfg.config.env = Some(vec![format!("IMAGE={}", i)]);
    cfg.rootfs.kind = "layers".into();
    let id = crate::image::register(&serde_json::to_vec(&cfg).unwrap(), None, None).unwrap();
    for t in tags {
        crate::image::tag(&id, t).unwrap();
    }
    id
}

fn stored_tags(id: &str) -> Vec<String> {
    crate::image::load(id).unwrap().tags
}

// ---------------------------------------------------------------- A-06

/// (labels, created seconds, tags, used by a container).
type GenImage = (BTreeMap<String, String>, i128, Vec<String>, bool);

#[derive(Clone, Debug)]
struct PruneCase {
    containers: Vec<(BTreeMap<String, String>, i128, bool)>,
    volumes: Vec<(BTreeMap<String, String>, bool, bool)>,
    images: Vec<GenImage>,
    pairs: Vec<(String, String)>,
    all: bool,
}

const IMAGE_TAGS: [&str; 5] = ["alpine:latest", "alpine:3.20", "myalpine:x", "reg.io/alpine:3.1", "busybox:1"];

fn prune_case() -> impl Strategy<Value = PruneCase> {
    let t = || (0i128..6).prop_map(|t| 1000 + t);
    (
        proptest::collection::vec((labels(), t(), any::<bool>()), 0..5),
        proptest::collection::vec((labels(), any::<bool>(), any::<bool>()), 0..4),
        proptest::collection::vec((labels(), t(), proptest::sample::subsequence(&IMAGE_TAGS[..], 0..3).prop_map(|v| v.into_iter().map(String::from).collect::<Vec<String>>()), any::<bool>()), 0..4),
        proptest::collection::vec(prop_oneof![pair("label", label_filter()), pair("label!", label_filter()), pair("until", time_str())], 0..4),
        any::<bool>(),
    )
        .prop_map(|(containers, volumes, mut images, pairs, all)| {
            // A tag names one image: the last image tagged with it keeps it.
            let mut seen = BTreeSet::new();
            for img in images.iter_mut().rev() {
                img.2.retain(|t| seen.insert(t.clone()));
            }
            PruneCase { containers, volumes, images, pairs: single(pairs, &["until"]), all }
        })
}

/// prune filter semantics: every `label`, no `label!`, created < until.
fn prune_model(pairs: &[(String, String)], labels: &BTreeMap<String, String>, created_s: i128) -> bool {
    model::eval(pairs, labels, |k, v| k == "until" && created_s < v.parse::<i128>().unwrap())
}

fn without_until(pairs: &[(String, String)]) -> Vec<(String, String)> {
    pairs.iter().filter(|(k, _)| k != "until").cloned().collect()
}

/// A-06: the container, volume and image prune endpoints remove exactly the
/// unused objects the filters select (labels, `label!`, `until`; volumes
/// `all`; images `dangling=false`) and keep everything else.
#[test]
fn a06_prop_prune_endpoints_remove_only_matching_objects() {
    store_property("filters::bug_pbt::store::a06_prop_prune_endpoints_remove_only_matching_objects", 24, prune_case(), |pc| {
        // Images first: containers below may use them.
        let imgs: Vec<String> = pc.images.iter().enumerate().map(|(i, (l, t, tags, _))| add_image(i, t * SEC, l, tags)).collect();
        let vols: Vec<String> = pc.volumes.iter().enumerate().map(|(i, (l, anon, _))| crate::ops::create_volume(&format!("v{}", i), "local", BTreeMap::new(), l.clone(), *anon).unwrap().name).collect();
        let mut n = 0;
        let mut users = |image: &str, volume: Option<&str>| {
            n += 1;
            add_container(100 + n, &BTreeMap::new(), 0, true, image, volume);
        };
        for (i, (_, _, _, used)) in pc.images.iter().enumerate() {
            if *used {
                users(&imgs[i], None);
            }
        }
        for (i, (_, _, used)) in pc.volumes.iter().enumerate() {
            if *used {
                users("", Some(&vols[i]));
            }
        }
        let ctrs: Vec<Container> = pc.containers.iter().enumerate().map(|(i, (l, t, running))| add_container(i, l, t * SEC, *running, "", None)).collect();

        // Containers: never running ones.
        let (status, body) = api("POST", &format!("/containers/prune?{}", filters_param(&pc.pairs)));
        prop_assert_eq!(status, 200, "{}", body);
        let want: BTreeSet<String> = ctrs.iter().zip(&pc.containers).filter(|(_, (l, t, running))| !running && prune_model(&pc.pairs, l, *t)).map(|(c, _)| c.id.clone()).collect();
        prop_assert_eq!(strs(&body["ContainersDeleted"]), want, "containers {:?} filters {:?}", pc.containers, pc.pairs);

        // Volumes: `until` is not a volume prune filter; `all` adds named volumes.
        let mut vpairs = without_until(&pc.pairs);
        if pc.all {
            vpairs.push(("all".into(), "true".into()));
        }
        let (status, body) = api("POST", &format!("/volumes/prune?{}", filters_param(&vpairs)));
        prop_assert_eq!(status, 200, "{}", body);
        let want: BTreeSet<String> = vols.iter().zip(&pc.volumes).filter(|(_, (l, anon, used))| (pc.all || *anon) && !used && prune_model(&without_until(&pc.pairs), l, 0)).map(|(v, _)| v.clone()).collect();
        prop_assert_eq!(strs(&body["VolumesDeleted"]), want, "volumes {:?} filters {:?}", pc.volumes, vpairs);

        // Images: dangling ones, or every unused one with dangling=false.
        let mut ipairs = pc.pairs.clone();
        if pc.all {
            ipairs.push(("dangling".into(), "false".into()));
        }
        let (status, body) = api("POST", &format!("/images/prune?{}", filters_param(&ipairs)));
        prop_assert_eq!(status, 200, "{}", body);
        let deleted: BTreeSet<String> = body["ImagesDeleted"].as_array().unwrap().iter().filter_map(|e| e["Deleted"].as_str().map(String::from)).collect();
        let want: BTreeSet<String> = imgs.iter().zip(&pc.images).filter(|(_, (l, t, tags, used))| !used && (pc.all || tags.is_empty()) && prune_model(&pc.pairs, l, *t)).map(|(id, _)| id.clone()).collect();
        prop_assert_eq!(deleted, want, "images {:?} filters {:?}", pc.images, ipairs);
        Ok(())
    });
}

// ---------------------------------------------------------------- D-20

/// D-20: the image prune report lists, for every removed image, one
/// `Untagged` entry per tag followed by its `Deleted` entry, like moby's
/// `ImageDeleteResponseItem` list, and agrees with the CLI's report lines.
#[test]
fn d20_prop_image_prune_reports_untagged_then_deleted() {
    let strategy = proptest::collection::vec((proptest::sample::subsequence(&IMAGE_TAGS[..], 0..4), any::<bool>()), 1..5).prop_map(|mut imgs| {
        let mut seen = BTreeSet::new();
        for img in imgs.iter_mut().rev() {
            img.0.retain(|t| seen.insert(t.to_string()));
        }
        imgs
    });
    store_property("filters::bug_pbt::store::d20_prop_image_prune_reports_untagged_then_deleted", 24, strategy, |imgs| {
        let ids: Vec<String> = imgs.iter().enumerate().map(|(i, (tags, _))| add_image(i, (1000 + i as i128) * SEC, &BTreeMap::new(), &tags.iter().map(|t| t.to_string()).collect::<Vec<_>>())).collect();
        let tags: BTreeMap<String, BTreeSet<String>> = ids.iter().map(|id| (id.clone(), stored_tags(id).into_iter().collect())).collect();
        for (i, (_, used)) in imgs.iter().enumerate() {
            if *used {
                add_container(100 + i, &BTreeMap::new(), 0, true, &ids[i], None);
            }
        }
        let (status, body) = api("POST", &format!("/images/prune?{}", filters_param(&[("dangling".into(), "false".into())])));
        prop_assert_eq!(status, 200, "{}", body);
        let report = body["ImagesDeleted"].as_array().unwrap().clone();
        // Split the report into runs of Untagged entries closed by a Deleted entry.
        let mut pending = BTreeSet::new();
        let mut deleted = BTreeSet::new();
        for e in &report {
            if let Some(t) = e["Untagged"].as_str() {
                prop_assert!(pending.insert(t.to_string()), "{} untagged twice in {:?}", t, report);
            } else if let Some(id) = e["Deleted"].as_str() {
                prop_assert_eq!(&pending, &tags[id], "tags reported for {} in {:?}", id, report);
                pending.clear();
                prop_assert!(deleted.insert(id.to_string()));
            } else {
                prop_assert!(false, "unexpected entry {}", e);
            }
        }
        prop_assert!(pending.is_empty(), "Untagged without Deleted: {:?}", report);
        let want: BTreeSet<String> = ids.iter().zip(&imgs).filter(|(_, (_, used))| !used).map(|(id, _)| id.clone()).collect();
        prop_assert_eq!(&deleted, &want);
        Ok(())
    });
}

// ---------------------------------------------------------------- A-08

/// A-08: `GET /volumes` applies its filters (name, driver, label, dangling):
/// the listed volumes are exactly those the model selects.
#[test]
fn a08_prop_volume_list_endpoint_applies_filters() {
    let strategy = (
        proptest::collection::vec((labels(), any::<bool>()), 0..5),
        proptest::collection::vec(
            prop_oneof![
                pair("name", sel(&["v1", "^v1$", "v", "^x", "v[02]"])),
                pair("driver", sel(&["local", "nfs"])),
                pair("label", label_filter()),
                pair("dangling", sel(&["true", "false", "1", "0"])),
            ],
            0..4,
        ),
    );
    store_property("filters::bug_pbt::store::a08_prop_volume_list_endpoint_applies_filters", 24, strategy, |(vols, pairs)| {
        let pairs = single(pairs, &["dangling"]);
        for (i, (l, used)) in vols.iter().enumerate() {
            crate::ops::create_volume(&format!("v{}", i), "local", BTreeMap::new(), l.clone(), false).unwrap();
            if *used {
                add_container(i, &BTreeMap::new(), 0, false, "", Some(&format!("v{}", i)));
            }
        }
        let (status, body) = api("GET", &format!("/volumes?{}", filters_param(&pairs)));
        prop_assert_eq!(status, 200, "{}", body);
        let got: BTreeSet<String> = body["Volumes"].as_array().unwrap().iter().map(|v| v["Name"].as_str().unwrap().to_string()).collect();
        let want: BTreeSet<String> = vols
            .iter()
            .enumerate()
            .filter(|(i, (l, used))| {
                let name = format!("v{}", i);
                model::eval(&pairs, l, |k, v| match k {
                    "name" => model::name(v, &name),
                    "driver" => v == "local",
                    "dangling" => (v == "true" || v == "1") == !used,
                    _ => unreachable!(),
                })
            })
            .map(|(i, _)| format!("v{}", i))
            .collect();
        prop_assert_eq!(got, want, "volumes {:?} filters {:?}", vols, pairs);
        Ok(())
    });
}

// ---------------------------------------------------------------- A-23

/// A-23: with `reference` filters, `GET /images/json` lists the images with a
/// matching tag and narrows each one's RepoTags to the matching tags.
#[test]
fn a23_prop_image_list_narrows_repo_tags_to_the_reference() {
    let strategy = (
        proptest::collection::vec(proptest::sample::subsequence(&IMAGE_TAGS[..], 0..4), 1..4),
        proptest::collection::vec(sel(&["alpine", "alpine:3*", "*alpine", "alp*", "busybox:1", "reg.io/*", "*", "myalpine", "nosuch", "*:latest"]), 0..3),
    );
    store_property("filters::bug_pbt::store::a23_prop_image_list_narrows_repo_tags_to_the_reference", 24, strategy, |(imgs, refs)| {
        let ids: Vec<String> = imgs.iter().enumerate().map(|(i, tags)| add_image(i, (1000 + i as i128) * SEC, &BTreeMap::new(), &tags.iter().map(|t| t.to_string()).collect::<Vec<_>>())).collect();
        let pairs: Vec<(String, String)> = refs.iter().map(|r| ("reference".to_string(), r.clone())).collect();
        let (status, body) = api("GET", &format!("/images/json?{}", filters_param(&pairs)));
        prop_assert_eq!(status, 200, "{}", body);
        let got: BTreeMap<String, BTreeSet<String>> = body.as_array().unwrap().iter().map(|i| (i["Id"].as_str().unwrap().to_string(), strs(&i["RepoTags"]))).collect();
        let mut want = BTreeMap::new();
        for id in ids.iter().collect::<BTreeSet<_>>() {
            let tags = stored_tags(id);
            let listed = !tags.is_empty() || refs.is_empty();
            let keep: BTreeSet<String> = tags.iter().filter(|t| refs.is_empty() || refs.iter().any(|r| model::reference(r, t))).cloned().collect();
            if listed && (refs.is_empty() || !keep.is_empty()) {
                want.insert(id.clone(), keep);
            }
        }
        prop_assert_eq!(got, want, "images {:?} references {:?}", imgs, refs);
        Ok(())
    });
}

// ---------------------------------------------------------------- D-14

/// D-14: `fast-docker images --filter` applies every image filter key (label,
/// before, since, until, dangling, reference) like `GET /images/json`, and a
/// `reference` filter also hides the tag rows that do not match.
#[test]
fn d14_prop_cli_image_rows_follow_filters() {
    let refs = || sel(&["i0", "i1", "i2"]);
    let strategy = (
        proptest::collection::vec((labels(), 0i128..4, proptest::sample::subsequence(&IMAGE_TAGS[..], 0..3)), 1..4),
        proptest::collection::vec(
            prop_oneof![
                pair("label", label_filter()),
                pair("before", refs()),
                pair("since", refs()),
                pair("until", (0i128..4).prop_map(|t| (1000 + t).to_string())),
                pair("dangling", Just("true".to_string())),
                pair("reference", sel(&["alpine", "alpine:3*", "*alpine", "alp*", "busybox:1", "reg.io/*", "*", "nosuch"])),
            ],
            0..3,
        ),
    );
    store_property("filters::bug_pbt::store::d14_prop_cli_image_rows_follow_filters", 32, strategy, |(imgs, pairs)| {
        let mut imgs = imgs;
        let mut seen = BTreeSet::new();
        for img in imgs.iter_mut().rev() {
            img.2.retain(|t| seen.insert(t.to_string()));
        }
        let pairs: Vec<(String, String)> = single(pairs, &["until"]).into_iter().filter(|(k, v)| !((k == "before" || k == "since") && v[1..].parse::<usize>().unwrap() >= imgs.len())).collect();
        let ids: Vec<String> = imgs.iter().enumerate().map(|(i, (l, t, tags))| add_image(i, (1000 + t) * SEC, l, &tags.iter().map(|t| t.to_string()).collect::<Vec<_>>())).collect();
        // before/since name images by tag-free ID.
        let at = |r: &str| 1000 + imgs[r[1..].parse::<usize>().unwrap()].1;
        let args: Vec<String> = pairs.iter().map(|(k, v)| if k == "before" || k == "since" { format!("{}={}", k, ids[v[1..].parse::<usize>().unwrap()]) } else { format!("{}={}", k, v) }).collect();
        let rows = crate::cli::bug_pbt_g1::image_rows(&args).map_err(|e| TestCaseError::fail(format!("{:#}", e)))?;
        let got: BTreeSet<(String, String, String)> = rows.iter().map(|r| (r["Repository"].as_str().unwrap().into(), r["Tag"].as_str().unwrap().into(), r["ID"].as_str().unwrap().into())).collect();
        let mut want = BTreeSet::new();
        for (id, (l, t, _)) in ids.iter().zip(&imgs) {
            let tags = stored_tags(id);
            let created = 1000 + t;
            // D-34: every before/since reference must hold (not any one of them).
            let times_ok = pairs.iter().all(|(k, v)| match k.as_str() {
                "before" => created < at(v),
                "since" => created > at(v),
                _ => true,
            });
            let image_ok = times_ok && model::eval(&pairs, l, |k, v| match k {
                "before" | "since" => true,
                "until" => created < v.parse::<i128>().unwrap(),
                "dangling" => tags.is_empty(),
                "reference" => tags.iter().any(|x| model::reference(v, x)),
                _ => unreachable!(),
            });
            if !image_ok {
                continue;
            }
            let entries: Vec<(String, String)> = if tags.is_empty() { vec![("<none>".into(), "<none>".into())] } else { tags.iter().map(|x| { let i = x.rfind(':').unwrap(); (x[..i].to_string(), x[i + 1..].to_string()) }).collect() };
            let rfs: Vec<&String> = pairs.iter().filter(|(k, _)| k == "reference").map(|(_, v)| v).collect();
            for (r, tg) in entries {
                if rfs.is_empty() || rfs.iter().any(|p| model::reference(p, &format!("{}:{}", r, tg))) {
                    want.insert((r, tg, id.clone()));
                }
            }
        }
        prop_assert_eq!(got, want, "images {:?} filters {:?}", imgs, args);
        Ok(())
    });
}

/// D-14: `fast-docker images --filter reference=alpine` lists only alpine rows.
#[test]
fn d14_example_images_reference() {
    isolated_store_case_wiped("filters::bug_pbt::store::d14_example_images_reference", || {
        add_image(0, SEC, &BTreeMap::new(), &["alpine:latest".into()]);
        add_image(1, SEC, &BTreeMap::new(), &["busybox:1".into()]);
        let rows = crate::cli::bug_pbt_g1::image_rows(&["reference=alpine".into()]).unwrap();
        assert_eq!(rows.iter().map(|r| r["Repository"].as_str().unwrap()).collect::<Vec<_>>(), ["alpine"]);
    });
}

// ---------------------------------------------------------------- A-46

/// A-46: removing a volume with force never fails for a name that does not
/// exist (`docker volume rm -f`), through ops and `DELETE /volumes/{name}?force=1`;
/// without force it is still "no such volume", and existing volumes go.
#[test]
fn a46_prop_force_remove_of_missing_volume_succeeds() {
    let strategy = (proptest::collection::btree_set("[a-z][a-z0-9_.-]{0,6}", 0..4), proptest::collection::vec("[a-z][a-z0-9_.-]{0,6}", 1..4));
    store_property("filters::bug_pbt::store::a46_prop_force_remove_of_missing_volume_succeeds", 32, strategy, |(present, names)| {
        for p in &present {
            crate::ops::create_volume(p, "local", BTreeMap::new(), BTreeMap::new(), false).unwrap();
        }
        for (i, n) in names.iter().enumerate() {
            let exists = crate::ops::list_volumes().iter().any(|v| v.name == *n);
            if !exists {
                let e = crate::ops::remove_volume(n, false).unwrap_err();
                prop_assert_eq!(e.to_string(), format!("get {}: no such volume", n));
            }
            if i % 2 == 0 {
                prop_assert!(crate::ops::remove_volume(n, true).is_ok(), "rm -f {} (exists: {})", n, exists);
            } else {
                let (status, body) = api("DELETE", &format!("/volumes/{}?force=1", pct(n)));
                prop_assert_eq!(status, 204, "DELETE {} (exists: {}): {}", n, exists, body);
            }
            prop_assert!(!crate::ops::list_volumes().iter().any(|v| v.name == *n));
        }
        Ok(())
    });
}

// ---------------------------------------------------------------- C-25

const DF_TYPES: [(&str, &[&str], &str); 4] = [
    ("image", &["LayersSize", "Images"], "ImageUsage"),
    ("container", &["Containers"], "ContainerUsage"),
    ("volume", &["Volumes"], "VolumeUsage"),
    ("build-cache", &["BuildCache"], "BuildCacheUsage"),
];

/// C-25: `GET /system/df?type=…` returns only the requested sections (all
/// four without `type`), and the `*Usage` summaries, when present, belong to
/// exactly those sections.
#[test]
fn c25_prop_system_df_sections_follow_type() {
    let strategy = (proptest::collection::vec(sel(&["image", "container", "volume", "build-cache"]), 0..5), sel(&["1.47", "1.52"]));
    store_property("filters::bug_pbt::store::c25_prop_system_df_sections_follow_type", 24, strategy, |(types, version)| {
        crate::ops::create_volume("v", "local", BTreeMap::new(), BTreeMap::new(), false).unwrap();
        let q: Vec<String> = types.iter().map(|t| format!("type={}", t)).collect();
        let (status, body) = api("GET", &format!("/v{}/system/df?{}", version, q.join("&")));
        prop_assert_eq!(status, 200, "{}", body);
        let keys: BTreeSet<String> = body.as_object().unwrap().keys().cloned().collect();
        let wanted: Vec<_> = DF_TYPES.iter().filter(|(t, _, _)| types.is_empty() || types.iter().any(|x| x == t)).collect();
        let sections: BTreeSet<String> = wanted.iter().flat_map(|(_, ks, _)| ks.iter().map(|k| k.to_string())).collect();
        let usage: BTreeSet<String> = wanted.iter().map(|(_, _, u)| u.to_string()).collect();
        let legacy: BTreeSet<String> = keys.iter().filter(|k| !k.ends_with("Usage")).cloned().collect();
        let got_usage: BTreeSet<String> = keys.iter().filter(|k| k.ends_with("Usage")).cloned().collect();
        prop_assert_eq!(legacy, sections, "types {:?}", types);
        prop_assert!(got_usage.is_empty() || got_usage == usage, "types {:?}: usage keys {:?}", types, got_usage);
        Ok(())
    });
}

// ---------------------------------------------------------------- examples

/// A-06: `POST /containers/prune?filters={"label":["keep=no"]}` keeps an
/// exited container labeled keep=yes.
#[test]
fn a06_example_prune_keeps_unmatched_label() {
    isolated_store_case_wiped("filters::bug_pbt::store::a06_example_prune_keeps_unmatched_label", || {
        let keep = add_container(0, &[("keep".to_string(), "yes".to_string())].into(), 0, false, "", None);
        let gone = add_container(1, &[("keep".to_string(), "no".to_string())].into(), 0, false, "", None);
        let (_, body) = api("POST", &format!("/containers/prune?{}", filters_param(&[("label".into(), "keep=no".into())])));
        assert_eq!(strs(&body["ContainersDeleted"]), [gone.id].into());
        assert!(crate::container::find(&keep.id).is_ok());
    });
}

/// D-20: `docker image prune -a` through the API reports `untagged:` lines.
#[test]
fn d20_example_untagged_entries() {
    isolated_store_case_wiped("filters::bug_pbt::store::d20_example_untagged_entries", || {
        let id = add_image(0, 1, &BTreeMap::new(), &["alpine:latest".into()]);
        let (_, body) = api("POST", &format!("/images/prune?{}", filters_param(&[("dangling".into(), "false".into())])));
        let tags = stored_tags_before(&body);
        assert_eq!(body["ImagesDeleted"].as_array().unwrap().len(), 2, "{}", body);
        assert_eq!(tags, 1);
        assert_eq!(body["ImagesDeleted"][1], json!({"Deleted": id}));
    });
}

fn stored_tags_before(body: &Value) -> usize {
    body["ImagesDeleted"].as_array().unwrap().iter().filter(|e| e.get("Untagged").is_some()).count()
}

/// A-08: `docker volume ls -f dangling=true` through the API.
#[test]
fn a08_example_dangling_volumes() {
    isolated_store_case_wiped("filters::bug_pbt::store::a08_example_dangling_volumes", || {
        crate::ops::create_volume("free", "local", BTreeMap::new(), BTreeMap::new(), false).unwrap();
        crate::ops::create_volume("used", "local", BTreeMap::new(), BTreeMap::new(), false).unwrap();
        add_container(0, &BTreeMap::new(), 0, false, "", Some("used"));
        let (_, body) = api("GET", &format!("/volumes?{}", filters_param(&[("dangling".into(), "true".into())])));
        assert_eq!(body["Volumes"].as_array().unwrap().iter().map(|v| v["Name"].as_str().unwrap()).collect::<Vec<_>>(), ["free"]);
    });
}

/// A-23: `reference=alpine:3*` on an image tagged alpine:3.20 and myalpine:x.
#[test]
fn a23_example_repo_tags_narrowed() {
    isolated_store_case_wiped("filters::bug_pbt::store::a23_example_repo_tags_narrowed", || {
        add_image(0, 1, &BTreeMap::new(), &["alpine:3.20".into(), "myalpine:x".into()]);
        let (_, body) = api("GET", &format!("/images/json?{}", filters_param(&[("reference".into(), "alpine:3*".into())])));
        assert_eq!(body[0]["RepoTags"], json!(["alpine:3.20"]));
    });
}

/// A-46: `volume rm -f nosuch`.
#[test]
fn a46_example_force_remove_missing() {
    isolated_store_case_wiped("filters::bug_pbt::store::a46_example_force_remove_missing", || {
        assert!(crate::ops::remove_volume("nosuch", true).is_ok());
    });
}

/// C-25: `?type=volume` returns no Images, Containers or BuildCache.
#[test]
fn c25_example_volume_only() {
    isolated_store_case_wiped("filters::bug_pbt::store::c25_example_volume_only", || {
        let (_, body) = api("GET", "/system/df?type=volume");
        assert!(body.get("Volumes").is_some() && body.get("Images").is_none() && body.get("Containers").is_none() && body.get("BuildCache").is_none(), "{}", body);
    });
}

/// The Filters the API parses for the prune requests above equal the CLI's.
#[test]
fn prune_query_matches_cli_form() {
    let pairs = vec![("label".to_string(), "keep=no".to_string()), ("until".to_string(), "1000".to_string())];
    assert_eq!(Filters::from_query(Some(&super::query_of(&pairs))).unwrap(), Filters::from_cli(&super::args_of(&pairs)).unwrap());
}
