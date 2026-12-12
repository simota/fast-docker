//! Property tests for past bugs in the BuildKit endpoint (tests/bug_pbt/bugs:
//! A-69, C-15, F-50, F-60). Requests are encoded and events decoded with a
//! small protobuf codec written here from the wire format, not with
//! `crate::proto`; expected selections come from a reference model of
//! BuildKit's prune semantics.

use super::*;
use proptest::prelude::*;
use proptest::test_runner::{Config, TestCaseError, TestRunner};

// ---------------------------------------------------------------- protobuf

fn varint(mut v: u64, out: &mut Vec<u8>) {
    loop {
        let b = (v & 0x7f) as u8;
        v >>= 7;
        if v == 0 {
            out.push(b);
            return;
        }
        out.push(b | 0x80);
    }
}

fn enc_str(field: u64, s: &str, out: &mut Vec<u8>) {
    varint(field << 3 | 2, out);
    varint(s.len() as u64, out);
    out.extend_from_slice(s.as_bytes());
}

fn enc_int(field: u64, v: u64, out: &mut Vec<u8>) {
    varint(field << 3, out);
    varint(v, out);
}

#[derive(Debug, Clone, PartialEq)]
enum Val {
    Int(u64),
    Bytes(Vec<u8>),
}

fn dec(mut b: &[u8]) -> Vec<(u64, Val)> {
    fn rv(b: &mut &[u8]) -> u64 {
        let mut v = 0u64;
        let mut shift = 0;
        loop {
            let x = b[0];
            *b = &b[1..];
            v |= ((x & 0x7f) as u64) << shift;
            if x & 0x80 == 0 {
                return v;
            }
            shift += 7;
        }
    }
    let mut out = Vec::new();
    while !b.is_empty() {
        let key = rv(&mut b);
        match key & 7 {
            0 => out.push((key >> 3, Val::Int(rv(&mut b)))),
            2 => {
                let n = rv(&mut b) as usize;
                out.push((key >> 3, Val::Bytes(b[..n].to_vec())));
                b = &b[n..];
            }
            w => panic!("unexpected wire type {}", w),
        }
    }
    out
}

fn field(msg: &[(u64, Val)], f: u64) -> Option<Val> {
    msg.iter().find(|(k, _)| *k == f).map(|(_, v)| v.clone())
}

fn bytes(v: Option<Val>) -> Vec<u8> {
    match v {
        Some(Val::Bytes(b)) => b,
        _ => Vec::new(),
    }
}

// ---------------------------------------------------------------- store harness

fn store_case(test: &str, body: impl FnOnce()) {
    if std::env::var("FAST_DOCKER_G6A_STORE_TEST").as_deref() == Ok(test) {
        body();
        return;
    }
    let root = std::env::temp_dir().join(format!("fast-docker-g6a-store-{}", util::random_id()));
    fs::create_dir_all(&root).unwrap();
    let result = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", test, "--nocapture", "--test-threads=1"])
        .env("FAST_DOCKER_G6A_STORE_TEST", test)
        .env("FAST_DOCKER_ROOT", &root)
        .output()
        .unwrap();
    let _ = fs::remove_dir_all(&root);
    let stdout = String::from_utf8_lossy(&result.stdout);
    assert!(result.status.success(), "child case failed: {}\n{}", stdout, String::from_utf8_lossy(&result.stderr));
    assert!(stdout.contains("1 passed"), "child ran no test named {}: {}", test, stdout);
}

fn run_prop<S: Strategy>(cases: u32, strat: S, f: impl Fn(S::Value) -> Result<(), TestCaseError>)
where
    S::Value: std::fmt::Debug,
{
    let mut r = TestRunner::new(Config { cases, failure_persistence: None, ..Config::default() });
    if let Err(e) = r.run(&strat, f) {
        panic!("{}", e);
    }
}

/// Builds `FROM scratch` + one COPY of `content`, with or without provenance
/// (an index with an attestation, or a plain manifest).
fn built_image(content: &str, provenance: bool) -> String {
    let dir = util::root().join(format!("g6a-bk-{}", util::random_id()));
    fs::create_dir_all(dir.join("ctx")).unwrap();
    fs::write(dir.join("ctx/f"), content).unwrap();
    fs::write(dir.join("Dockerfile"), "FROM scratch\nCOPY f /f\n").unwrap();
    let opts = BuildOpts {
        tags: vec![],
        attest_names: vec![],
        provenance: provenance.then(|| "min".to_string()),
        sbom: None,
        dockerfile: Some(dir.join("Dockerfile").to_string_lossy().to_string()),
        build_args: vec![],
        no_cache: true,
        quiet: true,
        target: None,
        labels: vec![],
        platform: None,
        pull: false,
        context: dir.join("ctx").to_string_lossy().to_string(),
        secrets: vec![],
        ssh: vec![],
        session: None,
        named_contexts: vec![],
        extra_hosts: vec![],
    };
    let id = build::build_with_output(&opts, Box::new(std::io::sink())).unwrap();
    let _ = fs::remove_dir_all(&dir);
    id
}

fn image_exporter(names: &[String]) -> Vec<(String, BTreeMap<String, String>)> {
    let mut attrs = BTreeMap::new();
    if !names.is_empty() {
        attrs.insert("name".to_string(), names.join(","));
    }
    vec![("image".to_string(), attrs)]
}

// ---------------------------------------------------------------- A-69, C-15

/// A-69: the image exporter reports its progress ("writing image …", "naming
/// to …") as VertexStatus messages of the current vertex, never as log text:
/// every event is a vertex update or a status whose `vertex` is the digest of
/// the vertex last started.
#[test]
fn a69_prop_export_progress_is_vertex_status() {
    store_case("buildkit::bug_pbt_g6a::a69_prop_export_progress_is_vertex_status", || {
        let names = prop::collection::vec(prop::sample::select(vec!["g6a/a", "g6a/b:2", "localhost:5000/x/y:z", "g6a-c"]).prop_map(String::from), 0..3);
        run_prop(16, (names, any::<bool>(), 0u32..1000), |(names, prov, n)| {
            let id = built_image(&format!("x{}", n), prov);
            let b = Arc::new(Build::new(&util::random_id(), "no-session"));
            export(&b, &image_exporter(&names), &[(None, id.clone())]).map_err(|e| TestCaseError::fail(format!("{:#}", e)))?;
            let events = b.st.lock().unwrap().events.clone();
            let mut current: Option<Vec<u8>> = None;
            let mut statuses = Vec::new();
            for ev in &events {
                let top = dec(ev);
                prop_assert_eq!(top.len(), 1, "one message per event");
                match &top[0] {
                    (1, Val::Bytes(v)) => current = Some(bytes(field(&dec(v), 1))),
                    (2, Val::Bytes(s)) => {
                        let s = dec(s);
                        prop_assert_eq!(Some(bytes(field(&s, 2))), current.clone(), "status of another vertex");
                        statuses.push(String::from_utf8(bytes(field(&s, 1))).unwrap());
                    }
                    (f, _) => return Err(TestCaseError::fail(format!("event field {} (not a vertex or status) during export", f))),
                }
            }
            let mut want = vec![format!("writing image {}", image::load(&id).unwrap().display_id())];
            want.extend(names.iter().map(|n| format!("naming to {}", Reference::parse(n).unwrap().full_string())));
            prop_assert_eq!(statuses, want);
            Ok(())
        });
    });
}

/// C-15: the exporter response names the image by its descriptor:
/// `containerimage.descriptor` decodes to {mediaType, digest, size} of the
/// stored top blob (index or manifest), its digest is `containerimage.digest`,
/// and no key claims a config digest that is not the image config's.
#[test]
fn c15_prop_exporter_response_descriptor_matches_blob() {
    store_case("buildkit::bug_pbt_g6a::c15_prop_exporter_response_descriptor_matches_blob", || {
        run_prop(16, (any::<bool>(), 0u32..1000), |(prov, n)| {
            let id = built_image(&format!("c{}", n), prov);
            let b = Arc::new(Build::new(&util::random_id(), "no-session"));
            let resp = export(&b, &image_exporter(&[]), &[(None, id.clone())]).map_err(|e| TestCaseError::fail(format!("{:#}", e)))?;
            let digest = resp.get("containerimage.digest").cloned().unwrap_or_default();
            let raw = base64::Engine::decode(&base64::engine::general_purpose::STANDARD, resp.get("containerimage.descriptor").cloned().unwrap_or_default()).unwrap();
            let d: serde_json::Value = serde_json::from_slice(&raw).unwrap();
            let blob = image::read_blob(&digest).unwrap();
            let blob_json: serde_json::Value = serde_json::from_slice(&blob).unwrap();
            prop_assert_eq!(d["digest"].as_str(), Some(digest.as_str()));
            prop_assert_eq!(d["size"].as_u64(), Some(blob.len() as u64));
            prop_assert_eq!(&d["mediaType"], &blob_json["mediaType"]);
            prop_assert_eq!(blob_json["mediaType"].as_str(), Some(if prov { crate::registry::MT_OCI_INDEX } else { crate::registry::MT_OCI_MANIFEST }));
            for (k, v) in &resp {
                if k.contains("config.digest") {
                    prop_assert_eq!(v, &id, "{} is not the config digest", k);
                }
            }
            Ok(())
        });
    });
}

#[test]
fn c15_example_no_config_digest_key() {
    store_case("buildkit::bug_pbt_g6a::c15_example_no_config_digest_key", || {
        let id = built_image("e", true);
        let b = Arc::new(Build::new(&util::random_id(), "no-session"));
        let resp = export(&b, &image_exporter(&["g6a/e".to_string()]), &[(None, id.clone())]).unwrap();
        assert!(!resp.contains_key("containerimage.config.digest"), "{:?}", resp);
        assert!(resp.contains_key("containerimage.descriptor"));
    });
}

#[test]
fn a69_example_status_message_shape() {
    let b = Build::new("b", "s");
    b.start("exporting to image");
    b.status("writing image sha256:abc", 0);
    let events = b.st.lock().unwrap().events.clone();
    let vertex = bytes(field(&dec(&bytes(field(&dec(&events[0]), 1))), 1));
    let st = dec(&bytes(field(&dec(&events[1]), 2)));
    assert_eq!(bytes(field(&st, 1)), b"writing image sha256:abc");
    assert_eq!(bytes(field(&st, 2)), vertex);
}

// ---------------------------------------------------------------- F-50, F-60

const HOUR: i128 = 3_600_000_000_000;

#[derive(Debug, Clone)]
struct Rcd {
    n: usize,
    kind: &'static str,
    desc: &'static str,
    age_h: i128,
    size: u64,
}

fn rname(n: usize) -> String {
    format!("{:x}{}", n, "e".repeat(63))
}

fn records() -> impl Strategy<Value = Vec<Rcd>> {
    prop::collection::vec((prop::sample::select(vec!["regular", "source.local"]), prop::sample::select(vec!["COPY a /", "RUN make", "RUN make test", "ADD b /", "RUN test"]), 0u64..60), 0..10).prop_flat_map(|v| {
        let n = v.len();
        (Just(v), Just((0..n).collect::<Vec<usize>>()).prop_shuffle()).prop_map(|(v, order)| v.into_iter().enumerate().map(|(i, (kind, desc, size))| Rcd { n: i, kind, desc, age_h: order[i] as i128, size }).collect())
    })
}

#[derive(Debug, Clone)]
enum Cond {
    Id(&'static str),
    Type(&'static str),
    Desc(&'static str),
    Bare(&'static str),
}

impl Cond {
    fn text(&self) -> String {
        match self {
            Cond::Id(v) => format!("id~={}", v),
            Cond::Type(v) => format!("type=={}", v),
            Cond::Desc(v) => format!("description~={}", v),
            Cond::Bare(k) => k.to_string(),
        }
    }

    /// BuildKit: `~=` on id is a prefix (fast-docker IDs are hex, values here are
    /// prefixes or non-hex), on description a substring (plain words), `==`
    /// equality; bare inuse/shared hold for no fast-docker record, private for all.
    fn holds(&self, r: &Rcd) -> bool {
        match self {
            Cond::Id(v) => rname(r.n).starts_with(v),
            Cond::Type(v) => r.kind == *v,
            Cond::Desc(v) => r.desc.contains(v),
            Cond::Bare(k) => *k == "private",
        }
    }
}

fn cond() -> impl Strategy<Value = Cond> {
    prop_oneof![
        prop::sample::select(vec!["0", "1", "2e", "3eee", "zz"]).prop_map(Cond::Id),
        prop::sample::select(vec!["regular", "source.local", "frontend"]).prop_map(Cond::Type),
        prop::sample::select(vec!["make", "RUN", "test", "COPY", "zzz"]).prop_map(Cond::Desc),
        prop::sample::select(vec!["inuse", "shared", "private"]).prop_map(Cond::Bare),
    ]
}

fn prune_req(conds: &[Cond], keep_h: Option<i128>, keep_bytes: u64) -> Vec<u8> {
    let mut out = Vec::new();
    if !conds.is_empty() {
        enc_str(1, &conds.iter().map(Cond::text).collect::<Vec<_>>().join(","), &mut out);
    }
    if let Some(h) = keep_h {
        enc_int(3, (h * HOUR + HOUR / 2) as u64, &mut out);
    }
    if keep_bytes > 0 {
        enc_int(4, keep_bytes, &mut out);
    }
    out
}

/// Reference selection: records matching every condition and last used
/// before the keep duration, least recently used first, until what is left
/// of the cache fits in keepBytes (all of them when keepBytes is 0).
fn model(rs: &[Rcd], conds: &[Cond], keep_h: Option<i128>, keep_bytes: u64) -> Vec<usize> {
    let mut m: Vec<&Rcd> = rs.iter().filter(|r| conds.iter().all(|c| c.holds(r)) && keep_h.is_none_or(|h| r.age_h > h)).collect();
    m.sort_by_key(|r| std::cmp::Reverse(r.age_h));
    let total: u64 = rs.iter().map(|r| r.size).sum();
    let mut k = m.len();
    if keep_bytes > 0 {
        k = 0;
        let mut freed = 0;
        while k < m.len() && total - freed > keep_bytes {
            freed += m[k].size;
            k += 1;
        }
    }
    let mut v: Vec<usize> = m[..k].iter().map(|r| r.n).collect();
    v.sort();
    v
}

fn selected(p: &build::CachePrune, rs: &[Rcd], now: i128) -> Vec<usize> {
    let entries = rs
        .iter()
        .map(|r| {
            let used = now - r.age_h * HOUR;
            let json = serde_json::json!({"ID": rname(r.n)[..25].to_string(), "Type": r.kind, "Description": r.desc, "InUse": false, "Shared": false, "Size": r.size, "LastUsedAt": util::rfc3339(used)});
            (PathBuf::from(rname(r.n)), rname(r.n), json, used, r.size)
        })
        .collect();
    let mut v: Vec<usize> = build::select_entries(p, entries).into_iter().map(|(path, _)| rs.iter().find(|r| path.to_str() == Some(rname(r.n).as_str())).unwrap().n).collect();
    v.sort();
    v
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 1024, failure_persistence: None, ..ProptestConfig::default() })]

    /// F-50: a BuildKit PruneRequest (filter expression, keepDuration,
    /// keepBytes) selects exactly the records the reference model does.
    #[test]
    fn f50_prop_prune_request_honoured(rs in records(), conds in prop::collection::vec(cond(), 0..3), keep_h in prop::option::of(0i128..10), keep_bytes in prop_oneof![Just(0u64), 1u64..400]) {
        let now = util::now_nanos();
        let p = prune_request(&prune_req(&conds, keep_h, keep_bytes)).unwrap();
        prop_assert_eq!(selected(&p, &rs, now), model(&rs, &conds, keep_h, keep_bytes));
    }

    /// F-60: the conditions of one filter expression all hold (AND), also
    /// when several name the same key.
    #[test]
    fn f60_prop_conditions_in_one_expression_all_hold(rs in records(), conds in prop::collection::vec(cond(), 2..5)) {
        let p = prune_request(&prune_req(&conds, None, 0)).unwrap();
        for r in &rs {
            let rec = serde_json::json!({"ID": rname(r.n)[..25].to_string(), "Type": r.kind, "Description": r.desc, "LastUsedAt": util::rfc3339(util::now_nanos())});
            prop_assert_eq!(p.matches(&rec), conds.iter().all(|c| c.holds(r)), "{:?} on {:?}", conds, r);
        }
    }
}

#[test]
fn f50_example_keep_duration_keeps_recent() {
    let now = util::now_nanos();
    let rs = vec![Rcd { n: 0, kind: "regular", desc: "RUN a", age_h: 0, size: 1 }, Rcd { n: 1, kind: "regular", desc: "RUN b", age_h: 5, size: 1 }];
    let p = prune_request(&prune_req(&[], Some(2), 0)).unwrap();
    assert_eq!(selected(&p, &rs, now), vec![1]);
}

#[test]
fn f60_example_two_descriptions() {
    let p = prune_request(&prune_req(&[Cond::Desc("make"), Cond::Desc("test")], None, 0)).unwrap();
    let rec = |d: &str| serde_json::json!({"ID": "abc", "Type": "regular", "Description": d, "LastUsedAt": "2026-01-01T00:00:00Z"});
    assert!(p.matches(&rec("RUN make test")));
    assert!(!p.matches(&rec("RUN make")));
}
