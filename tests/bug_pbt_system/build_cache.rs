//! System properties for the builder's API and BuildKit endpoints and the build
//! cache (tests/bug_pbt/bugs: A-67, A-69, B-29, F-49, F-51). Builds go through
//! the Engine API (legacy builder), the docker CLI + buildx against fast-docker's
//! BuildKit endpoint, or the fast-docker CLI; expected results come from models of
//! the request (hosts asked for, quiet flag, prune filters and budget).

use crate::common::{self, Sys};
use proptest::prelude::*;
use std::collections::BTreeSet;
use std::io::Write;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

fn scratch_dir(s: &Sys, tag: &str) -> PathBuf {
    let d = s.root.join(format!("pbt-{}-{}", tag, SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos()));
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn tar_of(dir: &Path) -> Vec<u8> {
    let o = Command::new("tar").arg("-C").arg(dir).arg("-cf").arg("-").arg(".").output().unwrap();
    assert!(o.status.success());
    o.stdout
}

fn pct(s: &str) -> String {
    s.bytes().map(|b| if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) { (b as char).to_string() } else { format!("%{:02X}", b) }).collect()
}

/// One request with a raw body; returns (status, body).
fn api_raw(s: &mut Sys, method: &str, path: &str, content_type: &str, body: &[u8]) -> (u16, String) {
    s.api_start();
    let mut c = UnixStream::connect(&s.sock).unwrap();
    c.set_read_timeout(Some(Duration::from_secs(120))).unwrap();
    write!(c, "{} {} HTTP/1.1\r\nHost: docker\r\nContent-Type: {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", method, path, content_type, body.len()).unwrap();
    c.write_all(body).unwrap();
    let (status, _, body) = common::parse_http(&common::read_response(&mut c));
    (status, body)
}

/// The docker CLI (with buildx) against this store's Engine API socket.
fn docker(s: &mut Sys, args: &[&str], buildkit: bool) -> common::Out {
    s.api_start();
    let cfg = s.root.join("docker-config");
    std::fs::create_dir_all(&cfg).unwrap();
    let o = Command::new("timeout")
        .arg("-s")
        .arg("KILL")
        .arg("120")
        .arg("docker")
        .args(args)
        .env("DOCKER_HOST", format!("unix://{}", s.sock.display()))
        .env("DOCKER_CONFIG", &cfg)
        .env("DOCKER_BUILDKIT", if buildkit { "1" } else { "0" })
        .env("BUILDKIT_PROGRESS", "plain")
        .stdin(Stdio::null())
        .output()
        .unwrap();
    common::Out { code: o.status.code().unwrap_or(-1), stdout: String::from_utf8_lossy(&o.stdout).into(), stderr: String::from_utf8_lossy(&o.stderr).into() }
}

fn stream_lines(body: &str) -> Vec<serde_json::Value> {
    body.lines().filter(|l| !l.trim().is_empty()).map(|l| serde_json::from_str(l).unwrap_or_else(|e| panic!("bad JSON line {:?}: {}", l, e))).collect()
}

// ---------------------------------------------------------------- A-67

fn host_entry() -> impl Strategy<Value = (String, String, char)> {
    let ip = prop_oneof![(1u8..255, 0u8..255, 1u8..255).prop_map(|(a, b, c)| format!("10.{}.{}.{}", a, b, c)), (1u16..0xffff).prop_map(|x| format!("fd00::{:x}", x))];
    (prop::sample::select(vec!["db", "cache.internal", "h-1", "svc.example.com"]), ip, prop::sample::select(vec![':', '='])).prop_map(|(n, ip, sep)| (n.to_string(), ip, sep))
}

fn has_entry(hosts: &str, name: &str, ip: &str) -> bool {
    hosts.lines().any(|l| {
        let f: Vec<&str> = l.split_whitespace().collect();
        f.first() == Some(&ip) && f[1..].contains(&name)
    })
}

/// Unique names per case, each with one address.
fn distinct(entries: Vec<(String, String, char)>) -> Vec<(String, String, char)> {
    let mut seen = BTreeSet::new();
    entries.into_iter().filter(|(n, _, _)| seen.insert(n.clone())).collect()
}

const HOSTS_DF: &str = "FROM pbt:latest\nRUN cat /etc/hosts > /hosts.out\n";

proptest! {
    #![proptest_config(common::config(4))]

    /// A-67 (Engine API): every `extrahosts` entry (`host:ip` or `host=ip`)
    /// is in /etc/hosts of RUN steps.
    #[test]
    #[ignore = "system: needs root and cgroup2 (scripts/bug_pbt_system.sh)"]
    fn a67_prop_api_extrahosts_reach_run_steps(entries in prop::collection::vec(host_entry(), 1..4)) {
        let entries = distinct(entries);
        let mut s = Sys::new();
        let ctx = scratch_dir(&s, "ctx");
        std::fs::write(ctx.join("Dockerfile"), HOSTS_DF).unwrap();
        let list: Vec<String> = entries.iter().map(|(n, ip, sep)| format!("{}{}{}", n, sep, ip)).collect();
        let (status, body) = api_raw(&mut s, "POST", &format!("/build?t=a67:api&nocache=1&extrahosts={}", pct(&list.join(","))), "application/x-tar", &tar_of(&ctx));
        prop_assert_eq!(status, 200, "{}", body);
        prop_assert!(!body.contains("errorDetail"), "{}", body);
        let hosts = s.fast_docker(&["run", "--rm", "--network", "none", "a67:api", "cat", "/hosts.out"]);
        prop_assert!(hosts.ok(), "{:?}", hosts);
        for (n, ip, _) in &entries {
            prop_assert!(has_entry(&hosts.stdout, n, ip), "{} {} missing from RUN /etc/hosts:\n{}", ip, n, hosts.stdout);
        }
    }

    /// A-67 (BuildKit): `docker build --add-host` entries (the `add-hosts`
    /// frontend attribute) are in /etc/hosts of RUN steps.
    #[test]
    #[ignore = "system: needs root and cgroup2 (scripts/bug_pbt_system.sh)"]
    fn a67_prop_buildkit_add_hosts_reach_run_steps(entries in prop::collection::vec(host_entry(), 1..4)) {
        let entries = distinct(entries);
        let mut s = Sys::new();
        let ctx = scratch_dir(&s, "ctx");
        std::fs::write(ctx.join("Dockerfile"), HOSTS_DF).unwrap();
        let mut args: Vec<String> = vec!["build".into(), "--no-cache".into(), "-t".into(), "a67:bk".into()];
        for (n, ip, sep) in &entries {
            args.push("--add-host".into());
            args.push(format!("{}{}{}", n, sep, ip));
        }
        args.push(ctx.to_string_lossy().to_string());
        let a: Vec<&str> = args.iter().map(String::as_str).collect();
        let o = docker(&mut s, &a, true);
        prop_assert!(o.ok(), "{:?}", o);
        let hosts = s.fast_docker(&["run", "--rm", "--network", "none", "a67:bk", "cat", "/hosts.out"]);
        prop_assert!(hosts.ok(), "{:?}", hosts);
        for (n, ip, _) in &entries {
            prop_assert!(has_entry(&hosts.stdout, n, ip), "{} {} missing from RUN /etc/hosts:\n{}", ip, n, hosts.stdout);
        }
    }
}

#[test]
#[ignore = "system: needs root and cgroup2 (scripts/bug_pbt_system.sh)"]
fn a67_example_api_add_host() {
    let mut s = Sys::new();
    let ctx = scratch_dir(&s, "ctx");
    std::fs::write(ctx.join("Dockerfile"), HOSTS_DF).unwrap();
    let (status, body) = api_raw(&mut s, "POST", "/build?t=a67:ex&extrahosts=myhost%3A1.2.3.4", "application/x-tar", &tar_of(&ctx));
    assert_eq!(status, 200, "{}", body);
    let hosts = s.fast_docker(&["run", "--rm", "--network", "none", "a67:ex", "cat", "/hosts.out"]);
    assert!(has_entry(&hosts.stdout, "myhost", "1.2.3.4"), "{:?}", hosts);
}

// ---------------------------------------------------------------- A-69

/// Lines of buildx plain progress about transfers and the export.
fn progress_lines(out: &str) -> Vec<String> {
    out.lines().filter(|l| ["transferring dockerfile", "transferring context", "writing image", "naming to"].iter().any(|k| l.contains(k))).map(String::from).collect()
}

/// A plain-progress status line is `#N <name>[ <current>][ done]`; a log line
/// carries the elapsed seconds after `#N` (`#N 0.012 <text>`).
fn is_log_line(l: &str) -> bool {
    let mut w = l.split_whitespace();
    w.next().is_some_and(|n| n.starts_with('#')) && w.next().is_some_and(|t| t.contains('.') && t.chars().all(|c| c.is_ascii_digit() || c == '.'))
}

proptest! {
    #![proptest_config(common::config(4))]

    /// A-69: transfer and export progress of a BuildKit build are vertex
    /// statuses (rendered `#N transferring context: …`, `#N writing image …`,
    /// `#N naming to …`), never log text with a timestamp.
    #[test]
    #[ignore = "system: needs root and cgroup2 (scripts/bug_pbt_system.sh)"]
    fn a69_prop_transfer_and_export_progress_are_statuses(sizes in prop::collection::vec(0usize..5000, 0..4), tagged in any::<bool>()) {
        let mut s = Sys::new();
        let ctx = scratch_dir(&s, "ctx");
        let mut df = "FROM scratch\n".to_string();
        for (i, n) in sizes.iter().enumerate() {
            std::fs::write(ctx.join(format!("f{}", i)), vec![b'x'; *n]).unwrap();
            df.push_str(&format!("COPY f{} /f{}\n", i, i));
        }
        if sizes.is_empty() {
            df.push_str("LABEL a=b\n");
        }
        std::fs::write(ctx.join("Dockerfile"), &df).unwrap();
        let c = ctx.to_string_lossy().to_string();
        let mut args = vec!["build", "--progress=plain"];
        if tagged {
            args.extend(["-t", "a69:x"]);
        }
        args.push(&c);
        let o = docker(&mut s, &args, true);
        prop_assert!(o.ok(), "{:?}", o);
        let out = format!("{}{}", o.stdout, o.stderr);
        let lines = progress_lines(&out);
        for want in ["transferring dockerfile", "transferring context", "writing image"].iter().chain(tagged.then_some(&"naming to")) {
            prop_assert!(lines.iter().any(|l| l.contains(want) && !is_log_line(l)), "no {} status in:\n{}", want, out);
        }
        for l in &lines {
            prop_assert!(!is_log_line(l), "progress sent as log text: {:?}\n{}", l, out);
        }
    }
}

// ---------------------------------------------------------------- B-29

proptest! {
    #![proptest_config(common::config(6))]

    /// B-29: the legacy builder answers `q=1`/`q=true` with the image ID as a
    /// `stream` message (`<id>\n`) and no `aux`; otherwise with `aux.ID`.
    #[test]
    #[ignore = "system: needs root and cgroup2 (scripts/bug_pbt_system.sh)"]
    fn b29_prop_quiet_build_streams_the_id(q in prop::option::of(prop::sample::select(vec!["1", "true", "0", "false"])), label in 0u32..1000) {
        let mut s = Sys::new();
        let ctx = scratch_dir(&s, "ctx");
        std::fs::write(ctx.join("f"), "f").unwrap();
        std::fs::write(ctx.join("Dockerfile"), format!("FROM scratch\nCOPY f /f\nLABEL n={}\n", label)).unwrap();
        let qs = q.map(|v| format!("&q={}", v)).unwrap_or_default();
        let (status, body) = api_raw(&mut s, "POST", &format!("/build?t=b29:x{}", qs), "application/x-tar", &tar_of(&ctx));
        prop_assert_eq!(status, 200, "{}", body);
        let id = s.fast_docker(&["inspect", "-f", "{{.Id}}", "b29:x"]).stdout.trim().to_string();
        prop_assert!(id.starts_with("sha256:"), "{}", id);
        let msgs = stream_lines(&body);
        let quiet = matches!(q, Some("1") | Some("true"));
        let aux: Vec<&serde_json::Value> = msgs.iter().filter(|m| m.get("aux").is_some()).collect();
        if quiet {
            prop_assert!(aux.is_empty(), "aux in quiet output: {}", body);
            let line = format!("{}\n", id);
            prop_assert_eq!(msgs.last().and_then(|m| m["stream"].as_str()), Some(line.as_str()), "{}", body);
        } else {
            prop_assert_eq!(aux.len(), 1, "{}", body);
            prop_assert_eq!(aux[0]["aux"]["ID"].as_str(), Some(id.as_str()));
            prop_assert!(!msgs.iter().any(|m| m["stream"].as_str() == Some(&format!("{}\n", id))), "{}", body);
        }
    }
}

// ---------------------------------------------------------------- F-49, F-51

const HOUR: i128 = 3_600_000_000_000;

#[derive(Debug, Clone)]
struct Rec {
    id: String,
    desc: String,
    size: u64,
    used: i128,
}

fn parse_rfc3339(s: &str) -> i128 {
    // YYYY-MM-DDTHH:MM:SS(.fffffffff)Z
    let (date, time) = s.trim_end_matches('Z').split_once('T').unwrap();
    let d: Vec<i64> = date.split('-').map(|x| x.parse().unwrap()).collect();
    let (hms, frac) = time.split_once('.').unwrap_or((time, "0"));
    let t: Vec<i64> = hms.split(':').map(|x| x.parse().unwrap()).collect();
    // days from civil (Howard Hinnant)
    let (y, m) = if d[1] <= 2 { (d[0] - 1, d[1] + 9) } else { (d[0], d[1] - 3) };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * m + 2) / 5 + d[2] - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146097 + doe - 719468;
    let secs = days * 86400 + t[0] * 3600 + t[1] * 60 + t[2];
    let frac_ns: i128 = format!("{:0<9}", frac)[..9].parse().unwrap();
    secs as i128 * 1_000_000_000 + frac_ns
}

fn cache_records(s: &mut Sys) -> Vec<Rec> {
    let (status, _, body) = s.api("GET", "/system/df?type=build-cache", None);
    assert_eq!(status, 200, "{}", body);
    let v: serde_json::Value = serde_json::from_str(&body).unwrap();
    v["BuildCache"].as_array().cloned().unwrap_or_default().iter().map(|r| Rec { id: r["ID"].as_str().unwrap().into(), desc: r["Description"].as_str().unwrap_or_default().into(), size: r["Size"].as_u64().unwrap_or(0), used: parse_rfc3339(r["LastUsedAt"].as_str().unwrap()) }).collect()
}

/// Builds `FROM scratch` + one COPY per size (distinct contents and sizes),
/// then sets each cache record's last use to `now - age[i]` hours. Returns the
/// records as the API reports them.
fn populate(s: &mut Sys, sizes: &[usize], ages: &[i128]) -> Vec<Rec> {
    let ctx = scratch_dir(s, "ctx");
    let mut df = "FROM scratch\n".to_string();
    for (i, n) in sizes.iter().enumerate() {
        std::fs::write(ctx.join(format!("f{}", i)), vec![b'a' + i as u8; *n]).unwrap();
        df.push_str(&format!("COPY f{} /f{}\n", i, i));
    }
    std::fs::write(ctx.join("Dockerfile"), &df).unwrap();
    let o = s.fast_docker(&["build", "-q", "-t", "pbt-cache:1", ctx.to_str().unwrap()]);
    assert!(o.ok(), "{:?}", o);
    let now = SystemTime::now();
    let mut files: Vec<PathBuf> = std::fs::read_dir(s.root.join("buildcache")).unwrap().flatten().map(|e| e.path()).collect();
    files.sort();
    assert_eq!(files.len(), sizes.len(), "one record per COPY");
    for (f, a) in files.iter().zip(ages) {
        let t = now - Duration::from_nanos((a * HOUR) as u64);
        std::fs::File::options().write(true).open(f).unwrap().set_modified(t).unwrap();
    }
    cache_records(s)
}

#[derive(Debug, Clone)]
struct Filt {
    until_h: Option<i128>,
    id_prefix: Option<usize>,
    desc: Option<String>,
    bogus: bool,
}

fn filt() -> impl Strategy<Value = Filt> {
    (prop::option::of(0i128..8), prop::option::of(0usize..8), prop::option::of(prop::sample::select(vec!["COPY", "f1", "f2 ", "/f0", "zzz"]).prop_map(String::from)), prop::bool::weighted(0.1)).prop_map(|(until_h, id_prefix, desc, bogus)| Filt { until_h, id_prefix, desc, bogus })
}

/// The reference selection: records matching the filters (until: last used
/// before; id: prefix; description: substring), least recently used first,
/// until what remains of the cache fits keep (all of them when keep is 0).
fn expected(rs: &[Rec], f: &Filt, id_value: &Option<String>, until: Option<i128>, keep: u64) -> BTreeSet<String> {
    let mut m: Vec<&Rec> = rs.iter().filter(|r| until.is_none_or(|u| r.used < u) && id_value.as_ref().is_none_or(|p| r.id.starts_with(p.as_str())) && f.desc.as_ref().is_none_or(|d| r.desc.contains(d.as_str()))).collect();
    m.sort_by_key(|r| r.used);
    let total: u64 = rs.iter().map(|r| r.size).sum();
    let mut k = m.len();
    if keep > 0 {
        k = 0;
        let mut freed = 0;
        while k < m.len() && total - freed > keep {
            freed += m[k].size;
            k += 1;
        }
    }
    m[..k].iter().map(|r| r.id.clone()).collect()
}

fn ages(n: usize) -> impl Strategy<Value = Vec<i128>> {
    Just((1..=n as i128).collect::<Vec<i128>>()).prop_shuffle()
}

proptest! {
    #![proptest_config(common::config(6))]

    /// F-49: POST /build/prune removes exactly the records its filters and
    /// keep-storage select (LRU first, until the rest fits), leaves the others,
    /// and rejects unknown filter keys with 400 without removing anything.
    #[test]
    #[ignore = "system: needs root and cgroup2 (scripts/bug_pbt_system.sh)"]
    fn f49_prop_api_build_prune_honours_filters_and_keep_storage(
        (sizes, ages) in prop::collection::vec(1usize..20_000, 2..6).prop_flat_map(|s| { let n = s.len(); (Just(s), ages(n)) }),
        f in filt(),
        keep_frac in prop_oneof![Just(None), (1u64..100).prop_map(Some)],
    ) {
        let mut s = Sys::new();
        let before = populate(&mut s, &sizes, &ages);
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos() as i128;
        let until = f.until_h.map(|h| now - h * HOUR - HOUR / 2);
        let mut ids: Vec<&String> = before.iter().map(|r| &r.id).collect();
        ids.sort();
        let id_value = f.id_prefix.map(|i| if i < ids.len() { ids[i][..4].to_string() } else { "zzzz".to_string() });
        let total: u64 = before.iter().map(|r| r.size).sum();
        let keep = keep_frac.map(|p| total * p / 100).unwrap_or(0);
        let mut filters = serde_json::Map::new();
        if let Some(u) = until {
            filters.insert("until".into(), serde_json::json!({ format!("{}.{:09}", u / 1_000_000_000, u % 1_000_000_000): true }));
        }
        if let Some(v) = &id_value {
            filters.insert("id".into(), serde_json::json!({ v.clone(): true }));
        }
        if let Some(d) = &f.desc {
            filters.insert("description".into(), serde_json::json!({ d.clone(): true }));
        }
        if f.bogus {
            filters.insert("bogus".into(), serde_json::json!({"x": true}));
        }
        let q = format!("/build/prune?filters={}{}", pct(&serde_json::Value::Object(filters).to_string()), if keep > 0 { format!("&keep-storage={}", keep) } else { String::new() });
        let (status, _, body) = s.api("POST", &q, None);
        let after: BTreeSet<String> = cache_records(&mut s).into_iter().map(|r| r.id).collect();
        let all: BTreeSet<String> = before.iter().map(|r| r.id.clone()).collect();
        if f.bogus {
            prop_assert_eq!(status, 400, "{}", body);
            prop_assert_eq!(after, all);
            return Ok(());
        }
        prop_assert_eq!(status, 200, "{}", body);
        let want = expected(&before, &f, &id_value, until, keep);
        let v: serde_json::Value = serde_json::from_str(&body).unwrap();
        let deleted: BTreeSet<String> = v["CachesDeleted"].as_array().cloned().unwrap_or_default().iter().map(|x| x.as_str().unwrap().to_string()).collect();
        prop_assert_eq!(&deleted, &want, "records {:?} query {}", before, q);
        prop_assert_eq!(after, all.difference(&want).cloned().collect::<BTreeSet<_>>());
    }

    /// F-51: `system prune` also prunes the build cache, honouring its
    /// `until` filter: records last used before it go, the others stay.
    #[test]
    #[ignore = "system: needs root and cgroup2 (scripts/bug_pbt_system.sh)"]
    fn f51_prop_system_prune_clears_build_cache(
        (sizes, ages) in prop::collection::vec(1usize..5000, 1..5).prop_flat_map(|s| { let n = s.len(); (Just(s), ages(n)) }),
        until_h in prop::option::of(0i128..6),
        all in any::<bool>(),
    ) {
        let mut s = Sys::new();
        let before = populate(&mut s, &sizes, &ages);
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos() as i128;
        let until = until_h.map(|h| now - h * HOUR - HOUR / 2);
        let mut args = vec!["system".to_string(), "prune".into(), "-f".into()];
        if all {
            args.push("-a".into());
        }
        if let Some(u) = until {
            args.push("--filter".into());
            args.push(format!("until={}", u / 1_000_000_000));
        }
        let a: Vec<&str> = args.iter().map(String::as_str).collect();
        let o = s.fast_docker(&a);
        prop_assert!(o.ok(), "{:?}", o);
        let after: BTreeSet<String> = cache_records(&mut s).into_iter().map(|r| r.id).collect();
        // until is given in whole seconds: stay clear of that rounding
        let keep: BTreeSet<String> = before.iter().filter(|r| until.is_some_and(|u| r.used >= u)).map(|r| r.id.clone()).collect();
        prop_assert_eq!(after, keep, "{:?} {:?}", before, o);
    }
}

#[test]
#[ignore = "system: needs root and cgroup2 (scripts/bug_pbt_system.sh)"]
fn f49_example_prune_keeps_filtered_out() {
    let mut s = Sys::new();
    let before = populate(&mut s, &[10, 20], &[1, 2]);
    let (status, _, body) = s.api("POST", "/build/prune?filters=%7B%22description%22%3A%7B%22f1%22%3Atrue%7D%7D", None);
    assert_eq!(status, 200, "{}", body);
    let left: Vec<String> = cache_records(&mut s).into_iter().map(|r| r.desc).collect();
    assert_eq!(left.len(), 1, "{:?} -> {:?}", before, left);
    assert!(left[0].contains("f0"), "{:?}", left);
}

#[test]
#[ignore = "system: needs root and cgroup2 (scripts/bug_pbt_system.sh)"]
fn b29_example_quiet_build_prints_id() {
    let mut s = Sys::new();
    let ctx = scratch_dir(&s, "ctx");
    std::fs::write(ctx.join("Dockerfile"), "FROM scratch\nLABEL a=b\n").unwrap();
    let (status, body) = api_raw(&mut s, "POST", "/build?q=1&t=b29:ex", "application/x-tar", &tar_of(&ctx));
    assert_eq!(status, 200, "{}", body);
    let msgs = stream_lines(&body);
    assert!(msgs.iter().all(|m| m.get("aux").is_none()), "{}", body);
    assert!(msgs.last().and_then(|m| m["stream"].as_str()).is_some_and(|s| s.starts_with("sha256:") && s.ends_with('\n')), "{}", body);
}

#[test]
#[ignore = "system: needs root and cgroup2 (scripts/bug_pbt_system.sh)"]
fn f51_example_system_prune_clears_cache() {
    let mut s = Sys::new();
    populate(&mut s, &[10, 20], &[1, 2]);
    assert!(s.fast_docker(&["system", "prune", "-f"]).ok());
    assert!(cache_records(&mut s).is_empty());
}
