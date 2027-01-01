//! What survives a machine that loses power, and what running commands see: store
//! records and image layers after a crash (G-67, G-68), commits of a container
//! (G-33, G-35), the output of detached execs (G-34), the size of a new terminal (G-69)
//! and variables the client has not set (G-72).

use crate::common::{self, bin, Sys, IMAGE};
use proptest::prelude::*;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::os::fd::FromRawFd;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

fn sh(program: &str, args: &[&str]) {
    let o = Command::new(program).args(args).output().unwrap();
    assert!(o.status.success(), "{} {:?}: {}", program, args, String::from_utf8_lossy(&o.stderr));
}

// ---------------------------------------------------------------- G-67, G-68

/// An ext4 file system in a file, and its state as a crash leaves it: a copy of the
/// block device without what the page cache still holds.
struct Disk {
    dir: PathBuf,
    mounted: Vec<PathBuf>,
}

impl Disk {
    fn new() -> Disk {
        let dir = std::env::temp_dir().join(format!("fast-docker-pbt-disk-{}-{:?}", std::process::id(), Instant::now()).replace([' ', '{', '}', ':', ','], ""));
        std::fs::create_dir_all(&dir).unwrap();
        let mut disk = Disk { dir, mounted: vec![] };
        let image = disk.dir.join("live.img");
        std::fs::File::create(&image).unwrap().set_len(192 << 20).unwrap();
        sh("mkfs.ext4", &["-q", "-E", "lazy_itable_init=0,lazy_journal_init=0", image.to_str().unwrap()]);
        disk.mount("live");
        disk
    }

    /// The commit interval keeps the kernel's own timer out of the experiment.
    fn mount(&mut self, name: &str) -> PathBuf {
        let (image, at) = (self.dir.join(format!("{name}.img")), self.dir.join(name));
        std::fs::create_dir_all(&at).unwrap();
        sh("mount", &["-o", "loop,commit=300", image.to_str().unwrap(), at.to_str().unwrap()]);
        self.mounted.push(at.clone());
        at
    }

    fn live(&self) -> PathBuf {
        self.dir.join("live")
    }

    /// Commits the journal, as its five second timer does, and cuts the power.
    fn crash(&mut self) -> PathBuf {
        let mut f = std::fs::File::create(self.live().join("unrelated")).unwrap();
        f.write_all(b"x").unwrap();
        f.sync_all().unwrap();
        std::fs::copy(self.dir.join("live.img"), self.dir.join("crashed.img")).unwrap();
        self.mount("crashed")
    }
}

impl Drop for Disk {
    fn drop(&mut self) {
        for m in self.mounted.iter().rev() {
            let _ = Command::new("umount").args(["-R", m.to_str().unwrap()]).status();
        }
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn files(dir: &Path, base: &Path, out: &mut BTreeMap<PathBuf, Vec<u8>>) {
    for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let t = e.file_type().unwrap();
        if t.is_dir() {
            files(&e.path(), base, out);
        } else if t.is_file() {
            out.insert(e.path().strip_prefix(base).unwrap().to_path_buf(), std::fs::read(e.path()).unwrap());
        }
    }
}

fn store(root: &Path, below: &str) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut out = BTreeMap::new();
    files(&root.join(below), root, &mut out);
    out
}

fn on(root: &Path, args: &[&str]) -> String {
    let o = Command::new(bin()).env("FAST_DOCKER_ROOT", root).args(args).output().unwrap();
    assert!(o.status.success(), "{:?}: {}", args, String::from_utf8_lossy(&o.stderr));
    String::from_utf8_lossy(&o.stdout).trim().to_string()
}

fn tar_of(dir: &Path, name: &str, contents: &[(String, Vec<u8>)]) -> PathBuf {
    let tree = dir.join(format!("{name}-tree"));
    for (path, data) in contents {
        let p = tree.join(path);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, data).unwrap();
    }
    let tar = dir.join(format!("{name}.tar"));
    sh("tar", &["-C", tree.to_str().unwrap(), "-cf", tar.to_str().unwrap(), "."]);
    tar
}

fn layer_files() -> impl Strategy<Value = Vec<(String, Vec<u8>)>> {
    proptest::collection::btree_map("[a-z]{1,4}/[a-z]{1,4}x", (any::<u8>(), prop_oneof![1usize..5000, 100_000usize..400_000]), 1..8)
        .prop_map(|m| m.into_iter().map(|(name, (seed, len))| (name, (0..len).map(|i| (i % 249) as u8 ^ seed).collect())).collect())
}

proptest! {
    #![proptest_config(common::config(4))]

    /// G-67: after a power loss every container, network and volume record that
    /// exists can be read, and so can every listing.
    #[test]
    #[ignore = "system: needs root and cgroup2 (scripts/bug_pbt_system.sh)"]
    fn g67_prop_records_survive_a_power_loss(containers in 1usize..4, volumes in 0usize..3, label in "[a-z]{1,300}") {
        let mut disk = Disk::new();
        let root = disk.live().join("root");
        let tar = tar_of(&disk.dir, "base", &[("bin/x".into(), b"x".to_vec())]);
        on(&root, &["import", tar.to_str().unwrap(), "base"]);
        Command::new("sync").status().unwrap();
        for i in 0..volumes {
            on(&root, &["volume", "create", "--label", &format!("l={label}"), &format!("v{i}")]);
        }
        for i in 0..containers {
            on(&root, &["create", "--network", "none", "--label", &format!("l={label}"), "--name", &format!("c{i}"), "base", "/bin/x"]);
        }
        let before: BTreeMap<_, _> = store(&root, "").into_iter().filter(|(p, _)| p.extension().is_some_and(|e| e == "json")).collect();
        let crashed = disk.crash().join("root");
        let after: BTreeMap<_, _> = store(&crashed, "").into_iter().filter(|(p, _)| p.extension().is_some_and(|e| e == "json")).collect();
        prop_assert_eq!(after.len(), before.len());
        for (path, data) in &after {
            prop_assert!(serde_json::from_slice::<Value>(data).is_ok(), "{} holds {} bytes", path.display(), data.len());
        }
        prop_assert_eq!(on(&crashed, &["ps", "-aq"]).lines().count(), containers);
        prop_assert_eq!(on(&crashed, &["volume", "ls", "-q"]).lines().count(), volumes);
    }

}

proptest! {
    #![proptest_config(common::config(16))]

    /// G-68: a layer that has its final name after a power loss has all of its
    /// files and its archive, however the image was made and whether or not the
    /// archive of its base had to be made again.
    #[test]
    #[ignore = "system: needs root and cgroup2 (scripts/bug_pbt_system.sh)"]
    fn g68_prop_layers_survive_a_power_loss(base in layer_files(), added in layer_files(), how in prop_oneof![1 => Just(0u8), 3 => Just(1), 1 => Just(2)], archived in any::<bool>()) {
        let mut disk = Disk::new();
        let root = disk.live().join("root");
        let tar = tar_of(&disk.dir, "base", &base);
        on(&root, &["import", tar.to_str().unwrap(), "base"]);
        if !archived {
            for path in store(&root, "image").into_keys().filter(|p| p.extension().is_some_and(|e| e == "blob" || e == "blobinfo")) {
                std::fs::remove_file(root.join(path)).unwrap();
            }
        }
        if how > 0 {
            let ctx = disk.dir.join("ctx");
            for (path, data) in &added {
                let p = ctx.join("new").join(path);
                std::fs::create_dir_all(p.parent().unwrap()).unwrap();
                std::fs::write(p, data).unwrap();
            }
            std::fs::write(ctx.join("Dockerfile"), "FROM base\nCOPY new /new\n").unwrap();
            on(&root, &["build", "-q", "-t", "built", ctx.to_str().unwrap()]);
        }
        if how > 1 {
            let saved = disk.dir.join("saved.tar");
            on(&root, &["save", "-o", saved.to_str().unwrap(), "built"]);
            on(&root, &["rmi", "-f", "built", "base"]);
            on(&root, &["load", "-i", saved.to_str().unwrap()]);
        }
        let before = store(&root, "image");
        let crashed = disk.crash().join("root");
        let after = store(&crashed, "image");
        prop_assert!(after.len() > base.len());
        for (path, data) in &after {
            let want = &before[path];
            prop_assert!(data == want, "{}: {} bytes instead of {}", path.display(), data.len(), want.len());
        }
        let image = if how > 0 { "built" } else { "base" };
        let flat = on(&crashed, &["create", "--network", "none", image, "/x"]);
        let archive = disk.dir.join("flat.tar");
        on(&crashed, &["export", "-o", archive.to_str().unwrap(), &flat]);
        let listing = Command::new("tar").arg("-tf").arg(&archive).output().unwrap();
        prop_assert!(base.iter().all(|(p, _)| String::from_utf8_lossy(&listing.stdout).lines().any(|l| l.trim_start_matches("./") == p)));
    }

}

proptest! {
    #![proptest_config(common::config(4))]

    // ------------------------------------------------------------ G-33

    /// G-33: an image committed from a container that keeps writing holds the files
    /// of one moment: two counters written one after the other never differ by more
    /// than the write in between, whatever lies between them in the layer.
    #[test]
    #[ignore = "system: needs root and cgroup2 (scripts/bug_pbt_system.sh)"]
    fn g33_prop_commit_sees_one_moment(bulk in proptest::collection::vec(8u64..40, 1..4), rounds in 1usize..3) {
        let s = Sys::new();
        let fill: String = bulk.iter().enumerate().map(|(i, mib)| format!("dd if=/dev/zero of=/w/m{i} bs=1M count={mib} 2>/dev/null; ")).collect();
        let counters: Vec<String> = ["a", "m0a", "n", "z"].iter().map(|n| format!("printf %08d $i 1<>/w/{n}")).collect();
        let script = format!("mkdir /w; {fill}i=0; {c}; echo ready; while :; do i=$((i+1)); {c}; done", c = counters.join("; "));
        let o = s.fast_docker(&["run", "-d", "--network", "none", "--name", "busy", IMAGE, "bash", "-c", &script]);
        prop_assert!(o.ok(), "{:?}", o);
        let deadline = Instant::now() + Duration::from_secs(60);
        while !s.fast_docker(&["logs", "busy"]).stdout.contains("ready") {
            prop_assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(50));
        }
        for _ in 0..rounds {
            let o = s.fast_docker(&["commit", "busy", "snapshot"]);
            prop_assert!(o.ok(), "{:?}", o);
            let o = s.fast_docker(&["run", "--rm", "--network", "none", "snapshot", "bash", "-c", "for f in a m0a n z; do cat /w/$f; echo; done"]);
            let seen: Vec<i64> = o.stdout.lines().map(|l| l.parse::<i64>().unwrap()).collect();
            prop_assert_eq!(seen.len(), 4);
            prop_assert!(seen.iter().max().unwrap() - seen.iter().min().unwrap() <= 1, "{:?}", seen);
            let state = s.fast_docker(&["inspect", "--format", "{{.State.Status}}", "busy"]);
            prop_assert_eq!(state.stdout.trim(), "running");
        }
    }

    // ------------------------------------------------------------ G-35

    /// G-35, G-85: a container can be committed in any state, and every commit that
    /// made an image, and no other, is an event of its container with the image, its
    /// reference and the message.
    #[test]
    #[ignore = "system: needs root and cgroup2 (scripts/bug_pbt_system.sh)"]
    fn g35_prop_commits_are_events(commits in proptest::collection::vec((proptest::option::of("[a-z]{1,8}"), proptest::option::of("[a-z ]{1,12}x"), any::<bool>()), 1..5), state in 0u8..3) {
        let s = Sys::new();
        let (how, command) = [(&["create"][..], "true"), (&["run", "-dt"], "cat"), (&["run", "-i"], "true")][state as usize];
        let o = s.fast_docker(&[how, &["--network", "none", "--name", "c", IMAGE, command]].concat());
        prop_assert!(o.ok(), "{:?}", o);
        let mut want = Vec::new();
        for (tag, message, valid) in &commits {
            let mut args = vec!["commit"];
            if let Some(m) = message {
                args.extend(["-m", m]);
            }
            if !valid {
                args.extend(["-c", "BOGUS x"]);
            }
            args.push("c");
            args.extend(tag.as_deref());
            let o = s.fast_docker(&args);
            prop_assert_eq!(o.ok(), *valid, "{:?}", o);
            if *valid {
                let reference = tag.as_ref().map(|t| format!("{t}:latest")).unwrap_or_default();
                want.push((message.clone().unwrap_or_default(), o.stdout.trim().to_string(), reference));
            }
        }
        let events = s.fast_docker(&["events", "--since", "0", "--until", "0s", "--filter", "event=commit", "--format", "{{json .}}"]).stdout;
        let got: Vec<_> = events.lines().map(|l| {
            let e: Value = serde_json::from_str(l).unwrap();
            assert_eq!((&e["Type"], &e["Actor"]["Attributes"]["name"]), (&json!("container"), &json!("c")));
            let a = |k: &str| e["Actor"]["Attributes"][k].as_str().unwrap().to_string();
            (a("comment"), a("imageID"), a("imageRef"))
        }).collect();
        prop_assert_eq!(got, want);
    }

    // ------------------------------------------------------------ G-34

    /// G-34: what a detached exec writes reaches nobody: not the engine's own
    /// output, and the exec still runs to its end.
    #[test]
    #[ignore = "system: needs root and cgroup2 (scripts/bug_pbt_system.sh)"]
    fn g34_prop_detached_exec_output_is_discarded(words in proptest::collection::vec("[a-z]{6,12}", 1..4), to_stderr in any::<bool>(), attach in any::<bool>(), code in 0i32..4) {
        let s = Sys::new();
        let log = s.root.join("engine.log");
        let out = std::fs::File::create(&log).unwrap();
        let engine = Running(s.cmd().args(["system", "service", "--socket", s.sock.to_str().unwrap()]).stdout(out.try_clone().unwrap()).stderr(out).spawn().unwrap());
        let deadline = Instant::now() + Duration::from_secs(20);
        while std::os::unix::net::UnixStream::connect(&s.sock).is_err() {
            prop_assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(20));
        }
        let o = s.fast_docker(&["run", "-d", "--network", "none", "--name", "c", IMAGE, "sleep", "100"]);
        prop_assert!(o.ok(), "{:?}", o);
        let script = format!("echo {}{}; exit {code}", words.join(" "), if to_stderr { " >&2" } else { "" });
        let body = json!({"Cmd": ["sh", "-c", script], "AttachStdout": attach, "AttachStderr": attach});
        let (_, _, created) = s.api_on_running("POST", "/containers/c/exec", &body.to_string());
        let id = serde_json::from_str::<Value>(&created).unwrap()["Id"].as_str().unwrap().to_string();
        let (status, _, answer) = s.api_on_running("POST", &format!("/exec/{id}/start"), &json!({"Detach": true}).to_string());
        prop_assert_eq!((status, answer.as_str()), (200, ""));
        let ended = loop {
            let (_, _, info) = s.api_on_running("GET", &format!("/exec/{id}/json"), "");
            let info: Value = serde_json::from_str(&info).unwrap();
            if info["Running"] == false {
                break info["ExitCode"].clone();
            }
            prop_assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(20));
        };
        drop(engine);
        prop_assert_eq!(ended, json!(code));
        let log = std::fs::read_to_string(&log).unwrap();
        prop_assert!(!words.iter().any(|w| log.contains(w.as_str())), "{}", log);
    }

    // ------------------------------------------------------------ G-69

    /// G-69: the first thing a process reads from its terminal is the size of the
    /// client's, for `run`, `exec` and the API's `ConsoleSize` alike.
    #[test]
    #[ignore = "system: needs root and cgroup2 (scripts/bug_pbt_system.sh)"]
    fn g69_prop_terminals_start_with_the_size_of_the_client(rows in 1u16..300, cols in 1u16..500) {
        let mut s = Sys::new();
        let want = format!("{rows} {cols}");
        let o = s.fast_docker(&["run", "-d", "--network", "none", "--name", "c", IMAGE, "sleep", "100"]);
        prop_assert!(o.ok(), "{:?}", o);
        let size = ["stty", "size"];
        prop_assert_eq!(on_terminal(&s, rows, cols, &[&["run", "--rm", "-t", "--network", "none", IMAGE][..], &size].concat()), want.clone());
        prop_assert_eq!(on_terminal(&s, rows, cols, &[&["exec", "-t", "c"][..], &size].concat()), want.clone());

        let create = json!({"Image": IMAGE, "Cmd": size, "Tty": true, "HostConfig": {"NetworkMode": "none", "ConsoleSize": [rows, cols]}});
        let (status, _, body) = s.api("POST", "/containers/create?name=sized", Some(&create.to_string()));
        prop_assert_eq!(status, 201, "{}", body);
        s.api("POST", "/containers/sized/start", None);
        s.api("POST", "/containers/sized/wait", None);
        let logged = s.fast_docker(&["logs", "sized"]).stdout;
        prop_assert_eq!(logged.trim(), want.as_str());

        let (_, _, created) = s.api("POST", "/containers/c/exec", Some(&json!({"Cmd": ["sh", "-c", "stty size >/data/size; echo >/data/done"], "Tty": true}).to_string()));
        let id = serde_json::from_str::<Value>(&created).unwrap()["Id"].as_str().unwrap().to_string();
        s.api("POST", &format!("/exec/{id}/start"), Some(&json!({"Detach": true, "Tty": true, "ConsoleSize": [rows, cols]}).to_string()));
        let deadline = Instant::now() + Duration::from_secs(20);
        while !s.fast_docker(&["exec", "c", "cat", "/data/done"]).ok() {
            prop_assert!(Instant::now() < deadline);
        }
        let written = s.fast_docker(&["exec", "c", "cat", "/data/size"]).stdout;
        prop_assert_eq!(written.trim(), want.as_str());
    }

    // ------------------------------------------------------------ G-72

    /// G-72: `exec -e NAME` gives the process the client's value, and no variable of
    /// that name when the client has none, even one the container was created with.
    #[test]
    #[ignore = "system: needs root and cgroup2 (scripts/bug_pbt_system.sh)"]
    fn g72_prop_exec_environment_has_only_set_names(own in proptest::option::of("[a-z]{1,6}"), client in proptest::option::of("[a-z]{0,6}")) {
        let s = Sys::new();
        let mut args = vec!["run", "-d", "--network", "none", "--name", "c"];
        let given = own.as_ref().map(|v| format!("G72={v}"));
        if let Some(e) = &given {
            args.extend(["-e", e]);
        }
        args.extend([IMAGE, "sleep", "100"]);
        let o = s.fast_docker(&args);
        prop_assert!(o.ok(), "{:?}", o);
        let mut c = s.cmd();
        c.env_remove("G72").args(["exec", "-e", "G72", "c", "env"]);
        if let Some(v) = &client {
            c.env("G72", v);
        }
        let out = String::from_utf8(c.output().unwrap().stdout).unwrap();
        let got: Vec<&str> = out.lines().filter(|l| l.starts_with("G72")).collect();
        let want: Vec<String> = client.iter().map(|v| format!("G72={v}")).collect();
        prop_assert_eq!(got, want.iter().map(String::as_str).collect::<Vec<_>>());
    }
}

/// A service that ends with its test.
struct Running(std::process::Child);

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Runs the CLI on a new terminal of the given size; returns what it shows.
fn on_terminal(s: &Sys, rows: u16, cols: u16, args: &[&str]) -> String {
    let (mut master, mut slave) = (0, 0);
    let size = libc::winsize { ws_row: rows, ws_col: cols, ws_xpixel: 0, ws_ypixel: 0 };
    let r = unsafe { libc::openpty(&mut master, &mut slave, std::ptr::null_mut(), std::ptr::null_mut(), &size) };
    assert_eq!(r, 0);
    let (mut master, slave) = unsafe { (std::fs::File::from_raw_fd(master), std::fs::File::from_raw_fd(slave)) };
    let mut c = s.cmd();
    c.args(args).stdin(slave.try_clone().unwrap()).stdout(slave.try_clone().unwrap()).stderr(slave);
    let mut child = c.spawn().unwrap();
    drop(c);
    let mut out = Vec::new();
    let mut buf = [0u8; 4096];
    while let Ok(n) = master.read(&mut buf) {
        if n == 0 {
            break;
        }
        out.extend_from_slice(&buf[..n]);
    }
    assert!(child.wait().unwrap().success(), "{:?}: {}", args, String::from_utf8_lossy(&out));
    String::from_utf8_lossy(&out).trim().to_string()
}
