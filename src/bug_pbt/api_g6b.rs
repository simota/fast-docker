//! Past-bug properties for the image endpoints of the Engine API
//! (tests/bug_pbt/bugs/{A-24,B-30,B-32,C-16,C-17,C-18,C-19,C-20}.json).
//! Requests go through the real router (`connect_in_process`) of a store in
//! a child process; pushes and pulls reach an in-test registry on 127.0.0.1.
//! Expectations come from the generated registry/archive contents.

use super::*;
use crate::transfer::bug_pbt_g6b::support::*;
use proptest::prelude::*;
use proptest::test_runner::TestCaseError;
use std::collections::{BTreeMap, BTreeSet};

const T: &str = "api::bug_pbt_g6b::";

fn fail(msg: String) -> TestCaseError {
    TestCaseError::fail(msg)
}

/// One request through the in-process router; returns (status, body) with a
/// chunked body decoded.
pub(crate) fn call(method: &str, path: &str, body: &str) -> (u16, String) {
    let mut s = connect_in_process().unwrap();
    s.set_read_timeout(Some(Duration::from_secs(120))).unwrap();
    write!(s, "{} {} HTTP/1.1\r\nHost: docker\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}", method, path, body.len(), body).unwrap();
    let mut raw = Vec::new();
    let mut buf = [0u8; 65536];
    loop {
        if let Some(end) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
            let head = String::from_utf8_lossy(&raw[..end]).to_ascii_lowercase();
            let b = &raw[end + 4..];
            if let Some(len) = head.lines().find_map(|l| l.strip_prefix("content-length:")).and_then(|v| v.trim().parse::<usize>().ok()) {
                if b.len() >= len {
                    break;
                }
            } else if head.contains("transfer-encoding: chunked") {
                if b.ends_with(b"0\r\n\r\n") {
                    break;
                }
            } else if head.starts_with("http/1.1 204") {
                break;
            }
        }
        match s.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => raw.extend_from_slice(&buf[..n]),
        }
    }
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
    (status, body)
}

fn json_lines(body: &str) -> Vec<Value> {
    body.lines().filter(|l| !l.trim().is_empty()).map(|l| serde_json::from_str(l).unwrap_or_else(|_| json!({"unparsed": l}))).collect()
}

fn get_json(path: &str) -> Value {
    let (st, body) = call("GET", path, "");
    assert_eq!(st, 200, "GET {}: {}", path, body);
    serde_json::from_str(&body).unwrap()
}

fn quiet_pull(name: &str) -> Result<String> {
    let mut sink = Vec::new();
    image::pull(name, None, &mut image::PullOutput { out: &mut sink, quiet: true })
}

fn load_archive(bytes: &[u8]) {
    let dir = scratch("api-archive");
    let p = dir.join("in.tar");
    std::fs::write(&p, bytes).unwrap();
    crate::transfer::load(Some(p.to_str().unwrap()), true).unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}

fn spec_strategy(platform: usize) -> BoxedStrategy<ImageSpec> {
    image_spec(registry_comp().boxed(), platform).boxed()
}

/// A registry top for the host: a manifest, or an index with the host
/// platform first plus `others`.
fn host_top() -> impl Strategy<Value = Top> {
    (spec_strategy(0), proptest::option::of((spec_strategy(1), any::<bool>(), any::<bool>())))
        .prop_map(|(host, other)| match other {
            None => Top::Single(gen_image(&host)),
            Some((o, docker_list, attest)) => Top::Index(gen_index(vec![gen_image(&host), gen_image(&o)], &[attest, false], docker_list, 0)),
        })
}

// ------------------------------------------------------------------ A-24 (API)

/// A-24 (API): `POST /images/create` whose pull fails before anything is
/// streamed answers with an HTTP error, not a 200 stream: 404 with Docker's
/// "pull access denied" message for an authorization refusal (401 after the
/// token request, 403), 500 with the error text for any other failure; a
/// successful pull streams 200.
#[test]
fn a24_prop_api_pull_failures_are_http_errors() {
    isolated(&format!("{}a24_prop_api_pull_failures_are_http_errors", T), || {
        let fault = prop_oneof![
            Just(None),
            Just(Some(Fault::Unauthorized)),
            prop_oneof![Just(400u16), Just(403), Just(404), Just(429), Just(500), Just(503)].prop_map(|c| Some(Fault::Status(c))),
        ];
        runner(32).run(&(fault, spec_strategy(0)), |(fault, spec)| {
            reset_store();
            let reg = MiniRegistry::start();
            reg.publish("app", "v1", &Top::Single(gen_image(&spec)));
            reg.state.lock().unwrap().manifest_fault = fault;
            let (status, body) = call("POST", &format!("/images/create?fromImage={}/app&tag=v1", reg.host), "");
            match fault {
                None => prop_assert_eq!(status, 200, "{}", body),
                Some(Fault::Unauthorized) | Some(Fault::Status(403)) => {
                    prop_assert_eq!(status, 404, "{}", body);
                    let v: Value = serde_json::from_str(&body).map_err(|e| fail(format!("{}: {}", e, body)))?;
                    prop_assert_eq!(v["message"].as_str().map(String::from), Some(format!("pull access denied for {}/app, repository does not exist or may require 'docker login'", reg.host)));
                }
                Some(f) => {
                    prop_assert_eq!(status, 500, "{:?}: {}", f, body);
                    let v: Value = serde_json::from_str(&body).map_err(|e| fail(format!("{}: {}", e, body)))?;
                    let msg = v["message"].as_str().unwrap_or_default();
                    prop_assert!(!msg.contains("pull access denied"), "{:?}: {}", f, msg);
                }
            }
            Ok(())
        }).unwrap();
    });
}

// ------------------------------------------------------------------ B-30

/// B-30: for any image a container uses (pulled manifests and indexes,
/// imported tarballs), `GET /containers/json` ImageID, `GET
/// /containers/{id}/json` Image and the `GET /images/json` Id of that image
/// are the same value, and for pulled images it is the registry's top
/// descriptor digest (Docker 29's image ID).
#[test]
fn b30_prop_image_id_agrees_across_ps_inspect_and_images() {
    isolated(&format!("{}b30_prop_image_id_agrees_across_ps_inspect_and_images", T), || {
        runner(16).run(&(proptest::collection::vec(host_top(), 1..3), 0usize..2), |(tops, imports)| {
            reset_store();
            let reg = MiniRegistry::start();
            // (name, config id, expected Docker 29 ID if known)
            let mut images: Vec<(String, String, Option<String>)> = Vec::new();
            for (i, top) in tops.iter().enumerate() {
                reg.publish(&format!("r{}", i), "v", top);
                let name = format!("{}/r{}:v", reg.host, i);
                let id = quiet_pull(&name).map_err(|e| fail(format!("pull: {:#}", e)))?;
                images.push((name, id, Some(top.digest().to_string())));
            }
            for k in 0..imports {
                let dir = scratch("b30-import");
                let p = dir.join("l.tar");
                std::fs::write(&p, layer_tar(5_000_000 + k as u64)).unwrap();
                let name = format!("imported{}:v", k);
                let id = crate::transfer::import(p.to_str().unwrap(), Some(&name), &[], None).unwrap();
                let _ = std::fs::remove_dir_all(&dir);
                images.push((name, id, None));
            }
            let mut ids = Vec::new();
            for (i, (name, id, _)) in images.iter().enumerate() {
                let mut c = Container { id: format!("{:064x}", i + 1), name: format!("c{}", i), created: 1, ..Default::default() };
                c.spec.image = name.clone();
                c.spec.image_id = id.clone();
                c.create().unwrap();
                c.update_state(|s| s.status = "created".into()).unwrap();
                ids.push(c.id.clone());
            }
            let ps = get_json("/v1.48/containers/json?all=1");
            let imgs = get_json("/v1.48/images/json");
            for (i, (name, _, want)) in images.iter().enumerate() {
                let ps_id = ps.as_array().unwrap().iter().find(|c| c["Id"] == ids[i].as_str()).map(|c| c["ImageID"].clone());
                let inspect_id = get_json(&format!("/v1.48/containers/{}/json", ids[i]))["Image"].clone();
                let images_id = imgs.as_array().unwrap().iter().find(|m| m["RepoTags"].as_array().is_some_and(|t| t.iter().any(|t| t == name.as_str()))).map(|m| m["Id"].clone());
                prop_assert_eq!(ps_id.clone(), images_id.clone(), "ps vs images for {}", name);
                prop_assert_eq!(Some(inspect_id), images_id.clone(), "inspect vs images for {}", name);
                if let Some(w) = want {
                    prop_assert_eq!(images_id, Some(json!(w)), "images ID of pulled {}", name);
                }
            }
            Ok(())
        }).unwrap();
    });
}

// ------------------------------------------------------------------ B-32

/// B-32: an image's Descriptor carries annotations only when the stored
/// descriptor has them: for pulled images `GET /images/{name}/json` and `GET
/// /images/json` show the registry descriptor (mediaType, digest, size)
/// without annotations; for a name loaded from a Docker 29 archive, image
/// inspect shows exactly that name's index.json entry.
#[test]
fn b32_prop_descriptor_annotations_only_from_loaded_archives() {
    isolated(&format!("{}b32_prop_descriptor_annotations_only_from_loaded_archives", T), || {
        let items = (0usize..3).prop_flat_map(|n| (0..n).map(|i| archive_item(i, comp().boxed(), ANY).boxed()).collect::<Vec<_>>());
        runner(16).run(&(proptest::collection::vec(host_top(), 0..3), items), |(tops, items)| {
            reset_store();
            let reg = MiniRegistry::start();
            for (i, top) in tops.iter().enumerate() {
                reg.publish(&format!("r{}", i), "v", top);
                quiet_pull(&format!("{}/r{}:v", reg.host, i)).map_err(|e| fail(format!("pull: {:#}", e)))?;
            }
            if !items.is_empty() {
                load_archive(&build_archive(&items));
            }
            let list = get_json("/v1.48/images/json");
            for (i, top) in tops.iter().enumerate() {
                let name = format!("{}/r{}:v", reg.host, i);
                let d = get_json(&format!("/v1.48/images/{}/json", name))["Descriptor"].clone();
                prop_assert_eq!(d.clone(), json!({"mediaType": top.mt(), "digest": top.digest(), "size": top.bytes().len()}), "inspect Descriptor of pulled {}", name);
                let listed = list.as_array().unwrap().iter().find(|m| m["RepoTags"].as_array().is_some_and(|t| t.iter().any(|t| t == name.as_str()))).map(|m| m["Descriptor"].clone());
                prop_assert_eq!(listed, Some(d), "images list Descriptor of pulled {}", name);
            }
            for it in &items {
                for n in &it.names {
                    let d = get_json(&format!("/v1.48/images/{}/json", n))["Descriptor"].clone();
                    prop_assert_eq!(d, name_entry(it, n), "inspect Descriptor of loaded {}", n);
                }
            }
            Ok(())
        }).unwrap();
    });
}

// ------------------------------------------------------------------ C-16, C-18

/// C-16: `POST /images/{name}/push` without a tag pushes every local tag of
/// that repository (not only `latest`), and nothing of repositories that
/// merely share a prefix or path; with `?tag=` or a tagged name it pushes
/// only that tag. C-18: the layer lines of the stream are id/status records.
#[test]
fn c16_prop_push_without_tag_pushes_every_local_tag() {
    isolated(&format!("{}c16_prop_push_without_tag_pushes_every_local_tag", T), || {
        let tags = proptest::sample::subsequence(vec!["1", "2", "latest", "x-y"], 1..=4);
        runner(16).run(&(spec_strategy(0), tags, 0usize..3, any::<u8>()), |(spec, tags, form, pick)| {
            reset_store();
            let reg = MiniRegistry::start();
            reg.publish("seed", "v", &Top::Single(gen_image(&spec)));
            let id = quiet_pull(&format!("{}/seed:v", reg.host)).map_err(|e| fail(format!("pull: {:#}", e)))?;
            for t in &tags {
                image::tag(&id, &format!("{}/app:{}", reg.host, t)).unwrap();
            }
            for decoy in [format!("{}/appx:9", reg.host), format!("{}/app/sub:8", reg.host), "other.example.com/app:7".to_string()] {
                image::tag(&id, &decoy).unwrap();
            }
            let one = tags[pick as usize % tags.len()];
            let (path, want): (String, BTreeSet<String>) = match form {
                0 => (format!("/images/{}/app/push", reg.host), tags.iter().map(|t| t.to_string()).collect()),
                1 => (format!("/images/{}/app/push?tag={}", reg.host, one), [one.to_string()].into()),
                _ => (format!("/images/{}/app:{}/push", reg.host, one), [one.to_string()].into()),
            };
            let (status, body) = call("POST", &path, "");
            prop_assert_eq!(status, 200, "{}", body);
            let lines = json_lines(&body);
            prop_assert!(!lines.iter().any(|l| l.get("error").is_some()), "push failed: {}", body);
            let puts = reg.state.lock().unwrap().puts.clone();
            let pushed: BTreeSet<String> = puts.iter().filter(|(r, t, _, _)| r == "app" && !t.starts_with("sha256:")).map(|(_, t, _, _)| t.clone()).collect();
            prop_assert_eq!(pushed, want, "pushed tags for {}", path);
            prop_assert!(puts.iter().all(|(r, _, _, _)| r == "app"), "pushed to another repository: {:?}", puts.iter().map(|p| &p.0).collect::<Vec<_>>());
            for l in &lines {
                if let Some(s) = l["status"].as_str() {
                    let layer_line = s.split_once(": ").is_some_and(|(id, st)| id.len() == 12 && matches!(st, "Pushed" | "Layer already exists"));
                    prop_assert!(!layer_line, "layer progress sent as a plain status: {}", l);
                }
            }
            Ok(())
        }).unwrap();
    });
}

/// C-16 (target selection, any registry). Fails at HEAD for Docker Hub
/// names: local tags are keyed by the familiar name (`foo:1`) but the
/// selection compares them with the full name (`docker.io/library/foo`), so
/// `POST /images/foo/push` pushes only `foo` (latest). Counterexample: name
/// `foo`, local tags {foo:2, foox:9, foo/sub:8}: targets {foo:latest}
/// instead of {foo:2}.
#[test]
#[ignore = "fails at HEAD: push without tag of a docker.io name ignores its local tags"]
fn c16_prop_push_targets_are_the_local_tags_of_the_repository() {
    let repos = prop_oneof![Just("foo"), Just("team/foo"), Just("docker.io/library/foo"), Just("ghcr.io/o/foo"), Just("localhost:5000/foo"), Just("127.0.0.1:5000/a/b")];
    let mut r = runner(256);
    r.run(&(repos, proptest::sample::subsequence(vec!["1", "2", "latest"], 1..=3)), |(repo, tags)| {
        let parsed = Reference::parse(repo).unwrap();
        let familiar = parsed.familiar_name();
        let mut local: Vec<String> = tags.iter().map(|t| format!("{}:{}", familiar, t)).collect();
        local.push(format!("{}x:9", familiar));
        local.push(format!("{}/sub:8", familiar));
        // `foo` and `foo:latest` name the same tag.
        let key = |n: &String| Reference::parse(n).unwrap().tagged_key().unwrap();
        let got: BTreeSet<String> = push_targets(repo, None, || Ok(local.clone())).unwrap().iter().map(key).collect();
        let want: BTreeSet<String> = tags.iter().map(|t| key(&format!("{}:{}", repo, t))).collect();
        prop_assert_eq!(got, want, "local tags {:?}", local);
        Ok(())
    }).unwrap();
}

/// C-16: the case from the API docs: no tag, two local tags.
#[test]
fn c16_example_two_local_tags() {
    isolated(&format!("{}c16_example_two_local_tags", T), || {
        reset_store();
        let reg = MiniRegistry::start();
        let spec = ImageSpec { layers: vec![(4, Comp::Gzip)], platform: 0, style: Style::Oci, nonce: 1 };
        reg.publish("seed", "v", &Top::Single(gen_image(&spec)));
        let id = quiet_pull(&format!("{}/seed:v", reg.host)).unwrap();
        image::tag(&id, &format!("{}/app:1", reg.host)).unwrap();
        image::tag(&id, &format!("{}/app:2", reg.host)).unwrap();
        let (status, _) = call("POST", &format!("/images/{}/app/push", reg.host), "");
        assert_eq!(status, 200);
        assert_eq!(reg.tags("app"), BTreeSet::from(["1".to_string(), "2".to_string()]));
    });
}

proptest! {
    #![proptest_config(proptest::test_runner::Config { cases: 512, failure_persistence: None, ..Default::default() })]

    /// C-18: a push output line becomes `{"status", "progressDetail": {},
    /// "id"}` exactly when it is `<12 hex digits>: Pushed` or `<12 hex>:
    /// Layer already exists`; any other line is `{"status": line}`; an id
    /// record renders back to the line as "id: status".
    #[test]
    fn c18_prop_push_lines_become_id_records_exactly_for_layer_lines(
        id in prop_oneof!["[0-9a-f]{12}", "[0-9a-f]{11}", "[0-9a-f]{13}", "[0-9a-f]{6}[g-z][0-9a-f]{5}", "[a-z ]{0,14}"],
        sep in prop_oneof![Just(": "), Just(":"), Just(" ")],
        status in prop_oneof![Just("Pushed".to_string()), Just("Layer already exists".to_string()), Just("Preparing".to_string()), Just("Pushed: extra".to_string()), "[A-Za-z ]{0,12}"],
    ) {
        let line = format!("{}{}{}", id, sep, status);
        let rec = push_progress_record(&line);
        let layer = sep == ": " && id.len() == 12 && id.chars().all(|c| c.is_ascii_digit() || ('a'..='f').contains(&c)) && (status == "Pushed" || status == "Layer already exists");
        if layer {
            prop_assert_eq!(rec.clone(), json!({"status": status, "progressDetail": {}, "id": id}));
            prop_assert_eq!(format!("{}: {}", rec["id"].as_str().unwrap(), rec["status"].as_str().unwrap()), line);
        } else {
            prop_assert_eq!(rec, json!({"status": line}));
        }
    }
}

/// C-18: the commit's example line.
#[test]
fn c18_example_pushed_line() {
    assert_eq!(push_progress_record("abc123def456: Pushed"), json!({"status": "Pushed", "progressDetail": {}, "id": "abc123def456"}));
}

// ------------------------------------------------------------------ C-17

/// C-17: `POST /images/create?fromImage=<repo>` with an empty or missing
/// tag pulls every tag the registry lists for the repository; a tag in the
/// name or the `tag` parameter pulls only that tag. Afterwards exactly
/// those local tags exist, each pointing at its own image.
#[test]
fn c17_prop_pull_without_tag_pulls_every_tag() {
    isolated(&format!("{}c17_prop_pull_without_tag_pulls_every_tag", T), || {
        let tags = proptest::sample::subsequence(vec!["1", "2", "latest", "x-y"], 1..=4);
        runner(16).run(&(tags, proptest::collection::vec(spec_strategy(0), 4), 0usize..4, any::<u8>()), |(tags, specs, form, pick)| {
            reset_store();
            let reg = MiniRegistry::start();
            let mut cfg = BTreeMap::new();
            for (t, s) in tags.iter().zip(&specs) {
                let im = gen_image(s);
                cfg.insert(t.to_string(), im.config_digest.clone());
                reg.publish("app", t, &Top::Single(im));
            }
            let one = tags[pick as usize % tags.len()].to_string();
            let repo = format!("{}/app", reg.host);
            let (query, want): (String, BTreeSet<String>) = match form {
                0 => (format!("fromImage={}", repo), cfg.keys().cloned().collect()),
                1 => (format!("fromImage={}&tag=", repo), cfg.keys().cloned().collect()),
                2 => (format!("fromImage={}&tag={}", repo, one), [one.clone()].into()),
                _ => (format!("fromImage={}:{}", repo, one), [one.clone()].into()),
            };
            let (status, body) = call("POST", &format!("/images/create?{}", query), "");
            prop_assert_eq!(status, 200, "{}", body);
            prop_assert!(!json_lines(&body).iter().any(|l| l.get("error").is_some()), "pull failed: {}", body);
            for t in cfg.keys() {
                let got = image::resolve(&format!("{}:{}", repo, t)).unwrap();
                let expect = want.contains(t).then(|| cfg[t].clone());
                prop_assert_eq!(got, expect, "local {}:{} after {}", repo, t, query);
            }
            Ok(())
        }).unwrap();
    });
}

// ------------------------------------------------------------------ C-19

/// C-19: after `POST /images/{src}/tag`, the new name shows the same image
/// ID and Descriptor as the source name, for sources whose image has other
/// names with other descriptors (the same config pulled as an index and as
/// a plain manifest), and for targets that already named the image.
#[test]
fn c19_prop_api_tag_copies_the_source_descriptor() {
    isolated(&format!("{}c19_prop_api_tag_copies_the_source_descriptor", T), || {
        runner(16).run(&c19_case(), |case| c19_check(&case, |src, repo, tag| {
            let (st, body) = call("POST", &format!("/images/{}/tag?repo={}&tag={}", src, repo, tag), "");
            if st != 201 {
                return Err(fail(format!("tag: {} {}", st, body)));
            }
            Ok(())
        })).unwrap();
    });
}

/// (host image spec, other platform spec, pull index first, source choice, target choice)
pub(crate) type C19Case = (ImageSpec, ImageSpec, bool, bool, u8);

pub(crate) fn c19_case() -> impl Strategy<Value = C19Case> {
    (spec_strategy(0), spec_strategy(1), any::<bool>(), any::<bool>(), 0u8..3)
}

/// Pulls one config both as part of an index (`a:v`) and as a single
/// manifest (`b:v`), tags `src -> dst` with `tag`, and compares what the API
/// shows for both names.
pub(crate) fn c19_check(case: &C19Case, tag: impl Fn(&str, &str, &str) -> Result<(), TestCaseError>) -> Result<(), TestCaseError> {
    let (host, other, index_first, src_is_index, target) = case;
    reset_store();
    let reg = MiniRegistry::start();
    let x = gen_index(vec![gen_image(host), gen_image(other)], &[], false, 0);
    reg.publish("a", "v", &Top::Index(x));
    reg.publish("b", "v", &Top::Single(gen_image(host)));
    let (a, b) = (format!("{}/a:v", reg.host), format!("{}/b:v", reg.host));
    let order = if *index_first { [&a, &b] } else { [&b, &a] };
    for n in order {
        quiet_pull(n).map_err(|e| fail(format!("pull {}: {:#}", n, e)))?;
    }
    let (src, existing) = if *src_is_index { (&a, &b) } else { (&b, &a) };
    let (repo, t) = match target {
        0 => (format!("{}/c", reg.host), "v".to_string()),
        1 => (format!("{}/c", reg.host), "w".to_string()),
        _ => existing.rsplit_once(':').map(|(r, t)| (r.to_string(), t.to_string())).unwrap(),
    };
    let dst = format!("{}:{}", repo, t);
    let before = get_json(&format!("/v1.48/images/{}/json", src));
    tag(src, &repo, &t)?;
    let s = get_json(&format!("/v1.48/images/{}/json", src));
    let d = get_json(&format!("/v1.48/images/{}/json", dst));
    prop_assert_eq!(&s["Descriptor"], &before["Descriptor"], "tagging changed the source");
    prop_assert_eq!(&d["Id"], &s["Id"], "ID of {} vs {}", dst, src);
    prop_assert_eq!(&d["Descriptor"], &s["Descriptor"], "Descriptor of {} vs {}", dst, src);
    Ok(())
}

// ------------------------------------------------------------------ C-20

fn c20_item(host_reg: &str, specs: &[ImageSpec], present: Vec<bool>, attest: bool) -> ArchiveItem {
    let images: Vec<GenImage> = specs.iter().map(gen_image).collect();
    let x = gen_index(images, &[attest], false, 1);
    ArchiveItem { names: vec![format!("{}/app:v1", host_reg)], top: Top::Index(x), present, attest_present: attest, sources: vec![] }
}

fn c20_specs() -> impl Strategy<Value = Vec<ImageSpec>> {
    proptest::sample::subsequence((1..PLATFORMS.len()).collect::<Vec<_>>(), 2..=3)
        .prop_flat_map(|others| std::iter::once(0).chain(others).map(spec_strategy).collect::<Vec<_>>())
}

/// C-20: pushing a name loaded from an index of which only some platforms
/// are local (the host and at least one other, not all) pushes one manifest
/// (the host platform's image), not an index, and the API stream carries the
/// `manifestPushedInsteadOfIndex` notice naming the original index and the
/// selected manifest.
#[test]
fn c20_prop_partial_index_pushes_host_manifest_with_notice() {
    isolated(&format!("{}c20_prop_partial_index_pushes_host_manifest_with_notice", T), || {
        runner(16).run(&(c20_specs(), any::<u64>(), any::<bool>()), |(specs, mask, attest)| {
            reset_store();
            let reg = MiniRegistry::start();
            let n = specs.len();
            // host present, at least one other present, at least one missing
            let mut present: Vec<bool> = (0..n).map(|i| i == 0 || mask >> i & 1 == 1).collect();
            present[1] = true;
            if present.iter().all(|p| *p) {
                present[n - 1] = false;
            }
            let item = c20_item(&reg.host, &specs, present, attest);
            load_archive(&build_archive(std::slice::from_ref(&item)));
            let host = &item.top.images()[0];
            let (status, body) = call("POST", &format!("/images/{}/app/push?tag=v1", reg.host), "");
            prop_assert_eq!(status, 200, "{}", body);
            let lines = json_lines(&body);
            prop_assert!(!lines.iter().any(|l| l.get("error").is_some()), "push failed: {}", body);
            let (mt, bytes) = reg.manifest("app", "v1").ok_or_else(|| fail("tag not pushed".into()))?;
            let pushed: Value = serde_json::from_slice(&bytes).unwrap();
            prop_assert!(pushed.get("manifests").is_none(), "an index ({}) was pushed for a partly local index", mt);
            prop_assert_eq!(pushed["config"]["digest"].as_str(), Some(host.config_digest.as_str()));
            let aux = lines.iter().find_map(|l| l.get("aux").cloned()).ok_or_else(|| fail(format!("no fallback notice: {}", body)))?;
            prop_assert_eq!(&aux["manifestPushedInsteadOfIndex"], &json!(true));
            prop_assert_eq!(aux["originalIndex"]["digest"].as_str(), Some(item.top.digest()));
            prop_assert_eq!(aux["selectedManifest"]["digest"].as_str(), Some(host.manifest_digest.as_str()));
            Ok(())
        }).unwrap();
    });
}

/// C-20 complement: when every platform of the loaded index is local, the
/// push sends the original index (Docker 29 pushes the whole image).
///
/// Fails at HEAD: a name with its own descriptor always takes the
/// single-image path, and `complete_index` only accepts an index whose
/// entries are the image's own manifest and attestations, so a complete
/// multi-platform index is pushed as the host manifest plus the fallback
/// notice. Counterexample: OCI index [amd64, arm64, ppc64le] (no layers but
/// one zstd layer on ppc64le), all present: tag v1 gets sha256:9e06436b…
/// (the amd64 manifest) instead of the index sha256:4b60d6e0….
#[test]
#[ignore = "fails at HEAD: a complete multi-platform loaded index is pushed as the host manifest only"]
fn c20_prop_complete_index_pushes_the_original_index() {
    isolated(&format!("{}c20_prop_complete_index_pushes_the_original_index", T), || {
        runner(16).run(&c20_specs(), |specs| {
            reset_store();
            let reg = MiniRegistry::start();
            let item = c20_item(&reg.host, &specs, vec![true; specs.len()], false);
            load_archive(&build_archive(std::slice::from_ref(&item)));
            let (status, body) = call("POST", &format!("/images/{}/app/push?tag=v1", reg.host), "");
            prop_assert_eq!(status, 200, "{}", body);
            let (_, bytes) = reg.manifest("app", "v1").ok_or_else(|| fail("tag not pushed".into()))?;
            prop_assert_eq!(sha(&bytes), item.top.digest().to_string());
            Ok(())
        }).unwrap();
    });
}

// ------------------------------------------------------------------ examples

fn fixed_spec(platform: usize, nonce: u64) -> ImageSpec {
    ImageSpec { layers: vec![(4, Comp::Gzip)], platform, style: Style::Oci, nonce }
}

/// B-30: a container of a pulled two-platform image: ps showed the config
/// digest while `images` showed the index digest.
#[test]
fn b30_example_multi_platform_image_id() {
    isolated(&format!("{}b30_example_multi_platform_image_id", T), || {
        reset_store();
        let reg = MiniRegistry::start();
        let top = Top::Index(gen_index(vec![gen_image(&fixed_spec(0, 1)), gen_image(&fixed_spec(1, 2))], &[], false, 0));
        reg.publish("r", "v", &top);
        let name = format!("{}/r:v", reg.host);
        let id = quiet_pull(&name).unwrap();
        let mut c = Container { id: format!("{:064x}", 7), name: "c".into(), created: 1, ..Default::default() };
        c.spec.image = name;
        c.spec.image_id = id;
        c.create().unwrap();
        c.update_state(|s| s.status = "created".into()).unwrap();
        let ps = get_json("/v1.48/containers/json?all=1");
        assert_eq!(ps[0]["ImageID"], json!(top.digest()));
    });
}

/// B-32: a pulled image's Descriptor had synthesized name annotations.
#[test]
fn b32_example_pulled_descriptor_has_no_annotations() {
    isolated(&format!("{}b32_example_pulled_descriptor_has_no_annotations", T), || {
        reset_store();
        let reg = MiniRegistry::start();
        reg.publish("r", "v", &Top::Single(gen_image(&fixed_spec(0, 3))));
        quiet_pull(&format!("{}/r:v", reg.host)).unwrap();
        let d = get_json(&format!("/v1.48/images/{}/r:v/json", reg.host))["Descriptor"].clone();
        assert!(d.get("annotations").is_none(), "{}", d);
    });
}

/// C-17: `fromImage=repo` with no tag pulled only `latest`.
#[test]
fn c17_example_two_tags_no_latest() {
    isolated(&format!("{}c17_example_two_tags_no_latest", T), || {
        reset_store();
        let reg = MiniRegistry::start();
        reg.publish("app", "1", &Top::Single(gen_image(&fixed_spec(0, 4))));
        reg.publish("app", "2", &Top::Single(gen_image(&fixed_spec(0, 5))));
        let (status, body) = call("POST", &format!("/images/create?fromImage={}/app", reg.host), "");
        assert_eq!(status, 200, "{}", body);
        for t in ["1", "2"] {
            assert!(image::resolve(&format!("{}/app:{}", reg.host, t)).unwrap().is_some(), "{} not pulled: {}", t, body);
        }
    });
}

/// C-19: tagging the index-pulled name gave the new name the manifest
/// descriptor of the other (single-manifest) name.
#[test]
fn c19_example_tag_index_pulled_name() {
    isolated(&format!("{}c19_example_tag_index_pulled_name", T), || {
        let case: C19Case = (fixed_spec(0, 6), fixed_spec(1, 7), false, true, 0);
        c19_check(&case, |src, repo, tag| {
            let (st, body) = call("POST", &format!("/images/{}/tag?repo={}&tag={}", src, repo, tag), "");
            assert_eq!(st, 201, "{}", body);
            Ok(())
        })
        .unwrap();
    });
}

/// C-20: a loaded index with two of three platforms was pushed as a
/// regenerated two-entry index without a notice.
#[test]
fn c20_example_two_of_three_platforms() {
    isolated(&format!("{}c20_example_two_of_three_platforms", T), || {
        reset_store();
        let reg = MiniRegistry::start();
        let specs = [fixed_spec(0, 8), fixed_spec(1, 9), fixed_spec(2, 10)];
        let item = c20_item(&reg.host, &specs, vec![true, true, false], false);
        load_archive(&build_archive(std::slice::from_ref(&item)));
        let (status, body) = call("POST", &format!("/images/{}/app/push?tag=v1", reg.host), "");
        assert_eq!(status, 200, "{}", body);
        assert!(body.contains("manifestPushedInsteadOfIndex"), "{}", body);
        let (_, bytes) = reg.manifest("app", "v1").unwrap();
        assert!(serde_json::from_slice::<Value>(&bytes).unwrap().get("manifests").is_none());
    });
}
