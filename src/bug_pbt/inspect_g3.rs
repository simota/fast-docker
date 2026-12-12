//! Property tests for past bugs in inspect JSON shapes (tests/bug_pbt/bugs/*.json:
//! A-29, A-31, A-33, B-01). Expected shapes come from tables of Docker's
//! Engine API types (field names, omitempty, version gates) written here,
//! not from this module's serializers. Store-backed inspect properties
//! (container, network) live in `api::bug_pbt_g3`, which isolates FAST_DOCKER_ROOT.

use super::*;
use crate::image::{ImageConfig, ImageMeta, RootFs, RunConfig};
use proptest::prelude::*;
use std::collections::BTreeMap;

/// Docker's `container.Config` keys without omitempty: what image inspect
/// shows as `Config` before API 1.50.
const CONTAINER_CONFIG_KEYS: [&str; 17] = ["Hostname", "Domainname", "User", "AttachStdin", "AttachStdout", "AttachStderr", "Tty", "OpenStdin", "StdinOnce", "Env", "Cmd", "Image", "Volumes", "WorkingDir", "Entrypoint", "OnBuild", "Labels"];
/// OCI `ImageConfig` fields (`docker image inspect` templates may name any).
const OCI_KEYS: [&str; 13] = ["User", "ExposedPorts", "Env", "Entrypoint", "Cmd", "Volumes", "WorkingDir", "Labels", "StopSignal", "ArgsEscaped", "Healthcheck", "OnBuild", "Shell"];

fn api() -> impl Strategy<Value = u32> {
    prop_oneof![Just(40u32), Just(44), Just(47), Just(48), Just(49), Just(50), Just(51), Just(52), Just(53), Just(57), 40u32..=57]
}

fn strs() -> impl Strategy<Value = Option<Vec<String>>> {
    proptest::option::of(proptest::collection::vec("[a-z=/ ]{0,5}", 0..3))
}

/// A run config with any subset of fields set, and the Docker JSON value each
/// set field must keep.
fn run_config() -> impl Strategy<Value = (RunConfig, BTreeMap<String, Value>)> {
    (
        "[a-z0-9:]{0,4}",
        proptest::option::of(proptest::collection::btree_map("[0-9]{2,4}/(tcp|udp)", Just(json!({})), 0..2)),
        strs(),
        strs(),
        strs(),
        "(/[a-z]{1,3}){0,2}",
        proptest::option::of(proptest::collection::btree_map("[a-z.]{1,4}", "[a-z]{0,3}", 0..2)),
        proptest::option::of(prop_oneof![Just("SIGTERM".to_string()), Just("SIGKILL".to_string())]),
        proptest::option::of(any::<bool>()),
    )
        .prop_map(|(user, ports, env, entrypoint, cmd, workdir, labels, stop, tty)| {
            let mut want = BTreeMap::new();
            let mut rc = RunConfig { user: user.clone(), working_dir: workdir.clone(), ..Default::default() };
            if !user.is_empty() {
                want.insert("User".into(), json!(user));
            }
            if !workdir.is_empty() {
                want.insert("WorkingDir".into(), json!(workdir));
            }
            if let Some(p) = ports {
                want.insert("ExposedPorts".into(), json!(p));
                rc.exposed_ports = Some(p);
            }
            for (k, v, slot) in [("Env", env, &mut rc.env), ("Entrypoint", entrypoint, &mut rc.entrypoint), ("Cmd", cmd, &mut rc.cmd)] {
                if let Some(v) = v {
                    want.insert(k.into(), json!(v));
                    *slot = Some(v);
                }
            }
            if let Some(l) = labels {
                want.insert("Labels".into(), json!(l));
                rc.labels = Some(l);
            }
            if let Some(s) = stop {
                want.insert("StopSignal".into(), json!(s));
                rc.stop_signal = Some(s);
            }
            if let Some(t) = tty {
                // A field this struct does not model, kept from the stored config.
                want.insert("Tty".into(), json!(t));
                rc.extra.insert("Tty".into(), json!(t));
            }
            (rc, want)
        })
}

fn image_with(rc: RunConfig, author: Option<String>, parent: String) -> Image {
    let config = ImageConfig { created: Some("2024-01-02T03:04:05Z".into()), author, architecture: "amd64".into(), os: "linux".into(), variant: None, config: rc, rootfs: RootFs { kind: "layers".into(), diff_ids: vec![] }, history: vec![] };
    Image { id: format!("sha256:{:064x}", 7), config, meta: ImageMeta { id: format!("sha256:{:064x}", 7), parent, ..Default::default() }, tags: vec![], variant_of: vec![], index_id: None, ref_key: None }
}

fn text() -> impl Strategy<Value = String> {
    prop_oneof![Just(String::new()), Just(" ".to_string()), Just("Jane <j@x>".to_string()), Just("名前".to_string()), "[a-z ]{1,12}", Just(format!("sha256:{:064x}", 3))]
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 384, ..ProptestConfig::default() })]

    /// A-29: before API 1.50 image inspect `Config` has every key of Docker's
    /// container config, set fields keep their stored values, and strict
    /// templates on any of those keys (or on an OCI key, at any version) work.
    #[test]
    fn a29_prop_image_config_has_docker_default_keys((rc, want) in run_config(), minor in api()) {
        set_request_api_minor(minor);
        let v = image(&image_with(rc, None, String::new()));
        let cfg = v["Config"].as_object().expect("Config is an object");
        if minor < 50 {
            for k in CONTAINER_CONFIG_KEYS {
                prop_assert!(cfg.contains_key(k), "v1.{} Config lacks {}: {:?}", minor, k, cfg.keys().collect::<Vec<_>>());
            }
            for (k, x) in &want {
                prop_assert_eq!(cfg.get(k), Some(x), "v1.{} Config.{}", minor, k);
            }
        }
        let view = typed_view(&v);
        let keys: Vec<&str> = if minor < 50 { CONTAINER_CONFIG_KEYS.iter().chain(OCI_KEYS.iter()).copied().collect() } else { OCI_KEYS.to_vec() };
        for k in keys {
            let r = crate::format::Template::new(&format!("{{{{.Config.{}}}}}", k)).unwrap().missing_key_error().render(&view);
            prop_assert!(r.is_ok(), "v1.{} {{{{.Config.{}}}}}: {:?}", minor, k, r.err().map(|e| e.to_string()));
        }
        set_request_api_minor(LATEST_API_MINOR);
    }

    /// B-01: from API 1.52 image inspect omits Author/Parent only when empty;
    /// a non-empty value is always shown, and before 1.52 both are always present.
    #[test]
    fn b01_prop_author_parent_dropped_only_when_empty(author in proptest::option::of(text()), parent in text(), minor in api()) {
        set_request_api_minor(minor);
        let v = image(&image_with(RunConfig::default(), author.clone(), parent.clone()));
        set_request_api_minor(LATEST_API_MINOR);
        for (k, s) in [("Author", author.unwrap_or_default()), ("Parent", parent)] {
            if minor >= 52 && s.is_empty() {
                prop_assert!(v.get(k).is_none(), "v1.{} {} should be omitted", minor, k);
            } else {
                prop_assert_eq!(v.get(k), Some(&json!(s)), "v1.{} {}", minor, k);
            }
        }
    }

    /// A-31: on a user-defined network `Aliases` is the user aliases (null when
    /// none) and `DNSNames` is name, aliases, short ID; on the default bridge both are null.
    #[test]
    fn a31_prop_endpoint_aliases_and_dns_names(
        name in "[a-z][a-z0-9_.-]{0,8}",
        id in "[0-9a-f]{64}",
        net in prop_oneof![Just("bridge".to_string()), "[a-z]{1,6}"],
        aliases in proptest::collection::vec("[a-z0-9]{1,6}", 0..4),
        has_att in any::<bool>(),
        has_ep in any::<bool>(),
    ) {
        let c = Container { id: id.clone(), name: name.clone(), ..Default::default() };
        let n = Network { id: format!("{:064x}", 9), name: net.clone(), driver: "bridge".into(), ..Default::default() };
        let att = NetAttach { name: net.clone(), aliases: aliases.clone(), ..Default::default() };
        let aliases = if has_att { aliases } else { vec![] };
        let ep = EndpointState { network: net.clone(), ..Default::default() };
        let v = endpoint_json(&c, &n, has_ep.then_some(&ep), has_att.then_some(&att));
        if net == "bridge" {
            prop_assert_eq!(&v["Aliases"], &Value::Null);
            prop_assert_eq!(&v["DNSNames"], &Value::Null);
        } else {
            prop_assert_eq!(&v["Aliases"], &if aliases.is_empty() { Value::Null } else { json!(aliases) });
            let mut dns = vec![name.clone()];
            dns.extend(aliases.iter().cloned());
            dns.push(id[..12].to_string());
            prop_assert_eq!(&v["DNSNames"], &json!(dns));
        }
    }

    /// A-33: volume `Labels` is null exactly when there are none, else the map.
    #[test]
    fn a33_prop_volume_labels_null_iff_empty(name in "[a-z0-9]{1,10}", labels in proptest::collection::btree_map("[a-z.]{1,5}", "[a-z]{0,3}", 0..3), opts in proptest::collection::btree_map("[a-z]{1,4}", "[a-z]{0,3}", 0..2)) {
        let v = volume(&crate::ops::VolumeMeta { name, driver: "local".into(), created: 0, labels: labels.clone(), anonymous: false, opts });
        prop_assert_eq!(&v["Labels"], &if labels.is_empty() { Value::Null } else { json!(labels) });
    }
}

/// A-29: `{{.Config.Tty}}` on an image whose stored config has no Tty.
#[test]
fn a29_example_tty_default_false() {
    set_request_api_minor(47);
    let v = image(&image_with(RunConfig { cmd: Some(vec!["sh".into()]), ..Default::default() }, None, String::new()));
    set_request_api_minor(LATEST_API_MINOR);
    assert_eq!(v["Config"]["Tty"], false);
    assert_eq!(v["Config"]["Hostname"], "");
}

/// B-01: `MAINTAINER foo` survives at API 1.52.
#[test]
fn b01_example_maintainer_kept() {
    set_request_api_minor(52);
    let v = image(&image_with(RunConfig::default(), Some("foo".into()), String::new()));
    set_request_api_minor(LATEST_API_MINOR);
    assert_eq!(v["Author"], "foo");
    assert!(v.get("Parent").is_none());
}

/// A-31: an endpoint with no aliases on a user network.
#[test]
fn a31_example_no_alias_no_short_id() {
    let c = Container { id: format!("{:064x}", 1), name: "web".into(), ..Default::default() };
    let n = Network { name: "net1".into(), ..Default::default() };
    let v = endpoint_json(&c, &n, None, None);
    assert_eq!(v["Aliases"], Value::Null);
    assert_eq!(v["DNSNames"], json!(["web", &c.id[..12]]));
}

/// A-33: a volume without labels.
#[test]
fn a33_example_no_labels_is_null() {
    let v = volume(&crate::ops::VolumeMeta { name: "v".into(), driver: "local".into(), ..Default::default() });
    assert_eq!(v["Labels"], Value::Null);
}
