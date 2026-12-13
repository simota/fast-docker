//! Past-bug properties for image save / load / push / pull and `docker cp`
//! (tests/bug_pbt/bugs/{A-52,B-02,B-33,B-34,C-02,C-22,C-23,F-52}.json).
//! Inputs are generated images, Docker 29 style archives and registries
//! (`support`); expected values come from those generated inputs or from
//! independent models (path resolution, tag merging), never from fast-docker's own
//! transfer helpers. Store-backed cases run in a child process with a private
//! FAST_DOCKER_ROOT (`support::isolated`).

#[path = "transfer_g6b_support.rs"]
pub(crate) mod support;

use super::*;
use proptest::prelude::*;
use proptest::test_runner::TestCaseError;
use std::collections::{BTreeMap, BTreeSet};
use support::*;

const T: &str = "transfer::bug_pbt_g6b::";

fn fail(msg: String) -> TestCaseError {
    TestCaseError::fail(msg)
}

fn load_archive(bytes: &[u8]) -> Result<()> {
    let dir = scratch("archive");
    let p = dir.join("in.tar");
    fs::write(&p, bytes)?;
    let r = load(Some(p.to_str().unwrap()), true);
    let _ = fs::remove_dir_all(&dir);
    r
}

fn save_names(names: &[String]) -> Vec<u8> {
    let dir = scratch("save");
    let p = dir.join("out.tar");
    save(names, Some(p.to_str().unwrap())).unwrap();
    let b = fs::read(&p).unwrap();
    let _ = fs::remove_dir_all(&dir);
    b
}

fn quiet_pull(name: &str) -> Result<String> {
    let mut sink = Vec::new();
    image::pull(name, None, &mut image::PullOutput { out: &mut sink, quiet: true })
}

// ------------------------------------------------------------------ A-52

/// An image registered from a generated config (no layers), tagged with `tags`.
fn plain_image(nonce: usize, tags: &[String]) -> String {
    let cfg = serde_json::to_vec(&json!({"architecture": "amd64", "os": "linux", "config": {"Labels": {"n": nonce.to_string()}}, "rootfs": {"type": "layers", "diff_ids": []}})).unwrap();
    let id = image::register(&cfg, None, None).unwrap();
    for t in tags {
        image::tag(&id, t).unwrap();
    }
    id
}

/// A-52: `save` with several references to one image (tags, its ID, repeats)
/// writes one manifest.json entry per distinct image, whose RepoTags are the
/// union of the requested tags in request order. Model: a name that is a tag
/// requests that tag; an image ID requests every tag of the image.
#[test]
fn a52_prop_save_writes_one_entry_per_image_with_union_of_tags() {
    isolated(&format!("{}a52_prop_save_writes_one_entry_per_image_with_union_of_tags", T), || {
        let strat = (proptest::collection::vec(0usize..4, 1..4), proptest::collection::vec((0usize..4, any::<bool>()), 1..8));
        runner(48).run(&strat, |(tag_counts, picks)| {
            reset_store();
            image::init_dirs().unwrap();
            let mut images: Vec<(String, Vec<String>)> = Vec::new();
            for (i, n) in tag_counts.iter().enumerate() {
                let tags: Vec<String> = (0..*n).map(|k| format!("r{}:t{}", (i + k) % 2, i * 10 + k)).collect();
                images.push((plain_image(i, &tags), tags));
            }
            let mut names = Vec::new();
            let mut want: Vec<(String, Vec<String>)> = Vec::new();
            for (pick, by_id) in picks {
                let (id, tags) = &images[pick % images.len()];
                let (name, requested): (String, Vec<String>) = if by_id || tags.is_empty() {
                    let mut all = tags.clone();
                    all.sort();
                    (id.clone(), all)
                } else {
                    let t = tags[pick % tags.len()].clone();
                    (t.clone(), vec![t])
                };
                names.push(name);
                match want.iter_mut().find(|(i, _)| i == id) {
                    Some((_, ts)) => {
                        for t in requested {
                            if !ts.contains(&t) {
                                ts.push(t);
                            }
                        }
                    }
                    None => want.push((id.clone(), requested)),
                }
            }
            let items = save_items(&names).map_err(|e| fail(format!("{:#}", e)))?;
            let out = save_to(Vec::new(), &items, true).map_err(|e| fail(format!("{:#}", e)))?;
            let files = tar_files(&out);
            let manifest: Vec<Value> = serde_json::from_slice(&files["manifest.json"]).unwrap();
            let got: Vec<(String, Vec<String>)> = manifest.iter().map(|m| (
                format!("sha256:{}", m["Config"].as_str().unwrap().trim_start_matches("blobs/sha256/")),
                m["RepoTags"].as_array().unwrap().iter().map(|t| t.as_str().unwrap().to_string()).collect(),
            )).collect();
            prop_assert_eq!(got, want, "names {:?}", names);
            Ok(())
        }).unwrap();
    });
}

/// A-52: the review case: `save a:1 a:2` of one image.
#[test]
fn a52_example_two_tags_of_one_image() {
    isolated(&format!("{}a52_example_two_tags_of_one_image", T), || {
        reset_store();
        image::init_dirs().unwrap();
        let id = plain_image(1, &["a:1".into(), "a:2".into()]);
        let out = save_to(Vec::new(), &save_items(&["a:1".into(), "a:2".into()]).unwrap(), true).unwrap();
        let manifest: Vec<Value> = serde_json::from_slice(&tar_files(&out)["manifest.json"]).unwrap();
        assert_eq!(manifest.len(), 1);
        assert_eq!(manifest[0]["RepoTags"], json!(["a:1", "a:2"]));
        assert_eq!(manifest[0]["Config"], json!(format!("blobs/sha256/{}", id.trim_start_matches("sha256:"))));
    });
}

// ------------------------------------------------------------------ B-02

/// B-02: `docker save` writes the stored layer blobs as they are: every layer
/// an archive manifest lists is the compressed blob the registry served
/// (pulled images) or the blob fast-docker stored (imported layers), byte for byte,
/// under its own digest.
#[test]
fn b02_prop_save_writes_stored_compressed_layer_blobs() {
    isolated(&format!("{}b02_prop_save_writes_stored_compressed_layer_blobs", T), || {
        let strat = (proptest::collection::vec(image_spec(registry_comp().boxed(), 0), 1..3), proptest::collection::vec(0u64..1_000_000, 0..2));
        runner(24).run(&strat, |(specs, imports)| {
            reset_store();
            image::init_dirs().unwrap();
            let reg = MiniRegistry::start();
            let mut names = Vec::new();
            // diff_id -> expected archive blob bytes
            let mut expect: BTreeMap<String, Vec<u8>> = BTreeMap::new();
            for (i, s) in specs.iter().enumerate() {
                let im = gen_image(s);
                reg.publish(&format!("p{}", i), "v", &Top::Single(gen_image(s)));
                let name = format!("{}/p{}:v", reg.host, i);
                quiet_pull(&name).map_err(|e| fail(format!("pull: {:#}", e)))?;
                for l in &im.layers {
                    expect.entry(l.diff_id.clone()).or_insert_with(|| l.blob.clone());
                }
                names.push(name);
            }
            for (k, seed) in imports.iter().enumerate() {
                let dir = scratch("import");
                let p = dir.join("layer.tar");
                fs::write(&p, layer_tar(*seed + 7_000_000)).unwrap();
                let name = format!("imported{}:v", k);
                import(p.to_str().unwrap(), Some(&name), &[], None).unwrap();
                let _ = fs::remove_dir_all(&dir);
                let diff_id = sha(&layer_tar(*seed + 7_000_000));
                let stored = fs::read(util::root().join("image/layers").join(format!("{}.blob", diff_id.trim_start_matches("sha256:")))).unwrap();
                expect.insert(diff_id, stored);
                names.push(name);
            }
            let files = tar_files(&save_names(&names));
            let manifest: Vec<Value> = serde_json::from_slice(&files["manifest.json"]).unwrap();
            prop_assert_eq!(manifest.len(), names.len());
            for m in &manifest {
                let cfg: Value = serde_json::from_slice(&files[m["Config"].as_str().unwrap()]).unwrap();
                let diff_ids: Vec<&str> = cfg["rootfs"]["diff_ids"].as_array().unwrap().iter().map(|d| d.as_str().unwrap()).collect();
                let layers = m["Layers"].as_array().unwrap();
                prop_assert_eq!(layers.len(), diff_ids.len());
                for (l, d) in layers.iter().zip(diff_ids) {
                    let path = l.as_str().unwrap();
                    let bytes = files.get(path).ok_or_else(|| fail(format!("{} missing", path)))?;
                    prop_assert_eq!(format!("blobs/sha256/{}", hex::encode(Sha256::digest(bytes))), path.to_string());
                    prop_assert!(bytes == &expect[d], "layer {} in the archive is not the stored blob", d);
                }
            }
            Ok(())
        }).unwrap();
    });
}

/// B-02: one pulled gzip layer is saved as the registry's blob.
#[test]
fn b02_example_pulled_gzip_layer_saved_as_is() {
    isolated(&format!("{}b02_example_pulled_gzip_layer_saved_as_is", T), || {
        reset_store();
        let reg = MiniRegistry::start();
        let spec = ImageSpec { layers: vec![(5, Comp::Gzip)], platform: 0, style: Style::Docker, nonce: 1 };
        let im = gen_image(&spec);
        reg.publish("x", "1", &Top::Single(gen_image(&spec)));
        quiet_pull(&format!("{}/x:1", reg.host)).unwrap();
        let files = tar_files(&save_names(&[format!("{}/x:1", reg.host)]));
        let path = format!("blobs/sha256/{}", im.layers[0].digest.trim_start_matches("sha256:"));
        assert_eq!(files.get(&path), Some(&im.layers[0].blob));
    });
}

// ------------------------------------------------------------------ B-33

/// The single generated top a registry serves for B-33: a manifest, or an
/// index holding the host platform and maybe others and attestations.
fn registry_top() -> impl Strategy<Value = Top> {
    let arch = match std::env::consts::ARCH {
        "x86_64" => "amd64",
        "aarch64" => "arm64",
        "x86" => "386",
        other => other,
    };
    let host = PLATFORMS.iter().position(|p| p.0 == arch).expect("host architecture missing from registry fixtures");
    let others = proptest::sample::subsequence((0..PLATFORMS.len()).filter(|&p| p != host).collect::<Vec<_>>(), 0..=2);
    (any::<bool>(), others, any::<bool>(), proptest::collection::vec(any::<bool>(), 3), any::<u64>())
        .prop_flat_map(move |(single, others, docker_list, attest, order)| {
            let plats: Vec<usize> = std::iter::once(host).chain(others).collect();
            let specs: Vec<BoxedStrategy<ImageSpec>> = plats.iter().map(|p| image_spec(registry_comp().boxed(), *p).boxed()).collect();
            (specs, Just((single, docker_list, attest, order)))
        })
        .prop_map(|(specs, (single, docker_list, attest, order))| {
            let images: Vec<GenImage> = specs.iter().map(gen_image).collect();
            if single {
                Top::Single(images.into_iter().next().unwrap())
            } else {
                Top::Index(gen_index(images, &attest, docker_list, order))
            }
        })
}

/// What Docker 29 pushes under the tag for a pulled image: the original top
/// when every entry of it is local (an index holding only the host manifest),
/// otherwise the host platform's original manifest.
fn expected_push(top: &Top) -> (String, Vec<u8>) {
    match top {
        Top::Single(im) => (im.manifest_digest.clone(), im.manifest.clone()),
        Top::Index(x) if x.images.len() == 1 && x.attestations.is_empty() => (x.digest.clone(), x.bytes.clone()),
        Top::Index(x) => (x.images[0].manifest_digest.clone(), x.images[0].manifest.clone()),
    }
}

/// Pushes `name` and checks the registry received the original bytes.
fn check_push(reg: &MiniRegistry, name: &str, repo: &str, top: &Top, what: &str) -> Result<(), TestCaseError> {
    let (want_digest, want) = expected_push(top);
    let host = top.images()[0];
    reg.state.lock().unwrap().puts.clear();
    push_to(name, true, &mut Vec::new()).map_err(|e| fail(format!("{} push: {:#}", what, e)))?;
    let puts = reg.state.lock().unwrap().puts.clone();
    let tagged = puts.iter().rev().find(|(r, t, _, _)| r == repo && t == "v1").ok_or_else(|| fail(format!("{}: tag not pushed", what)))?;
    prop_assert!(tagged.3 == want, "{}: pushed {} under the tag instead of {}", what, sha(&tagged.3), want_digest);
    let pushed_host = reg.manifest(repo, &host.manifest_digest).map(|m| m.1);
    prop_assert!(pushed_host.as_deref() == Some(&host.manifest[..]), "{}: host manifest not pushed byte for byte", what);
    Ok(())
}

/// B-33: a pulled image is pushed and saved with the registry's own bytes:
/// the pushed tag carries the original manifest (or the original index when
/// it is complete locally), and the saved archive names the original top
/// digest and carries the original manifest.
#[test]
fn b33_prop_pull_then_push_and_save_keep_original_manifest_bytes() {
    isolated(&format!("{}b33_prop_pull_then_push_and_save_keep_original_manifest_bytes", T), || {
        runner(24).run(&registry_top(), |top| {
            reset_store();
            let reg = MiniRegistry::start();
            reg.publish("src", "v1", &top);
            let name = format!("{}/src:v1", reg.host);
            quiet_pull(&name).map_err(|e| fail(format!("pull: {:#}", e)))?;
            check_push(&reg, &name, "src", &top, "pulled")?;
            let host = top.images()[0];
            let files = tar_files(&save_names(std::slice::from_ref(&name)));
            let index: Value = serde_json::from_slice(&files["index.json"]).unwrap();
            prop_assert_eq!(index["manifests"][0]["digest"].as_str(), Some(top.digest()));
            let mpath = format!("blobs/sha256/{}", host.manifest_digest.trim_start_matches("sha256:"));
            prop_assert!(files.get(&mpath) == Some(&host.manifest), "saved archive lacks the original manifest");
            let manifest: Vec<Value> = serde_json::from_slice(&files["manifest.json"]).unwrap();
            prop_assert_eq!(manifest[0]["Config"].as_str().map(String::from), Some(format!("blobs/sha256/{}", host.config_digest.trim_start_matches("sha256:"))));
            Ok(())
        }).unwrap();
    });
}

/// B-33 (round trip through an archive): after `load(save(pulled))` into an
/// empty store, a push still sends the registry's original bytes.
///
/// Fails at HEAD: `load` unpacks the layers listed in manifest.json through
/// a decompressing reader and stores them as fast-docker's own gzip, so the
/// original compressed layer blobs are lost and `original_manifest` no
/// longer validates; push then regenerates the manifest. Counterexample: an
/// OCI index [amd64 manifest with one zstd layer, its attestation]: pushed
/// sha256:de3e0e74… instead of the original amd64 manifest sha256:248247cf….
#[test]
#[ignore = "fails at HEAD: load recompresses manifest.json layers, so push after load(save) regenerates the manifest"]
fn b33_prop_push_after_load_of_saved_pull_keeps_original_bytes() {
    isolated(&format!("{}b33_prop_push_after_load_of_saved_pull_keeps_original_bytes", T), || {
        runner(24).run(&registry_top(), |top| {
            reset_store();
            let reg = MiniRegistry::start();
            reg.publish("src", "v1", &top);
            let name = format!("{}/src:v1", reg.host);
            quiet_pull(&name).map_err(|e| fail(format!("pull: {:#}", e)))?;
            let archive = save_names(std::slice::from_ref(&name));
            reset_store();
            load_archive(&archive).map_err(|e| fail(format!("load: {:#}", e)))?;
            check_push(&reg, &name, "src", &top, "loaded")
        }).unwrap();
    });
}

/// B-33: a pulled Docker v2 manifest is pushed back byte for byte.
#[test]
fn b33_example_docker_v2_manifest_pushed_unchanged() {
    isolated(&format!("{}b33_example_docker_v2_manifest_pushed_unchanged", T), || {
        reset_store();
        let reg = MiniRegistry::start();
        let spec = ImageSpec { layers: vec![(9, Comp::Gzip)], platform: 0, style: Style::Docker, nonce: 3 };
        let im = gen_image(&spec);
        reg.publish("src", "v1", &Top::Single(gen_image(&spec)));
        let name = format!("{}/src:v1", reg.host);
        quiet_pull(&name).unwrap();
        reg.state.lock().unwrap().puts.clear();
        push_to(&name, true, &mut Vec::new()).unwrap();
        let puts = reg.state.lock().unwrap().puts.clone();
        assert_eq!(puts.last().map(|p| sha(&p.3)), Some(im.manifest_digest.clone()));
    });
}

// ------------------------------------------------------------------ load: B-34, C-02, C-22, C-23

fn archive_items(comps: BoxedStrategy<Comp>, kinds: Kinds) -> impl Strategy<Value = Vec<ArchiveItem>> {
    (1usize..=3).prop_flat_map(move |n| (0..n).map(|i| archive_item(i, comps.clone(), kinds).boxed()).collect::<Vec<_>>())
}

/// Single manifests and OCI indexes (attestations, missing platforms).
const OCI: Kinds = Kinds { single: true, docker_list: false, min_present: 1 };
/// OCI indexes with at least two present platforms.
const OCI_MULTI: Kinds = Kinds { single: false, docker_list: false, min_present: 2 };

fn familiar(reg: &str, repo: &str) -> String {
    match (reg, repo.strip_prefix("library/")) {
        ("docker.io", Some(r)) if !r.contains('/') => r.to_string(),
        ("docker.io", _) => repo.to_string(),
        _ => format!("{}/{}", reg, repo),
    }
}

fn check_load_registers_present_platforms(items: &[ArchiveItem]) -> Result<(), TestCaseError> {
    reset_store();
    load_archive(&build_archive(items)).map_err(|e| fail(format!("load failed: {:#}", e)))?;
    for it in items {
        let present = it.present_images();
        let want: BTreeMap<String, String> = if matches!(it.top, Top::Index(_)) && present.len() >= 2 {
            present.iter().map(|im| (platform_key(im.platform), im.config_digest.clone())).collect()
        } else {
            BTreeMap::new()
        };
        for n in &it.names {
            prop_assert_eq!(image::resolve(n).unwrap(), Some(it.default_image().config_digest.clone()), "name {}", n);
            prop_assert_eq!(image::variants(n), want.clone(), "variants of {}", n);
        }
    }
    Ok(())
}

/// B-34: `docker load` accepts any Docker 29 archive (attestation manifests,
/// platforms whose blobs the archive does not carry, single-entry indexes,
/// any layer compression), tags every name to the default present platform
/// and registers exactly the present real platforms as variants when there
/// are two or more. Tops: flat manifests and OCI indexes.
#[test]
fn b34_prop_load_accepts_docker29_archives_and_registers_present_platforms() {
    isolated(&format!("{}b34_prop_load_accepts_docker29_archives_and_registers_present_platforms", T), || {
        runner(40).run(&archive_items(comp().boxed(), OCI), |items| check_load_registers_present_platforms(&items)).unwrap();
    });
}

/// B-34, extended to Docker manifest lists (`docker save` keeps an image's
/// own top media type, so a list-topped image is saved with a list).
///
/// Fails at HEAD: `load_index_variants` only considers entries whose media
/// type is an OCI index, so the present platforms of a Docker manifest list
/// are never registered. Counterexample: list [amd64, arm64, arm/v7, 386]
/// with arm64 and arm/v7 present: variants {} instead of
/// {linux/arm64, linux/arm/v7}.
#[test]
#[ignore = "fails at HEAD: platforms of a loaded Docker manifest list are not registered as variants"]
fn b34_prop_load_registers_present_platforms_of_docker_lists() {
    isolated(&format!("{}b34_prop_load_registers_present_platforms_of_docker_lists", T), || {
        runner(40).run(&archive_items(comp().boxed(), ANY), |items| check_load_registers_present_platforms(&items)).unwrap();
    });
}

/// B-34: an index with an attestation listed first and a missing platform.
#[test]
fn b34_example_attestation_first_and_missing_platform() {
    isolated(&format!("{}b34_example_attestation_first_and_missing_platform", T), || {
        reset_store();
        let a = gen_image(&ImageSpec { layers: vec![(1, Comp::Gzip)], platform: 0, style: Style::Oci, nonce: 1 });
        let b = gen_image(&ImageSpec { layers: vec![(2, Comp::Gzip)], platform: 1, style: Style::Oci, nonce: 2 });
        let x = gen_index(vec![a, b], &[true, false], false, 2);
        let item = ArchiveItem { names: vec!["demo:1".into()], top: Top::Index(x), present: vec![true, false], attest_present: true, sources: vec![] };
        load_archive(&build_archive(&[item])).unwrap();
        assert!(image::resolve("demo:1").unwrap().is_some());
        assert!(image::variants("demo:1").is_empty());
    });
}

fn check_recorded_descriptors_present(items: &[ArchiveItem]) -> Result<(), TestCaseError> {
    reset_store();
    load_archive(&build_archive(items)).map_err(|e| fail(format!("load failed: {:#}", e)))?;
    let mut recorded = Vec::new();
    for (id, meta) in meta_files() {
        for k in ["descriptor", "manifest_descriptor"] {
            if let Some(d) = meta[k]["digest"].as_str() {
                recorded.push((format!("meta {} {}", id, k), d.to_string()));
            }
        }
    }
    let repos = store_json("repositories.json");
    for (k, pair) in repos["descriptors"].as_object().into_iter().flatten() {
        for (i, d) in pair.as_array().into_iter().flatten().enumerate() {
            if let Some(d) = d["digest"].as_str() {
                recorded.push((format!("name {} [{}]", k, i), d.to_string()));
            }
        }
    }
    for (k, d) in repos["indexes"].as_object().into_iter().flatten() {
        recorded.push((format!("index {}", k), d.as_str().unwrap_or_default().to_string()));
    }
    prop_assert!(!recorded.is_empty());
    for (what, d) in recorded {
        prop_assert!(store_has_blob(&d), "{} records {} but the blob is not stored", what, d);
    }
    Ok(())
}

/// C-02: after loading any archive whose names carry an index (OCI index or
/// Docker list, platforms present or not, attestations), every descriptor the
/// store records (per image and per name, top and platform manifest) points
/// at a blob present in the store.
#[test]
fn c02_prop_loaded_index_descriptors_point_at_present_blobs() {
    isolated(&format!("{}c02_prop_loaded_index_descriptors_point_at_present_blobs", T), || {
        let kinds = Kinds { single: false, docker_list: true, min_present: 1 };
        runner(40).run(&archive_items(comp().boxed(), kinds), |items| check_recorded_descriptors_present(&items)).unwrap();
    });
}

/// C-02, extended to flat (single-manifest) archive entries.
///
/// Fails at HEAD: for an index.json entry that is a manifest, load records
/// the entry as the image's descriptor but never stores the manifest blob.
/// Counterexample: one flat Docker v2 manifest entry `ghcr.io/o/img0:t0`
/// (linux/386, no layers): meta descriptor records the manifest digest
/// sha256:79899e77…, which is not in the store.
#[test]
#[ignore = "fails at HEAD: load records a flat manifest entry's descriptor without storing the manifest blob"]
fn c02_prop_loaded_descriptors_point_at_present_blobs_incl_flat_manifests() {
    isolated(&format!("{}c02_prop_loaded_descriptors_point_at_present_blobs_incl_flat_manifests", T), || {
        runner(40).run(&archive_items(comp().boxed(), ANY), |items| check_recorded_descriptors_present(&items)).unwrap();
    });
}

/// C-02: a nested index with one present platform: the index and manifest blobs are stored.
#[test]
fn c02_example_nested_index_blobs_stored() {
    isolated(&format!("{}c02_example_nested_index_blobs_stored", T), || {
        reset_store();
        let a = gen_image(&ImageSpec { layers: vec![(3, Comp::Gzip)], platform: 0, style: Style::Oci, nonce: 4 });
        let b = gen_image(&ImageSpec { layers: vec![], platform: 2, style: Style::Oci, nonce: 5 });
        let x = gen_index(vec![a, b], &[], false, 0);
        let (idx, man) = (x.digest.clone(), x.images[0].manifest_digest.clone());
        let item = ArchiveItem { names: vec!["demo:1".into()], top: Top::Index(x), present: vec![true, false], attest_present: false, sources: vec![] };
        load_archive(&build_archive(&[item])).unwrap();
        assert!(store_has_blob(&idx));
        assert!(store_has_blob(&man));
    });
}

/// C-22: every present platform of a loaded multi-platform OCI index keeps
/// its original manifest: saving the name again writes each non-default
/// present platform's manifest byte for byte, with its config and layer
/// blobs. (The default platform is covered by the ignored round-trip
/// property below, which fails at HEAD.)
#[test]
fn c22_prop_loaded_platforms_keep_original_manifests() {
    isolated(&format!("{}c22_prop_loaded_platforms_keep_original_manifests", T), || {
        runner(32).run(&archive_items(registry_comp().boxed(), OCI_MULTI), |items| {
            reset_store();
            load_archive(&build_archive(&items)).map_err(|e| fail(format!("load failed: {:#}", e)))?;
            for it in &items {
                let default = it.default_image().config_digest.clone();
                for n in &it.names {
                    let files = tar_files(&save_names(std::slice::from_ref(n)));
                    for im in it.present_images().into_iter().filter(|im| im.config_digest != default) {
                        for (d, b) in im.blobs() {
                            let got = files.get(&format!("blobs/sha256/{}", d.trim_start_matches("sha256:")));
                            prop_assert!(got == Some(&b), "blob {} of platform {} missing or changed in the save of {}", d, platform_key(im.platform), n);
                        }
                    }
                }
            }
            Ok(())
        }).unwrap();
    });
}

/// C-22 / B-33 round trip (the `load(save(x))` identity contract): for any
/// Docker 29 archive with compressed layers, saving each loaded name
/// reproduces the archive's top digest and carries the top and every present
/// platform's blobs unchanged, and loading that output into an empty store
/// gives the same IDs, variants and top digest.
///
/// Fails at HEAD: `load` recompresses the layers listed in manifest.json
/// (the default platform), so its original manifest no longer validates and
/// save writes a generated manifest and index. Counterexample: OCI index
/// [386 (one zstd layer)] loaded as `img0:t0`: saved top digest
/// sha256:85e462ad… instead of sha256:c1ba3704…. (Also fails for flat
/// entries, see the C-02 ignored property.)
#[test]
#[ignore = "fails at HEAD: load recompresses the default platform's layers, so save(load(x)) changes the top digest"]
fn c22_prop_load_save_round_trip_keeps_digests() {
    isolated(&format!("{}c22_prop_load_save_round_trip_keeps_digests", T), || {
        runner(32).run(&archive_items(registry_comp().boxed(), ANY), |items| {
            reset_store();
            load_archive(&build_archive(&items)).map_err(|e| fail(format!("load failed: {:#}", e)))?;
            for it in &items {
                for n in &it.names {
                    let before = (image::resolve(n).unwrap(), image::variants(n));
                    let out = save_names(std::slice::from_ref(n));
                    let files = tar_files(&out);
                    let index: Value = serde_json::from_slice(&files["index.json"]).unwrap();
                    let entries = index["manifests"].as_array().unwrap();
                    prop_assert_eq!(entries.len(), 1);
                    prop_assert_eq!(entries[0]["digest"].as_str(), Some(it.top.digest()), "top digest of {} changed by load+save", n);
                    let top_blob = files.get(&format!("blobs/sha256/{}", it.top.digest().trim_start_matches("sha256:")));
                    prop_assert!(top_blob.map(|b| &b[..]) == Some(it.top.bytes()), "top blob of {} missing or changed", n);
                    for im in it.present_images() {
                        for (d, b) in im.blobs() {
                            let got = files.get(&format!("blobs/sha256/{}", d.trim_start_matches("sha256:")));
                            prop_assert!(got == Some(&b), "blob {} of platform {} missing from the save of {}", d, platform_key(im.platform), n);
                        }
                    }
                    let store = util::root();
                    let backup = store.with_extension("bak");
                    let _ = fs::remove_dir_all(&backup);
                    fs::rename(&store, &backup).unwrap();
                    fs::create_dir_all(&store).unwrap();
                    image::init_dirs().unwrap();
                    let res = load_archive(&out);
                    let after = (image::resolve(n).unwrap(), image::variants(n));
                    let again = tar_files(&save_names(std::slice::from_ref(n)));
                    let index2: Value = serde_json::from_slice(&again["index.json"]).unwrap();
                    fs::remove_dir_all(&store).unwrap();
                    fs::rename(&backup, &store).unwrap();
                    res.map_err(|e| fail(format!("reload of {}: {:#}", n, e)))?;
                    prop_assert_eq!(after, before, "load(save) of {} changed the image", n);
                    prop_assert_eq!(index2["manifests"][0]["digest"].as_str(), Some(it.top.digest()));
                }
            }
            Ok(())
        }).unwrap();
    });
}

/// C-22: two present non-default platforms of a three-platform index keep their manifests.
#[test]
fn c22_example_two_of_three_platforms() {
    isolated(&format!("{}c22_example_two_of_three_platforms", T), || {
        reset_store();
        let imgs: Vec<GenImage> = (0..3).map(|p| gen_image(&ImageSpec { layers: vec![(p as u64 + 20, Comp::Gzip)], platform: p, style: Style::Docker, nonce: p as u64 })).collect();
        let arm = (imgs[2].manifest_digest.clone(), imgs[2].manifest.clone());
        let x = gen_index(imgs, &[], false, 0);
        let item = ArchiveItem { names: vec!["demo:1".into()], top: Top::Index(x), present: vec![false, true, true], attest_present: false, sources: vec![] };
        load_archive(&build_archive(&[item])).unwrap();
        let files = tar_files(&save_names(&["demo:1".into()]));
        assert_eq!(files.get(&format!("blobs/sha256/{}", arm.0.trim_start_matches("sha256:"))), Some(&arm.1));
    });
}

/// C-23: every `containerd.io/distribution.source.<registry>: <repo>`
/// annotation on a loaded name becomes the RepoDigest
/// `familiar(<registry>/<repo>)@<entry digest>` of the image the name is
/// loaded to; no other repo digests appear.
#[test]
fn c23_prop_distribution_source_annotations_become_repo_digests() {
    isolated(&format!("{}c23_prop_distribution_source_annotations_become_repo_digests", T), || {
        runner(40).run(&archive_items(comp().boxed(), ANY), |items| {
            reset_store();
            load_archive(&build_archive(&items)).map_err(|e| fail(format!("load failed: {:#}", e)))?;
            let mut want: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
            for it in &items {
                let e = want.entry(it.default_image().config_digest.clone()).or_default();
                for (reg, repo) in &it.sources {
                    e.insert(format!("{}@{}", familiar(reg, repo), it.top.digest()));
                }
            }
            for (id, meta) in meta_files() {
                let got: BTreeSet<String> = meta["repo_digests"].as_array().into_iter().flatten().filter_map(|d| d.as_str().map(String::from)).collect();
                prop_assert_eq!(got, want.get(&id).cloned().unwrap_or_default(), "RepoDigests of {}", id);
            }
            Ok(())
        }).unwrap();
    });
}

/// C-23: the docker.io library case.
#[test]
fn c23_example_docker_io_library_source() {
    isolated(&format!("{}c23_example_docker_io_library_source", T), || {
        reset_store();
        let im = gen_image(&ImageSpec { layers: vec![], platform: 0, style: Style::Oci, nonce: 9 });
        let (cfg, d) = (im.config_digest.clone(), im.manifest_digest.clone());
        let item = ArchiveItem { names: vec!["alpine:3".into()], top: Top::Single(im), present: vec![true], attest_present: false, sources: vec![("docker.io".into(), "library/alpine".into())] };
        load_archive(&build_archive(&[item])).unwrap();
        assert_eq!(image::load(&cfg).unwrap().meta.repo_digests, vec![format!("alpine@{}", d)]);
    });
}

// ------------------------------------------------------------------ F-52

#[derive(Clone, Debug, PartialEq, Eq)]
enum Node {
    Dir,
    File(Vec<u8>),
    Link(String),
}

type Tree = BTreeMap<Vec<String>, Node>;

fn tree_strategy() -> impl Strategy<Value = Tree> {
    let name = prop_oneof![Just("a"), Just("b"), Just("c"), Just("d")].prop_map(String::from);
    let path = proptest::collection::vec(name.clone(), 1..4);
    let target_comp = prop_oneof![4 => name, 1 => Just("..".to_string()), 1 => Just(".".to_string()), 1 => Just("nope".to_string())];
    let target = (any::<bool>(), proptest::collection::vec(target_comp, 1..4)).prop_map(|(abs, cs)| format!("{}{}", if abs { "/" } else { "" }, cs.join("/")));
    let kind = prop_oneof![Just(None), any::<u8>().prop_map(|b| Some(Node::File(vec![b; (b % 5) as usize]))), target.prop_map(|t| Some(Node::Link(t)))];
    proptest::collection::vec((path, kind), 1..10).prop_map(|entries| {
        let mut t: Tree = BTreeMap::new();
        'next: for (p, k) in entries {
            for i in 1..p.len() {
                match t.get(&p[..i]) {
                    Some(Node::Dir) | None => {}
                    _ => continue 'next,
                }
            }
            if t.contains_key(&p) {
                continue;
            }
            for i in 1..p.len() {
                t.insert(p[..i].to_vec(), Node::Dir);
            }
            t.insert(p, k.unwrap_or(Node::Dir));
        }
        t
    })
}

/// Model of `docker cp` source resolution in a container root (chroot rules:
/// absolute link targets start at the root, `..` stops at the root, every
/// link on the way is followed). Returns None for a link loop.
fn model_resolve(t: &Tree, comps: &[String], follow_last: bool) -> Option<Vec<String>> {
    let mut parts: Vec<String> = Vec::new();
    let mut pending: Vec<(String, bool)> = comps.iter().enumerate().map(|(i, c)| (c.clone(), i + 1 == comps.len())).rev().collect();
    let mut hops = 0;
    while let Some((c, last)) = pending.pop() {
        match c.as_str() {
            "." | "" => continue,
            ".." => {
                parts.pop();
                continue;
            }
            _ => {}
        }
        let mut cand = parts.clone();
        cand.push(c.clone());
        match t.get(&cand) {
            Some(Node::Link(target)) if follow_last || !last => {
                hops += 1;
                if hops > 40 {
                    return None;
                }
                if target.starts_with('/') {
                    parts.clear();
                }
                let tc: Vec<String> = target.split('/').filter(|s| !s.is_empty()).map(String::from).collect();
                let n = tc.len();
                for (i, x) in tc.into_iter().enumerate().rev() {
                    pending.push((x, last && i + 1 == n));
                }
            }
            _ => parts.push(c),
        }
    }
    Some(parts)
}

fn subtree(t: &Tree, at: &[String]) -> Option<Tree> {
    let node = if at.is_empty() { &Node::Dir } else { t.get(at)? };
    let mut out: Tree = BTreeMap::new();
    out.insert(vec![], node.clone());
    if *node == Node::Dir {
        for (k, v) in t.range(at.to_vec()..) {
            if !k.starts_with(at) {
                break;
            }
            if k.len() > at.len() {
                out.insert(k[at.len()..].to_vec(), v.clone());
            }
        }
    }
    Some(out)
}

fn materialize(t: &Tree, root: &Path) {
    for (k, v) in t {
        let p = root.join(k.join("/"));
        match v {
            Node::Dir => fs::create_dir_all(&p).unwrap(),
            Node::File(b) => fs::write(&p, b).unwrap(),
            Node::Link(target) => std::os::unix::fs::symlink(target, &p).unwrap(),
        }
    }
}

fn read_back(p: &Path) -> Tree {
    let mut out: Tree = BTreeMap::new();
    fn walk(p: &Path, rel: Vec<String>, out: &mut Tree) {
        let md = fs::symlink_metadata(p).unwrap();
        if md.file_type().is_symlink() {
            out.insert(rel, Node::Link(fs::read_link(p).unwrap().to_string_lossy().into()));
        } else if md.is_dir() {
            out.insert(rel.clone(), Node::Dir);
            for e in fs::read_dir(p).unwrap().flatten() {
                let mut r = rel.clone();
                r.push(e.file_name().to_string_lossy().into());
                walk(&e.path(), r, out);
            }
        } else {
            out.insert(rel, Node::File(fs::read(p).unwrap()));
        }
    }
    walk(p, vec![], &mut out);
    out
}

/// F-52: `docker cp CTR:PATH HOSTDIR` resolves every link on the way inside
/// the container root; the final component is copied as it is (a link stays
/// a link, also when dangling) unless `-L`, which copies what it points to;
/// the copy always takes the name of the last path component. Expected
/// trees come from a chroot path-resolution model over generated trees with
/// relative, absolute, `..` and dangling links.
#[test]
fn f52_prop_cp_out_keeps_final_links_and_names_like_the_model() {
    let paths = proptest::collection::vec(proptest::collection::vec(prop_oneof![6 => prop_oneof![Just("a"), Just("b"), Just("c"), Just("d")].prop_map(String::from), 1 => Just("..".to_string()), 1 => Just(".".to_string())], 0..3), 1..6);
    let names = proptest::collection::vec(prop_oneof![Just("a"), Just("b"), Just("c"), Just("d")].prop_map(String::from), 6);
    let mut r = runner(256);
    r.run(&(tree_strategy(), paths, names, any::<bool>()), |(tree, paths, names, abs)| {
        let root = scratch("cp-root");
        materialize(&tree, &root);
        for (i, mut comps) in paths.into_iter().enumerate() {
            comps.push(names[i % names.len()].clone());
            let p = format!("{}{}", if abs { "/" } else { "" }, comps.join("/"));
            let base = comps.last().unwrap().clone();
            for follow in [false, true] {
                let Some(loc) = model_resolve(&tree, &comps, follow) else { continue };
                let expect = subtree(&tree, &loc);
                let (got_path, got_name) = resolve_in_root(&root, &p, follow);
                prop_assert_eq!(got_name.to_string_lossy().to_string(), base.clone(), "copy name for {} (follow {})", p, follow);
                let exists = fs::symlink_metadata(&got_path).is_ok();
                prop_assert_eq!(exists, expect.is_some(), "{} (follow {}) resolves to {:?}, model {:?}", p, follow, got_path, loc);
                if let Some(expect) = expect {
                    let out = scratch("cp-out");
                    copy_into(&got_path, &got_name, &out).map_err(|e| fail(format!("copy {}: {:#}", p, e)))?;
                    let got = read_back(&out.join(&base));
                    let _ = fs::remove_dir_all(&out);
                    prop_assert_eq!(got, expect, "copy of {} (follow {})", p, follow);
                }
            }
        }
        let _ = fs::remove_dir_all(&root);
        Ok(())
    }).unwrap();
}

/// F-52: the commit's case: /etc/localtime -> /usr/share/UTC, plus a dangling link.
#[test]
fn f52_example_localtime_and_dangling_link() {
    let root = scratch("cp-ex");
    fs::create_dir_all(root.join("etc")).unwrap();
    fs::create_dir_all(root.join("usr/share")).unwrap();
    fs::write(root.join("usr/share/UTC"), "tz").unwrap();
    std::os::unix::fs::symlink("/usr/share/UTC", root.join("etc/localtime")).unwrap();
    std::os::unix::fs::symlink("/missing", root.join("etc/dangling")).unwrap();
    let out = scratch("cp-ex-out");
    let (p, n) = resolve_in_root(&root, "/etc/localtime", false);
    copy_into(&p, &n, &out).unwrap();
    assert_eq!(fs::read_link(out.join("localtime")).unwrap(), Path::new("/usr/share/UTC"));
    let (p, n) = resolve_in_root(&root, "/etc/dangling", false);
    copy_into(&p, &n, &out).unwrap();
    assert_eq!(fs::read_link(out.join("dangling")).unwrap(), Path::new("/missing"));
    let (p, n) = resolve_in_root(&root, "/etc/localtime", true);
    let out2 = scratch("cp-ex-out2");
    copy_into(&p, &n, &out2).unwrap();
    assert_eq!(fs::read(out2.join("localtime")).unwrap(), b"tz");
    for d in [root, out, out2] {
        let _ = fs::remove_dir_all(d);
    }
}
