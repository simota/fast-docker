//! What a container sees and leaves behind: its user, PID namespace, cgroup,
//! generated /etc files, /.dockerenv, link-local addresses and the changes `diff`
//! reports (bugs A-44, A-48, A-50, B-05, B-06, B-07, B-15, C-03, C-04, C-10). The
//! expected values are written from Docker 29's behaviour as reference models.

use crate::common::{self, Sys};
use proptest::prelude::*;
use serde_json::{json, Value};
use std::collections::BTreeSet;

fn inspect(s: &Sys, id: &str) -> Value {
    let o = s.fast_docker(&["inspect", id]);
    assert!(o.ok(), "{:?}", o);
    serde_json::from_str::<Value>(&o.stdout).unwrap()[0].clone()
}

fn run_ok(s: &Sys, args: &[&str]) -> String {
    let o = s.fast_docker(args);
    assert!(o.ok(), "{:?}: {:?}", args, o);
    o.stdout
}

// ---------------------------------------------------------------------------------
// A-44: --user resolution (image passwd: root 0:0, nobody 65534:65534; group: root 0,
// nogroup 65534).

#[derive(Clone, Debug)]
enum U {
    Num(u32),
    Name(&'static str),
    Empty,
}

#[derive(Clone, Debug)]
enum G {
    Num(u32),
    Name(&'static str),
}

fn user_spec() -> impl Strategy<Value = (U, Option<G>)> {
    let u = prop_oneof![
        4 => prop_oneof![1u32..1000, 1000u32..70000, Just(0u32), Just(65534u32), Just(65533u32)].prop_map(U::Num),
        1 => prop_oneof![Just("root"), Just("nobody")].prop_map(U::Name),
        1 => Just(U::Empty),
    ];
    let g = prop_oneof![(0u32..70000).prop_map(G::Num), prop_oneof![Just("root"), Just("nogroup")].prop_map(G::Name)];
    (u, proptest::option::of(g)).prop_filter("`:G` needs a group", |(u, g)| !matches!(u, U::Empty) || g.is_some())
}

/// runc's user lookup against the image's passwd/group: a name or a uid that has a
/// passwd entry takes that entry's gid; a uid without an entry gets gid 0; an
/// explicit group wins.
fn model_ids(u: &U, g: &Option<G>) -> (u32, u32) {
    let passwd = [("root", 0u32, 0u32), ("nobody", 65534, 65534)];
    let groups = [("root", 0u32), ("nogroup", 65534)];
    let (uid, gid) = match u {
        U::Num(n) => (*n, passwd.iter().find(|p| p.1 == *n).map(|p| p.2).unwrap_or(0)),
        U::Name(n) => passwd.iter().find(|p| p.0 == *n).map(|p| (p.1, p.2)).unwrap(),
        U::Empty => (0, 0),
    };
    let gid = match g {
        None => gid,
        Some(G::Num(n)) => *n,
        Some(G::Name(n)) => groups.iter().find(|x| x.0 == *n).unwrap().1,
    };
    (uid, gid)
}

fn spec_string(u: &U, g: &Option<G>) -> String {
    let us = match u {
        U::Num(n) => n.to_string(),
        U::Name(n) => n.to_string(),
        U::Empty => String::new(),
    };
    match g {
        None => us,
        Some(G::Num(n)) => format!("{}:{}", us, n),
        Some(G::Name(n)) => format!("{}:{}", us, n),
    }
}

proptest! {
    #![proptest_config(common::config(6))]

    /// A-44: the process runs with the uid/gid runc's lookup gives for `--user`; in
    /// particular a numeric uid with no passwd entry runs with primary gid 0.
    #[test]
    #[ignore = "system: needs root and cgroup2 (scripts/bug_pbt_system.sh)"]
    fn a44_prop_user_spec_resolves_like_runc(specs in proptest::collection::vec(user_spec(), 1..5)) {
        let s = Sys::new();
        for (u, g) in &specs {
            let spec = spec_string(u, g);
            let out = run_ok(&s, &["run", "--rm", "--network", "none", "--user", &spec, common::IMAGE, "sh", "-c", "id -u; id -g"]);
            let (uid, gid) = model_ids(u, g);
            prop_assert_eq!(out, format!("{}\n{}\n", uid, gid), "--user {}", spec);
        }
    }
}

#[test]
#[ignore = "system: needs root and cgroup2 (scripts/bug_pbt_system.sh)"]
fn a44_example_numeric_user_gid_0() {
    let s = Sys::new();
    assert_eq!(run_ok(&s, &["run", "--rm", "--network", "none", "--user", "1234", common::IMAGE, "id", "-g"]), "0\n");
}

// ---------------------------------------------------------------------------------
// A-48: --pid container:<x>.

fn pid_ns_inode(pid: i64) -> u64 {
    use std::os::unix::fs::MetadataExt;
    std::fs::metadata(format!("/proc/{}/ns/pid", pid)).unwrap().ino()
}

#[derive(Clone, Copy, Debug)]
enum PidMode {
    /// `--pid container:<target>` with the target running.
    JoinRunning,
    /// `--pid container:<target>` with the target stopped.
    JoinStopped,
    /// No `--pid`: a private namespace.
    Private,
}

proptest! {
    #![proptest_config(common::config(6))]

    /// A-48: a container started with `--pid container:<target>` lives in the
    /// target's PID namespace (same namespace inode; PID 1 is the target's init and
    /// every target process is visible); without it, it has its own namespace; a
    /// stopped target is refused.
    #[test]
    #[ignore = "system: needs root and cgroup2 (scripts/bug_pbt_system.sh)"]
    fn a48_prop_pid_container_joins_target_namespace(modes in proptest::collection::vec(prop_oneof![
        3 => Just(PidMode::JoinRunning), 1 => Just(PidMode::JoinStopped), 2 => Just(PidMode::Private)], 1..4), extra in 0usize..3) {
        let s = Sys::new();
        let bg = "sleep 1000 & ".repeat(extra);
        let script = format!("{}while :; do sleep 0.05; done", bg);
        let target = run_ok(&s, &["run", "-d", "--network", "none", common::IMAGE, "sh", "-c", &script, "pbtmarker"]).trim().to_string();
        let stopped = run_ok(&s, &["create", "--network", "none", common::IMAGE, "true"]).trim().to_string();
        let tpid = inspect(&s, &target)["State"]["Pid"].as_i64().unwrap();
        let tns = pid_ns_inode(tpid);
        let probe = "stat -L -c %i /proc/self/ns/pid; cat /proc/1/cmdline; echo; ls /proc | grep -c '^[0-9]*$'";
        for m in &modes {
            let mut a = vec!["run", "--rm", "--network", "none"];
            let join_target = format!("container:{}", target);
            let join_stopped = format!("container:{}", stopped);
            match m {
                PidMode::JoinRunning => a.extend(["--pid", join_target.as_str()]),
                PidMode::JoinStopped => a.extend(["--pid", join_stopped.as_str()]),
                PidMode::Private => {}
            }
            a.extend([common::IMAGE, "sh", "-c", probe]);
            let o = s.fast_docker(&a);
            if let PidMode::JoinStopped = m {
                prop_assert!(!o.ok(), "{:?}", o);
                prop_assert!(o.stderr.contains("cannot join PID of a non running container"), "{:?}", o);
                continue;
            }
            prop_assert!(o.ok(), "{:?}", o);
            let lines: Vec<&str> = o.stdout.lines().collect();
            let ns: u64 = lines[0].parse().unwrap();
            let init_cmd = lines[1];
            let nprocs: usize = lines[2].parse().unwrap();
            match m {
                PidMode::JoinRunning => {
                    prop_assert_eq!(ns, tns);
                    prop_assert!(init_cmd.contains("pbtmarker"), "PID 1 is {:?}", init_cmd);
                    // The target's init, its sleeps and its current `sleep 0.05`
                    // (maybe between two), plus this container's sh, ls and grep.
                    prop_assert!(nprocs > 1 + extra + 1, "{} processes visible", nprocs);
                }
                _ => {
                    prop_assert_ne!(ns, tns);
                    prop_assert!(!init_cmd.contains("pbtmarker"), "PID 1 is {:?}", init_cmd);
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------------
// A-50, B-15: /.dockerenv exists; diff shows only the container's own changes.

/// Files a container may write. The image has /data, /etc, /root but no /sbin.
const USER_FILES: [&str; 8] = ["/data/f1", "/etc/userfile", "/etc/sub/f", "/newdir/f", "/root/f", "/sbin/tool", "/f", "/hosts"];
const LOWER_DIRS: [&str; 3] = ["/data", "/etc", "/root"];

/// `docker diff`: A for paths the container added, C for lower directories that
/// changed below; init-layer files never appear.
fn model_diff(files: &BTreeSet<&str>) -> Vec<String> {
    let mut out = BTreeSet::new();
    for f in files {
        let parts: Vec<&str> = f.trim_start_matches('/').split('/').collect();
        for i in 1..=parts.len() {
            let p = format!("/{}", parts[..i].join("/"));
            let kind = if i < parts.len() && LOWER_DIRS.contains(&p.as_str()) { 'C' } else { 'A' };
            out.insert((p, kind));
        }
    }
    out.into_iter().map(|(p, k)| format!("{} {}", k, p)).collect()
}

proptest! {
    #![proptest_config(common::config(8))]

    /// B-15 / A-50: every container has an empty /.dockerenv (mode 755), and `diff`
    /// lists exactly the files the container created and their directories, never
    /// /.dockerenv, /etc/hosts, /etc/hostname, /etc/resolv.conf or (with --init)
    /// /sbin/docker-init, nor a directory that only holds them.
    #[test]
    #[ignore = "system: needs root and cgroup2 (scripts/bug_pbt_system.sh)"]
    fn b15_prop_dockerenv_present_and_diff_shows_only_user_changes(
        files in proptest::collection::btree_set(prop::sample::select(USER_FILES.to_vec()), 0..4),
        init in any::<bool>(),
    ) {
        let s = Sys::new();
        let mut script = String::from("set -e; test -f /.dockerenv; stat -c '%a %s' /.dockerenv; ");
        for f in &files {
            let dir = &f[..f.rfind('/').unwrap()];
            if !dir.is_empty() {
                script.push_str(&format!("mkdir -p {}; ", dir));
            }
            script.push_str(&format!("echo x > {}; ", f));
        }
        let mut a = vec!["run", "-d", "--network", "none"];
        if init {
            a.push("--init");
        }
        a.extend([common::IMAGE, "sh", "-c", &script]);
        let id = run_ok(&s, &a).trim().to_string();
        let code = run_ok(&s, &["wait", &id]);
        prop_assert_eq!(code.trim(), "0", "{}", s.fast_docker(&["logs", &id]).stderr);
        prop_assert_eq!(run_ok(&s, &["logs", &id]), "755 0\n");
        let diff: Vec<String> = run_ok(&s, &["diff", &id]).lines().map(String::from).collect();
        prop_assert_eq!(diff, model_diff(&files), "init {}", init);
    }
}

#[test]
#[ignore = "system: needs root and cgroup2 (scripts/bug_pbt_system.sh)"]
fn a50_example_untouched_container_has_empty_diff() {
    let s = Sys::new();
    let id = run_ok(&s, &["run", "-d", "--network", "none", common::IMAGE, "true"]).trim().to_string();
    run_ok(&s, &["wait", &id]);
    assert_eq!(run_ok(&s, &["diff", &id]), "");
}

// ---------------------------------------------------------------------------------
// B-05, B-06, B-07: /etc/hosts and /etc/resolv.conf of running containers.

#[derive(Clone, Copy, Debug, PartialEq)]
enum Net {
    Bridge,
    Custom,
}

#[derive(Clone, Debug)]
struct FilesCase {
    net: Net,
    hostname: String,
    domain: String,
    extra: Vec<(String, String)>,
    links: Vec<String>,
    dns: Vec<String>,
    search: Vec<String>,
    options: Vec<String>,
}

fn files_case() -> impl Strategy<Value = FilesCase> {
    (
        prop_oneof![Just(Net::Bridge), Just(Net::Custom)],
        "[a-z][a-z0-9]{0,6}",
        prop_oneof![Just(String::new()), "[a-z]{1,6}\\.(org|lan)"],
        proptest::collection::vec(("[a-z]{1,6}", (1u8..255, 1u8..255)), 0..3),
        proptest::collection::vec("[a-z]{1,6}", 0..3),
        proptest::collection::vec((1u8..255).prop_map(|x| format!("192.0.2.{}", x)), 0..3),
        proptest::collection::vec("[a-z]{1,6}\\.test", 0..3),
        proptest::collection::vec(prop_oneof![(0u8..10).prop_map(|n| format!("ndots:{}", n)), Just("rotate".into()), (1u8..9).prop_map(|n| format!("timeout:{}", n))], 0..4),
    )
        .prop_map(|(net, hostname, domain, extra, links, dns, search, options)| FilesCase {
            net,
            hostname,
            domain,
            extra: extra.into_iter().map(|(n, (a, b))| (n, format!("198.51.{}.{}", a, b))).collect(),
            links: links.into_iter().collect::<BTreeSet<_>>().into_iter().collect(),
            dns,
            search,
            options,
        })
}

const PREAMBLE: &str = "127.0.0.1\tlocalhost\n::1\tlocalhost ip6-localhost ip6-loopback\nfe00::\tip6-localnet\nff00::\tip6-mcastprefix\nff02::1\tip6-allnodes\nff02::2\tip6-allrouters\n";

fn ip_on(v: &Value) -> String {
    let nets = v["NetworkSettings"]["Networks"].as_object().unwrap();
    nets.values().next().unwrap()["IPAddress"].as_str().unwrap().to_string()
}

proptest! {
    #![proptest_config(common::config(8))]

    /// B-05 / B-06 / B-07: a running container's /etc/hosts is Docker's preamble,
    /// the --add-host entries, one `IP alias ID name` line per --link, then its own
    /// address naming `host.domain host` (or `host`); its resolv.conf carries the
    /// --dns-option values on one `options` line (embedded DNS: `ndots:0` when none),
    /// and inspect reports them as HostConfig.DnsOptions.
    #[test]
    #[ignore = "system: needs root and cgroup2 (scripts/bug_pbt_system.sh)"]
    fn b05_prop_generated_etc_files_match_docker(c in files_case()) {
        let s = Sys::new();
        let net = match c.net {
            Net::Bridge => "bridge".to_string(),
            Net::Custom => {
                run_ok(&s, &["network", "create", "pbtnet"]);
                "pbtnet".to_string()
            }
        };
        let mut targets = Vec::new();
        for (i, alias) in c.links.iter().enumerate() {
            let name = format!("tgt{}", i);
            let id = run_ok(&s, &["run", "-d", "--name", &name, "--network", &net, common::IMAGE, "sleep", "1000"]).trim().to_string();
            let ip = ip_on(&inspect(&s, &id));
            targets.push((name, alias.clone(), id, ip));
        }
        let mut a: Vec<String> = vec!["run".into(), "-d".into(), "--network".into(), net.clone(), "-h".into(), c.hostname.clone()];
        if !c.domain.is_empty() {
            a.extend(["--domainname".into(), c.domain.clone()]);
        }
        for (n, ip) in &c.extra {
            a.extend(["--add-host".into(), format!("{}:{}", n, ip)]);
        }
        for (name, alias, _, _) in &targets {
            a.extend(["--link".into(), format!("{}:{}", name, alias)]);
        }
        for d in &c.dns {
            a.extend(["--dns".into(), d.clone()]);
        }
        for d in &c.search {
            a.extend(["--dns-search".into(), d.clone()]);
        }
        for o in &c.options {
            a.extend(["--dns-option".into(), o.clone()]);
        }
        a.extend([common::IMAGE.into(), "sleep".into(), "1000".into()]);
        let refs: Vec<&str> = a.iter().map(|x| x.as_str()).collect();
        let id = run_ok(&s, &refs).trim().to_string();
        let v = inspect(&s, &id);
        let own_ip = ip_on(&v);
        prop_assert_eq!(&v["HostConfig"]["DnsOptions"], &json!(c.options));

        let hosts = run_ok(&s, &["exec", &id, "cat", "/etc/hosts"]);
        let mut want = PREAMBLE.to_string();
        for (n, ip) in &c.extra {
            want.push_str(&format!("{}\t{}\n", ip, n));
        }
        for (name, alias, tid, ip) in &targets {
            want.push_str(&format!("{}\t{} {} {}\n", ip, alias, &tid[..12], name));
        }
        let names = if c.domain.is_empty() { c.hostname.clone() } else { format!("{}.{} {}", c.hostname, c.domain, c.hostname) };
        want.push_str(&format!("{}\t{}\n", own_ip, names));
        prop_assert_eq!(hosts, want);

        let resolv = run_ok(&s, &["exec", &id, "cat", "/etc/resolv.conf"]);
        let only = |k: &str| -> Vec<String> { resolv.lines().filter(|l| l.starts_with(k)).map(String::from).collect() };
        let (options, search, ns) = (only("options"), only("search"), only("nameserver"));
        let user_opts = format!("options {}", c.options.join(" "));
        let user_search = format!("search {}", c.search.join(" "));
        match c.net {
            Net::Custom => {
                prop_assert_eq!(ns, vec!["nameserver 127.0.0.11".to_string()], "{}", resolv);
                let want_opts = if c.options.is_empty() { "options ndots:0".to_string() } else { user_opts };
                prop_assert_eq!(options, vec![want_opts], "{}", resolv);
                if !c.search.is_empty() {
                    prop_assert_eq!(&search, &vec![user_search.clone()], "{}", resolv);
                }
            }
            Net::Bridge => {
                if !c.options.is_empty() {
                    prop_assert_eq!(&options, &vec![user_opts.clone()], "{}", resolv);
                } else if !c.dns.is_empty() {
                    prop_assert!(options.is_empty(), "{}", resolv);
                }
                if !c.search.is_empty() {
                    prop_assert_eq!(&search, &vec![user_search.clone()], "{}", resolv);
                }
                if !c.dns.is_empty() {
                    let want_ns: Vec<String> = c.dns.iter().map(|d| format!("nameserver {}", d)).collect();
                    prop_assert_eq!(ns, want_ns, "{}", resolv);
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------------
// C-03, C-04: --cgroup-parent and --cgroupns.

#[derive(Clone, Copy, Debug)]
enum Ns {
    Default,
    Private,
    Host,
}

proptest! {
    #![proptest_config(common::config(8))]

    /// C-03 / C-04: the container's cgroup is `<parent>/<id>` (leading `/` of the
    /// parent ignored; `fast-docker/<id>` without a parent), seen as such with
    /// `--cgroupns host` and as `/` in a private cgroup namespace; inspect reports
    /// HostConfig.CgroupParent as given and CgroupnsMode (default "private").
    #[test]
    #[ignore = "system: needs root and cgroup2 (scripts/bug_pbt_system.sh)"]
    fn c03_prop_cgroup_parent_and_namespace(runs in proptest::collection::vec((
        prop_oneof![Just(String::new()), Just("/".to_string()), "pbtcg[a-z]{3}", "/pbtcg[a-z]{3}/sub", "pbtcg[a-z]{3}/a/b"],
        prop_oneof![Just(Ns::Default), Just(Ns::Private), Just(Ns::Host)],
    ), 1..4)) {
        let s = Sys::new();
        let mut made = BTreeSet::new();
        for (parent, ns) in &runs {
            let mut a = vec!["run", "-d", "--network", "none"];
            if !parent.is_empty() {
                a.extend(["--cgroup-parent", parent.as_str()]);
            }
            match ns {
                Ns::Default => {}
                Ns::Private => a.extend(["--cgroupns", "private"]),
                Ns::Host => a.extend(["--cgroupns", "host"]),
            }
            a.extend([common::IMAGE, "cat", "/proc/self/cgroup"]);
            let id = run_ok(&s, &a).trim().to_string();
            run_ok(&s, &["wait", &id]);
            let out = run_ok(&s, &["logs", &id]);
            let v2 = out.lines().find(|l| l.starts_with("0::")).unwrap_or_default().to_string();
            let p = parent.trim_start_matches('/');
            if !p.is_empty() {
                made.insert(p.split('/').next().unwrap().to_string());
            }
            let path = if p.is_empty() { format!("/fast-docker/{}", id) } else { format!("/{}/{}", p.trim_end_matches('/'), id) };
            let want = match ns {
                Ns::Host => format!("0::{}", path),
                _ => "0::/".to_string(),
            };
            prop_assert_eq!(v2, want, "parent {:?} ns {:?}", parent, ns);
            let v = inspect(&s, &id);
            prop_assert_eq!(&v["HostConfig"]["CgroupParent"], &json!(parent));
            let mode = match ns {
                Ns::Host => "host",
                _ => "private",
            };
            prop_assert_eq!(&v["HostConfig"]["CgroupnsMode"], &json!(mode));
            run_ok(&s, &["rm", "-f", &id]);
        }
        for top in made {
            remove_cgroup_tree(&std::path::Path::new("/sys/fs/cgroup").join(top));
        }
    }
}

fn remove_cgroup_tree(p: &std::path::Path) {
    if let Ok(rd) = std::fs::read_dir(p) {
        for e in rd.flatten() {
            if e.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                remove_cgroup_tree(&e.path());
            }
        }
    }
    let _ = std::fs::remove_dir(p);
}

// ---------------------------------------------------------------------------------
// C-10: IPAMConfig.LinkLocalIPs (Engine API).

/// The local /32 addresses in /proc/net/fib_trie output.
fn local_addrs(fib: &str) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    let mut last = String::new();
    for l in fib.lines() {
        let t = l.trim_start_matches([' ', '|', '+', '-']).trim();
        if l.contains("|-- ") {
            last = t.to_string();
        } else if t.starts_with("/32 host LOCAL") {
            out.insert(last.clone());
        }
    }
    out
}

proptest! {
    #![proptest_config(common::config(8))]

    /// C-10: the link-local IPs requested in IPAMConfig.LinkLocalIPs at create are
    /// configured on the container's interface (and nothing else in 169.254/16); an
    /// invalid one makes the start fail naming it.
    #[test]
    #[ignore = "system: needs root and cgroup2 (scripts/bug_pbt_system.sh)"]
    fn c10_prop_api_link_local_ips_are_configured(
        addrs in proptest::collection::btree_set((1u8..255, 1u8..255).prop_map(|(a, b)| format!("169.254.{}.{}", a, b)), 0..3),
        bad in proptest::option::weighted(0.25, prop_oneof![Just("169.254.1"), Just("fe80::1%eth0"), Just(" 169.254.9.9")]),
    ) {
        let mut s = Sys::new();
        run_ok(&s, &["network", "create", "pbtll"]);
        let mut req: Vec<String> = addrs.iter().cloned().collect();
        if let Some(b) = bad {
            req.push(b.to_string());
        }
        let body = json!({
            "Image": common::IMAGE,
            "Cmd": ["cat", "/proc/net/fib_trie"],
            "HostConfig": {"NetworkMode": "pbtll"},
            "NetworkingConfig": {"EndpointsConfig": {"pbtll": {"IPAMConfig": {"LinkLocalIPs": req}}}},
        });
        let (status, _, out) = s.api("POST", "/containers/create", Some(&body.to_string()));
        prop_assert_eq!(status, 201, "{}", out);
        let id = serde_json::from_str::<Value>(&out).unwrap()["Id"].as_str().unwrap().to_string();
        let (status, _, out) = s.api("POST", &format!("/containers/{}/start", id), None);
        if let Some(b) = bad {
            prop_assert!(status >= 400, "start of {:?} gave {} {}", req, status, out);
            prop_assert!(out.contains(&format!("invalid link-local address {}", b)), "{}", out);
            return Ok(());
        }
        prop_assert_eq!(status, 204, "{}", out);
        run_ok(&s, &["wait", &id]);
        let fib = run_ok(&s, &["logs", &id]);
        let got: BTreeSet<String> = local_addrs(&fib).into_iter().filter(|a| a.starts_with("169.254.")).collect();
        prop_assert_eq!(got, addrs);
    }
}
