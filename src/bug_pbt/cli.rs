//! Property tests for past bugs in `fast-docker run/create` (tests/bug_pbt/bugs/*.json).
//! The main property is CLI/API agreement: for a generated set of `docker run`
//! flags, `fast-docker run` (clap -> `create_opts` -> `validate_create`) and the Engine
//! API (the body the docker CLI sends for the same flags -> `create_opts_from_api`
//! -> `validate_create`) must accept or reject alike, with the same message,
//! the same request and the same warnings. The docker CLI's translation of
//! flags into a body, and its client-side checks, are modelled here from the
//! docker CLI (opts/*.go), not taken from fast-docker.

use super::*;
use crate::api;
use proptest::prelude::*;
use proptest::sample::select;
use std::collections::BTreeSet;

// ---------------------------------------------------------------------------
// Flag sets and the docker CLI model

#[derive(Debug, Clone, Default)]
struct Flags {
    workdir: Option<&'static str>,
    runtime: Option<&'static str>,
    publish: Vec<&'static str>,
    publish_all: bool,
    network: Option<&'static str>,
    restart: Option<&'static str>,
    rm: bool,
    oom_kill_disable: bool,
    swappiness: Option<i64>,
    cap_add: Vec<&'static str>,
    cap_drop: Vec<&'static str>,
    cpuset_mems: Option<&'static str>,
    blkio_weight: Option<u16>,
    weight_device: Vec<&'static str>,
    /// (0 read-bps, 1 write-bps, 2 read-iops, 3 write-iops, value)
    throttle: Vec<(usize, &'static str)>,
    cgroup_rules: Vec<&'static str>,
    annotations: Vec<&'static str>,
    links: Vec<&'static str>,
    link_local: Vec<&'static str>,
}

const THROTTLE_FLAGS: [&str; 4] = ["--device-read-bps", "--device-write-bps", "--device-read-iops", "--device-write-iops"];
const THROTTLE_KEYS: [&str; 4] = ["BlkioDeviceReadBps", "BlkioDeviceWriteBps", "BlkioDeviceReadIOps", "BlkioDeviceWriteIOps"];

impl Flags {
    /// `fast-docker run` arguments (`--flag=value`, so negative numbers parse).
    fn argv(&self) -> Vec<String> {
        let mut a: Vec<String> = Vec::new();
        let mut kv = |k: &str, v: &str| a.push(format!("{}={}", k, v));
        if let Some(w) = self.workdir { kv("--workdir", w); }
        if let Some(r) = self.runtime { kv("--runtime", r); }
        self.publish.iter().for_each(|p| kv("--publish", p));
        if let Some(n) = self.network { kv("--network", n); }
        if let Some(r) = self.restart { kv("--restart", r); }
        if let Some(s) = self.swappiness { kv("--memory-swappiness", &s.to_string()); }
        self.cap_add.iter().for_each(|c| kv("--cap-add", c));
        self.cap_drop.iter().for_each(|c| kv("--cap-drop", c));
        if let Some(m) = self.cpuset_mems { kv("--cpuset-mems", m); }
        if let Some(w) = self.blkio_weight { kv("--blkio-weight", &w.to_string()); }
        self.weight_device.iter().for_each(|d| kv("--blkio-weight-device", d));
        self.throttle.iter().for_each(|(k, d)| kv(THROTTLE_FLAGS[*k], d));
        self.cgroup_rules.iter().for_each(|r| kv("--device-cgroup-rule", r));
        self.annotations.iter().for_each(|x| kv("--annotation", x));
        self.links.iter().for_each(|l| kv("--link", l));
        self.link_local.iter().for_each(|l| kv("--link-local-ip", l));
        if self.publish_all { a.push("--publish-all".into()); }
        if self.rm { a.push("--rm".into()); }
        if self.oom_kill_disable { a.push("--oom-kill-disable".into()); }
        a.extend(["alpine".to_string(), "true".to_string()]);
        a
    }

    /// The `POST /containers/create` body the docker CLI (29) sends for these
    /// flags, or the error it prints without contacting the daemon (when
    /// several flags are bad, it reports one of them).
    fn docker_body(&self) -> std::result::Result<Value, Vec<String>> {
        let mut client_errors: Vec<String> = Vec::new();
        let mut hc = json!({});
        hc["Runtime"] = json!(self.runtime.unwrap_or(""));
        let mut bindings = serde_json::Map::new();
        let mut exposed = serde_json::Map::new();
        for p in &self.publish {
            let (body, proto) = p.split_once('/').unwrap_or((p, "tcp"));
            let parts: Vec<&str> = body.split(':').collect();
            let (ip, hp, cp) = match parts[..] {
                [cp] => ("", "", cp),
                [hp, cp] => ("", hp, cp),
                [ip, hp, cp] => (ip, hp, cp),
                _ => unreachable!(),
            };
            let key = format!("{}/{}", cp, proto);
            exposed.insert(key.clone(), json!({}));
            bindings.entry(key).or_insert_with(|| json!([])).as_array_mut().unwrap().push(json!({"HostIp": ip, "HostPort": hp}));
        }
        hc["PortBindings"] = Value::Object(bindings);
        hc["PublishAllPorts"] = json!(self.publish_all);
        hc["NetworkMode"] = json!(self.network.unwrap_or("default"));
        hc["AutoRemove"] = json!(self.rm);
        let (name, count) = match self.restart {
            None => ("", 0),
            Some(r) => match r.split_once(':') {
                Some((n, c)) => (n, c.parse().unwrap()),
                None => (r, 0),
            },
        };
        hc["RestartPolicy"] = json!({"Name": name, "MaximumRetryCount": count});
        // opts.RestartPolicy.IsNone: "" or "no".
        if self.rm && !matches!(name, "" | "no") {
            client_errors.push("conflicting options: cannot specify both --restart and --rm".into());
        }
        hc["OomKillDisable"] = json!(self.oom_kill_disable);
        // -1 is the flag's default and means "not set".
        if let Some(s) = self.swappiness.filter(|s| *s != -1) {
            hc["MemorySwappiness"] = json!(s);
        }
        hc["CapAdd"] = json!(docker_caps(&self.cap_add));
        hc["CapDrop"] = json!(docker_caps(&self.cap_drop));
        hc["CpusetMems"] = json!(self.cpuset_mems.unwrap_or(""));
        hc["BlkioWeight"] = json!(self.blkio_weight.unwrap_or(0));
        let mut weights = Vec::new();
        for d in &self.weight_device {
            match docker_weight_device(d) {
                Ok(v) => weights.push(v),
                Err(e) => client_errors.push(e),
            }
        }
        hc["BlkioWeightDevice"] = json!(weights);
        for (k, key) in THROTTLE_KEYS.iter().enumerate() {
            let mut list = Vec::new();
            for (_, d) in self.throttle.iter().filter(|(j, _)| *j == k) {
                match docker_throttle_device(d, k < 2) {
                    Ok(v) => list.push(v),
                    Err(e) => client_errors.push(e),
                }
            }
            hc[*key] = json!(list);
        }
        for r in &self.cgroup_rules {
            if !docker_cgroup_rule_ok(r) {
                client_errors.push(format!("invalid device cgroup format '{}'", r));
            }
        }
        hc["DeviceCgroupRules"] = json!(self.cgroup_rules);
        let annotations: BTreeMap<&str, &str> = self.annotations.iter().map(|a| a.split_once('=').unwrap_or((a, ""))).collect();
        if !annotations.is_empty() {
            hc["Annotations"] = json!(annotations);
        }
        hc["Links"] = json!(self.links);
        let mut b = json!({"Image": "alpine", "Cmd": ["true"], "ExposedPorts": exposed, "HostConfig": hc});
        if let Some(w) = self.workdir {
            b["WorkingDir"] = json!(w);
        }
        if let Some(n) = self.network.filter(|_| !self.link_local.is_empty()) {
            b["NetworkingConfig"] = json!({"EndpointsConfig": {n: {"IPAMConfig": {"LinkLocalIPs": self.link_local}}}});
        }
        if client_errors.is_empty() { Ok(b) } else { Err(client_errors) }
    }
}

/// docker CLI NormalizeCapability + sorted, de-duplicated.
fn docker_caps(list: &[&str]) -> Vec<String> {
    let set: BTreeSet<String> = list
        .iter()
        .map(|c| c.to_ascii_uppercase())
        .map(|c| if c == "ALL" || c.starts_with("CAP_") { c } else { format!("CAP_{}", c) })
        .collect();
    set.into_iter().collect()
}


/// docker CLI opts.ValidateWeightDevice.
fn docker_weight_device(val: &str) -> std::result::Result<Value, String> {
    let Some((path, w)) = val.split_once(':').filter(|(k, _)| !k.is_empty()) else { return Err(format!("bad format: {}", val)) };
    if !path.starts_with("/dev/") {
        return Err(format!("bad format for device path: {}", val));
    }
    // strconv.ParseUint(v, 10, 16): decimal digits only.
    let weight = Some(w).filter(|w| !w.is_empty() && w.bytes().all(|b| b.is_ascii_digit())).and_then(|w| w.parse::<u16>().ok());
    match weight {
        Some(n) if n == 0 || (10..=1000).contains(&n) => Ok(json!({"Path": path, "Weight": n})),
        _ => Err(format!("invalid weight for device: {}", val)),
    }
}

/// Rates (bytes per second for bps, per docker's units.RAMInBytes) of the
/// values the generator uses; None = rejected.
const RATES: &[(&str, Option<u64>, Option<u64>)] = &[
    // (value, as bps, as iops)
    ("1024", Some(1024), Some(1024)),
    ("1mb", Some(1 << 20), None),
    ("10k", Some(10 << 10), None),
    ("2G", Some(2 << 30), None),
    ("1.5m", Some(1_572_864), None),
    ("0", Some(0), Some(0)),
    ("abc", None, None),
    ("-1", None, None),
    ("100", Some(100), Some(100)),
];

/// docker CLI opts.ValidateThrottleBpsDevice / ValidateThrottleIOpsDevice.
fn docker_throttle_device(val: &str, bps: bool) -> std::result::Result<Value, String> {
    let Some((path, v)) = val.split_once(':').filter(|(k, _)| !k.is_empty()) else { return Err(format!("bad format: {}", val)) };
    if !path.starts_with("/dev/") {
        return Err(format!("bad format for device path: {}", val));
    }
    let rate = RATES.iter().find(|r| r.0 == v).and_then(|r| if bps { r.1 } else { r.2 });
    match rate {
        Some(r) => Ok(json!({"Path": path, "Rate": r})),
        None if bps => Err(format!("invalid rate for device: {}. The correct format is <device-path>:<number>[<unit>]. Number must be a positive integer. Unit is optional and can be kb, mb, or gb", val)),
        None => Err(format!("invalid rate for device: {}. The correct format is <device-path>:<number>. Number must be a positive integer", val)),
    }
}

/// docker CLI ValidateDeviceCgroupRule: `^([acb]) ([0-9]+|\*):([0-9]+|\*) ([rwm]{1,3})$`.
fn docker_cgroup_rule_ok(r: &str) -> bool {
    let num = |s: &str| s == "*" || (!s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()));
    let parts: Vec<&str> = r.split(' ').collect();
    let [t, dev, access] = parts[..] else { return false };
    matches!(t, "a" | "b" | "c")
        && dev.split_once(':').is_some_and(|(a, b)| num(a) && num(b))
        && (1..=3).contains(&access.len())
        && access.bytes().all(|b| matches!(b, b'r' | b'w' | b'm'))
}

// ---------------------------------------------------------------------------
// The two front ends

fn parse_run(argv: &[String]) -> CreateArgs {
    let full = ["fast-docker", "run"].iter().map(|s| s.to_string()).chain(argv.iter().cloned());
    match Cli::try_parse_from(full).map_err(|e| e.to_string()).unwrap().cmd {
        Cmd::Run(a) => a,
        _ => unreachable!(),
    }
}

fn cli_create(f: &Flags) -> Result<CreateOpts> {
    let o = create_opts(&parse_run(&f.argv()))?;
    ops::validate_create(&o)?;
    Ok(o)
}

fn api_create(body: &Value) -> Result<CreateOpts> {
    let o = api::create_opts_from_api(None, body, None)?;
    ops::validate_create(&o)?;
    Ok(o)
}

/// What a create request means, in a form both front ends must agree on.
#[derive(Debug, PartialEq)]
struct Meaning {
    image: String,
    cmd: Option<Vec<String>>,
    workdir: Option<String>,
    runtime: String,
    network: String,
    ports: Vec<(String, u16, u16, String)>,
    publish_all: bool,
    restart: (String, i64),
    auto_remove: bool,
    oom_kill_disable: Option<bool>,
    memory_swappiness: Option<i64>,
    cap_add: Vec<String>,
    cap_drop: Vec<String>,
    cpuset_mems: String,
    blkio_weight: u16,
    blkio: Vec<Vec<Value>>,
    device_cgroup_rules: Vec<String>,
    annotations: BTreeMap<String, String>,
    links: Vec<(String, String)>,
    link_local_ips: Vec<String>,
    warnings: Vec<&'static str>,
}

fn meaning(o: &CreateOpts) -> Meaning {
    let s = &o.spec;
    let mut ports: Vec<(String, u16, u16, String)> = o.publish.iter().flat_map(|p| network::parse_publish(p).unwrap()).map(|b| (b.host_ip, b.host_port, b.container_port, b.proto)).collect();
    ports.sort();
    Meaning {
        image: s.image.clone(),
        cmd: o.cmd.clone(),
        workdir: o.workdir.clone().filter(|w| !w.is_empty()),
        runtime: o.runtime.clone(),
        network: match s.network.as_str() {
            "" | "default" => network::DEFAULT_NETWORK.to_string(),
            n => n.to_string(),
        },
        ports,
        publish_all: s.publish_all,
        restart: (if s.restart_policy.is_empty() { "no".into() } else { s.restart_policy.clone() }, s.restart_max),
        auto_remove: s.auto_remove,
        oom_kill_disable: o.oom_kill_disable,
        memory_swappiness: o.memory_swappiness,
        cap_add: s.cap_add.clone(),
        cap_drop: s.cap_drop.clone(),
        cpuset_mems: s.cpuset_mems.clone(),
        blkio_weight: s.blkio_weight,
        blkio: vec![s.blkio_weight_device.clone(), s.blkio_read_bps.clone(), s.blkio_write_bps.clone(), s.blkio_read_iops.clone(), s.blkio_write_iops.clone()],
        device_cgroup_rules: s.device_cgroup_rules.clone(),
        annotations: s.annotations.clone(),
        links: s.links.iter().map(|l| l.split_once(':').map(|(n, a)| (n.to_string(), a.to_string())).unwrap_or((l.clone(), l.clone()))).collect(),
        link_local_ips: s.link_local_ips.clone(),
        warnings: ops::create_warnings(o),
    }
}

const SWAPPINESS_WARNING: &str = "Your kernel does not support memory swappiness capabilities or the cgroup is not mounted. Memory swappiness discarded.";
const OOM_WARNING: &str = "Your kernel does not support OomKillDisable. OomKillDisable discarded.";
const LINK_WARNING: &str = "Links on the default bridge network are deprecated and will be removed in a future release. Use a custom network instead.";

/// The warnings dockerd (cgroup v2) returns for these flags.
fn docker_warnings(f: &Flags) -> Vec<&'static str> {
    let mut w = Vec::new();
    if f.swappiness.is_some_and(|s| s >= 0) {
        w.push(SWAPPINESS_WARNING);
    }
    if f.oom_kill_disable {
        w.push(OOM_WARNING);
    }
    if !f.links.is_empty() && matches!(f.network.unwrap_or("default"), "default" | "bridge") {
        w.push(LINK_WARNING);
    }
    w
}

/// CLI/API agreement for one flag set (see the module comment).
fn check_parity(f: &Flags) -> std::result::Result<(), TestCaseError> {
    let cli = cli_create(f);
    match f.docker_body() {
        Err(client_errors) => {
            let e = cli.err().ok_or_else(|| TestCaseError::fail(format!("fast-docker accepted {:?}; the docker CLI refuses it with one of {:?}", f.argv(), client_errors)))?;
            prop_assert!(e.downcast_ref::<ClientError>().is_some(), "{:?}: {} is not a client-side error", f.argv(), e);
            prop_assert!(client_errors.contains(&e.to_string()), "{:?}: {:?}, docker CLI: {:?}", f.argv(), e.to_string(), client_errors);
        }
        Ok(body) => {
            let api = api_create(&body);
            match (&cli, &api) {
                (Ok(c), Ok(a)) => {
                    let (mc, ma) = (meaning(c), meaning(a));
                    prop_assert_eq!(&mc, &ma, "{:?}\nbody {}", f.argv(), body);
                    prop_assert_eq!(&mc.warnings, &docker_warnings(f), "{:?}", f.argv());
                }
                (Err(c), Err(a)) => {
                    prop_assert_eq!(c.to_string(), a.to_string(), "{:?}\nbody {}", f.argv(), body);
                    prop_assert_eq!(api::status_of(c), api::status_of(a));
                }
                _ => prop_assert!(false, "{:?}: CLI {:?} but API {:?}\nbody {}", f.argv(), cli.as_ref().map(|_| ()).map_err(|e| e.to_string()), api.as_ref().map(|_| ()).map_err(|e| e.to_string()), body),
            }
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Generators

const WORKDIRS: &[&str] = &["", "/", "/srv", "/a/../b", "rel", "./x", " /x"];
const RUNTIMES: &[&str] = &["runc", "io.containerd.runc.v2", "fast-docker", "kata", "RUNC", "crun", ""];
const PUBLISH: &[&str] = &["80", "8080:80", "127.0.0.1:8081:81/udp", "53/udp"];
const NETWORKS: &[&str] = &["bridge", "default", "none", "host", "container:web", "container:", "containerweb", "mynet"];
const RESTARTS: &[&str] = &["no", "always", "unless-stopped", "on-failure", "on-failure:3", "bogus"];
const CAPS_ADD: &[&str] = &["net_admin", "NET_ADMIN", "cap_kill", "CAP_kill", "Sys_Time", "all", "ALL", ""];
const CAPS_DROP: &[&str] = &["mknod", "CAP_MKNOD", "chown", "setuid", "Chown"];
const MEMS: &[&str] = &["0", "0-1", "1", "0,1", "4095"];
const WEIGHT_DEVICES: &[&str] = &["/dev/sda:500", "/dev/sda:5", "/dev/sda:0", "/dev/sdb:1000", "/dev/sdb:1001", "sda:500", "/dev/sda", "/dev/sda:abc", "/dev/sda:65536", "/dev/sda:10"];
const THROTTLE_DEVICES: &[&str] = &["/dev/sda:1024", "/dev/sda:1mb", "/dev/sdb:10k", "/dev/sda:2G", "/dev/sda:1.5m", "/dev/sda:0", "/dev/sda:abc", "/dev/sda:-1", "sda:100", "/dev/sda", "/dev/sdb:100"];
const CGROUP_RULES: &[&str] = &["c 1:3 rwm", "a *:* m", "b 8:0 r", "c 1:3 rrr", "x 1:3 rwm", "c 1:3", "c 1:3 rwmx", "c1:3 rwm", "c *:3 w"];
const ANNOTATIONS: &[&str] = &["a=b", "com.example/k=v", "k", "x=y=z", "a=c"];
const LINKS: &[&str] = &["db", "db:alias", "cache:c"];

fn some_of(vals: &'static [&'static str], max: usize) -> impl Strategy<Value = Vec<&'static str>> {
    proptest::collection::vec(select(vals), 0..=max)
}

prop_compose! {
    fn base_flags()(
        workdir in proptest::option::of(select(WORKDIRS)),
        runtime in proptest::option::of(select(RUNTIMES)),
        publish in some_of(PUBLISH, 2),
        publish_all in any::<bool>(),
        network in proptest::option::of(select(NETWORKS)),
        restart in proptest::option::of(select(RESTARTS)),
        rm in any::<bool>(),
        oom_kill_disable in any::<bool>(),
        swappiness in proptest::option::of(prop_oneof![Just(-1i64), Just(0), Just(100), Just(101), 0i64..=100]),
        caps in (some_of(CAPS_ADD, 3), some_of(CAPS_DROP, 2)),
        cpuset_mems in proptest::option::of(select(MEMS)),
        blkio_weight in proptest::option::of(prop_oneof![Just(0u16), Just(5), Just(10), Just(1000), Just(1001), 0u16..1200]),
        devices in (some_of(WEIGHT_DEVICES, 2), proptest::collection::vec((0usize..4, select(THROTTLE_DEVICES)), 0..3), some_of(CGROUP_RULES, 2)),
        annotations in some_of(ANNOTATIONS, 3),
        links in some_of(LINKS, 2),
        link_local in some_of(&["169.254.1.1", "fe80::1"], 2),
    ) -> Flags {
        let link_local = if network == Some("mynet") { link_local } else { vec![] };
        Flags {
            workdir, runtime, publish, publish_all, network, restart, rm, oom_kill_disable, swappiness,
            cap_add: caps.0, cap_drop: caps.1, cpuset_mems, blkio_weight,
            weight_device: devices.0, throttle: devices.1, cgroup_rules: devices.2,
            annotations, links, link_local,
        }
    }
}

/// Flag sets mostly free of unrelated failures, so a property about one option
/// is decided by that option.
fn quiet(mut f: Flags) -> Flags {
    f.weight_device.retain(|d| docker_weight_device(d).is_ok());
    f.throttle.retain(|(k, d)| docker_throttle_device(d, *k < 2).is_ok());
    f.cgroup_rules.retain(|r| docker_cgroup_rule_ok(r));
    if f.rm {
        f.restart = None;
    }
    f
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 512, ..ProptestConfig::default() })]

    /// D-30, D-32, D-33 (and every create option): for any flag set, `fast-docker run`
    /// and the API given the docker CLI's body for the same flags agree on
    /// acceptance, error, request and warnings; client-side errors are the
    /// docker CLI's.
    #[test]
    fn d30_prop_cli_and_api_create_agree(f in base_flags()) {
        check_parity(&f)?;
    }

    /// D-22: a relative --workdir is refused by `fast-docker run` exactly as by the API.
    #[test]
    fn d22_prop_workdir_checked_like_the_api(f in base_flags(), w in select(WORKDIRS)) {
        let mut f = quiet(f);
        f.workdir = Some(w);
        check_parity(&f)?;
    }

    /// D-23: --runtime is validated (not dropped) by `fast-docker run`, as by the API.
    #[test]
    fn d23_prop_runtime_checked_like_the_api(f in base_flags(), r in select(RUNTIMES)) {
        let mut f = quiet(f);
        f.runtime = Some(r);
        f.workdir = None;
        check_parity(&f)?;
    }

    /// D-24: -p/-P with --network container:X is refused like the API does.
    #[test]
    fn d24_prop_publish_with_container_network_checked_like_the_api(
        f in base_flags(), n in select(NETWORKS), publish in some_of(PUBLISH, 2), all in any::<bool>(),
    ) {
        let mut f = quiet(f);
        (f.network, f.publish, f.publish_all, f.workdir, f.runtime) = (Some(n), publish, all, None, None);
        f.link_local.clear();
        check_parity(&f)?;
    }

    /// D-26: --rm with a restart policy other than "no" is the docker CLI's
    /// client-side error (ClientError, exact message); with "no" it is accepted.
    #[test]
    fn d26_prop_rm_with_restart_is_a_client_error(f in base_flags(), r in select(RESTARTS)) {
        let mut f = quiet(f);
        (f.rm, f.restart) = (true, Some(r));
        check_parity(&f)?;
    }

    /// D-26 (residual): the docker CLI treats `--restart ""` as no policy
    /// (RestartPolicy.IsNone), so `--rm --restart ""` is accepted. fast-docker refuses
    /// it. Counterexample: `fast-docker run --rm --restart= alpine true` fails with
    /// "conflicting options: cannot specify both --restart and --rm".
    #[test]
    #[ignore = "fails at HEAD: --rm --restart \"\" is refused"]
    fn d26_prop_rm_with_empty_restart_is_accepted(f in base_flags()) {
        let mut f = quiet(f);
        (f.rm, f.restart, f.workdir, f.runtime, f.cpuset_mems, f.blkio_weight) = (true, Some(""), None, None, None, None);
        prop_assert!(f.docker_body().is_ok());
        let r = cli_create(&f).map(|_| ()).map_err(|e| e.to_string());
        prop_assert_eq!(r, Ok(()), "{:?}", f.argv());
    }

    /// D-30: --oom-kill-disable is sent, not dropped: the same request field
    /// and the same "discarded" warning as the API.
    #[test]
    fn d30_prop_oom_kill_disable_like_the_api(f in base_flags(), oom in any::<bool>(), sw in proptest::option::of(-1i64..=101)) {
        let mut f = quiet(f);
        (f.oom_kill_disable, f.swappiness) = (oom, sw);
        check_parity(&f)?;
    }

    /// D-31: capability names reach the request as the docker CLI sends them.
    #[test]
    fn d31_prop_capabilities_normalized_like_the_docker_cli(f in base_flags(), add in some_of(CAPS_ADD, 4), drop in some_of(CAPS_DROP, 3)) {
        let mut f = quiet(f);
        (f.cap_add, f.cap_drop) = (add, drop);
        check_parity(&f)?;
    }

    /// D-31: effective_caps is sorted, duplicate-free, `ALL` or `CAP_*`,
    /// idempotent and insensitive to input order and case.
    #[test]
    fn d31_prop_effective_caps_normal_form(add in proptest::collection::vec("(?:[cC][aA][pP]_)?([nN][eE][tT]_[aA][dD][mM][iI][nN]|[kK][iI][lL][lL]|[cC][hH][oO][wW][nN]|[aA][lL][lL]|[mM][kK][nN][oO][dD])".prop_map(String::from), 0..6), rot in 0usize..6) {
        let own = |v: &[String]| v.to_vec();
        let (a, _) = effective_caps(&own(&add), &[]);
        let mut sorted = a.clone();
        sorted.sort();
        sorted.dedup();
        prop_assert_eq!(&a, &sorted);
        prop_assert!(a.iter().all(|c| c == "ALL" || c.starts_with("CAP_")), "{:?}", a);
        prop_assert_eq!(&effective_caps(&a, &[]).0, &a);
        let mut shuffled: Vec<String> = add.iter().map(|c| c.to_lowercase()).collect();
        let n = shuffled.len().max(1);
        shuffled.rotate_left(rot % n);
        prop_assert_eq!(&effective_caps(&shuffled, &[]).0, &a);
        let refs: Vec<&str> = add.iter().map(String::as_str).collect();
        prop_assert_eq!(a, docker_caps(&refs));
    }

    /// D-33: the options only the API used to take (--cpuset-mems,
    /// --blkio-weight[-device], --device-*-bps/iops, --device-cgroup-rule,
    /// --memory-swappiness, --annotation, --link-local-ip) are parsed as
    /// options, not taken for the image, with the docker CLI's checks.
    #[test]
    fn d33_prop_api_only_options_parse_like_the_docker_cli(
        mems in proptest::option::of(select(MEMS)),
        weight in proptest::option::of(prop_oneof![Just(0u16), 10u16..=1000, Just(1001)]),
        devices in (some_of(WEIGHT_DEVICES, 2), proptest::collection::vec((0usize..4, select(THROTTLE_DEVICES)), 0..3), some_of(CGROUP_RULES, 2)),
        sw in proptest::option::of(-1i64..=101),
        annotations in some_of(ANNOTATIONS, 3),
        link_local in some_of(&["169.254.1.1", "fe80::1"], 2),
    ) {
        let f = Flags {
            cpuset_mems: mems, blkio_weight: weight, weight_device: devices.0, throttle: devices.1, cgroup_rules: devices.2,
            swappiness: sw, annotations, network: Some("mynet"), link_local, ..Default::default()
        };
        check_parity(&f)?;
    }

    /// D-33: parse_weight_device accepts `/dev/X:w` iff w is 0 or 10..=1000
    /// (decimal digits); the messages are the docker CLI's.
    #[test]
    fn d33_prop_weight_device_oracle(path in select(&["/dev/sda", "/dev/nvme0n1", "sda", "/dev/", "dev/sda"][..]), w in prop_oneof![0u32..1100, Just(65535), Just(65536)], colon in any::<bool>()) {
        let spec = if colon { format!("{}:{}", path, w) } else { format!("{}{}", path, w) };
        let got = parse_weight_device(&spec).map_err(|e| e.to_string());
        prop_assert_eq!(got, docker_weight_device(&spec), "{}", spec);
    }
}

/// D-22..D-24: the commit's reproductions.
#[test]
fn d22_example_relative_workdir_runtime_and_container_network() {
    let run = |args: &[&str]| {
        let a = parse_run(&args.iter().map(|s| s.to_string()).collect::<Vec<_>>());
        create_opts(&a).and_then(|o| ops::validate_create(&o)).map_err(|e| e.to_string()).err()
    };
    assert_eq!(run(&["-w", "rel", "alpine"]).as_deref(), Some("the working directory 'rel' is invalid, it needs to be an absolute path"));
    assert_eq!(run(&["--runtime", "kata", "alpine"]).as_deref(), Some("unknown or invalid runtime name: kata"));
    assert_eq!(run(&["-p", "80", "--network", "container:web", "alpine"]).as_deref(), Some("conflicting options: port publishing and the container type network mode"));
}

#[test]
fn d26_example_rm_with_restart_always() {
    let a = parse_run(&["--rm".into(), "--restart".into(), "always".into(), "alpine".into()]);
    let e = create_opts(&a).map(|_| ()).unwrap_err();
    assert!(e.downcast_ref::<ClientError>().is_some());
    assert_eq!(e.to_string(), "conflicting options: cannot specify both --restart and --rm");
}

#[test]
fn d30_example_oom_kill_disable_warns() {
    let o = create_opts(&parse_run(&["--oom-kill-disable".into(), "alpine".into()])).unwrap();
    assert_eq!((o.oom_kill_disable, ops::create_warnings(&o)), (Some(true), vec![OOM_WARNING]));
}

#[test]
fn d31_example_mixed_case_duplicates() {
    let o = create_opts(&parse_run(&["--cap-add".into(), "net_admin".into(), "--cap-add".into(), "NET_ADMIN".into(), "alpine".into()])).unwrap();
    assert_eq!(o.spec.cap_add, ["CAP_NET_ADMIN"]);
}

#[test]
fn d32_example_link_on_default_bridge_warns() {
    let o = create_opts(&parse_run(&["--link".into(), "db".into(), "alpine".into()])).unwrap();
    assert_eq!(ops::create_warnings(&o), [LINK_WARNING]);
}

#[test]
fn d33_example_cpuset_mems_is_an_option() {
    let a = parse_run(&["--cpuset-mems".into(), "0".into(), "alpine".into()]);
    assert_eq!((a.cpuset_mems.as_deref(), a.args.first().map(String::as_str)), (Some("0"), Some("alpine")));
}
