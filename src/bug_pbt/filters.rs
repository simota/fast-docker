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
                let config = crate::image::ImageConfig { created: Some(crate::util::rfc3339(c.created)), ..Default::default() };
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

// ======================================================================
// Worker G1: list/prune/events filters (D-01..D-21, A-07, B-18, B-19, E-01).
// The reference model below is written from moby's `filters.Args` /
// `MatchKVList` semantics and the Docker CLI's `opts.ParseFlag`; it never
// calls the matchers under test.
// ======================================================================

mod model {
    use std::collections::BTreeMap;

    /// moby `MatchKVList` for one value: `k` needs the key, `k=v` (split at
    /// the first `=`) needs that exact value.
    pub fn label(labels: &BTreeMap<String, String>, l: &str) -> bool {
        match l.find('=') {
            Some(i) => labels.get(&l[..i]).map(|v| v == &l[i + 1..]).unwrap_or(false),
            None => labels.contains_key(l),
        }
    }

    /// Groups `(key, value)` pairs by key, in first-seen key order.
    pub fn group(pairs: &[(String, String)]) -> Vec<(String, Vec<String>)> {
        let mut out: Vec<(String, Vec<String>)> = Vec::new();
        for (k, v) in pairs {
            match out.iter_mut().find(|(x, _)| x == k) {
                Some((_, vs)) => vs.push(v.clone()),
                None => out.push((k.clone(), vec![v.clone()])),
            }
        }
        out
    }

    /// `filters.Args` evaluation: every key must hold; `label` (and `label!`)
    /// need every value, every other key needs one of its values.
    pub fn eval(pairs: &[(String, String)], labels: &BTreeMap<String, String>, one: impl Fn(&str, &str) -> bool) -> bool {
        group(pairs).iter().all(|(k, vs)| match k.as_str() {
            "label" => vs.iter().all(|l| label(labels, l)),
            "label!" => vs.iter().all(|l| !label(labels, l)),
            _ => vs.is_empty() || vs.iter().any(|v| one(k, v)),
        })
    }

    /// Go-regexp style name match with moby's exact-match shortcut.
    pub fn name(pattern: &str, name: &str) -> bool {
        pattern == name || regex::Regex::new(pattern).map(|r| r.is_match(name)).unwrap_or(false)
    }

    /// `80`, `80/udp`, `8000-8080[/proto]` (lo <= hi) against one port.
    pub fn port(filter: &str, port: u16, proto: &str) -> bool {
        let (range, want) = match filter.find('/') {
            Some(i) => (&filter[..i], &filter[i + 1..]),
            None => (filter, "tcp"),
        };
        let (lo, hi) = match range.find('-') {
            Some(i) => (range[..i].parse::<u16>().unwrap(), range[i + 1..].parse::<u16>().unwrap()),
            None => (range.parse::<u16>().unwrap(), range.parse::<u16>().unwrap()),
        };
        lo <= port && port <= hi && want == proto
    }

    /// The glob of `docker images --filter reference=`: `*` matches any run of
    /// characters except `/`, everything else is literal (the generators use
    /// no other metacharacters). A pattern without a tag also matches `:*`.
    pub fn glob(p: &str, s: &str) -> bool {
        fn m(p: &[u8], s: &[u8]) -> bool {
            match p.first() {
                None => s.is_empty(),
                Some(b'*') => (0..=s.len()).take_while(|i| *i == 0 || s[*i - 1] != b'/').any(|i| m(&p[1..], &s[i..])),
                Some(c) => s.first() == Some(c) && m(&p[1..], &s[1..]),
            }
        }
        m(p.as_bytes(), s.as_bytes())
    }

    pub fn reference(r: &str, tag: &str) -> bool {
        glob(r, tag) || glob(&format!("{}:*", r), tag)
    }
}

fn sel(xs: &'static [&'static str]) -> impl Strategy<Value = String> + Clone {
    proptest::sample::select(xs).prop_map(String::from)
}

fn args_of(pairs: &[(String, String)]) -> Vec<String> {
    pairs.iter().map(|(k, v)| format!("{}={}", k, v)).collect()
}

fn query_of(pairs: &[(String, String)]) -> String {
    let mut m: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (k, v) in pairs {
        m.entry(k.clone()).or_default().push(v.clone());
    }
    serde_json::to_string(&m).unwrap()
}

/// Both front ends: `--filter k=v` flags and the `?filters=` JSON.
fn both_forms(pairs: &[(String, String)]) -> [Filters; 2] {
    [Filters::from_cli(&args_of(pairs)).unwrap(), Filters::from_query(Some(&query_of(pairs))).unwrap()]
}

const LABEL_KEYS: [&str; 3] = ["a", "b", "c"];
const LABEL_VALUES: [&str; 4] = ["", "x", "y", "x=y"];

fn labels() -> impl Strategy<Value = BTreeMap<String, String>> + Clone {
    proptest::collection::btree_map(sel(&LABEL_KEYS), sel(&LABEL_VALUES), 0..4)
}

/// `k`, `k=`, `k=v`, `k=x=y` over the label keys plus one nobody has.
fn label_filter() -> impl Strategy<Value = String> + Clone {
    (sel(&["a", "b", "c", "d"]), proptest::option::of(sel(&LABEL_VALUES))).prop_map(|(k, v)| match v {
        Some(v) => format!("{}={}", k, v),
        None => k,
    })
}

fn cases(n: u32) -> ProptestConfig {
    ProptestConfig { cases: n, failure_persistence: None, ..ProptestConfig::default() }
}

// ---------------------------------------------------------------- containers

const STATUSES: [&str; 7] = ["created", "restarting", "running", "removing", "paused", "exited", "dead"];
const EXIT_CODES: [i32; 7] = [0, 1, -1, 125, 137, 255, i32::MAX];
const IMAGES: [(&str, &str); 2] = [("alpine", "sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"), ("busybox", "sha256:bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb")];
const PORTS: [u16; 6] = [0, 1, 80, 81, 8080, 65535];
const PROTOS: [&str; 3] = ["tcp", "udp", "sctp"];
const CTR_NAMES: [&str; 5] = ["web", "web1", "pidsrc", "pids", "db.1"];

/// Every spelling of an image reference that resolves to the same image.
fn spellings(i: usize) -> Vec<String> {
    let (name, id) = IMAGES[i];
    let hex = &id[7..];
    vec![name.into(), format!("{}:latest", name), format!("docker.io/library/{}:latest", name), format!("docker.io/library/{}", name), id.into(), hex.into(), hex[..12].into()]
}

/// The stand-in for `image::resolve`: the spellings above, nothing else.
fn resolve_image(r: &str) -> Option<String> {
    (0..IMAGES.len()).find(|i| spellings(*i).iter().any(|s| s == r)).map(|i| IMAGES[i].1.to_string())
}

#[derive(Clone, Debug)]
struct Ctr {
    c: Container,
    /// Every (port, proto) the container exposes or publishes.
    exposed: Vec<(u16, String)>,
}

fn container() -> impl Strategy<Value = Ctr> {
    let ports = proptest::collection::vec((proptest::sample::select(&PORTS[..]), sel(&PROTOS)), 0..3);
    let exposed = proptest::collection::vec((proptest::sample::select(&PORTS[..]), sel(&PROTOS), any::<bool>()), 0..3);
    (
        (0usize..CTR_NAMES.len(), 0u8..16, sel(&STATUSES), proptest::sample::select(&EXIT_CODES[..]), sel(&["", "starting", "healthy", "unhealthy"])),
        (labels(), any::<bool>(), 0usize..2, 0usize..7),
        (ports, exposed),
    )
        .prop_map(|((n, id, status, exit, health), (mut labels, task, img, spelling), (ports, exposed))| {
            let mut c = Container { id: format!("{:x}{:063x}", id, n), name: CTR_NAMES[n].into(), created: 1000, ..Default::default() };
            c.state.status = status;
            c.state.exit_code = exit;
            c.state.health = health;
            if task {
                labels.insert("com.docker.swarm.task.id".into(), "t1".into());
            }
            c.spec.labels = labels;
            c.spec.image = spellings(img)[spelling].clone();
            c.spec.image_id = IMAGES[img].1.into();
            c.spec.ports = ports.iter().map(|(p, proto)| crate::container::PortBinding { host_ip: String::new(), host_port: 1, container_port: *p, proto: proto.clone(), ipv6: false }).collect();
            c.spec.exposed_ports = exposed.iter().map(|(p, proto, explicit)| if *explicit || proto != "tcp" { format!("{}/{}", p, proto) } else { p.to_string() }).collect();
            let mut all_exposed: Vec<(u16, String)> = exposed.iter().map(|(p, proto, _)| (*p, proto.clone())).collect();
            all_exposed.extend(ports.iter().map(|(p, proto)| (*p, proto.clone())));
            Ctr { c, exposed: all_exposed }
        })
}

/// Container semantics per key (moby `includeContainerInList`), on the data
/// the generator chose.
fn ctr_model(x: &Ctr, pairs: &[(String, String)]) -> bool {
    let c = &x.c;
    model::eval(pairs, &c.spec.labels, |k, v| match k {
        "status" => c.state.status == v,
        "name" => model::name(v, &c.name) || model::name(v, &format!("/{}", c.name)),
        "id" => c.id.starts_with(v),
        "exited" => c.state.status == "exited" && v.parse::<i32>().ok() == Some(c.state.exit_code),
        "health" => (if c.state.health.is_empty() { "none" } else { c.state.health.as_str() }) == v,
        "is-task" => (v == "true" || v == "1") == c.spec.labels.contains_key("com.docker.swarm.task.id"),
        "publish" => c.spec.ports.iter().any(|p| model::port(v, p.container_port, &p.proto)),
        "expose" => x.exposed.iter().any(|(p, proto)| model::port(v, *p, proto)),
        "ancestor" => resolve_image(v).as_deref() == Some(c.spec.image_id.as_str()),
        other => panic!("model has no key {}", other),
    })
}

fn port_filter() -> impl Strategy<Value = String> + Clone {
    (proptest::sample::select(&PORTS[..]), proptest::option::of(proptest::sample::select(&PORTS[..])), proptest::option::of(sel(&PROTOS))).prop_map(|(a, b, proto)| {
        let range = match b {
            Some(b) => format!("{}-{}", a.min(b), a.max(b)),
            None => a.to_string(),
        };
        match proto {
            Some(p) => format!("{}/{}", range, p),
            None => range,
        }
    })
}

fn pair(k: &'static str, v: impl Strategy<Value = String> + Clone) -> impl Strategy<Value = (String, String)> + Clone {
    v.prop_map(move |v| (k.to_string(), v))
}

fn ancestor_value() -> impl Strategy<Value = String> + Clone {
    prop_oneof![(0usize..2, 0usize..7).prop_map(|(i, s)| spellings(i)[s].clone()), sel(&["nosuch", "alpine:3", "docker.io/library/nosuch"]),]
}

/// Checks a container filter against the model through both front ends.
fn check_containers(cs: &[Ctr], pairs: &[(String, String)]) -> Result<(), TestCaseError> {
    for f in both_forms(pairs) {
        let cf = ContainerFilter::compile_with(f, |r| Err(anyhow!("No such container: {}", r)), resolve_image).unwrap();
        for x in cs {
            prop_assert_eq!(
                cf.matches(&x.c),
                ctr_model(x, pairs),
                "container {:?} status {} exit {} health {:?} labels {:?} image {} ports {:?} exposed {:?}; filters {:?}",
                x.c.name,
                x.c.state.status,
                x.c.state.exit_code,
                x.c.state.health,
                x.c.spec.labels,
                x.c.spec.image,
                x.c.spec.ports.iter().map(|p| (p.container_port, &p.proto)).collect::<Vec<_>>(),
                x.c.spec.exposed_ports,
                pairs
            );
        }
    }
    Ok(())
}

proptest! {
    #![proptest_config(cases(256))]

    /// D-01: several `label` filters must all hold (moby `MatchKVList`), for
    /// containers over both the CLI and the API form; adding a label filter
    /// never enlarges the selection.
    #[test]
    fn d01_prop_every_label_filter_must_match(
        cs in proptest::collection::vec(container(), 1..6),
        ls in proptest::collection::vec(label_filter(), 1..4),
        extra in label_filter(),
    ) {
        let pairs: Vec<(String, String)> = ls.iter().map(|l| ("label".to_string(), l.clone())).collect();
        check_containers(&cs, &pairs)?;
        let mut more = pairs.clone();
        more.push(("label".into(), extra));
        let narrow = ContainerFilter::compile_with(Filters::from_query(Some(&query_of(&more))).unwrap(), |_| Ok(0), |_| None).unwrap();
        let wide = ContainerFilter::compile_with(Filters::from_query(Some(&query_of(&pairs))).unwrap(), |_| Ok(0), |_| None).unwrap();
        for x in &cs {
            prop_assert!(!narrow.matches(&x.c) || wide.matches(&x.c), "adding {:?} selected {:?}", more.last(), x.c.spec.labels);
        }
    }

    /// D-02: values of one non-label key are alternatives (`--filter
    /// status=exited --filter status=running` lists both); keys are ANDed.
    /// The CLI form and the API form select the same containers.
    #[test]
    fn d02_prop_values_of_one_key_are_alternatives(
        cs in proptest::collection::vec(container(), 1..6),
        pairs in proptest::collection::vec(prop_oneof![
            pair("status", sel(&STATUSES)),
            pair("exited", proptest::sample::select(&EXIT_CODES[..4]).prop_map(|e| e.to_string())),
            pair("name", sel(&["web", "^/web$", "pids$", "db", "x"])),
            pair("id", sel(&["0", "1", "2", "f", "00", "1000"])),
            pair("health", sel(&["starting", "healthy", "unhealthy", "none"])),
            pair("label", label_filter()),
        ], 1..6),
    ) {
        check_containers(&cs, &pairs)?;
    }

    /// D-03: `exited=N` selects exited containers with exit code N only;
    /// created/running/... containers (exit code 0 by default) never match.
    #[test]
    fn d03_prop_exited_selects_only_exited_containers(
        cs in proptest::collection::vec(container(), 1..6),
        codes in proptest::collection::vec(proptest::sample::select(&EXIT_CODES[..]), 1..3),
    ) {
        let pairs: Vec<(String, String)> = codes.iter().map(|c| ("exited".to_string(), c.to_string())).collect();
        check_containers(&cs, &pairs)?;
        for x in &cs {
            let f = ContainerFilter::compile_with(Filters::from_query(Some(&query_of(&[("exited".into(), x.c.state.exit_code.to_string())]))).unwrap(), |_| Ok(0), |_| None).unwrap();
            prop_assert_eq!(f.matches(&x.c), x.c.state.status == "exited", "status {} exit {}", x.c.state.status, x.c.state.exit_code);
        }
    }

    /// D-04: `ancestor` accepts any reference to the image: spellings that
    /// resolve to the same image select the same containers.
    #[test]
    fn d04_prop_ancestor_matches_every_spelling_of_the_image(
        cs in proptest::collection::vec(container(), 1..6),
        refs in proptest::collection::vec(ancestor_value(), 1..3),
        a in 0usize..7,
        b in 0usize..7,
        img in 0usize..2,
    ) {
        let pairs: Vec<(String, String)> = refs.iter().map(|r| ("ancestor".to_string(), r.clone())).collect();
        check_containers(&cs, &pairs)?;
        let s = spellings(img);
        let f = |r: &str| ContainerFilter::compile_with(Filters::from_query(Some(&query_of(&[("ancestor".into(), r.into())]))).unwrap(), |_| Ok(0), resolve_image).unwrap();
        let (fa, fb) = (f(&s[a]), f(&s[b]));
        for x in &cs {
            prop_assert_eq!(fa.matches(&x.c), fb.matches(&x.c), "{} vs {} on a container created from {}", &s[a], &s[b], x.c.spec.image);
        }
    }

    /// D-05: `health`, `publish`, `expose` and `is-task` are applied, never
    /// ignored: the selection equals the per-key predicate.
    #[test]
    fn d05_prop_health_publish_expose_istask_are_applied(
        cs in proptest::collection::vec(container(), 1..6),
        pairs in proptest::collection::vec(prop_oneof![
            pair("health", sel(&["starting", "healthy", "unhealthy", "none"])),
            pair("publish", port_filter()),
            pair("expose", port_filter()),
            pair("is-task", sel(&["true", "false", "1", "0"])),
        ], 1..4),
    ) {
        // is-task takes a single value.
        let mut pairs = pairs;
        if let Some(last) = pairs.iter().rposition(|(k, _)| k == "is-task") {
            let keep = pairs[last].clone();
            pairs.retain(|(k, _)| k != "is-task");
            pairs.push(keep);
        }
        check_containers(&cs, &pairs)?;
    }

    /// A-07: `name` is a regular expression (moby `Args.Match`), tried against
    /// the container name with and without its leading `/`; for networks and
    /// volumes against the name. An invalid pattern only matches itself.
    #[test]
    fn a07_prop_name_filter_is_regex(
        cs in proptest::collection::vec(container(), 1..6),
        pats in proptest::collection::vec(sel(&["^/web$", "web$", "^/pids$", "pids", "pid.", "db.1", "db\\.1", "^/db", "(", "web|db", ".", "^$"]), 1..3),
        vnames in proptest::collection::vec(sel(&["pids", "pidsrc", "web", "db.1", "dbx1"]), 1..5),
        vpat in sel(&["^pids$", "pids", "^web", "db.1", "db\\.1", "(", "s$", "^$"]),
    ) {
        let pairs: Vec<(String, String)> = pats.iter().map(|p| ("name".to_string(), p.clone())).collect();
        check_containers(&cs, &pairs)?;
        let vf = VolumeFilter::compile(Filters::from_cli(&[format!("name={}", vpat)]).unwrap()).unwrap();
        let nf = NetworkFilter::compile(Filters::from_cli(&[format!("name={}", vpat)]).unwrap()).unwrap();
        for n in &vnames {
            let v = VolumeMeta { name: n.clone(), driver: "local".into(), ..Default::default() };
            prop_assert_eq!(vf.matches(&v, |_| false), model::name(&vpat, n), "volume {} name={}", n, vpat);
            let net = Network { name: n.clone(), id: "0".repeat(64), driver: "bridge".into(), ..Default::default() };
            prop_assert_eq!(nf.matches(&net, &HashSet::new()), model::name(&vpat, n), "network {} name={}", n, vpat);
        }
    }

    /// B-18: one `before=r` / `since=r` reference selects exactly the
    /// containers created strictly before / after r; with the containers
    /// created at r's time they partition the set.
    #[test]
    fn b18_prop_before_since_partition_containers(
        created in proptest::collection::vec(time(), 1..8),
        r in time(),
    ) {
        let cs: Vec<Container> = created.iter().enumerate().map(|(i, t)| ctr_at(i, *t)).collect();
        let pick = |key: &str| -> Vec<usize> {
            let cf = ContainerFilter::compile_with(Filters::from_cli(&[format!("{}=ref", key)]).unwrap(), |n| if n == "ref" { Ok(r) } else { Err(anyhow!("No such container: {}", n)) }, |_| None).unwrap();
            (0..cs.len()).filter(|i| cf.matches(&cs[*i])).collect()
        };
        let (before, since) = (pick("before"), pick("since"));
        prop_assert_eq!(&before, &(0..cs.len()).filter(|i| created[*i] < r).collect::<Vec<_>>());
        prop_assert_eq!(&since, &(0..cs.len()).filter(|i| created[*i] > r).collect::<Vec<_>>());
        let same = (0..cs.len()).filter(|i| created[*i] == r).count();
        prop_assert_eq!(before.len() + since.len() + same, cs.len());
    }
}
// ---------------------------------------------------------------- keys and values

/// The keys Docker documents per resource (CLI reference / Engine API).
const DOC_CONTAINER_KEYS: &[&str] = &["ancestor", "before", "expose", "exited", "health", "id", "isolation", "is-task", "label", "name", "network", "publish", "since", "status", "volume"];
const DOC_IMAGE_KEYS: &[&str] = &["before", "dangling", "label", "reference", "since", "until"];
const DOC_NETWORK_KEYS: &[&str] = &["dangling", "driver", "id", "label", "name", "scope", "type"];
const DOC_VOLUME_KEYS: &[&str] = &["dangling", "driver", "label", "name"];
const DOC_EVENT_KEYS: &[&str] = &["config", "container", "daemon", "event", "image", "label", "network", "node", "plugin", "scope", "secret", "service", "type", "volume"];

/// (resource, accepted keys, compile).
type Compile = fn(Filters) -> anyhow::Result<()>;
fn resources() -> Vec<(&'static str, Vec<&'static str>, Compile)> {
    vec![
        ("containers", DOC_CONTAINER_KEYS.to_vec(), |f| ContainerFilter::compile_with(f, |_| Ok(0), |_| None).map(drop)),
        ("images", DOC_IMAGE_KEYS.to_vec(), |f| ImageFilter::compile_with(f, |_| Ok(0)).map(drop)),
        ("networks", DOC_NETWORK_KEYS.to_vec(), |f| NetworkFilter::compile(f).map(drop)),
        ("volumes", DOC_VOLUME_KEYS.to_vec(), |f| VolumeFilter::compile(f).map(drop)),
        ("events", DOC_EVENT_KEYS.to_vec(), |f| crate::events::Filter::new(f).map(drop)),
        ("prune", vec!["label", "label!", "until"], |f| PruneFilter::compile(f, &[]).map(drop)),
        ("image prune", vec!["label", "label!", "until", "dangling"], |f| PruneFilter::compile(f, &["dangling"]).map(drop)),
        // moby's volume prune accepts label, label! and all; no until.
        ("volume prune", vec!["label", "label!", "all"], |f| PruneFilter::compile(f, &["all"]).map(drop)),
    ]
}

/// A value every resource accepts for `key` (so only the key can fail).
fn valid_value(key: &str) -> &'static str {
    match key {
        "status" => "running",
        "exited" => "0",
        "health" => "healthy",
        "is-task" | "dangling" | "all" => "true",
        "type" => "custom",
        "until" => "1h",
        _ => "x",
    }
}

fn filter_key() -> impl Strategy<Value = String> {
    prop_oneof![
        "[a-z!-]{0,7}",
        sel(&["Label", "labels", "label!", "", "lable", "stauts", "status ", "driver", "reference", "until", "all", "type", "scope", "event", "dangling", "ancestor", "image", "container"]),
        sel(DOC_CONTAINER_KEYS),
        sel(DOC_EVENT_KEYS),
    ]
}

fn is_invalid_parameter(e: &anyhow::Error) -> bool {
    e.downcast_ref::<crate::errdefs::InvalidParameter>().is_some()
}

fn check_keys(res: std::ops::Range<usize>, keys: &[String]) -> Result<(), TestCaseError> {
    for (name, accepted, compile) in &resources()[res] {
        let mut f = Filters::default();
        keys.iter().for_each(|k| f.add(k, valid_value(k)));
        let unknown: Vec<&String> = keys.iter().filter(|k| !accepted.contains(&k.as_str())).collect();
        match compile(f) {
            Ok(()) => prop_assert!(unknown.is_empty(), "{} accepted unknown keys {:?}", name, unknown),
            Err(e) => {
                prop_assert!(unknown.iter().any(|k| e.to_string() == format!("invalid filter '{}'", k)), "{} keys {:?}: {}", name, keys, e);
                prop_assert!(is_invalid_parameter(&e), "{}: not InvalidParameter: {}", name, e);
            }
        }
    }
    Ok(())
}

/// Absolute `until` spellings with the time they denote (Unix seconds).
const UNTIL_ABS: [(&str, i128); 6] = [
    ("1970-01-01T00:00:10Z", 10),
    ("2001-09-09T01:46:40Z", 1_000_000_000),
    ("2001-09-09T02:46:40+01:00", 1_000_000_000),
    ("2024-02-29T00:00:00Z", 1_709_164_800),
    ("1000000000", 1_000_000_000),
    ("1709164800.5", 1_709_164_800),
];
const UNTIL_BAD: [&str; 9] = ["", "yesterday", "10x", "abc", "1.2.3", "h", "--1", "1y", "1h30"];
const SEC: i128 = 1_000_000_000;
/// About the year 9900: far beyond any `until` the generators produce.
const FAR: i128 = 250_000_000_000 * SEC;

#[derive(Clone, Debug)]
enum Until {
    Abs(String, i128),
    Ago(String, i128),
    Bad(String),
}

fn until_value() -> impl Strategy<Value = Until> {
    prop_oneof![
        proptest::sample::select(&UNTIL_ABS[..]).prop_map(|(s, t)| Until::Abs(s.into(), t * SEC)),
        (0i128..4_000_000_000).prop_map(|n| Until::Abs(n.to_string(), n * SEC)),
        (0i128..1000, proptest::sample::select(&[("s", 1i128), ("m", 60), ("h", 3600), ("d", 86400)][..])).prop_map(|(n, (u, m))| Until::Ago(format!("{}{}", n, u), n * m * SEC)),
        sel(&UNTIL_BAD).prop_map(Until::Bad),
    ]
}

/// Checks `until` through a matcher `m(created)` built from `compile`.
type Matcher = Box<dyn Fn(i128) -> bool>;

fn check_until(u: &Until, compile: impl Fn(&str) -> anyhow::Result<Matcher>) -> Result<(), TestCaseError> {
    let s = match u {
        Until::Abs(s, _) | Until::Ago(s, _) | Until::Bad(s) => s.clone(),
    };
    let t0 = crate::util::now_nanos();
    let r = compile(&s);
    let t1 = crate::util::now_nanos();
    match (u, r) {
        (Until::Bad(_), Ok(_)) => prop_assert!(false, "until={:?} was accepted", s),
        (Until::Bad(_), Err(e)) => prop_assert_eq!(e.to_string(), format!("invalid filter 'until={}'", s)),
        (_, Err(e)) => prop_assert!(false, "until={:?} rejected: {}", s, e),
        (Until::Abs(_, t), Ok(m)) => {
            // Float spellings may round by a few ns; whole seconds around t are exact.
            prop_assert!(m(t - SEC) && !m(t + SEC) && !m(FAR), "until={} at {}", s, t);
        }
        (Until::Ago(_, d), Ok(m)) => {
            prop_assert!(m(t0 - d - SEC) && !m(t1 - d + SEC) && !m(FAR), "until={}", s);
        }
    }
    Ok(())
}

/// (key, domain, near misses) of the enumerated and boolean filter values.
const ENUMS: [(&str, &str, &[&str]); 8] = [
    ("containers", "status", &["created", "restarting", "running", "removing", "paused", "exited", "dead"]),
    ("containers", "health", &["starting", "healthy", "unhealthy", "none"]),
    ("containers", "exited", &["0", "1", "-1", "137", "+1", "-0", "255"]),
    ("containers", "is-task", &["true", "false", "1", "0"]),
    ("images", "dangling", &["true", "false", "1", "0"]),
    ("networks", "dangling", &["true", "false", "1", "0"]),
    ("volumes", "dangling", &["true", "false", "1", "0"]),
    ("networks", "type", &["custom", "builtin"]),
];
const NEAR_MISSES: [&str; 17] = ["", "True", "TRUE", "RUNNING", " running", "running ", "bogus", "maybe", "yes", "2", "1.0", "0x1", "x", "Healthy", "Custom", "foo", "t"];

proptest! {
    #![proptest_config(cases(256))]

    /// D-06: a key a resource does not support is rejected with
    /// `invalid filter '<key>'` (InvalidParameter, HTTP 400) on every list
    /// command/endpoint and on events; supported keys are accepted.
    #[test]
    fn d06_prop_unknown_keys_are_rejected_by_every_resource(keys in proptest::collection::vec(filter_key(), 1..4)) {
        check_keys(0..5, &keys)?;
    }

    /// D-07: container/network and image prune filters accept `label`,
    /// `label!`, `until` (plus `dangling` for images) and reject every other
    /// key before anything is selected.
    #[test]
    fn d07_prop_prune_rejects_unknown_keys(keys in proptest::collection::vec(filter_key(), 1..4)) {
        check_keys(5..7, &keys)?;
    }

    /// D-08: an `until` value is either parsed to the time it denotes or
    /// rejected with `invalid filter 'until=…'`; never silently dropped (for
    /// prune and image list filters).
    #[test]
    fn d08_prop_until_is_parsed_or_rejected(u in until_value(), extra in prop_oneof![Just(&[][..]), Just(&["dangling"][..]), Just(&["all"][..])]) {
        check_until(&u, |s| {
            let pf = PruneFilter::compile(Filters::from_query(Some(&query_of(&[("until".into(), s.into())]))).unwrap(), extra)?;
            Ok(Box::new(move |created| pf.matches(&BTreeMap::new(), created)))
        })?;
        check_until(&u, |s| {
            let f = ImageFilter::compile_with(Filters::from_query(Some(&query_of(&[("until".into(), s.into())]))).unwrap(), |_| Ok(0))?;
            Ok(Box::new(move |created| f.matches(&image_at(created, &[], BTreeMap::new()))))
        })?;
    }

    /// D-09: values of enumerated and boolean keys are validated: compile
    /// succeeds exactly for members of the key's domain.
    #[test]
    fn d09_prop_enumerated_values_are_validated(
        (res, key, domain) in proptest::sample::select(&ENUMS[..]),
        v in prop_oneof![sel(&["created", "running", "exited", "dead", "healthy", "none", "true", "false", "1", "0", "-1", "+1", "custom", "builtin"]), sel(&NEAR_MISSES)],
    ) {
        let f = Filters::from_query(Some(&query_of(&[(key.to_string(), v.clone())]))).unwrap();
        let r = resources().into_iter().find(|(n, _, _)| *n == res).unwrap().2(f);
        // `exited` takes any integer (Go `strconv.Atoi`: optional sign, digits).
        let atoi = |v: &str| { let d = v.strip_prefix(['+', '-']).unwrap_or(v); !d.is_empty() && d.bytes().all(|b| b.is_ascii_digit()) };
        let want = if key == "exited" { atoi(&v) } else { domain.contains(&v.as_str()) };
        prop_assert_eq!(r.is_ok(), want, "{} {}={:?}: {:?}", res, key, v, r.as_ref().err().map(|e| e.to_string()));
        if let Err(e) = r {
            prop_assert!(is_invalid_parameter(&e), "{}", e);
        }
    }
}

/// D-07 (fails at HEAD): volume prune accepts `until`, which moby's volume
/// prune rejects (`acceptedPruneFilters` = label, label!, all), and then
/// ignores it: `ops::prune_volumes` only checks labels, so
/// `POST /volumes/prune?filters={"until":["24h"]}` removes unused volumes of
/// any age instead of failing. Counterexample: keys = ["until"].
#[test]
#[ignore = "fails at HEAD: volume prune accepts and ignores until"]
fn d07_prop_volume_prune_rejects_until() {
    let mut runner = proptest::test_runner::TestRunner::new(cases(64));
    runner.run(&proptest::collection::vec(prop_oneof![filter_key(), Just("until".to_string())], 1..4), |keys| check_keys(7..8, &keys)).unwrap();
}

/// D-08 (fails at HEAD): `until` spellings that are only floats in Rust's
/// grammar are accepted. Docker's `GetTimestamp` parses a duration, an RFC3339
/// time or `<int>[.<frac>]` seconds and rejects anything else, so
/// `until=inf` is a client error there; fast-docker reads it as the end of time and
/// a prune with it removes every candidate whatever its age.
/// Counterexample: `PruneFilter::compile({"until":["inf"]})` is Ok and
/// matches an object created at i128::MAX - 1.
#[test]
#[ignore = "fails at HEAD: until=inf/NaN/1e3 accepted (parse_time uses f64 parsing)"]
fn d08_prop_until_rejects_float_only_spellings() {
    let mut runner = proptest::test_runner::TestRunner::new(cases(64));
    runner
        .run(&sel(&["inf", "-inf", "infinity", "NaN", "nan", "1e3", "1E9", "1e-3", ".5e1"]), |s| {
            check_until(&Until::Bad(s), |s| {
                let pf = PruneFilter::compile(Filters::from_query(Some(&query_of(&[("until".into(), s.into())]))).unwrap(), &[])?;
                Ok(Box::new(move |created| pf.matches(&BTreeMap::new(), created)))
            })
        })
        .unwrap();
}

fn image_at(created: i128, tags: &[String], labels: BTreeMap<String, String>) -> Image {
    let mut config = crate::image::ImageConfig { created: Some(crate::util::rfc3339(created)), ..Default::default() };
    config.config.labels = Some(labels);
    Image { id: "sha256:x".into(), config, meta: Default::default(), tags: tags.to_vec(), variant_of: vec![], index_id: None, ref_key: None }
}

/// D-06: the reproduction from the commit message.
#[test]
fn d06_example_misspelled_key_is_rejected() {
    let e = ContainerFilter::compile_with(Filters::from_cli(&["lable=x".into()]).unwrap(), |_| Ok(0), |_| None).unwrap_err();
    assert_eq!(e.to_string(), "invalid filter 'lable'");
    let e = VolumeFilter::compile(Filters::from_query(Some(r#"{"stauts":["running"]}"#)).unwrap()).unwrap_err();
    assert_eq!(e.to_string(), "invalid filter 'stauts'");
}

/// D-07: `POST /containers/prune?filters={"lable":["keep"]}` fails instead of pruning everything.
#[test]
fn d07_example_prune_typo_is_rejected() {
    let e = PruneFilter::compile(Filters::from_query(Some(r#"{"lable":["keep"]}"#)).unwrap(), &[]).unwrap_err();
    assert_eq!(e.to_string(), "invalid filter 'lable'");
}

/// D-08: `container prune --filter until=10x` is rejected.
#[test]
fn d08_example_unparsable_until_is_rejected() {
    for u in ["yesterday", "10x"] {
        let e = PruneFilter::compile(Filters::from_cli(&[format!("until={}", u)]).unwrap(), &[]).unwrap_err();
        assert_eq!(e.to_string(), format!("invalid filter 'until={}'", u));
    }
}

/// D-09: the four reproductions from the inventory.
#[test]
fn d09_example_invalid_values() {
    let c = |a: &str| ContainerFilter::compile_with(Filters::from_cli(&[a.into()]).unwrap(), |_| Ok(0), |_| None).map(drop);
    assert_eq!(c("status=bogus").unwrap_err().to_string(), "invalid filter 'status=bogus'");
    assert_eq!(c("exited=x").unwrap_err().to_string(), "strconv.Atoi: parsing \"x\": invalid syntax");
    assert_eq!(VolumeFilter::compile(Filters::from_cli(&["dangling=maybe".into()]).unwrap()).unwrap_err().to_string(), "invalid filter 'dangling=maybe'");
    assert_eq!(NetworkFilter::compile(Filters::from_cli(&["type=foo".into()]).unwrap()).unwrap_err().to_string(), "invalid filter: 'type'='foo'");
}

// ---------------------------------------------------------------- parsing

#[derive(Clone, Debug)]
enum Json {
    Strings(Vec<String>),
    Bools(BTreeMap<String, bool>),
    Leaf(serde_json::Value),
}

fn json_filter_value() -> impl Strategy<Value = Json> {
    let s = || sel(&["", "x", "running", "a=b", "k="]);
    prop_oneof![
        proptest::collection::vec(s(), 0..3).prop_map(Json::Strings),
        proptest::collection::btree_map(s(), any::<bool>(), 0..3).prop_map(Json::Bools),
        prop_oneof![any::<bool>().prop_map(serde_json::Value::Bool), (-3i64..3).prop_map(|n| serde_json::json!(n)), s().prop_map(serde_json::Value::String), Just(serde_json::json!(1.5))].prop_map(Json::Leaf),
    ]
}

#[derive(Clone, Debug)]
enum Raw {
    Object(BTreeMap<String, Json>),
    NotObject(String),
    Garbage(String),
}

fn raw_filters() -> impl Strategy<Value = Raw> {
    prop_oneof![
        3 => proptest::collection::btree_map(sel(&["status", "label", "name", "", "a b"]), json_filter_value(), 0..4).prop_map(Raw::Object),
        1 => sel(&["[]", "[\"status\"]", "1", "\"status=running\"", "true", "[{\"status\":[\"x\"]}]"]).prop_map(Raw::NotObject),
        1 => sel(&["{bad", "{\"status\":", "{\"status\":[\"x\"]", "[", "nul", "{'status':['x']}", "status=running", "{\"a\":[\"x\"],}"]).prop_map(Raw::Garbage),
    ]
}

/// `opts.ParseFlag`: split at the first `=`, lowercase and trim the name, trim the value.
fn parse_flag_model(a: &str) -> Option<(String, String)> {
    let i = a.find('=')?;
    Some((a[..i].trim().to_lowercase(), a[i + 1..].trim().to_string()))
}

fn cli_arg() -> impl Strategy<Value = String> {
    prop_oneof![
        "[a-zA-Z =\t!]{0,10}",
        (sel(&["status", "Status", " status ", "LABEL", "\tlabel", "Name", "nokey", "", "ÉTAT", "İd"]), proptest::option::of(sel(&["running", " running ", "a=b", "=", "", "x\t"])), any::<bool>())
            .prop_map(|(k, v, eq)| match v {
                Some(v) => format!("{}={}", k, v),
                None if eq => format!("{}=", k),
                None => k,
            }),
    ]
}

proptest! {
    #![proptest_config(cases(256))]

    /// D-10: the `filters` query parameter parses exactly when it is a JSON
    /// object whose values are lists of strings (or the legacy `{"v":true}`
    /// form); invalid JSON, non-objects and non-list values are rejected with
    /// InvalidParameter instead of being read as "no filters".
    #[test]
    fn d10_prop_filters_query_parses_or_fails(raw in raw_filters()) {
        let text = match &raw {
            Raw::Object(m) => serde_json::to_string(&m.iter().map(|(k, v)| (k.clone(), match v {
                Json::Strings(s) => serde_json::json!(s),
                Json::Bools(b) => serde_json::json!(b),
                Json::Leaf(l) => l.clone(),
            })).collect::<serde_json::Map<String, serde_json::Value>>()).unwrap(),
            Raw::NotObject(s) | Raw::Garbage(s) => s.clone(),
        };
        let got = Filters::from_query(Some(&text));
        match &raw {
            Raw::Object(m) if !m.values().any(|v| matches!(v, Json::Leaf(_))) => {
                let want = Filters { map: m.iter().map(|(k, v)| (k.clone(), match v {
                    Json::Strings(s) => s.clone(),
                    Json::Bools(b) => b.iter().filter(|(_, t)| **t).map(|(x, _)| x.clone()).collect(),
                    Json::Leaf(_) => unreachable!(),
                })).collect() };
                prop_assert_eq!(got.unwrap(), want, "{}", text);
            }
            _ => {
                let e = got.expect_err(&text);
                prop_assert!(is_invalid_parameter(&e), "{}: {}", text, e);
                prop_assert!(e.to_string().starts_with("invalid filter"), "{}: {}", text, e);
            }
        }
    }

    /// D-10 (round trip): the API form of any CLI filter set parses to the
    /// same Filters as the CLI form, so both front ends select alike.
    #[test]
    fn d10_prop_cli_and_api_forms_parse_to_equal_filters(pairs in proptest::collection::vec((filter_key(), sel(&["", "x", "a=b", "running", "k="])), 0..5)) {
        let pairs: Vec<(String, String)> = pairs.into_iter().filter(|(k, _)| !k.contains('=') && k.trim() == k && k.to_lowercase() == *k).collect();
        let [cli, api] = both_forms(&pairs);
        prop_assert_eq!(cli, api);
    }

    /// D-11: a `--filter` flag without `=` is a client error; with `=` it parses.
    #[test]
    fn d11_prop_cli_filter_needs_equals(args in proptest::collection::vec(cli_arg(), 0..4)) {
        let r = Filters::from_cli(&args);
        match args.iter().find(|a| !a.contains('=')) {
            Some(bad) => {
                let e = r.expect_err(bad);
                prop_assert_eq!(e.to_string(), "bad format of filter (expected name=value)");
                prop_assert!(e.downcast_ref::<crate::cli::ClientError>().is_some());
            }
            None => prop_assert!(r.is_ok()),
        }
    }

    /// D-12: CLI keys are trimmed and lowercased and values trimmed
    /// (`opts.ParseFlag`), so `--filter " Status = running"` means `status=running`.
    #[test]
    fn d12_prop_cli_keys_and_values_are_normalized(args in proptest::collection::vec(cli_arg().prop_filter("needs =", |a| a.contains('=')), 0..4)) {
        let got = Filters::from_cli(&args).unwrap();
        let mut want = Filters::default();
        args.iter().map(|a| parse_flag_model(a).unwrap()).for_each(|(k, v)| want.map.entry(k).or_default().push(v));
        prop_assert_eq!(got, want, "{:?}", args);
    }
}

/// D-10: the inventory's reproductions.
#[test]
fn d10_example_malformed_filters_param() {
    assert!(Filters::from_query(Some("{bad")).is_err());
    assert_eq!(Filters::from_query(Some(r#"{"status":"running"}"#)).unwrap_err().to_string(), "invalid filter: values of 'status' must be a list");
}

/// D-11: `fast-docker ps -a --filter nokey` is a client error.
#[test]
fn d11_example_flag_without_equals() {
    assert_eq!(Filters::from_cli(&["nokey".into()]).unwrap_err().to_string(), "bad format of filter (expected name=value)");
}

/// D-12: `--filter Status=running` and `--filter " status = running"`.
#[test]
fn d12_example_normalized_flags() {
    let want = Filters::from_cli(&["status=running".into()]).unwrap();
    assert_eq!(Filters::from_cli(&["Status=running".into()]).unwrap(), want);
    assert_eq!(Filters::from_cli(&[" status = running".into()]).unwrap(), want);
}

// ---------------------------------------------------------------- before/since refs

/// [`time`] as a filter value (whole seconds since the epoch).
fn time_str() -> impl Strategy<Value = String> + Clone {
    (0i128..6).prop_map(|t| (1000 + t).to_string())
}

/// Reference objects for `before`/`since`, with their creation times.
const REFS: [(&str, i128); 3] = [("r1", 1001), ("r2", 1003), ("r3", 1005)];

fn ref_lookup(kind: &'static str) -> impl Fn(&str) -> anyhow::Result<i128> {
    move |r| REFS.iter().find(|(n, _)| *n == r).map(|(_, t)| *t).ok_or_else(|| anyhow!("No such {}: {}", kind, r))
}

/// `before` holds when created precedes every reference, `since` when it
/// follows every reference.
fn time_model(created: i128, pairs: &[(String, String)]) -> bool {
    let at = |r: &str| REFS.iter().find(|(n, _)| *n == r).unwrap().1;
    pairs.iter().all(|(k, v)| match k.as_str() {
        "before" => created < at(v),
        "since" => created > at(v),
        _ => true,
    })
}

// ---------------------------------------------------------------- images

const TAGS: [&str; 6] = ["alpine:latest", "alpine:3.20", "myalpine:x", "reg.io/alpine:3.1", "busybox:1", "busybox:latest"];

#[derive(Clone, Debug)]
struct Img {
    created: i128,
    tags: Vec<String>,
    labels: BTreeMap<String, String>,
}

fn image() -> impl Strategy<Value = Img> {
    (time(), proptest::sample::subsequence(&TAGS[..], 0..3), labels()).prop_map(|(t, tags, labels)| Img { created: t, tags: tags.into_iter().map(String::from).collect(), labels })
}

impl Img {
    /// Times in the image tests are whole seconds, so `until` spellings are exact.
    fn image(&self) -> Image {
        image_at(self.created * SEC, &self.tags, self.labels.clone())
    }
}

fn img_model(i: &Img, pairs: &[(String, String)]) -> bool {
    time_model(i.created, &pairs.iter().filter(|(k, _)| k == "before" || k == "since").cloned().collect::<Vec<_>>())
        && model::eval(pairs, &i.labels, |k, v| match k {
            "before" | "since" => true,
            "until" => i.created < v.parse::<i128>().unwrap(),
            "dangling" => i.tags.is_empty(),
            "reference" => i.tags.iter().any(|t| model::reference(v, t)),
            other => panic!("model has no key {}", other),
        })
}

fn image_pair() -> impl Strategy<Value = (String, String)> {
    prop_oneof![
        pair("label", label_filter()),
        pair("before", sel(&["r1", "r2", "r3"])),
        pair("since", sel(&["r1", "r2", "r3"])),
        pair("until", time_str()),
        pair("reference", sel(&["alpine", "alpine:3*", "*alpine", "alp*", "busybox:latest", "reg.io/*", "*", "nosuch"])),
        pair("dangling", Just("true".to_string())),
    ]
}

fn check_images(imgs: &[Img], pairs: &[(String, String)]) -> Result<(), TestCaseError> {
    // until takes one value (the last); keep generated sets to one.
    let mut pairs = pairs.to_vec();
    if let Some(last) = pairs.iter().rposition(|(k, _)| k == "until") {
        let keep = pairs[last].clone();
        pairs.retain(|(k, _)| k != "until");
        pairs.push(keep);
    }
    for f in both_forms(&pairs) {
        let imf = ImageFilter::compile_with(f, |r| ref_lookup("image")(r).map(|t| t * SEC)).unwrap();
        for i in imgs {
            prop_assert_eq!(imf.matches(&i.image()), img_model(i, &pairs), "image created {} tags {:?} labels {:?}; filters {:?}", i.created, i.tags, i.labels, pairs);
        }
    }
    Ok(())
}

// ---------------------------------------------------------------- networks and volumes

#[derive(Clone, Debug)]
struct Net {
    n: Network,
    used: bool,
}

const NET_NAMES: [&str; 6] = ["bridge", "host", "none", "n1", "n2", "front.1"];

fn network() -> impl Strategy<Value = Net> {
    (0usize..NET_NAMES.len(), 0u8..16, sel(&["bridge", "overlay", "macvlan", "host", "null"]), labels(), any::<bool>()).prop_map(|(i, id, driver, labels, used)| Net {
        n: Network { name: NET_NAMES[i].into(), id: format!("{:x}{:063x}", id, i), driver, labels, ..Default::default() },
        used,
    })
}

fn bool_model(v: &str) -> bool {
    v == "true" || v == "1"
}

fn net_model(x: &Net, pairs: &[(String, String)]) -> bool {
    let n = &x.n;
    let custom = !["bridge", "host", "none"].contains(&n.name.as_str());
    model::eval(pairs, &n.labels, |k, v| match k {
        "driver" => n.driver == v,
        "id" => n.id.starts_with(v),
        "name" => model::name(v, &n.name),
        "scope" => (if n.driver == "overlay" { "swarm" } else { "local" }) == v,
        "type" => (v == "custom") == custom,
        "dangling" => bool_model(v) == (custom && !x.used),
        other => panic!("model has no key {}", other),
    })
}

fn net_pair() -> impl Strategy<Value = (String, String)> {
    prop_oneof![
        pair("driver", sel(&["bridge", "overlay", "macvlan"])),
        pair("id", sel(&["0", "1", "f", "00"])),
        pair("label", label_filter()),
        pair("name", sel(&["n1", "^n", "front", "bridge", "^none$", "x"])),
        pair("scope", sel(&["local", "swarm"])),
        pair("type", sel(&["custom", "builtin"])),
        pair("dangling", sel(&["true", "false", "1", "0"])),
    ]
}

/// Keys that take one value keep only their last one.
fn single(pairs: Vec<(String, String)>, keys: &[&str]) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = pairs.iter().filter(|(k, _)| !keys.contains(&k.as_str())).cloned().collect();
    for k in keys {
        if let Some(p) = pairs.iter().rev().find(|(x, _)| x == k) {
            out.push(p.clone());
        }
    }
    out
}

#[derive(Clone, Debug)]
struct Vol {
    name: String,
    driver: String,
    labels: BTreeMap<String, String>,
    in_use: bool,
}

impl Vol {
    fn meta(&self) -> VolumeMeta {
        VolumeMeta { name: self.name.clone(), driver: self.driver.clone(), labels: self.labels.clone(), ..Default::default() }
    }
}

const VOL_NAMES: [&str; 5] = ["data", "data2", "cache", "a.b", "web_1"];

fn volume() -> impl Strategy<Value = Vol> {
    (0usize..VOL_NAMES.len(), sel(&["local", "nfs"]), labels(), any::<bool>()).prop_map(|(i, driver, labels, in_use)| Vol { name: VOL_NAMES[i].into(), driver, labels, in_use })
}

/// `in_use` is looked up by name; same-named generated volumes share it.
fn in_use(vs: &[Vol], n: &str) -> bool {
    vs.iter().any(|o| o.name == n && o.in_use)
}

fn effective(vs: &[Vol], x: &Vol) -> Vol {
    Vol { in_use: in_use(vs, &x.name), ..x.clone() }
}

fn vol_model(x: &Vol, pairs: &[(String, String)]) -> bool {
    model::eval(pairs, &x.labels, |k, v| match k {
        "name" => model::name(v, &x.name),
        "driver" => x.driver == v,
        "dangling" => bool_model(v) == !x.in_use,
        other => panic!("model has no key {}", other),
    })
}

fn vol_pair() -> impl Strategy<Value = (String, String)> {
    prop_oneof![
        pair("name", sel(&["data", "^data$", "a.b", "^c", "x"])),
        pair("driver", sel(&["local", "nfs", "other"])),
        pair("label", label_filter()),
        pair("dangling", sel(&["true", "false", "1", "0"])),
    ]
}

fn check_volumes(vs: &[Vol], pairs: &[(String, String)], forms: &[Filters]) -> Result<(), TestCaseError> {
    for f in forms {
        let vf = VolumeFilter::compile(f.clone()).unwrap();
        for x in vs {
            prop_assert_eq!(vf.matches(&x.meta(), |n| in_use(vs, n)), vol_model(&effective(vs, x), pairs), "volume {:?} driver {} labels {:?} in use {}; filters {:?}", x.name, x.driver, x.labels, in_use(vs, &x.name), f);
        }
    }
    Ok(())
}

// ---------------------------------------------------------------- events

fn event() -> impl Strategy<Value = serde_json::Value> {
    (sel(&["container", "image", "network", "volume"]), sel(&["start", "die", "create"]), labels(), proptest::option::of(sel(&["web", "a"])))
        .prop_map(|(ty, action, attrs, name)| {
            let mut attrs: serde_json::Map<String, serde_json::Value> = attrs.into_iter().map(|(k, v)| (k, serde_json::Value::String(v))).collect();
            if let Some(n) = name {
                attrs.insert("name".into(), n.into());
            }
            serde_json::json!({"Type": ty, "Action": action, "Actor": {"ID": "abc", "Attributes": attrs}})
        })
}

fn event_labels(ev: &serde_json::Value) -> BTreeMap<String, String> {
    ev["Actor"]["Attributes"].as_object().unwrap().iter().map(|(k, v)| (k.clone(), v.as_str().unwrap().to_string())).collect()
}

proptest! {
    #![proptest_config(cases(256))]

    /// D-13: a `before`/`since` reference that does not resolve fails the
    /// request (containers and images); when all resolve, every one applies.
    #[test]
    fn d13_prop_unresolvable_time_reference_fails(
        refs in proptest::collection::vec((sel(&["before", "since"]), sel(&["r1", "r2", "r3", "missing", "gone"])), 1..4),
        created in proptest::collection::vec(time(), 1..5),
    ) {
        let missing: Vec<&String> = refs.iter().map(|(_, r)| r).filter(|r| !REFS.iter().any(|(n, _)| n == r)).collect();
        for f in both_forms(&refs) {
            let c = ContainerFilter::compile_with(f.clone(), ref_lookup("container"), |_| None);
            let i = ImageFilter::compile_with(f, ref_lookup("image"));
            if missing.is_empty() {
                let (c, i) = (c.unwrap(), i.unwrap());
                for (n, t) in created.iter().enumerate() {
                    prop_assert_eq!(c.matches(&ctr_at(n, *t)), time_model(*t, &refs));
                    prop_assert_eq!(i.matches(&image_at(*t, &["x:1".into()], BTreeMap::new())), time_model(*t, &refs));
                }
            } else {
                let (ce, ie) = (c.err().map(|e| e.to_string()), i.err().map(|e| e.to_string()));
                prop_assert!(missing.iter().any(|m| ce.as_deref() == Some(&format!("No such container: {}", m))), "{:?}: {:?}", refs, ce);
                prop_assert!(missing.iter().any(|m| ie.as_deref() == Some(&format!("No such image: {}", m))), "{:?}: {:?}", refs, ie);
            }
        }
    }

    /// B-19: `label`, `before` and `since` on image lists select exactly the
    /// images the model selects (label: every value; before/since: strictly).
    #[test]
    fn b19_prop_image_label_before_since_follow_model(
        imgs in proptest::collection::vec(image(), 1..6),
        pairs in proptest::collection::vec(prop_oneof![pair("label", label_filter()), pair("before", sel(&["r1", "r2", "r3"])), pair("since", sel(&["r1", "r2", "r3"]))], 1..4),
    ) {
        check_images(&imgs, &pairs)?;
    }

    /// D-15: `until` on image lists selects the images created strictly
    /// before it, alone and combined with the other image keys.
    #[test]
    fn d15_prop_image_until_bounds_created(
        imgs in proptest::collection::vec(image(), 1..6),
        until in time(),
        pairs in proptest::collection::vec(image_pair(), 0..3),
    ) {
        let mut pairs = pairs;
        pairs.push(("until".into(), until.to_string()));
        check_images(&imgs, &pairs)?;
    }

    /// D-16: network lists apply `label` (key and value), `scope`, `type`,
    /// `dangling`, `driver`, `id`, `name`, with values of one key as
    /// alternatives, through the CLI and the API form alike.
    #[test]
    fn d16_prop_network_filters_follow_model(
        nets in proptest::collection::vec(network(), 1..6),
        pairs in proptest::collection::vec(net_pair(), 1..5),
    ) {
        let pairs = single(pairs, &["dangling"]);
        for f in both_forms(&pairs) {
            let nf = NetworkFilter::compile(f).unwrap();
            let used: HashSet<String> = nets.iter().filter(|x| x.used).map(|x| x.n.name.clone()).collect();
            for x in &nets {
                // `used` is by name; same-named generated networks share it.
                let x = Net { n: x.n.clone(), used: used.contains(&x.n.name) };
                prop_assert_eq!(nf.matches(&x.n, &used), net_model(&x, &pairs), "network {:?} driver {} labels {:?} used {}; filters {:?}", x.n.name, x.n.driver, x.n.labels, x.used, pairs);
            }
        }
    }

    /// D-17: volume lists apply `label` (key and value), `driver`, `name` and
    /// `dangling`; `dangling=1` means `dangling=true` and `dangling=0` means
    /// false, and true/false partition the volumes.
    #[test]
    fn d17_prop_volume_filters_follow_model(
        vols in proptest::collection::vec(volume(), 1..6),
        pairs in proptest::collection::vec(vol_pair(), 1..5),
    ) {
        let pairs = single(pairs, &["dangling"]);
        check_volumes(&vols, &pairs, &both_forms(&pairs))?;
        let pick = |v: &str| -> Vec<bool> {
            let f = VolumeFilter::compile(Filters::from_cli(&[format!("dangling={}", v)]).unwrap()).unwrap();
            vols.iter().map(|x| f.matches(&x.meta(), |n| in_use(&vols, n))).collect()
        };
        prop_assert_eq!(pick("1"), pick("true"));
        prop_assert_eq!(pick("0"), pick("false"));
        prop_assert!(pick("true").iter().zip(pick("false")).all(|(a, b)| *a != b));
    }

    /// D-18: `GET /volumes` requires every `label` value, and a key with an
    /// empty value list adds no constraint.
    #[test]
    fn d18_prop_volume_labels_all_and_empty_lists(
        vols in proptest::collection::vec(volume(), 1..6),
        pairs in proptest::collection::vec(prop_oneof![3 => pair("label", label_filter()), 1 => vol_pair()], 1..5),
        empty in proptest::sample::subsequence(&["name", "driver", "label", "dangling"][..], 0..4),
    ) {
        let pairs = single(pairs, &["dangling"]);
        let mut m: serde_json::Map<String, serde_json::Value> = serde_json::from_str(&query_of(&pairs)).unwrap();
        for k in &empty {
            m.entry(k.to_string()).or_insert(serde_json::json!([]));
        }
        let f = Filters::from_query(Some(&serde_json::Value::Object(m).to_string())).unwrap();
        check_volumes(&vols, &pairs, &[f])?;
    }

    /// D-19: event filters require every `label` value; values of the other
    /// keys stay alternatives.
    #[test]
    fn d19_prop_event_labels_all_must_match(
        evs in proptest::collection::vec(event(), 1..6),
        pairs in proptest::collection::vec(prop_oneof![3 => pair("label", label_filter()), 1 => pair("type", sel(&["container", "image", "network", "volume"]))], 1..5),
    ) {
        for f in both_forms(&pairs) {
            let ef = crate::events::Filter::new(f).unwrap();
            for ev in &evs {
                let want = model::eval(&pairs, &event_labels(ev), |k, v| k == "type" && ev["Type"] == v);
                prop_assert_eq!(ef.matches(ev), want, "event {}; filters {:?}", ev, pairs);
            }
        }
    }

    /// D-21: a name filter always matches the identical name (moby's
    /// `ExactMatch` before the regexp), also for network and volume names
    /// that are not regexps of themselves.
    #[test]
    fn d21_prop_name_filter_matches_identical_name(
        names in proptest::collection::vec(sel(&["a+b", "x(y", "a[b", "a\\b", "c++", "a*", "(", "[", "+", "web", "a.b", "a|b", "x)"]), 1..5),
        pat in 0usize..5,
    ) {
        let p = names[pat % names.len()].clone();
        let vf = VolumeFilter::compile(Filters::from_cli(&[format!("name={}", p)]).unwrap()).unwrap();
        let nf = NetworkFilter::compile(Filters::from_query(Some(&query_of(&[("name".into(), p.clone())]))).unwrap()).unwrap();
        for n in &names {
            let v = VolumeMeta { name: n.clone(), driver: "local".into(), ..Default::default() };
            let net = Network { name: n.clone(), id: "0".repeat(64), driver: "bridge".into(), ..Default::default() };
            prop_assert_eq!(vf.matches(&v, |_| false), model::name(&p, n), "volume {:?} name={:?}", n, p);
            prop_assert_eq!(nf.matches(&net, &HashSet::new()), model::name(&p, n), "network {:?} name={:?}", n, p);
            if *n == p {
                prop_assert!(vf.matches(&v, |_| false) && nf.matches(&net, &HashSet::new()));
            }
        }
    }

    /// Prune filters (A-06, D-07, D-08): `label` needs every value, `label!`
    /// excludes every value, `until` keeps objects created strictly before it.
    #[test]
    fn a06_prop_prune_filter_follows_model(
        objs in proptest::collection::vec((labels(), time()), 1..6),
        pairs in proptest::collection::vec(prop_oneof![pair("label", label_filter()), pair("label!", label_filter()), pair("until", time_str())], 0..4),
    ) {
        let pairs = single(pairs, &["until"]);
        for f in both_forms(&pairs) {
            let pf = PruneFilter::compile(f, &[]).unwrap();
            for (labels, created) in &objs {
                let want = model::eval(&pairs, labels, |k, v| k == "until" && *created < v.parse::<i128>().unwrap());
                prop_assert_eq!(pf.matches(labels, created * SEC), want, "labels {:?} created {}; filters {:?}", labels, created, pairs);
            }
        }
    }
}

// ---------------------------------------------------------------- examples

/// D-01: compose's project+service label pair; lbl2 differs in one label.
#[test]
fn d01_example_compose_project_and_service_labels() {
    let mk = |tier: &str| Container { spec: crate::container::Spec { labels: [("app".to_string(), "x".to_string()), ("tier".to_string(), tier.to_string())].into(), ..Default::default() }, ..Default::default() };
    let f = ContainerFilter::compile_with(Filters::from_query(Some(r#"{"label":["app=x","tier=web"]}"#)).unwrap(), |_| Ok(0), |_| None).unwrap();
    assert!(f.matches(&mk("web")));
    assert!(!f.matches(&mk("db")));
}

/// D-02: `ps -a --filter status=exited --filter status=running`.
#[test]
fn d02_example_two_statuses() {
    let f = ContainerFilter::compile_with(Filters::from_cli(&["status=exited".into(), "status=running".into()]).unwrap(), |_| Ok(0), |_| None).unwrap();
    for s in ["exited", "running"] {
        let mut c = ctr_at(0, 0);
        c.state.status = s.into();
        assert!(f.matches(&c), "{}", s);
    }
}

/// D-03: `?all=1&filters={"exited":["0"]}` must not list a created container.
#[test]
fn d03_example_created_container_has_not_exited() {
    let f = ContainerFilter::compile_with(Filters::from_query(Some(r#"{"exited":["0"]}"#)).unwrap(), |_| Ok(0), |_| None).unwrap();
    let mut c = ctr_at(0, 0);
    c.state.status = "created".into();
    assert!(!f.matches(&c));
}

/// D-04: a container created from `alpine` matches `ancestor=docker.io/library/alpine`.
#[test]
fn d04_example_normalized_ancestor() {
    let mut c = ctr_at(0, 0);
    c.spec.image = "alpine".into();
    c.spec.image_id = IMAGES[0].1.into();
    let f = ContainerFilter::compile_with(Filters::from_query(Some(r#"{"ancestor":["docker.io/library/alpine"]}"#)).unwrap(), |_| Ok(0), resolve_image).unwrap();
    assert!(f.matches(&c));
}

/// D-05: `ps --filter health=unhealthy` and `publish=80` are not ignored.
#[test]
fn d05_example_health_and_publish() {
    let c = ctr_at(0, 0);
    for a in ["health=unhealthy", "publish=80"] {
        let f = ContainerFilter::compile_with(Filters::from_cli(&[a.into()]).unwrap(), |_| Ok(0), |_| None).unwrap();
        assert!(!f.matches(&c), "{}", a);
    }
}

/// A-07: `name=^pids$` selects exactly "pids", `name=pids` does select "pidsrc".
#[test]
fn a07_example_anchored_name() {
    let names = |p: &str| -> Vec<&str> {
        let f = VolumeFilter::compile(Filters::from_cli(&[format!("name={}", p)]).unwrap()).unwrap();
        ["pids", "pidsrc"].into_iter().filter(|n| f.matches(&VolumeMeta { name: n.to_string(), ..Default::default() }, |_| false)).collect()
    };
    assert_eq!(names("^pids$"), ["pids"]);
    assert_eq!(names("pids"), ["pids", "pidsrc"]);
}

/// B-18: `ps -a --filter before=c2`.
#[test]
fn b18_example_before_reference() {
    let f = ContainerFilter::compile_with(Filters::from_cli(&["before=c2".into()]).unwrap(), |_| Ok(20), |_| None).unwrap();
    assert!(f.matches(&ctr_at(0, 10)));
    assert!(!f.matches(&ctr_at(1, 20)));
    assert!(!f.matches(&ctr_at(2, 30)));
}

/// B-19: `GET /images/json?filters={"label":["x"]}`.
#[test]
fn b19_example_image_label() {
    let f = ImageFilter::compile_with(Filters::from_query(Some(r#"{"label":["x"]}"#)).unwrap(), |_| Ok(0)).unwrap();
    assert!(f.matches(&image_at(1, &["a:1".into()], [("x".to_string(), "1".to_string())].into())));
    assert!(!f.matches(&image_at(1, &["a:1".into()], BTreeMap::new())));
}

/// D-13: `ps --filter before=missing` is an error, not an empty list.
#[test]
fn d13_example_missing_reference() {
    let e = ContainerFilter::compile_with(Filters::from_cli(&["before=missing".into()]).unwrap(), ref_lookup("container"), |_| None).unwrap_err();
    assert_eq!(e.to_string(), "No such container: missing");
}

/// D-15: `?filters={"until":["1h"]}` drops an image created now.
#[test]
fn d15_example_until_one_hour() {
    let f = ImageFilter::compile_with(Filters::from_query(Some(r#"{"until":["1h"]}"#)).unwrap(), |_| Ok(0)).unwrap();
    assert!(!f.matches(&image_at(crate::util::now_nanos(), &["a:1".into()], BTreeMap::new())));
    assert!(f.matches(&image_at(crate::util::now_nanos() - 2 * 3600 * SEC, &["a:1".into()], BTreeMap::new())));
}

/// D-16: `network ls --filter label=env=prod` must not list env=dev.
#[test]
fn d16_example_label_value() {
    let f = NetworkFilter::compile(Filters::from_cli(&["label=env=prod".into()]).unwrap()).unwrap();
    let dev = Network { name: "dev".into(), id: "1".repeat(64), labels: [("env".to_string(), "dev".to_string())].into(), ..Default::default() };
    assert!(!f.matches(&dev, &HashSet::new()));
}

/// D-17: `volume ls --filter dangling=1` lists unused volumes only.
#[test]
fn d17_example_dangling_one() {
    let f = VolumeFilter::compile(Filters::from_cli(&["dangling=1".into()]).unwrap()).unwrap();
    assert!(!f.matches(&VolumeMeta { name: "used".into(), ..Default::default() }, |_| true));
    assert!(f.matches(&VolumeMeta { name: "free".into(), ..Default::default() }, |_| false));
}

/// D-18: `{"label":["env=prod","env=dev"]}` selects nothing; `{"name":[]}` everything.
#[test]
fn d18_example_volume_labels_and_empty_list() {
    let v = |env: &str| VolumeMeta { name: env.into(), labels: [("env".to_string(), env.to_string())].into(), ..Default::default() };
    let f = VolumeFilter::compile(Filters::from_query(Some(r#"{"label":["env=prod","env=dev"]}"#)).unwrap()).unwrap();
    assert!(!f.matches(&v("prod"), |_| false) && !f.matches(&v("dev"), |_| false));
    let f = VolumeFilter::compile(Filters::from_query(Some(r#"{"name":[]}"#)).unwrap()).unwrap();
    assert!(f.matches(&v("prod"), |_| false));
}

/// D-19: `events --filter label=app=x --filter label=app=y` does not match app=x.
#[test]
fn d19_example_two_event_labels() {
    let ev = serde_json::json!({"Type": "container", "Action": "start", "Actor": {"ID": "a", "Attributes": {"app": "x"}}});
    let f = crate::events::Filter::new(Filters::from_cli(&["label=app=x".into(), "label=app=y".into()]).unwrap()).unwrap();
    assert!(!f.matches(&ev));
}

/// D-21: a network named `a+b` is found by `name=a+b`.
#[test]
fn d21_example_self_matching_name() {
    let f = NetworkFilter::compile(Filters::from_cli(&["name=a+b".into()]).unwrap()).unwrap();
    assert!(f.matches(&Network { name: "a+b".into(), id: "0".repeat(64), ..Default::default() }, &HashSet::new()));
}

// ---------------------------------------------------------------- E-01: candidates

#[derive(Clone, Copy, Debug)]
enum Life {
    Running,
    Paused,
    Restarting,
    Exited,
    Created,
    Dead,
    /// "running" with a pid that does not exist.
    RunningDeadPid,
    /// "restarting" with no monitor process.
    RestartingNoMonitor,
}

impl Life {
    /// Whether `ps` without `-a` lists it; None where the store's crash
    /// reconciliation decides (checked against the full scan only).
    fn listed(self) -> Option<bool> {
        match self {
            Life::Running | Life::Paused | Life::Restarting => Some(true),
            Life::Exited | Life::Created | Life::Dead => Some(false),
            Life::RunningDeadPid | Life::RestartingNoMonitor => None,
        }
    }
}

fn life() -> impl Strategy<Value = Life> {
    proptest::sample::select(&[Life::Running, Life::Paused, Life::Restarting, Life::Exited, Life::Created, Life::Dead, Life::RunningDeadPid, Life::RestartingNoMonitor][..])
}

fn e01_labels() -> impl Strategy<Value = BTreeMap<String, String>> {
    proptest::collection::btree_map(sel(&["p", "q"]), sel(&["a", "b", "", "a=b"]), 0..3)
}

proptest! {
    #![proptest_config(cases(48))]

    /// E-01: the containers `ps` / `GET /containers/json` list for a filter
    /// are the same whether they come from the label index or a full scan:
    /// without `all` only running, paused and restarting ones, whatever
    /// label filters are given.
    #[test]
    fn e01_prop_label_candidates_respect_all(
        cs in proptest::collection::vec((life(), e01_labels()), 1..7),
        filter in proptest::collection::vec((sel(&["p", "q"]), proptest::option::of(sel(&["a", "b", "", "a=b"]))), 0..3),
        all in any::<bool>(),
    ) {
        let root = std::env::temp_dir().join(format!("fast-docker-e01-{}", crate::util::random_id()));
        std::fs::create_dir_all(&root).unwrap();
        let me = std::process::id() as i32;
        let start = crate::util::process_start_time(me).unwrap();
        for (i, (life, labels)) in cs.iter().enumerate() {
            let mut c = Container { id: format!("{:064x}", i + 1), name: format!("c{}", i), created: i as i128, ..Default::default() };
            c.spec.labels = labels.clone();
            c.create_in(&root).unwrap();
            c.update_state_in(&root, |s| match life {
                Life::Running | Life::Paused => {
                    s.status = "running".into();
                    s.pid = me;
                    s.pid_start = start;
                    s.paused = matches!(life, Life::Paused);
                }
                Life::Restarting => {
                    s.status = "restarting".into();
                    s.monitor_pid = me;
                }
                Life::RestartingNoMonitor => s.status = "restarting".into(),
                Life::RunningDeadPid => {
                    s.status = "running".into();
                    s.pid = 0x3fff_fff0;
                    s.pid_start = 1;
                }
                Life::Exited => s.status = "exited".into(),
                Life::Created => s.status = "created".into(),
                Life::Dead => s.status = "dead".into(),
            })
            .unwrap();
        }
        let args: Vec<String> = filter.iter().map(|(k, v)| match v { Some(v) => format!("label={}={}", k, v), None => format!("label={}", k) }).collect();
        let f = ContainerFilter::compile(Filters::from_cli(&args).unwrap()).unwrap();
        let mut got: Vec<String> = f.candidates_in(&root, all).unwrap().into_iter().filter(|c| f.matches(c)).map(|c| c.name).collect();
        let mut scan: Vec<String> = crate::container::list_all_in(&root).unwrap().into_iter().filter(|c| all || c.live()).filter(|c| f.matches(c)).map(|c| c.name).collect();
        got.sort();
        scan.sort();
        let _ = std::fs::remove_dir_all(&root);
        prop_assert_eq!(&got, &scan, "all={} filters {:?}", all, args);
        let pairs: Vec<(String, String)> = args.iter().map(|a| ("label".to_string(), a["label=".len()..].to_string())).collect();
        for (i, (life, labels)) in cs.iter().enumerate() {
            if let Some(listed) = life.listed() {
                let want = (all || listed) && model::eval(&pairs, labels, |_, _| true);
                prop_assert_eq!(got.contains(&format!("c{}", i)), want, "c{} {:?} {:?} all={} filters {:?}", i, life, labels, all, args);
            }
        }
    }
}

/// Store-level properties (child processes with their own FAST_DOCKER_ROOT).
#[path = "filters_store.rs"]
mod store;
