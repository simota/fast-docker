//! Property tests for past bugs in container create (tests/bug_pbt/bugs/*.json):
//! translation of `POST /containers/create` bodies, the daemon-side checks,
//! warnings, command resolution, `--mount` parsing, log rotation and cgroup io
//! settings. Expected values come from tables of what Docker (moby, the docker
//! CLI, runc) accepts and answers, written here, not from the code under test.

use super::*;
use crate::api;
use proptest::prelude::*;
use proptest::sample::select;
use serde_json::{json, Value};
use std::collections::BTreeSet;

/// A `POST /containers/create` body as the daemon sees it, then the checks.
fn api_create(body: &Value) -> Result<CreateOpts> {
    let o = api::create_opts_from_api(None, body, None)?;
    validate_create(&o)?;
    Ok(o)
}

fn absent_or(vals: &'static [&'static str]) -> impl Strategy<Value = Option<&'static str>> {
    prop_oneof![Just(None), select(vals).prop_map(Some)]
}

/// `r` is Ok iff `expected` is empty; an error is a 400 whose message is one
/// of `expected` (when several checks fail, which one is reported is not part
/// of Docker's contract).
fn outcome_is<T>(r: &Result<T>, expected: &[String]) -> std::result::Result<(), TestCaseError> {
    match r {
        Ok(_) => prop_assert!(expected.is_empty(), "accepted; Docker rejects with one of {:?}", expected),
        Err(e) => {
            prop_assert!(expected.contains(&e.to_string()), "rejected with {:?}; Docker: {:?}", e.to_string(), expected);
            prop_assert_eq!(api::status_of(e), 400, "{}", e);
        }
    }
    Ok(())
}

/// Child-process isolation for code that reads `util::root()` (copied from
/// `ops::tests::isolated_store_case`).
fn isolated_store_case(test: &str, body: impl FnOnce()) {
    if std::env::var("FAST_DOCKER_OPS_PBT_STORE_TEST").as_deref() == Ok(test) {
        body();
        return;
    }
    let root = std::env::temp_dir().join(format!("fast-docker-ops-pbt-{}", util::random_id()));
    fs::create_dir_all(&root).unwrap();
    let result = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", test, "--nocapture", "--include-ignored"])
        .env("FAST_DOCKER_OPS_PBT_STORE_TEST", test)
        .env("FAST_DOCKER_ROOT", &root)
        .output()
        .unwrap();
    fs::remove_dir_all(&root).unwrap();
    assert!(result.status.success(), "child case failed: {}\n{}", String::from_utf8_lossy(&result.stdout), String::from_utf8_lossy(&result.stderr));
}

// ---------------------------------------------------------------------------
// A-13: the create checks dockerd applies (verifyContainerSettings)

const WORKDIRS: &[&str] = &["", "/", "/a", "/a/../b", ".", "rel", "./x", " /x", "a/b"];
const RUNTIMES: &[&str] = &["", "runc", "io.containerd.runc.v2", "fast-docker", "kata", "RUNC", " runc", "crun", "io.containerd.runc.v1"];
const NETMODES: &[&str] = &["", "default", "bridge", "none", "host", "container:", "container:web", "containerweb", "container", "mynet"];
const RESTARTS: &[&str] = &["", "no", "always", "unless-stopped", "on-failure", "On-Failure", "bogus", "never", "no "];

/// The messages dockerd answers for the settings of one request, in no order.
fn docker_create_violations(workdir: Option<&str>, runtime: &str, network: &str, publishes: bool, restart: &str, auto_remove: bool) -> Vec<String> {
    let mut v = Vec::new();
    if let Some(w) = workdir.filter(|w| !w.is_empty() && !w.starts_with('/')) {
        v.push(format!("the working directory '{}' is invalid, it needs to be an absolute path", w));
    }
    if !["", "runc", "io.containerd.runc.v2", "fast-docker"].contains(&runtime) {
        v.push(format!("unknown or invalid runtime name: {}", runtime));
    }
    // moby NetworkMode.IsContainer: the part before the first ':' is "container".
    if publishes && network.split_once(':').is_some_and(|(k, _)| k == "container") {
        v.push("conflicting options: port publishing and the container type network mode".into());
    }
    let policy = if restart.is_empty() { "no" } else { restart };
    if !["no", "always", "unless-stopped", "on-failure"].contains(&policy) {
        v.push(format!("invalid restart policy: unknown policy '{}'; use one of 'no', 'always', 'on-failure', or 'unless-stopped'", policy));
    }
    if auto_remove && policy != "no" {
        v.push("conflicting options: cannot specify both --restart and --rm".into());
    }
    v
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 512, ..ProptestConfig::default() })]

    /// A-13: `POST /containers/create` rejects (400) exactly the bodies dockerd
    /// rejects: relative WorkingDir, unknown Runtime, port publishing with a
    /// `container:` network mode, unknown restart policy (and --rm with one).
    #[test]
    fn a13_prop_api_create_rejects_what_dockerd_rejects(
        wd in absent_or(WORKDIRS),
        rt in absent_or(RUNTIMES),
        nm in absent_or(NETMODES),
        bindings in 0u8..3,
        publish_all in proptest::option::of(any::<bool>()),
        restart in absent_or(RESTARTS),
        auto_remove in proptest::option::of(any::<bool>()),
    ) {
        let mut b = json!({"Image": "alpine", "HostConfig": {}});
        if let Some(w) = wd { b["WorkingDir"] = json!(w); }
        let hc = &mut b["HostConfig"];
        if let Some(r) = rt { hc["Runtime"] = json!(r); }
        if let Some(n) = nm { hc["NetworkMode"] = json!(n); }
        match bindings {
            1 => hc["PortBindings"] = json!({}),
            2 => hc["PortBindings"] = json!({"80/tcp": [{"HostIp": "", "HostPort": "8080"}]}),
            _ => {}
        }
        if let Some(p) = publish_all { hc["PublishAllPorts"] = json!(p); }
        if let Some(r) = restart { hc["RestartPolicy"] = json!({"Name": r, "MaximumRetryCount": 0}); }
        if let Some(r) = auto_remove { hc["AutoRemove"] = json!(r); }
        let expected = docker_create_violations(wd, rt.unwrap_or(""), nm.unwrap_or(""), bindings == 2 || publish_all == Some(true), restart.unwrap_or(""), auto_remove == Some(true));
        outcome_is(&api_create(&b), &expected)?;
    }
}

/// A-13: the four cases of the commit, one by one.
#[test]
fn a13_example_invalid_create_bodies() {
    let msg = |b: Value| api_create(&b).err().map(|e| e.to_string());
    assert_eq!(msg(json!({"Image": "a", "WorkingDir": "rel"})).as_deref(), Some("the working directory 'rel' is invalid, it needs to be an absolute path"));
    assert_eq!(msg(json!({"Image": "a", "HostConfig": {"Runtime": "kata"}})).as_deref(), Some("unknown or invalid runtime name: kata"));
    assert_eq!(
        msg(json!({"Image": "a", "HostConfig": {"NetworkMode": "container:web", "PublishAllPorts": true}})).as_deref(),
        Some("conflicting options: port publishing and the container type network mode")
    );
    assert_eq!(
        msg(json!({"Image": "a", "HostConfig": {"RestartPolicy": {"Name": "bogus"}}})).as_deref(),
        Some("invalid restart policy: unknown policy 'bogus'; use one of 'no', 'always', 'on-failure', or 'unless-stopped'")
    );
    assert_eq!(msg(json!({"Image": "a", "WorkingDir": "/w", "HostConfig": {"Runtime": "runc"}})), None);
}

// ---------------------------------------------------------------------------
// A-14: Config.Volumes declares anonymous volumes

const DESTS: &[&str] = &["/a", "/b", "/c", "/d", "/data/x"];

proptest! {
    #![proptest_config(ProptestConfig { cases: 256, ..ProptestConfig::default() })]

    /// A-14: the mounts of a create body are dst(Binds) ∪ keys(Volumes), one
    /// per destination; a Volumes key not bound by Binds is an anonymous volume.
    #[test]
    fn a14_prop_config_volumes_become_anonymous_volumes(
        binds in proptest::collection::btree_map(select(DESTS), (0u8..2, any::<bool>()), 0..4),
        volumes in proptest::collection::btree_set(select(DESTS), 0..5),
    ) {
        let bind_specs: Vec<String> = binds.iter().map(|(dst, (kind, ro))| {
            let src = if *kind == 0 { "named1" } else { "/tmp" };
            format!("{}:{}{}", src, dst, if *ro { ":ro" } else { "" })
        }).collect();
        let vols: serde_json::Map<String, Value> = volumes.iter().map(|d| (d.to_string(), json!({}))).collect();
        let b = json!({"Image": "alpine", "Volumes": vols, "HostConfig": {"Binds": bind_specs}});
        let o = api_create(&b).unwrap();
        let mounts: Vec<Mount> = o.volumes.iter().map(|v| parse_volume(v).unwrap()).collect();
        let mut got: Vec<&str> = mounts.iter().map(|m| m.destination.as_str()).collect();
        got.sort();
        let mut want: Vec<&str> = binds.keys().copied().chain(volumes.iter().copied().filter(|d| !binds.contains_key(d))).collect();
        want.sort();
        prop_assert_eq!(&got, &want, "binds {:?} volumes {:?}", bind_specs, volumes);
        for m in &mounts {
            if !binds.contains_key(m.destination.as_str()) {
                prop_assert!(m.kind == "volume" && m.options.iter().any(|o| o == "anonymous"), "{:?} is not an anonymous volume", m.destination);
            }
        }
    }
}

/// A-14: `{"Volumes": {"/data": {}}}` creates an anonymous volume at /data.
#[test]
fn a14_example_volumes_key_alone() {
    let o = api_create(&json!({"Image": "alpine", "Volumes": {"/data": {}}})).unwrap();
    let m = parse_volume(&o.volumes[0]).unwrap();
    assert_eq!((o.volumes.len(), m.kind.as_str(), m.destination.as_str()), (1, "volume", "/data"));
}

// ---------------------------------------------------------------------------
// B-08 / C-08: settings cgroup v2 cannot honour are discarded with a warning

const SWAPPINESS_WARNING: &str = "Your kernel does not support memory swappiness capabilities or the cgroup is not mounted. Memory swappiness discarded.";
const OOM_WARNING: &str = "Your kernel does not support OomKillDisable. OomKillDisable discarded.";

fn api_warnings(body: &Value) -> Vec<&'static str> {
    create_warnings(&api_create(body).unwrap())
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 256, ..ProptestConfig::default() })]

    /// B-08: a MemorySwappiness value in a create body is discarded with
    /// dockerd's cgroup v2 warning; no value, no warning.
    #[test]
    fn b08_prop_memory_swappiness_is_discarded_with_a_warning(
        v in prop_oneof![Just(None), Just(Some(Value::Null)), (0i64..=300).prop_map(|v| Some(json!(v))), select(vec![0i64, 1, 60, 100, 101, i64::MAX]).prop_map(|v| Some(json!(v)))],
        oom in proptest::option::of(any::<bool>()),
    ) {
        let mut b = json!({"Image": "alpine", "HostConfig": {}});
        if let Some(v) = &v { b["HostConfig"]["MemorySwappiness"] = v.clone(); }
        if let Some(o) = oom { b["HostConfig"]["OomKillDisable"] = json!(o); }
        let w = api_warnings(&b);
        let present = v.as_ref().is_some_and(|v| v.is_i64());
        prop_assert_eq!(w.contains(&SWAPPINESS_WARNING), present, "{} -> {:?}", b, w);
        prop_assert_eq!(w.iter().filter(|x| **x == SWAPPINESS_WARNING).count() <= 1, true);
    }

    /// C-08: OomKillDisable=true is discarded with dockerd's warning; the
    /// request keeps whether the field was sent (inspect shows false, not null).
    #[test]
    fn c08_prop_oom_kill_disable_is_discarded_with_a_warning(
        v in prop_oneof![Just(None), Just(Some(Value::Null)), any::<bool>().prop_map(|b| Some(json!(b))), Just(Some(json!("true"))), Just(Some(json!(1)))],
        swappiness in proptest::option::of(0i64..200),
    ) {
        let mut b = json!({"Image": "alpine", "HostConfig": {}});
        if let Some(v) = &v { b["HostConfig"]["OomKillDisable"] = v.clone(); }
        if let Some(s) = swappiness { b["HostConfig"]["MemorySwappiness"] = json!(s); }
        let o = api_create(&b).unwrap();
        let w = create_warnings(&o);
        prop_assert_eq!(w.contains(&OOM_WARNING), v == Some(json!(true)), "{} -> {:?}", b, w);
        prop_assert_eq!(o.oom_kill_disable, v.as_ref().and_then(Value::as_bool), "{}", b);
    }
}

#[test]
fn b08_example_swappiness_60() {
    assert_eq!(api_warnings(&json!({"Image": "a", "HostConfig": {"MemorySwappiness": 60}})), [SWAPPINESS_WARNING]);
}

#[test]
fn c08_example_oom_kill_disable_true() {
    assert_eq!(api_warnings(&json!({"Image": "a", "HostConfig": {"OomKillDisable": true}})), [OOM_WARNING]);
    assert_eq!(api_warnings(&json!({"Image": "a", "HostConfig": {"OomKillDisable": false}})), Vec::<&str>::new());
}

// ---------------------------------------------------------------------------
// B-20: log drivers and options are validated at create

/// Options each driver's ValidateLogOpt accepts in moby (plus the generic
/// `mode`), for the drivers present when the bug was fixed.
fn docker_log_opts(driver: &str) -> Option<&'static [&'static str]> {
    Some(match driver {
        "json-file" => &["max-file", "max-size", "compress", "labels", "labels-regex", "env", "env-regex", "tag", "mode"],
        "local" => &["max-file", "max-size", "compress", "mode"],
        "syslog" => &["env", "env-regex", "labels", "labels-regex", "syslog-address", "syslog-facility", "syslog-tls-ca-cert", "syslog-tls-cert", "syslog-tls-key", "syslog-tls-skip-verify", "tag", "syslog-format", "mode"],
        "journald" => &["env", "env-regex", "labels", "labels-regex", "tag", "mode"],
        "gelf" => &["gelf-address", "gelf-compression-level", "gelf-compression-type", "gelf-tcp-max-reconnect", "gelf-tcp-reconnect-delay", "env", "env-regex", "labels", "labels-regex", "tag", "mode"],
        _ => return None,
    })
}

/// Option keys with a value each driver accepting the key also accepts.
const LOG_OPTS: &[(&str, &str)] = &[
    ("max-size", "10m"),
    ("max-file", "3"),
    ("compress", "true"),
    ("tag", "t"),
    ("labels", "a"),
    ("labels-regex", "^a"),
    ("env", "A"),
    ("env-regex", "^A"),
    ("syslog-address", "udp://127.0.0.1:514"),
    ("syslog-facility", "daemon"),
    ("syslog-format", "rfc5424"),
    ("gelf-address", "udp://127.0.0.1:12201"),
    ("gelf-compression-type", "gzip"),
    ("mode", "blocking"),
    ("foo", "x"),
    ("max_size", "10m"),
    ("MAX-SIZE", "10m"),
    ("fluentd-address", "localhost:24224"),
    ("", "x"),
];
const LOG_DRIVERS: &[&str] = &["", "json-file", "local", "syslog", "journald", "gelf", "json_file", "JSON-FILE", "Local", "bogus", "jsonfile"];

proptest! {
    #![proptest_config(ProptestConfig { cases: 512, ..ProptestConfig::default() })]

    /// B-20: create fails with Docker's message iff the log driver is unknown,
    /// an option is not one the driver takes, or gelf lacks gelf-address.
    #[test]
    fn b20_prop_unknown_log_drivers_and_options_are_rejected(
        driver in select(LOG_DRIVERS),
        opts in proptest::collection::btree_set(0..LOG_OPTS.len(), 0..4),
    ) {
        let opts: BTreeMap<String, String> = opts.iter().map(|i| (LOG_OPTS[*i].0.to_string(), LOG_OPTS[*i].1.to_string())).collect();
        let effective = if driver.is_empty() { "json-file" } else { driver };
        let expected: Vec<String> = match docker_log_opts(effective) {
            None => vec![format!("error looking up logging plugin {}: plugin \"{}\" not found", driver, driver)],
            Some(allowed) => {
                let mut v: Vec<String> = opts.keys().filter(|k| !allowed.contains(&k.as_str())).map(|k| format!("unknown log opt '{}' for {} log driver", k, effective)).collect();
                if effective == "gelf" && !opts.contains_key("gelf-address") {
                    v.push("gelf-address is a required parameter".into());
                }
                v
            }
        };
        let mut o = CreateOpts::for_image("alpine");
        o.spec.log_driver = driver.to_string();
        o.spec.log_opts = opts.clone();
        outcome_is(&validate_create(&o), &expected)?;
        // The API body carries the same request.
        let b = json!({"Image": "alpine", "HostConfig": {"LogConfig": {"Type": driver, "Config": opts}}});
        outcome_is(&api_create(&b), &expected)?;
    }
}

#[test]
fn b20_example_bogus_driver_and_unknown_opt() {
    let mut o = CreateOpts::for_image("alpine");
    o.spec.log_driver = "bogus".into();
    assert_eq!(validate_create(&o).unwrap_err().to_string(), "error looking up logging plugin bogus: plugin \"bogus\" not found");
    o.spec.log_driver = "json-file".into();
    o.spec.log_opts.insert("foo".into(), "bar".into());
    assert_eq!(validate_create(&o).unwrap_err().to_string(), "unknown log opt 'foo' for json-file log driver");
}

// ---------------------------------------------------------------------------
// B-21: the local log driver rotates by default

proptest! {
    #![proptest_config(ProptestConfig { cases: 256, ..ProptestConfig::default() })]

    /// B-21: `local` rotates at 20 MiB over 5 files unless max-size/max-file
    /// say otherwise; json-file (and other drivers' local copy) does not
    /// rotate unless asked.
    #[test]
    fn b21_prop_local_driver_rotates_by_default(
        driver in select(&["local", "json-file", "", "syslog", "journald"][..]),
        size in proptest::option::of(1u64..=4_000_000_000),
        files in proptest::option::of(1u32..=20),
    ) {
        let mut spec = Spec { log_driver: driver.to_string(), ..Default::default() };
        if let Some(s) = size { spec.log_opts.insert("max-size".into(), s.to_string()); }
        if let Some(f) = files { spec.log_opts.insert("max-file".into(), f.to_string()); }
        let local = driver == "local";
        let want = (size.unwrap_or(if local { 20 * 1024 * 1024 } else { 0 }), files.unwrap_or(if local { 5 } else { 1 }));
        prop_assert_eq!(crate::shim::log_rotation(&spec), want, "{} {:?}", driver, spec.log_opts);
    }
}

#[test]
fn b21_example_local_without_options() {
    let spec = Spec { log_driver: "local".into(), ..Default::default() };
    assert_eq!(crate::shim::log_rotation(&spec), (20 << 20, 5));
}

// ---------------------------------------------------------------------------
// B-22: entrypoint reset and "no command specified"

/// An override as a request carries it: absent, `[]`, `[""]`, one or two words.
fn argv(i: u8, words: &[&str]) -> Option<Vec<String>> {
    match i {
        0 => None,
        1 => Some(vec![]),
        2 => Some(vec![String::new()]),
        n => Some(words.iter().take(n as usize - 2).map(|w| w.to_string()).collect()),
    }
}

/// An image config value: absent, `[]`, one or two words.
fn image_argv(i: u8, words: &[&str]) -> Option<Vec<String>> {
    match i {
        0 => None,
        1 => Some(vec![]),
        n => Some(words.iter().take(n as usize - 1).map(|w| w.to_string()).collect()),
    }
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 512, ..ProptestConfig::default() })]

    /// B-22: Docker's merge of a create request with the image config: an
    /// entrypoint override replaces the image entrypoint (`""` resets it to
    /// nothing, never `[""]`) and drops the image cmd unless a cmd is given;
    /// with neither an entrypoint nor a cmd the create fails.
    #[test]
    fn b22_prop_entrypoint_reset_and_missing_command(ie in 0u8..4, ic in 0u8..4, ep in 0u8..5, cmd in 0u8..5) {
        let (image_ep, image_cmd) = (image_argv(ie, &["/ep", "-x"]), image_argv(ic, &["c1", "c2"]));
        let (o_ep, o_cmd) = (argv(ep, &["e1", "e2"]), argv(cmd, &["a1", "a2"]));
        // An entrypoint override of `[]` or `[""]` (`--entrypoint ""`) is a reset.
        let want_ep: Vec<String> = match &o_ep {
            None => image_ep.clone().unwrap_or_default(),
            Some(e) if e.is_empty() || e == &[""] => vec![],
            Some(e) => e.clone(),
        };
        let want_cmd: Vec<String> = if o_cmd.as_ref().is_some_and(|c| !c.is_empty()) {
            o_cmd.clone().unwrap()
        } else if o_ep.is_some() {
            vec![]
        } else {
            image_cmd.clone().unwrap_or_default()
        };
        let got = resolve_command(image_ep.as_ref(), image_cmd.as_ref(), o_ep.clone(), o_cmd.clone());
        let ctx = format!("image ep {:?} cmd {:?}, request ep {:?} cmd {:?}", image_ep, image_cmd, o_ep, o_cmd);
        if want_ep.is_empty() && want_cmd.is_empty() {
            let err = got.err().map(|e| e.to_string());
            prop_assert_eq!(err.as_deref(), Some("no command specified"), "{}", ctx);
        } else {
            let (e, c) = got.map_err(|e| TestCaseError::fail(format!("{}: {}", ctx, e)))?;
            prop_assert!(e != [""], "{}", ctx);
            prop_assert_eq!((e, c), (want_ep, want_cmd), "{}", ctx);
        }
    }
}

#[test]
fn b22_example_entrypoint_reset() {
    let ep = Some(vec!["/docker-entrypoint.sh".to_string()]);
    let cmd = Some(vec!["nginx".to_string()]);
    assert_eq!(resolve_command(ep.as_ref(), cmd.as_ref(), Some(vec![String::new()]), Some(vec!["ls".into()])).unwrap(), (vec![], vec!["ls".to_string()]));
    assert_eq!(resolve_command(ep.as_ref(), cmd.as_ref(), Some(vec![String::new()]), None).unwrap_err().to_string(), "no command specified");
}

// ---------------------------------------------------------------------------
// B-24: --mount errors, in Docker's order

proptest! {
    #![proptest_config(ProptestConfig { cases: 512, ..ProptestConfig::default() })]

    /// B-24: an unknown type is reported first ("mount type unknown"), then an
    /// empty target, then (bind) an empty source, then a missing bind source;
    /// key order and the key aliases do not matter.
    #[test]
    fn b24_prop_mount_errors_follow_dockers_order(
        kind in proptest::option::of(select(&["bind", "volume", "tmpfs", "foo", "npipe", "cluster", "image2"][..])),
        target in proptest::option::of((select(&["target", "destination", "dst"][..]), select(&["", "/t", "/data/x"][..]))),
        source in proptest::option::of((select(&["source", "src"][..]), 0usize..4)),
        readonly in any::<bool>(),
        order in any::<u64>(),
    ) {
        let k = kind.unwrap_or("volume");
        // Sources that make sense for the type: tmpfs takes none.
        let src_val = |i: usize| -> &str {
            match k {
                "bind" => ["", "/tmp", "/nonexistent-fast-docker-pbt", "/"][i],
                "volume" => ["", "vol1", "data", "vol1"][i],
                _ => ["", "x", "/tmp", "y"][i],
            }
        };
        let source = source.filter(|_| k != "tmpfs");
        let mut parts: Vec<String> = Vec::new();
        if let Some(k) = kind { parts.push(format!("type={}", k)); }
        if let Some((key, v)) = target { parts.push(format!("{}={}", key, v)); }
        if let Some((key, i)) = source { parts.push(format!("{}={}", key, src_val(i))); }
        if readonly { parts.push("readonly".into()); }
        prop_assume!(!parts.is_empty());
        let n = parts.len();
        parts.rotate_left((order % n as u64) as usize);
        if order & 1 == 1 { parts.reverse(); }
        let spec = parts.join(",");
        let tgt = target.map(|t| t.1).unwrap_or("");
        let src = source.map(|s| src_val(s.1)).unwrap_or("");
        let expected: std::result::Result<&str, String> = if !["bind", "volume", "tmpfs"].contains(&k) {
            Err(format!("invalid mount config for type \"{}\": mount type unknown", k))
        } else if tgt.is_empty() {
            Err(format!("invalid mount config for type \"{}\": field Target must not be empty", k))
        } else if k == "bind" && src.is_empty() {
            Err("invalid mount config for type \"bind\": field Source must not be empty".into())
        } else if k == "bind" && !Path::new(src).exists() {
            Err(format!("invalid mount config for type \"bind\": bind source path does not exist: {}", src))
        } else {
            Ok(tgt)
        };
        let got = parse_mount(&spec).map(|m| m.destination).map_err(|e| e.to_string());
        prop_assert_eq!(got.as_deref().map_err(String::as_str), expected.as_deref().map_err(String::as_str), "{}", spec);
    }
}

#[test]
fn b24_example_unknown_type_without_target() {
    assert_eq!(parse_mount("type=foo,source=/x").unwrap_err().to_string(), "invalid mount config for type \"foo\": mount type unknown");
    assert_eq!(parse_mount("type=bind,target=/x").unwrap_err().to_string(), "invalid mount config for type \"bind\": field Source must not be empty");
}

// ---------------------------------------------------------------------------
// C-05: CpusetMems is checked against the online memory nodes

/// Docker's list syntax (parsers.ParseUintList) for well-formed lists.
fn nodes_of(list: &str) -> BTreeSet<u32> {
    let mut out = BTreeSet::new();
    for part in list.split(',') {
        match part.split_once('-') {
            Some((a, b)) => out.extend(a.parse::<u32>().unwrap()..=b.parse::<u32>().unwrap()),
            None => {
                out.insert(part.parse::<u32>().unwrap());
            }
        }
    }
    out
}

/// Well-formed lists over nodes 0..6: singletons and ascending ranges.
fn mems_list() -> impl Strategy<Value = String> {
    proptest::collection::vec((0u32..6, 0u32..3, any::<bool>()), 1..4).prop_map(|parts| {
        parts.iter().map(|(a, len, range)| if *range { format!("{}-{}", a, a + len) } else { a.to_string() }).collect::<Vec<_>>().join(",")
    })
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 256, ..ProptestConfig::default() })]

    /// C-05: CpusetMems is kept, and a create asking for a memory node that is
    /// not online fails with dockerd's message.
    #[test]
    fn c05_prop_unavailable_memory_nodes_are_rejected(list in mems_list()) {
        let available = crate::cgroup::available_mems();
        let have = nodes_of(&available);
        let b = json!({"Image": "alpine", "HostConfig": {"CpusetMems": list}});
        let expected: Vec<String> = if nodes_of(&list).is_subset(&have) {
            vec![]
        } else {
            vec![format!("Requested memory nodes are not available - requested {}, available: {}", list, available)]
        };
        let r = api_create(&b);
        outcome_is(&r, &expected)?;
        if let Ok(o) = r {
            prop_assert_eq!(o.spec.cpuset_mems, list);
        }
    }

    /// C-05 (residual): dockerd rejects a CpusetMems value that is not a valid
    /// list ("Invalid value X for cpuset mems"); fast-docker parses it to no nodes and
    /// accepts it. Counterexample: `{"CpusetMems": "3-1"}` is accepted.
    #[test]
    #[ignore = "fails at HEAD: malformed CpusetMems (\"3-1\", \"a\", \"0,,1\") is accepted"]
    fn c05_prop_malformed_memory_node_lists_are_rejected(list in select(&["3-1", "a", "0,,1", " 0", "0-", "-1", "0-a", ","][..])) {
        let b = json!({"Image": "alpine", "HostConfig": {"CpusetMems": list}});
        let r = api_create(&b).map(|_| ());
        prop_assert_eq!(r.map_err(|e| e.to_string()), Err(format!("Invalid value {} for cpuset mems", list)));
    }
}

#[test]
fn c05_example_unavailable_node() {
    let available = crate::cgroup::available_mems();
    let e = api_create(&json!({"Image": "a", "HostConfig": {"CpusetMems": "4095"}})).map(|_| ()).unwrap_err();
    assert_eq!(e.to_string(), format!("Requested memory nodes are not available - requested 4095, available: {}", available));
}

// ---------------------------------------------------------------------------
// C-06: blkio weight range and the cgroup v2 io settings

/// runc's ConvertBlkIOToIOWeightValue.
fn runc_io_weight(w: u64) -> u64 {
    if w == 0 { 0 } else { 1 + (w - 10) * 9999 / 990 }
}

/// Character devices every Linux host has, with their numbers.
const DEVICES: &[(&str, &str)] = &[("/dev/null", "1:3"), ("/dev/zero", "1:5"), ("/dev/full", "1:7"), ("/dev/urandom", "1:9")];

fn tmp_cgroup() -> PathBuf {
    let d = std::env::temp_dir().join(format!("fast-docker-pbt-cg-{}", util::random_id()));
    fs::create_dir_all(&d).unwrap();
    d
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 256, ..ProptestConfig::default() })]

    /// C-06: a BlkioWeight outside 10..=1000 (0 = unset) is rejected with
    /// dockerd's message; an accepted one is kept.
    #[test]
    fn c06_prop_blkio_weight_range(w in prop_oneof![0u64..1200, select(vec![0u64, 1, 9, 10, 11, 999, 1000, 1001, 65535])]) {
        let b = json!({"Image": "alpine", "HostConfig": {"BlkioWeight": w}});
        let expected: Vec<String> = if w == 0 || (10..=1000).contains(&w) { vec![] } else { vec!["Range of blkio weight is from 10 to 1000".into()] };
        let r = api_create(&b);
        outcome_is(&r, &expected)?;
        if let Ok(o) = r {
            prop_assert_eq!(o.spec.blkio_weight as u64, w);
        }
    }

    /// C-06: blkio settings reach the cgroup v2 io controller as runc writes
    /// them: io.weight "default N" with runc's conversion; per-device weights
    /// and bps/iops limits as "MAJ:MIN ..." lines whose effect (the kernel
    /// applies key=value pairs in order) is the last value given per key.
    #[test]
    fn c06_prop_blkio_settings_are_written_to_the_io_controller(
        weight in prop_oneof![Just(0u16), 10u16..=1000],
        dev in 0..DEVICES.len(),
        weights in proptest::collection::vec(10u64..=1000, 0..3),
        limits in proptest::collection::vec((0usize..4, 0u64..1_000_000_000), 0..6),
    ) {
        let (path, num) = DEVICES[dev];
        let mut spec = Spec { blkio_weight: weight, ..Default::default() };
        spec.blkio_weight_device = weights.iter().map(|w| json!({"Path": path, "Weight": w})).collect();
        let keys = ["rbps", "wbps", "riops", "wiops"];
        for (k, rate) in &limits {
            let entry = json!({"Path": path, "Rate": rate});
            match *k { 0 => spec.blkio_read_bps.push(entry), 1 => spec.blkio_write_bps.push(entry), 2 => spec.blkio_read_iops.push(entry), _ => spec.blkio_write_iops.push(entry) }
        }
        let dir = tmp_cgroup();
        crate::cgroup::apply(&dir, &spec).unwrap();
        let io_weight = fs::read_to_string(dir.join("io.weight")).ok();
        let io_max = fs::read_to_string(dir.join("io.max")).ok();
        fs::remove_dir_all(&dir).unwrap();
        // io.weight: the last write is the device line when there is one.
        let want_weight = match weights.last() {
            Some(w) => Some(format!("{} {}", num, runc_io_weight(*w))),
            None if weight > 0 => Some(format!("default {}", runc_io_weight(weight as u64))),
            None => None,
        };
        prop_assert_eq!(io_weight, want_weight);
        if weight > 0 {
            let v = runc_io_weight(weight as u64);
            prop_assert!((1..=10000).contains(&v));
        }
        // io.max: one device, so one line; its effect is the last rate per key.
        let mut want: BTreeMap<String, u64> = BTreeMap::new();
        for (k, r) in &limits {
            want.insert(keys[*k].to_string(), *r);
        }
        match io_max {
            None => prop_assert!(want.is_empty(), "no io.max, want {:?}", want),
            Some(line) => {
                let mut it = line.split_whitespace();
                prop_assert_eq!(it.next(), Some(num), "{}", line);
                let mut got: BTreeMap<String, u64> = BTreeMap::new();
                for kv in it {
                    let (k, v) = kv.split_once('=').unwrap();
                    got.insert(k.to_string(), v.parse().unwrap());
                }
                prop_assert_eq!(&got, &want, "{}", line);
            }
        }
    }
}

#[test]
fn c06_example_weight_5_and_io_weight_endpoints() {
    let e = api_create(&json!({"Image": "a", "HostConfig": {"BlkioWeight": 5}})).map(|_| ()).unwrap_err();
    assert_eq!(e.to_string(), "Range of blkio weight is from 10 to 1000");
    let dir = tmp_cgroup();
    crate::cgroup::apply(&dir, &Spec { blkio_weight: 1000, ..Default::default() }).unwrap();
    assert_eq!(fs::read_to_string(dir.join("io.weight")).unwrap(), "default 10000");
    crate::cgroup::apply(&dir, &Spec { blkio_weight: 10, ..Default::default() }).unwrap();
    assert_eq!(fs::read_to_string(dir.join("io.weight")).unwrap(), "default 1");
    fs::remove_dir_all(&dir).unwrap();
}

// ---------------------------------------------------------------------------
// C-07: real-time CPU limits are refused on cgroup v2

proptest! {
    #![proptest_config(ProptestConfig { cases: 256, ..ProptestConfig::default() })]

    /// C-07: a create with a non-zero CpuRealtimePeriod or CpuRealtimeRuntime
    /// fails (400) with dockerd's message; zero, null or absent is accepted.
    #[test]
    fn c07_prop_realtime_cpu_limits_are_rejected(
        period in proptest::option::of(prop_oneof![Just(Value::Null), select(vec![0i64, 1, -1, 1_000_000, i64::MAX, i64::MIN]).prop_map(|v| json!(v)), any::<i64>().prop_map(|v| json!(v))]),
        runtime in proptest::option::of(prop_oneof![Just(Value::Null), select(vec![0i64, 1, -1, 950_000, i64::MAX, i64::MIN]).prop_map(|v| json!(v))]),
    ) {
        let mut b = json!({"Image": "alpine", "HostConfig": {}});
        if let Some(p) = &period { b["HostConfig"]["CpuRealtimePeriod"] = p.clone(); }
        if let Some(r) = &runtime { b["HostConfig"]["CpuRealtimeRuntime"] = r.clone(); }
        let nonzero = |v: &Option<Value>| v.as_ref().and_then(Value::as_i64).is_some_and(|v| v != 0);
        let expected: Vec<String> = if nonzero(&period) || nonzero(&runtime) { vec!["kernel does not support CPU real-time scheduler".into()] } else { vec![] };
        outcome_is(&api_create(&b), &expected)?;
    }
}

#[test]
fn c07_example_realtime_runtime() {
    let e = api_create(&json!({"Image": "a", "HostConfig": {"CpuRealtimeRuntime": 950000}})).map(|_| ()).unwrap_err();
    assert_eq!(e.to_string(), "kernel does not support CPU real-time scheduler");
}

// ---------------------------------------------------------------------------
// C-09: device cgroup rules, device requests and annotations reach inspect

/// `send_empty`: whether empty lists are sent as `[]` rather than left out.
fn c09_inspect_round_trip(rules: &[String], requests: &[Value], annotations: &BTreeMap<String, String>, send_empty: bool) {
    let mut hc = json!({});
    if !rules.is_empty() || send_empty {
        hc["DeviceCgroupRules"] = json!(rules);
    }
    if !requests.is_empty() || send_empty {
        hc["DeviceRequests"] = json!(requests);
    }
    if !annotations.is_empty() {
        hc["Annotations"] = json!(annotations);
    }
    let b = json!({"Image": "alpine", "HostConfig": hc});
    let o = api_create(&b).unwrap();
    let c = Container { id: format!("{:064x}", 7), name: "c".into(), spec: o.spec, ..Default::default() };
    let v = crate::inspect::container(&c);
    let h = &v["HostConfig"];
    let list_or_null = |l: Value| if l.as_array().is_some_and(|a| a.is_empty()) { Value::Null } else { l };
    assert_eq!(h["DeviceCgroupRules"], list_or_null(json!(rules)), "{}", b);
    assert_eq!(h["DeviceRequests"], list_or_null(json!(requests)), "{}", b);
    if annotations.is_empty() {
        assert!(h.get("Annotations").is_none(), "{}", h);
    } else {
        assert_eq!(h["Annotations"], json!(annotations), "{}", b);
    }
}

/// C-09: inspect shows the DeviceCgroupRules, DeviceRequests and Annotations a
/// create asked for: an empty list as null, no annotations as no field.
#[test]
fn c09_prop_inspect_echoes_device_rules_requests_and_annotations() {
    isolated_store_case("ops::bug_pbt::c09_prop_inspect_echoes_device_rules_requests_and_annotations", || {
        let rule = select(&["c 1:3 rwm", "b 8:* r", "a *:* m", "c 10:200 rw"][..]).prop_map(String::from);
        let request = (select(&["", "nvidia", "cdi"][..]), -1i64..3, proptest::collection::vec(select(&["gpu", "compute", "utility"][..]), 0..3))
            .prop_map(|(d, n, caps)| json!({"Driver": d, "Count": n, "DeviceIDs": null, "Capabilities": [caps], "Options": {}}));
        let key = select(&["a", "com.example/key", "io.kubernetes.cri.x", "k.v/w"][..]).prop_map(String::from);
        let strategy = (proptest::collection::vec(rule, 0..3), proptest::collection::vec(request, 0..3), proptest::collection::btree_map(key, "[a-z0-9 ]{0,6}", 0..4), any::<bool>());
        let mut runner = proptest::test_runner::TestRunner::new(ProptestConfig { cases: 128, ..ProptestConfig::default() });
        runner
            .run(&strategy, |(rules, requests, annotations, send_empty)| {
                c09_inspect_round_trip(&rules, &requests, &annotations, send_empty);
                Ok(())
            })
            .unwrap();
    });
}

#[test]
fn c09_example_device_cgroup_rule() {
    isolated_store_case("ops::bug_pbt::c09_example_device_cgroup_rule", || {
        c09_inspect_round_trip(&["c 1:3 rwm".to_string()], &[], &BTreeMap::from([("com.example/a".to_string(), "b".to_string())]), false);
        c09_inspect_round_trip(&[], &[], &BTreeMap::new(), true);
    });
}

// ---------------------------------------------------------------------------
// B-17: `update --pids-limit` with 0 or -1 lifts the limit

/// Applies `updates` (API body or `fast-docker update` flag) to a container created
/// with --pids-limit 7, writing its cgroup settings to a scratch directory as a
/// running container's update does; returns pids.max after each update.
fn b17_pids_max_after(updates: &[(bool, i64)]) -> Vec<String> {
    let dir = tmp_cgroup();
    let mut spec = Spec { pids_limit: 7, ..Default::default() };
    crate::cgroup::apply(&dir, &spec).unwrap();
    let mut out = Vec::new();
    for (api, v) in updates {
        let u = if *api {
            api::update_from_api(&json!({"PidsLimit": v}))
        } else {
            // `fast-docker update --pids-limit v` passes the flag's value through.
            Update { pids_limit: Some(*v), ..Default::default() }
        };
        update_spec(&mut spec, &u).unwrap();
        crate::cgroup::apply(&dir, &spec).unwrap();
        out.push(fs::read_to_string(dir.join("pids.max")).unwrap());
    }
    fs::remove_dir_all(&dir).unwrap();
    out
}

fn b17_check(updates: &[(bool, i64)]) -> std::result::Result<(), TestCaseError> {
    let got = b17_pids_max_after(updates);
    for (i, (_, v)) in updates.iter().enumerate() {
        // Engine API: PidsLimit "0 or -1 for unlimited".
        let want = if *v <= 0 { "max".to_string() } else { v.to_string() };
        prop_assert_eq!(&got[i], &want, "after {:?}", &updates[..=i]);
    }
    Ok(())
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 256, ..ProptestConfig::default() })]

    /// B-17: after any sequence of updates, pids.max is `max` when the last
    /// PidsLimit was 0 or negative and n when it was n > 0. API bodies take
    /// every value; the CLI draws 0-or-less from negative values only (see the
    /// next property for `--pids-limit 0`).
    #[test]
    fn b17_prop_update_pids_limit_zero_or_negative_lifts_the_limit(
        updates in proptest::collection::vec(prop_oneof![
            select(vec![-5i64, -1, 0, 1, 7, 100_000]).prop_map(|v| (true, v)),
            select(vec![-5i64, -1, 3, 100_000]).prop_map(|v| (false, v)),
        ], 1..6),
    ) {
        b17_check(&updates)?;
    }

    /// B-17 (residual): `fast-docker update --pids-limit 0` stores 0, which
    /// cgroup::apply treats as "leave pids.max alone", so the old limit stays;
    /// the docker CLI sends 0 and dockerd lifts the limit. Counterexample:
    /// --pids-limit 7, then `fast-docker update --pids-limit 0`: pids.max stays 7.
    #[test]
    #[ignore = "fails at HEAD: fast-docker update --pids-limit 0 keeps the old limit"]
    fn b17_prop_cli_update_pids_limit_zero_lifts_the_limit(
        updates in proptest::collection::vec(select(vec![-1i64, 0, 5]).prop_map(|v| (false, v)), 1..5),
    ) {
        b17_check(&updates)?;
    }
}

#[test]
fn b17_example_api_minus_one_then_zero() {
    assert_eq!(b17_pids_max_after(&[(true, -1), (true, 9), (true, 0)]), ["max", "9", "max"]);
}
