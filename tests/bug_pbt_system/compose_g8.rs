//! Compose system properties for F-59 (`compose cp -` fans stdin out to every replica),
//! F-62 (a watch rebuild reapplies initial_sync to the recreated containers) and
//! F-67 (a signal to an attached `compose up` stops its containers).

use crate::common::{self, Sys};
use proptest::prelude::*;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const NAMES: [&str; 3] = ["a", "b.txt", "d/c"];

/// Raw stdout of `fast-docker exec CTR cat PATH`, or None when it fails.
fn cat(s: &Sys, ctr: &str, path: &str) -> Option<Vec<u8>> {
    let o = s.cmd().args(["exec", ctr, "cat", path]).stdin(Stdio::null()).stderr(Stdio::null()).output().unwrap();
    o.status.success().then_some(o.stdout)
}

fn write_tree(dir: &Path, files: &[(usize, Vec<u8>)]) {
    for (i, data) in files {
        let p = dir.join(NAMES[*i]);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, data).unwrap();
    }
}

/// Archive of `files` made by the host's tar (independent of fast-docker's archive code).
fn host_tar(dir: &Path) -> Vec<u8> {
    let o = Command::new("tar").arg("-C").arg(dir).args(["-cf", "-", "."]).output().unwrap();
    assert!(o.status.success());
    o.stdout
}

/// Archives over NAMES[..names]: 2 = top-level files only, 3 = also a file in a subdirectory.
fn files(names: usize) -> impl Strategy<Value = Vec<(usize, Vec<u8>)>> {
    proptest::collection::btree_map(0..names, proptest::collection::vec(any::<u8>(), 0..2048), 1..=names).prop_map(|m| m.into_iter().collect())
}

fn f59_case(files: &[(usize, Vec<u8>)], replicas: usize) {
    let s = Sys::new();
    let proj = s.root.join("proj");
    let src = s.root.join("src");
    std::fs::create_dir_all(&proj).unwrap();
    std::fs::create_dir_all(&src).unwrap();
    std::fs::write(proj.join("compose.yaml"), format!("services:\n  svc:\n    image: {}\n    command: [\"sleep\", \"1000\"]\n    network_mode: none\n    stop_grace_period: 1s\n    scale: {}\n", common::IMAGE, replicas)).unwrap();
    let f = proj.join("compose.yaml");
    let f = f.to_str().unwrap();
    let o = s.fast_docker(&["compose", "-f", f, "-p", "g8cp", "up", "-d"]);
    assert!(o.ok(), "{:?}", o);
    write_tree(&src, files);
    let tar = host_tar(&src);
    let o = s.fast_docker_in(&["compose", "-f", f, "-p", "g8cp", "cp", "-", "svc:/tmp"], Some(&tar));
    assert!(o.ok(), "{:?}", o);
    for r in 1..=replicas {
        let ctr = format!("g8cp-svc-{}", r);
        for (i, data) in files {
            let got = cat(&s, &ctr, &format!("/tmp/{}", NAMES[*i]));
            assert_eq!(got.as_deref(), Some(data.as_slice()), "replica {} of {}, file {}", r, replicas, NAMES[*i]);
        }
    }
}

/// F-59 example: three replicas, one file; the archive reached only the first one.
#[test]
#[ignore = "system: needs root and cgroup2 (scripts/bug_pbt_system.sh)"]
fn f59_example_stdin_archive_reaches_every_replica() {
    f59_case(&[(0, b"hi\n".to_vec())], 3);
}

proptest! {
    #![proptest_config(common::config(4))]

    /// F-59: for any archive of top-level files and any replica count,
    /// `compose cp - svc:PATH` leaves every replica with exactly the archived bytes
    /// (fan-out completeness).
    #[test]
    #[ignore = "system: needs root and cgroup2 (scripts/bug_pbt_system.sh)"]
    fn f59_prop_flat_archive_reaches_every_replica(files in files(2), replicas in 1usize..=3) {
        f59_case(&files, replicas);
    }

    /// F-59 over the whole domain (archives with a subdirectory). Fails at HEAD, before
    /// any fan-out: unpacking `./d/c` into a running container canonicalizes
    /// /proc/PID/root/tmp/d, which the kernel resolves against the host's /tmp, so a
    /// directory the archive just created in the container "does not exist".
    /// Counterexample (seed 1): files = [(2 "d/c", <random bytes>)], replicas = 2; any
    /// content and replica count fail the same way:
    /// `unpack ./d/c: No such file or directory (os error 2) while canonicalizing
    /// /proc/PID/root/tmp/d`. Same defect as plain `fast-docker cp -` into a running
    /// container's directory that exists only in the container.
    #[test]
    #[ignore = "fails at HEAD: cp - into a running container cannot unpack a subdirectory missing on the host"]
    fn f59_prop_any_archive_reaches_every_replica(files in files(NAMES.len()), replicas in 1usize..=3) {
        f59_case(&files, replicas);
    }
}

/// Host side of an initial_sync rule: NAMES[i] -> content (None = absent).
type Tree = Vec<Option<Vec<u8>>>;

/// Host edits of one round: NAMES[i] -> new content (None = delete).
type Edits = Vec<(usize, Option<Vec<u8>>)>;

fn apply(app: &Path, tree: &mut Tree, edits: &[(usize, Option<Vec<u8>>)]) {
    for (i, e) in edits {
        let p = app.join(NAMES[*i]);
        match e {
            Some(d) => {
                std::fs::create_dir_all(p.parent().unwrap()).unwrap();
                std::fs::write(&p, d).unwrap();
            }
            None => {
                let _ = std::fs::remove_file(&p);
            }
        }
        tree[*i] = e.clone();
    }
}

/// Waits until every replica's /app holds exactly the host tree (for NAMES).
fn converge(s: &Sys, tree: &Tree, replicas: usize, what: &str) {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let mut diff = Vec::new();
        for r in 1..=replicas {
            let ctr = format!("g8w-web-{}", r);
            for (i, want) in tree.iter().enumerate() {
                let got = cat(s, &ctr, &format!("/app/{}", NAMES[i]));
                if got != *want {
                    diff.push(format!("{} /app/{}: want {:?} got {:?}", ctr, NAMES[i], want.as_ref().map(|v| String::from_utf8_lossy(v).to_string()), got.map(|v| String::from_utf8_lossy(&v).to_string())));
                }
            }
        }
        if diff.is_empty() {
            return;
        }
        assert!(Instant::now() < deadline, "{}: containers did not converge to the host tree: {:?}", what, diff);
        std::thread::sleep(Duration::from_millis(200));
    }
}

fn count(log: &Path, needle: &str) -> usize {
    std::fs::read_to_string(log).unwrap_or_default().matches(needle).count()
}

fn wait_log(log: &Path, needle: &str, n: usize) {
    let deadline = Instant::now() + Duration::from_secs(90);
    while count(log, needle) < n {
        assert!(Instant::now() < deadline, "no {:?} x{} in watch log: {}", needle, n, std::fs::read_to_string(log).unwrap_or_default());
        std::thread::sleep(Duration::from_millis(100));
    }
}

struct Kill(std::process::Child);
impl Drop for Kill {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn f62_case(initial: &[(usize, Vec<u8>)], replicas: usize, rounds: &[Edits]) {
    let s = Sys::new();
    let proj = s.root.join("proj");
    let app = proj.join("app");
    std::fs::create_dir_all(&app).unwrap();
    let mut tree: Tree = vec![None; NAMES.len()];
    let init: Vec<(usize, Option<Vec<u8>>)> = initial.iter().map(|(i, d)| (*i, Some(d.clone()))).collect();
    apply(&app, &mut tree, &init);
    std::fs::write(proj.join("VERSION"), "v1\n").unwrap();
    std::fs::write(proj.join("Dockerfile"), format!("FROM {}\nCOPY VERSION /VERSION\n", common::IMAGE)).unwrap();
    std::fs::write(
        proj.join("compose.yaml"),
        format!(
            "services:\n  web:\n    build: .\n    command: [\"sleep\", \"1000\"]\n    network_mode: none\n    stop_grace_period: 1s\n    scale: {}\n    develop:\n      watch:\n        - action: sync\n          path: ./app\n          target: /app\n          initial_sync: true\n        - action: rebuild\n          path: ./VERSION\n",
            replicas
        ),
    )
    .unwrap();
    let mut b = s.cmd();
    let o = b.current_dir(&proj).args(["compose", "-p", "g8w", "build"]).output().unwrap();
    assert!(o.status.success(), "build: {}", String::from_utf8_lossy(&o.stderr));
    let log = s.root.join("watch.log");
    let out = std::fs::File::create(&log).unwrap();
    let child = s.cmd().current_dir(&proj).args(["compose", "-p", "g8w", "watch"]).stdin(Stdio::null()).stdout(out.try_clone().unwrap()).stderr(out).spawn().unwrap();
    let _watch = Kill(child);
    wait_log(&log, "Watch enabled", 1);
    converge(&s, &tree, replicas, "initial sync");
    for (r, edits) in rounds.iter().enumerate() {
        apply(&app, &mut tree, edits);
        converge(&s, &tree, replicas, "sync before rebuild");
        std::fs::write(proj.join("VERSION"), format!("v{}\n", r + 2)).unwrap();
        wait_log(&log, "successfully built", r + 1);
        converge(&s, &tree, replicas, &format!("after rebuild {}", r + 1));
    }
}

fn edits() -> impl Strategy<Value = Edits> {
    proptest::collection::vec((0..NAMES.len(), proptest::option::weighted(0.7, proptest::collection::vec(b'a'..=b'z', 1..12))), 0..3)
}

/// F-62 example: one file, one rebuild; the rebuilt container lacked /app.
#[test]
#[ignore = "system: needs root and cgroup2 (scripts/bug_pbt_system.sh)"]
fn f62_example_rebuild_reapplies_initial_sync() {
    f62_case(&[(0, b"hook1\n".to_vec())], 1, &[vec![]]);
}

proptest! {
    #![proptest_config(common::config(3))]

    /// F-62: after any sequence of host edits and rebuilds, every replica's initial_sync
    /// target holds exactly the host tree (post-rebuild convergence).
    #[test]
    #[ignore = "system: needs root and cgroup2 (scripts/bug_pbt_system.sh)"]
    fn f62_prop_rebuild_converges_to_the_host_tree(
        initial in proptest::collection::btree_map(0..NAMES.len(), proptest::collection::vec(b'a'..=b'z', 1..12), 1..=NAMES.len()),
        replicas in 1usize..=2,
        rounds in proptest::collection::vec(edits(), 1..=2),
    ) {
        let initial: Vec<(usize, Vec<u8>)> = initial.into_iter().collect();
        f62_case(&initial, replicas, &rounds);
    }
}

/// `State.Running` of a container, from `fast-docker inspect`.
fn running(s: &Sys, ctr: &str) -> bool {
    let o = s.fast_docker(&["inspect", "--format", "{{.State.Running}}", ctr]);
    assert!(o.ok(), "{:?}", o);
    o.stdout.trim() == "true"
}

fn f67_case(services: usize, signal: libc::c_int) {
    let s = Sys::new();
    let proj = s.root.join("proj");
    std::fs::create_dir_all(&proj).unwrap();
    let mut yaml = String::from("services:\n");
    for i in 0..services {
        yaml += &format!("  s{}:\n    image: {}\n    command: [\"sleep\", \"1000\"]\n    network_mode: none\n    stop_grace_period: 1s\n", i, common::IMAGE);
    }
    std::fs::write(proj.join("compose.yaml"), yaml).unwrap();
    let f = proj.join("compose.yaml");
    let mut up = s.cmd().args(["compose", "-f", f.to_str().unwrap(), "-p", "g8int", "up"]).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap();
    let ctrs: Vec<String> = (0..services).map(|i| format!("g8int-s{}-1", i)).collect();
    let deadline = Instant::now() + Duration::from_secs(30);
    while !ctrs.iter().all(|c| s.fast_docker(&["inspect", c]).ok() && running(&s, c)) {
        assert!(Instant::now() < deadline, "attached up did not start {:?}", ctrs);
        std::thread::sleep(Duration::from_millis(100));
    }
    unsafe { libc::kill(up.id() as i32, signal) };
    let deadline = Instant::now() + Duration::from_secs(60);
    let status = loop {
        if let Some(status) = up.try_wait().unwrap() {
            break status;
        }
        if Instant::now() > deadline {
            let _ = up.kill();
            panic!("attached up did not exit after signal {}", signal);
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    assert_eq!(status.code(), Some(130), "exit status of attached up after signal {}", signal);
    for c in &ctrs {
        assert!(!running(&s, c), "{} still running after signal {} to attached up", c, signal);
    }
}

/// F-67 example: Ctrl-C on `compose up` left its container running.
#[test]
#[ignore = "system: needs root and cgroup2 (scripts/bug_pbt_system.sh)"]
fn f67_example_ctrl_c_stops_the_container() {
    f67_case(1, libc::SIGINT);
}

proptest! {
    #![proptest_config(common::config(4))]

    /// F-67: for any service count and either SIGINT or SIGTERM, an attached
    /// `compose up` exits 130 and leaves none of its containers running.
    #[test]
    #[ignore = "system: needs root and cgroup2 (scripts/bug_pbt_system.sh)"]
    fn f67_prop_signal_stops_every_container(services in 1usize..=3, signal in prop_oneof![Just(libc::SIGINT), Just(libc::SIGTERM)]) {
        f67_case(services, signal);
    }
}
