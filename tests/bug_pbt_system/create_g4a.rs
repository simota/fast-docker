//! System properties for create/update options (bugs B-17, C-08, C-09, D-30,
//! D-32): what only a real `fast-docker` binary, its Engine API and real cgroups show.

use crate::common::{self, Sys};
use proptest::prelude::*;
use proptest::sample::select;
use proptest::test_runner::{TestCaseError, TestRunner};
use serde_json::{json, Value};
use std::cell::RefCell;

const SWAPPINESS_WARNING: &str = "Your kernel does not support memory swappiness capabilities or the cgroup is not mounted. Memory swappiness discarded.";
const OOM_WARNING: &str = "Your kernel does not support OomKillDisable. OomKillDisable discarded.";
const LINK_WARNING: &str = "Links on the default bridge network are deprecated and will be removed in a future release. Use a custom network instead.";

fn inspect(s: &Sys, id: &str) -> Value {
    let o = s.fast_docker(&["inspect", id]);
    assert!(o.ok(), "{:?}", o);
    serde_json::from_str::<Value>(&o.stdout).unwrap()[0].clone()
}

fn api_json(s: &mut Sys, method: &str, path: &str, body: &Value) -> (u16, Value) {
    let (status, _, text) = s.api(method, path, Some(&body.to_string()));
    (status, serde_json::from_str(&text).unwrap_or(Value::String(text)))
}

/// Runs `cases` cases of `strategy` against one store (setting up a store per
/// case would dominate the run time).
fn run_with_store<S: Strategy>(cases: u32, strategy: S, setup: impl FnOnce(&mut Sys), test: impl Fn(&mut Sys, S::Value) -> Result<(), TestCaseError>) {
    let mut s = Sys::new();
    setup(&mut s);
    let s = RefCell::new(s);
    let mut runner = TestRunner::new(common::config(cases));
    if let Err(e) = runner.run(&strategy, |v| test(&mut s.borrow_mut(), v)) {
        panic!("{}", e);
    }
}

// ---------------------------------------------------------------------------
// D-32 / D-30 / C-08: `fast-docker create` prints the warnings the API returns and
// stores the same request

#[derive(Debug, Clone)]
struct WarnCase {
    swappiness: Option<i64>,
    oom: bool,
    /// The API body leaves OomKillDisable out (a client other than the docker CLI).
    omit_oom: bool,
    link: bool,
    network: Option<&'static str>,
}

fn warn_case() -> impl Strategy<Value = WarnCase> {
    (
        proptest::option::of(prop_oneof![Just(-1i64), Just(0), Just(100), Just(101), 0i64..=100]),
        any::<bool>(),
        any::<bool>(),
        any::<bool>(),
        proptest::option::of(select(&["bridge", "default", "none", "host"][..])),
    )
        .prop_map(|(swappiness, oom, omit_oom, link, network)| WarnCase { swappiness, oom, omit_oom: omit_oom && !oom, link, network })
}

/// D-32: for any warning-relevant flag set, `fast-docker create` prints (as
/// `WARNING: ...`) exactly the warnings `POST /containers/create` returns for
/// the docker CLI's body, and both are dockerd's. D-30/C-08: both containers
/// show the same HostConfig; OomKillDisable is false when sent, null when not.
#[test]
#[ignore = "system: needs root and cgroup2 (scripts/bug_pbt_system.sh)"]
fn d32_prop_cli_prints_the_create_warnings_the_api_returns() {
    run_with_store(
        16,
        warn_case(),
        |s| {
            let o = s.fast_docker(&["create", "--name", "db", "--network", "none", common::IMAGE, "true"]);
            assert!(o.ok(), "{:?}", o);
        },
        |s, c| {
            let mut args: Vec<String> = vec!["create".into()];
            if let Some(v) = c.swappiness {
                args.push(format!("--memory-swappiness={}", v));
            }
            if c.oom {
                args.push("--oom-kill-disable".into());
            }
            if c.link {
                args.extend(["--link".into(), "db".into()]);
            }
            if let Some(n) = c.network {
                args.push(format!("--network={}", n));
            }
            args.extend([common::IMAGE.to_string(), "true".into()]);
            let argv: Vec<&str> = args.iter().map(String::as_str).collect();
            let cli = s.fast_docker(&argv);

            let mut hc = json!({"NetworkMode": c.network.unwrap_or("default"), "Links": if c.link { json!(["db"]) } else { json!([]) }});
            if !c.omit_oom {
                hc["OomKillDisable"] = json!(c.oom);
            }
            if let Some(v) = c.swappiness.filter(|v| *v != -1) {
                hc["MemorySwappiness"] = json!(v);
            }
            let body = json!({"Image": common::IMAGE, "Cmd": ["true"], "HostConfig": hc});
            let (status, resp) = api_json(s, "POST", "/containers/create", &body);

            let mut want: Vec<&str> = Vec::new();
            if c.swappiness.is_some_and(|v| v >= 0) {
                want.push(SWAPPINESS_WARNING);
            }
            if c.oom {
                want.push(OOM_WARNING);
            }
            if c.link && matches!(c.network.unwrap_or("default"), "default" | "bridge") {
                want.push(LINK_WARNING);
            }
            prop_assert_eq!(cli.ok(), status == 201, "{:?}\nCLI {:?}\nAPI {} {}", argv, cli, status, resp);
            if !cli.ok() {
                return Ok(());
            }
            let cli_warnings: Vec<&str> = cli.stderr.lines().filter_map(|l| l.strip_prefix("WARNING: ")).collect();
            let api_warnings: Vec<&str> = resp["Warnings"].as_array().unwrap().iter().map(|w| w.as_str().unwrap()).collect();
            prop_assert_eq!(&cli_warnings, &api_warnings, "{:?}", argv);
            prop_assert_eq!(&cli_warnings, &want, "{:?}", argv);

            let (ci, ai) = (inspect(s, cli.stdout.trim()), inspect(s, resp["Id"].as_str().unwrap()));
            for k in ["MemorySwappiness", "NetworkMode", "Runtime", "PidsLimit", "CpusetMems", "BlkioWeight", "RestartPolicy", "AutoRemove", "CapAdd", "CapDrop"] {
                prop_assert_eq!(&ci["HostConfig"][k], &ai["HostConfig"][k], "{} for {:?}", k, argv);
            }
            prop_assert_eq!(&ci["HostConfig"]["OomKillDisable"], &json!(false), "{:?}", argv);
            let api_oom = if c.omit_oom { Value::Null } else { json!(false) };
            prop_assert_eq!(&ai["HostConfig"]["OomKillDisable"], &api_oom, "{}", body);
            let rm = s.fast_docker(&["rm", "-f", cli.stdout.trim(), resp["Id"].as_str().unwrap()]);
            prop_assert!(rm.ok(), "{:?}", rm);
            Ok(())
        },
    );
}

// ---------------------------------------------------------------------------
// B-17: `update --pids-limit` with 0 or -1 lifts the limit

fn pids_max(s: &Sys, id: &str) -> String {
    let pid = inspect(s, id)["State"]["Pid"].as_i64().unwrap();
    let cg = std::fs::read_to_string(format!("/proc/{}/cgroup", pid)).unwrap();
    let path = cg.lines().find_map(|l| l.strip_prefix("0::")).unwrap().to_string();
    std::fs::read_to_string(format!("/sys/fs/cgroup{}/pids.max", path)).unwrap().trim().to_string()
}

/// A sequence of pids-limit updates through the CLI (`fast-docker update`) or the API.
fn b17_case(s: &mut Sys, updates: &[(bool, i64)]) -> Result<(), TestCaseError> {
    let run = s.fast_docker(&["run", "-d", "--network", "none", "--pids-limit", "7", common::IMAGE, "sleep", "300"]);
    prop_assert!(run.ok(), "{:?}", run);
    let id = run.stdout.trim().to_string();
    prop_assert_eq!(pids_max(s, &id), "7");
    for (i, (api, v)) in updates.iter().enumerate() {
        if *api {
            let (status, resp) = api_json(s, "POST", &format!("/containers/{}/update", id), &json!({"PidsLimit": v}));
            prop_assert_eq!(status, 200, "{}", resp);
        } else {
            let o = s.fast_docker(&["update", &format!("--pids-limit={}", v), &id]);
            prop_assert!(o.ok(), "{:?}", o);
        }
        let want = if *v <= 0 { "max".to_string() } else { v.to_string() };
        prop_assert_eq!(pids_max(s, &id), want, "after {:?}", &updates[..=i]);
        let shown = inspect(s, &id)["HostConfig"]["PidsLimit"].clone();
        if *v > 0 {
            prop_assert_eq!(shown, json!(v), "after {:?}", &updates[..=i]);
        } else {
            prop_assert!(shown.is_null() || shown == json!(0), "PidsLimit {} after {:?}", shown, &updates[..=i]);
        }
    }
    let rm = s.fast_docker(&["rm", "-f", &id]);
    prop_assert!(rm.ok(), "{:?}", rm);
    Ok(())
}

/// B-17: after any sequence of `update` requests (CLI or API), pids.max is
/// `max` when the last request was 0 or negative ("0 or -1 for unlimited")
/// and n otherwise; inspect no longer shows a lifted limit.
#[test]
#[ignore = "system: needs root and cgroup2 (scripts/bug_pbt_system.sh)"]
fn b17_prop_update_pids_limit_zero_or_negative_lifts_the_limit() {
    // On a hybrid host the pids controller stays with cgroup v1 and the private
    // cgroup2 mount cannot limit pids; ops::bug_pbt::b17_* cover the logic there.
    if !std::fs::read_to_string("/sys/fs/cgroup/cgroup.controllers").unwrap_or_default().split_whitespace().any(|c| c == "pids") {
        eprintln!("skipped: no pids controller in cgroup2");
        return;
    }
    // API: 0 and negative values; CLI: negative values (0: ops::bug_pbt::b17_prop_cli_update_pids_limit_zero_lifts_the_limit).
    let update = prop_oneof![
        select(vec![-5i64, -1, 0, 1, 7, 100_000]).prop_map(|v| (true, v)),
        select(vec![-5i64, -1, 3, 100_000]).prop_map(|v| (false, v)),
    ];
    run_with_store(8, proptest::collection::vec(update, 1..5), |_| {}, |s, ups| b17_case(s, &ups));
}


// ---------------------------------------------------------------------------
// C-09: a container with device (GPU) requests does not start without them

/// C-09: a container whose create asked for DeviceRequests fails to start
/// (fast-docker cannot provide devices: no CDI vendor, or CDI injection unsupported);
/// without requests it starts.
#[test]
#[ignore = "system: needs root and cgroup2 (scripts/bug_pbt_system.sh)"]
fn c09_prop_device_requests_fail_start() {
    let request = (select(&["", "nvidia", "cdi"][..]), -1i64..3, proptest::collection::vec(select(&["gpu", "compute", "utility"][..]), 0..3))
        .prop_map(|(d, n, caps)| json!({"Driver": d, "Count": n, "Capabilities": [caps]}));
    run_with_store(8, proptest::collection::vec(request, 0..3), |_| {}, |s, reqs| {
        let body = json!({"Image": common::IMAGE, "Cmd": ["sleep", "300"], "HostConfig": {"NetworkMode": "none", "DeviceRequests": reqs}});
        let (status, resp) = api_json(s, "POST", "/containers/create", &body);
        prop_assert_eq!(status, 201, "{}", resp);
        let id = resp["Id"].as_str().unwrap().to_string();
        let (status, resp) = api_json(s, "POST", &format!("/containers/{}/start", id), &json!({}));
        if reqs.is_empty() {
            prop_assert_eq!(status, 204, "{}", resp);
        } else {
            let msg = resp["message"].as_str().unwrap_or_default().to_string();
            prop_assert!(status >= 400, "started with DeviceRequests {}: {} {}", json!(reqs), status, resp);
            prop_assert!(
                msg.contains("failed to discover GPU vendor from CDI: no known GPU vendor found") || msg.contains("CDI device injection is not supported"),
                "{}",
                msg
            );
        }
        let rm = s.fast_docker(&["rm", "-f", &id]);
        prop_assert!(rm.ok(), "{:?}", rm);
        Ok(())
    });
}
