//! G6b system properties: `export` and `cp` against real containers.
//! B-16 (export adds the missing init-layer files), F-53 (cp with relative host
//! paths), F-54 (export -o relative), F-55 (export of a running container leaves
//! mounts out and finishes), F-56 (export refuses to write a tar to a terminal).

use crate::common::{self, Sys};
use proptest::prelude::*;
use proptest::test_runner::{TestCaseError, TestRunner};
use std::collections::BTreeMap;
use std::io::Read;
use std::os::fd::{FromRawFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};


#[derive(Debug, Clone, PartialEq)]
enum Kind {
    File(Vec<u8>, u32),
    Dir,
    Link(String),
}

/// A tar listing: normalized path -> (kind, number of entries with that path).
type Listing = BTreeMap<String, (Kind, usize)>;

fn norm(p: &str) -> String {
    p.trim_start_matches("./").trim_end_matches('/').to_string()
}

fn list_tar(bytes: &[u8]) -> Listing {
    let mut out: Listing = BTreeMap::new();
    let mut a = tar::Archive::new(bytes);
    for e in a.entries().unwrap() {
        let mut e = e.unwrap();
        let path = norm(&e.path().unwrap().to_string_lossy());
        if path.is_empty() {
            continue;
        }
        let mode = e.header().mode().unwrap() & 0o7777;
        let kind = match e.header().entry_type() {
            tar::EntryType::Directory => Kind::Dir,
            tar::EntryType::Symlink => Kind::Link(e.link_name().unwrap().unwrap().to_string_lossy().into()),
            _ => {
                let mut v = Vec::new();
                e.read_to_end(&mut v).unwrap();
                Kind::File(v, mode)
            }
        };
        let slot = out.entry(path).or_insert((kind.clone(), 0));
        slot.0 = kind;
        slot.1 += 1;
    }
    out
}

fn scratch(s: &Sys, tag: &str) -> PathBuf {
    let n = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
    let d = s.root.join("g6b-host").join(format!("{}-{}", tag, n));
    std::fs::create_dir_all(&d).unwrap();
    d
}

/// Runs fast-docker with `cwd` as working directory and a deadline; None on timeout.
fn fast_docker_at(s: &Sys, cwd: &Path, args: &[&str], secs: u64) -> Option<common::Out> {
    let mut c = s.cmd();
    c.args(args).current_dir(cwd).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    wait_deadline(c.spawn().unwrap(), secs)
}

fn wait_deadline(mut child: std::process::Child, secs: u64) -> Option<common::Out> {
    let mut so = child.stdout.take();
    let mut se = child.stderr.take();
    let t1 = std::thread::spawn(move || {
        let mut v = Vec::new();
        if let Some(r) = so.as_mut() {
            let _ = r.read_to_end(&mut v);
        }
        v
    });
    let t2 = std::thread::spawn(move || {
        let mut v = Vec::new();
        if let Some(r) = se.as_mut() {
            let _ = r.read_to_end(&mut v);
        }
        v
    });
    let deadline = Instant::now() + Duration::from_secs(secs);
    let status = loop {
        if let Some(st) = child.try_wait().unwrap() {
            break Some(st);
        }
        if Instant::now() > deadline {
            let _ = child.kill();
            let _ = child.wait();
            break None;
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    let stdout = t1.join().unwrap();
    let stderr = t2.join().unwrap();
    status.map(|st| common::Out { code: st.code().unwrap_or(-1), stdout: String::from_utf8_lossy(&stdout).into(), stderr: String::from_utf8_lossy(&stderr).into() })
}

/// Builds a tar of `files` (relative path -> kind) for `fast-docker import`.
fn image_tar(dir: &Path, files: &[(String, Kind)]) -> PathBuf {
    let path = dir.join("image.tar");
    let mut b = tar::Builder::new(std::fs::File::create(&path).unwrap());
    let mut dirs = std::collections::BTreeSet::new();
    for (p, _) in files {
        let mut acc = PathBuf::new();
        let comps: Vec<_> = Path::new(p).components().collect();
        for c in &comps[..comps.len() - 1] {
            acc.push(c);
            dirs.insert(acc.to_string_lossy().to_string());
        }
    }
    for (p, k) in files {
        if matches!(k, Kind::Dir) {
            dirs.insert(p.clone());
        }
    }
    for d in &dirs {
        let mut h = tar::Header::new_gnu();
        h.set_entry_type(tar::EntryType::Directory);
        h.set_mode(0o755);
        h.set_size(0);
        h.set_uid(0);
        h.set_gid(0);
        b.append_data(&mut h, format!("{}/", d), std::io::empty()).unwrap();
    }
    for (p, k) in files {
        let mut h = tar::Header::new_gnu();
        h.set_uid(0);
        h.set_gid(0);
        match k {
            Kind::Dir => {}
            Kind::File(data, mode) => {
                h.set_entry_type(tar::EntryType::Regular);
                h.set_mode(*mode);
                h.set_size(data.len() as u64);
                b.append_data(&mut h, p, &data[..]).unwrap();
            }
            Kind::Link(t) => {
                h.set_entry_type(tar::EntryType::Symlink);
                h.set_mode(0o777);
                h.set_size(0);
                b.append_link(&mut h, p, t).unwrap();
            }
        }
    }
    b.into_inner().unwrap();
    path
}

fn content() -> impl Strategy<Value = Vec<u8>> {
    proptest::collection::vec(any::<u8>(), 1..64)
}

fn name() -> impl Strategy<Value = String> {
    "[a-z][a-z0-9]{0,6}"
}

fn imported_container(s: &Sys, dir: &Path, files: &[(String, Kind)], tag: &str) -> Result<String, TestCaseError> {
    let tar = image_tar(dir, files);
    let o = s.fast_docker(&["import", tar.to_str().unwrap(), tag]);
    prop_assert!(o.ok(), "import: {:?}", o);
    let o = s.fast_docker(&["create", "--network", "none", tag, "/bin/true"]);
    prop_assert!(o.ok(), "create: {:?}", o);
    Ok(o.stdout.trim().to_string())
}

const INIT: [&str; 4] = [".dockerenv", "etc/hostname", "etc/hosts", "etc/resolv.conf"];

#[derive(Debug, Clone)]
enum Init {
    Missing,
    Present(Kind),
}

fn init_state(i: usize) -> BoxedStrategy<Init> {
    let mut opts: Vec<BoxedStrategy<Init>> = vec![
        Just(Init::Missing).boxed(),
        Just(Init::Missing).boxed(),
        (content(), prop::sample::select(vec![0o644u32, 0o600, 0o755])).prop_map(|(c, m)| Init::Present(Kind::File(c, m))).boxed(),
        prop::sample::select(vec!["/elsewhere", "../x", "dangling"]).prop_map(|t| Init::Present(Kind::Link(t.to_string()))).boxed(),
    ];
    if i == 2 {
        opts.push(Just(Init::Present(Kind::Dir)).boxed());
    }
    prop::strategy::Union::new(opts).boxed()
}

fn b16_case() -> impl Strategy<Value = (Vec<Init>, Vec<(String, Vec<u8>)>)> {
    let states = (init_state(0), init_state(1), init_state(2), init_state(3)).prop_map(|(a, b, c, d)| vec![a, b, c, d]);
    let extra = proptest::collection::vec((prop::sample::select(vec!["data", "etc", "opt/x"]), name(), content()).prop_map(|(d, n, c)| (format!("{}/{}", d, n), c)), 0..3);
    (states, extra).prop_filter("at least one init file missing", |(st, _)| st.iter().any(|s| matches!(s, Init::Missing)))
}

/// B-16. Contract: `export` of a container contains each init-layer file
/// (.dockerenv, etc/hostname, etc/hosts, etc/resolv.conf) exactly once: what the
/// rootfs has, unchanged; a missing one as an empty root-owned file (0755 for
/// .dockerenv, 0644 otherwise). Every other rootfs path is exported once, as is.
#[test]
#[ignore = "system: needs root and cgroup2 (scripts/bug_pbt_system.sh)"]
fn b16_prop_export_has_each_init_file_once_and_keeps_existing_ones() {
    let s = Sys::new();
    let mut runner = TestRunner::new(common::config(6));
    let n = std::cell::Cell::new(0u32);
    runner
        .run(&b16_case(), |(states, extra)| {
            n.set(n.get() + 1);
            let n = n.get();
            let dir = scratch(&s, "b16");
            let mut files: Vec<(String, Kind)> = Vec::new();
            for (p, st) in INIT.iter().zip(&states) {
                if let Init::Present(k) = st {
                    files.push((p.to_string(), k.clone()));
                    if matches!(k, Kind::Dir) {
                        files.push((format!("{}/inner", p), Kind::File(b"in".to_vec(), 0o644)));
                    }
                }
            }
            for (p, c) in &extra {
                if !files.iter().any(|(q, _)| q == p || p.starts_with(&format!("{}/", q))) {
                    files.push((p.clone(), Kind::File(c.clone(), 0o644)));
                }
            }
            let id = imported_container(&s, &dir, &files, &format!("b16:{}", n))?;
            let out = dir.join("out.tar");
            let o = s.fast_docker(&["export", "-o", out.to_str().unwrap(), &id]);
            prop_assert!(o.ok(), "export: {:?}", o);
            let listing = list_tar(&std::fs::read(&out).unwrap());
            for (p, st) in INIT.iter().zip(&states) {
                let got = listing.get(*p);
                let want = match st {
                    Init::Missing => Kind::File(Vec::new(), if *p == ".dockerenv" { 0o755 } else { 0o644 }),
                    Init::Present(k) => k.clone(),
                };
                prop_assert_eq!(got, Some(&(want, 1)), "init file {} in {:?}", p, listing.keys().collect::<Vec<_>>());
            }
            for (p, k) in &files {
                prop_assert_eq!(listing.get(p), Some(&(k.clone(), 1)), "rootfs path {}", p);
            }
            let _ = s.fast_docker(&["rm", &id]);
            Ok(())
        })
        .unwrap();
}

/// Original report: an exported container had no init-layer files at all.
#[test]
#[ignore = "system: needs root and cgroup2 (scripts/bug_pbt_system.sh)"]
fn b16_example_export_of_minimal_rootfs() {
    let s = Sys::new();
    let dir = scratch(&s, "b16e");
    let id = imported_container(&s, &dir, &[("bin/x".into(), Kind::File(b"x".to_vec(), 0o755))], "b16e:1").unwrap();
    let out = dir.join("o.tar");
    assert!(s.fast_docker(&["export", "-o", out.to_str().unwrap(), &id]).ok());
    let l = list_tar(&std::fs::read(&out).unwrap());
    for p in INIT {
        assert!(l.contains_key(p), "{} missing: {:?}", p, l.keys().collect::<Vec<_>>());
    }
}

fn rel_form() -> impl Strategy<Value = (Option<String>, String, bool)> {
    // (subdirectory to create, file name, prefix with "./")
    (proptest::option::of(name()), name(), any::<bool>())
}

fn rel_path(sub: &Option<String>, file: &str, dot: bool) -> String {
    let base = match sub {
        Some(d) => format!("{}/{}", d, file),
        None => file.to_string(),
    };
    if dot {
        format!("./{}", base)
    } else {
        base
    }
}

/// F-53. Contract: `cp` resolves a relative host path against the caller's working
/// directory, in both directions, for a stopped container (whose rootfs is mounted
/// in a helper that changes directory). Out: `cp c:/data/F REL` writes cwd/REL
/// (or cwd/REL/F when REL is an existing directory). In: `cp REL c:/data/` puts
/// the host file under /data/<basename>.
#[test]
#[ignore = "system: needs root and cgroup2 (scripts/bug_pbt_system.sh)"]
fn f53_prop_cp_relative_host_paths_resolve_against_cwd() {
    let s = Sys::new();
    let mut runner = TestRunner::new(common::config(6));
    let n = std::cell::Cell::new(0u32);
    let case = (name(), content(), rel_form(), any::<bool>(), rel_form(), content());
    runner
        .run(&case, |(fname, data, (osub, ofile, odot), dst_is_dir, (isub, ifile, idot), idata)| {
            n.set(n.get() + 1);
            let n = n.get();
            let dir = scratch(&s, "f53");
            let cwd = dir.join("cwd");
            std::fs::create_dir_all(&cwd).unwrap();
            let src = format!("data/{}", fname);
            let id = imported_container(&s, &dir, &[(src.clone(), Kind::File(data.clone(), 0o644))], &format!("f53:{}", n))?;
            // Out of the container.
            if let Some(d) = &osub {
                std::fs::create_dir_all(cwd.join(d)).unwrap();
            }
            let rel = rel_path(&osub, &ofile, odot);
            if dst_is_dir {
                std::fs::create_dir_all(cwd.join(&rel)).unwrap();
            }
            let o = fast_docker_at(&s, &cwd, &["cp", &format!("{}:/{}", id, src), &rel], 60).expect("cp out timed out");
            prop_assert!(o.ok(), "cp out: {:?}", o);
            let want = if dst_is_dir { cwd.join(&rel).join(&fname) } else { cwd.join(&rel) };
            prop_assert_eq!(std::fs::read(&want).ok(), Some(data.clone()), "cp out to {} (cwd {})", rel, cwd.display());
            // Into the container.
            if let Some(d) = &isub {
                std::fs::create_dir_all(cwd.join(d)).unwrap();
            }
            let irel = rel_path(&isub, &format!("in-{}", ifile), idot);
            std::fs::write(cwd.join(&irel), &idata).unwrap();
            let o = fast_docker_at(&s, &cwd, &["cp", &irel, &format!("{}:/data/", id)], 60).expect("cp in timed out");
            prop_assert!(o.ok(), "cp in: {:?}", o);
            let out = dir.join("x.tar");
            prop_assert!(s.fast_docker(&["export", "-o", out.to_str().unwrap(), &id]).ok());
            let l = list_tar(&std::fs::read(&out).unwrap());
            let inside = format!("data/in-{}", ifile);
            prop_assert_eq!(l.get(&inside).map(|(k, _)| k.clone()), Some(Kind::File(idata.clone(), 0o644)), "cp in of {}", irel);
            let _ = s.fast_docker(&["rm", &id]);
            Ok(())
        })
        .unwrap();
}

/// Original report: `docker cp c:/etc/hostname ./out` of a stopped container wrote
/// `out` under the layer store instead of the current directory.
#[test]
#[ignore = "system: needs root and cgroup2 (scripts/bug_pbt_system.sh)"]
fn f53_example_cp_out_to_dot_relative() {
    let s = Sys::new();
    let dir = scratch(&s, "f53e");
    let id = imported_container(&s, &dir, &[("etc/hostname".into(), Kind::File(b"h\n".to_vec(), 0o644))], "f53e:1").unwrap();
    let o = fast_docker_at(&s, &dir, &["cp", &format!("{}:/etc/hostname", id), "./out"], 60).unwrap();
    assert!(o.ok(), "{:?}", o);
    assert_eq!(std::fs::read(dir.join("out")).unwrap(), b"h\n");
}

/// F-54. Contract: `export -o REL` of a stopped container writes the tar at
/// cwd/REL (the caller's directory), and it is the container's filesystem.
#[test]
#[ignore = "system: needs root and cgroup2 (scripts/bug_pbt_system.sh)"]
fn f54_prop_export_output_relative_to_cwd() {
    let s = Sys::new();
    let mut runner = TestRunner::new(common::config(6));
    let n = std::cell::Cell::new(0u32);
    runner
        .run(&(name(), content(), rel_form(), any::<bool>()), |(fname, data, (sub, file, dot), preexisting)| {
            n.set(n.get() + 1);
            let n = n.get();
            let dir = scratch(&s, "f54");
            let cwd = dir.join("cwd");
            std::fs::create_dir_all(&cwd).unwrap();
            let p = format!("data/{}", fname);
            let id = imported_container(&s, &dir, &[(p.clone(), Kind::File(data.clone(), 0o644))], &format!("f54:{}", n))?;
            if let Some(d) = &sub {
                std::fs::create_dir_all(cwd.join(d)).unwrap();
            }
            let rel = rel_path(&sub, &format!("{}.tar", file), dot);
            if preexisting {
                std::fs::write(cwd.join(&rel), b"old contents").unwrap();
            }
            let o = fast_docker_at(&s, &cwd, &["export", "-o", &rel, &id], 60).expect("export timed out");
            prop_assert!(o.ok(), "export: {:?}", o);
            let bytes = std::fs::read(cwd.join(&rel)).map_err(|e| TestCaseError::fail(format!("{} not in cwd: {}", rel, e)))?;
            let l = list_tar(&bytes);
            prop_assert_eq!(l.get(&p).map(|(k, _)| k.clone()), Some(Kind::File(data.clone(), 0o644)));
            let _ = s.fast_docker(&["rm", &id]);
            Ok(())
        })
        .unwrap();
}

#[derive(Debug, Clone)]
enum Mount {
    Volume(String, Vec<u8>),
    BindDir(Vec<u8>),
    BindFile(Vec<u8>),
}

/// F-55. Contract: `export` of a running container finishes, has the image's
/// files, and each mount point (/proc, /sys, every volume, bind-mounted directory
/// or file) is present but empty: nothing below it is exported.
#[test]
#[ignore = "system: needs root and cgroup2 (scripts/bug_pbt_system.sh)"]
fn f55_prop_export_of_running_container_leaves_mounts_empty() {
    let s = Sys::new();
    let mut cfg = common::config(4);
    cfg.max_shrink_iters = 0;
    let mut runner = TestRunner::new(cfg);
    let mount = prop_oneof![
        (name(), content()).prop_map(|(n, c)| Mount::Volume(n, c)),
        content().prop_map(Mount::BindDir),
        content().prop_map(Mount::BindFile),
    ];
    let n = std::cell::Cell::new(0u32);
    runner
        .run(&proptest::collection::vec(mount, 0..4), |mounts| {
            n.set(n.get() + 1);
            let n = n.get();
            let dir = scratch(&s, "f55");
            let mut args: Vec<String> = vec!["run".into(), "-d".into(), "--network".into(), "none".into()];
            let mut points: Vec<(String, bool)> = vec![("proc".into(), true), ("sys".into(), true)];
            for (i, m) in mounts.iter().enumerate() {
                let target = format!("mnt/m{}", i);
                match m {
                    Mount::Volume(v, c) => {
                        let vol = format!("g6b{}{}{}", n, i, v);
                        prop_assert!(s.fast_docker(&["volume", "create", &vol]).ok());
                        let o = s.fast_docker(&["volume", "inspect", &vol]);
                        let j: serde_json::Value = serde_json::from_str(&o.stdout).unwrap();
                        let mp = PathBuf::from(j[0]["Mountpoint"].as_str().unwrap());
                        std::fs::create_dir_all(mp.join("sub")).unwrap();
                        std::fs::write(mp.join("sub/f"), c).unwrap();
                        args.extend(["-v".into(), format!("{}:/{}", vol, target)]);
                        points.push((target, true));
                    }
                    Mount::BindDir(c) => {
                        let h = dir.join(format!("bind{}", i));
                        std::fs::create_dir_all(h.join("deep")).unwrap();
                        std::fs::write(h.join("deep/f"), c).unwrap();
                        args.extend(["-v".into(), format!("{}:/{}", h.display(), target)]);
                        points.push((target, true));
                    }
                    Mount::BindFile(c) => {
                        let h = dir.join(format!("file{}", i));
                        std::fs::write(&h, c).unwrap();
                        args.extend(["-v".into(), format!("{}:/{}", h.display(), target)]);
                        points.push((target, false));
                    }
                }
            }
            args.extend([common::IMAGE.to_string(), "sleep".into(), "1000".into()]);
            let a: Vec<&str> = args.iter().map(String::as_str).collect();
            let o = s.fast_docker(&a);
            prop_assert!(o.ok(), "run: {:?}", o);
            let id = o.stdout.trim().to_string();
            let out = dir.join("out.tar");
            let o = fast_docker_at(&s, &dir, &["export", "-o", out.to_str().unwrap(), &id], 40);
            let _ = s.fast_docker(&["rm", "-f", "-v", &id]);
            let o = o.ok_or_else(|| TestCaseError::fail("export of a running container did not finish in 40s"))?;
            prop_assert!(o.ok(), "export: {:?}", o);
            let l = list_tar(&std::fs::read(&out).unwrap());
            prop_assert!(l.contains_key("bin/sh"), "image files missing");
            for (p, is_dir) in &points {
                let got = l.get(p).map(|(k, _)| k.clone());
                if *is_dir {
                    prop_assert_eq!(got, Some(Kind::Dir), "mount point {}", p);
                } else {
                    prop_assert!(matches!(&got, Some(Kind::File(c, _)) if c.is_empty()), "bind file {}: {:?}", p, got);
                }
                let below: Vec<&String> = l.keys().filter(|k| k.starts_with(&format!("{}/", p))).take(5).collect();
                prop_assert!(below.is_empty(), "exported below mount point {}: {:?}", p, below);
            }
            Ok(())
        })
        .unwrap();
}

#[derive(Debug, Clone, Copy)]
enum OutMode {
    Pty,
    PtyWithOutput,
    Pipe,
    Redirect,
}

fn openpty() -> (OwnedFd, OwnedFd) {
    let (mut m, mut sl) = (0, 0);
    let r = unsafe { libc::openpty(&mut m, &mut sl, std::ptr::null_mut(), std::ptr::null(), std::ptr::null()) };
    assert_eq!(r, 0, "openpty");
    unsafe { (OwnedFd::from_raw_fd(m), OwnedFd::from_raw_fd(sl)) }
}

/// F-56. Contract: `export` without -o whose stdout is a terminal fails with
/// "cowardly refusing to save to a terminal" and writes nothing to it; with -o, or
/// with stdout a pipe or file, it writes the container's tar.
#[test]
#[ignore = "system: needs root and cgroup2 (scripts/bug_pbt_system.sh)"]
fn f56_prop_export_refuses_terminal_stdout_only() {
    let s = Sys::new();
    let mut cfg = common::config(6);
    cfg.max_shrink_iters = 0;
    let mut runner = TestRunner::new(cfg);
    let modes = prop::sample::select(vec![OutMode::Pty, OutMode::Pty, OutMode::PtyWithOutput, OutMode::Pipe, OutMode::Redirect]);
    runner
        .run(&(modes, any::<bool>()), |(mode, running)| {
            let dir = scratch(&s, "f56");
            let o = if running { s.fast_docker(&["run", "-d", "--network", "none", common::IMAGE, "sleep", "1000"]) } else { s.fast_docker(&["create", "--network", "none", common::IMAGE, "true"]) };
            prop_assert!(o.ok(), "{:?}", o);
            let id = o.stdout.trim().to_string();
            let file = dir.join("o.tar");
            let mut c = s.cmd();
            c.arg("export");
            if matches!(mode, OutMode::PtyWithOutput) {
                c.args(["-o", file.to_str().unwrap()]);
            }
            c.arg(&id).stdin(Stdio::null()).stderr(Stdio::piped());
            let mut reader = None;
            match mode {
                OutMode::Pty | OutMode::PtyWithOutput => {
                    let (m, sl) = openpty();
                    c.stdout(Stdio::from(sl));
                    let mut mf = std::fs::File::from(m);
                    reader = Some(std::thread::spawn(move || {
                        let mut v = Vec::new();
                        let mut buf = [0u8; 65536];
                        // EIO once the slave side is closed by every process.
                        while let Ok(k) = mf.read(&mut buf) {
                            if k == 0 {
                                break;
                            }
                            v.extend_from_slice(&buf[..k]);
                        }
                        v
                    }));
                }
                OutMode::Pipe => {
                    c.stdout(Stdio::piped());
                }
                OutMode::Redirect => {
                    c.stdout(Stdio::from(std::fs::File::create(&file).unwrap()));
                }
            }
            let child = c.spawn().unwrap();
            drop(c);
            let res = wait_deadline(child, 60);
            let tty_bytes = reader.map(|r| r.join().unwrap()).unwrap_or_default();
            let _ = s.fast_docker(&["rm", "-f", &id]);
            let o = res.ok_or_else(|| TestCaseError::fail(format!("export ({:?}) did not finish", mode)))?;
            match mode {
                OutMode::Pty => {
                    prop_assert!(!o.ok(), "export to a terminal succeeded");
                    prop_assert!(o.stderr.contains("cowardly refusing to save to a terminal"), "{:?}", o);
                    prop_assert!(tty_bytes.is_empty(), "{} bytes written to the terminal", tty_bytes.len());
                }
                _ => {
                    prop_assert!(o.ok(), "export ({:?}): {:?}", mode, o);
                    let bytes = if matches!(mode, OutMode::Pipe) { o.stdout.clone().into_bytes() } else { std::fs::read(&file).unwrap() };
                    if matches!(mode, OutMode::Pipe) {
                        // stdout was decoded lossily; only check the tar header magic.
                        prop_assert!(bytes.len() > 512 && &bytes[257..262] == b"ustar", "no tar on the pipe");
                    } else {
                        prop_assert!(list_tar(&bytes).contains_key("bin/sh"), "tar lacks bin/sh");
                    }
                    prop_assert!(tty_bytes.is_empty(), "{} bytes written to the terminal with -o", tty_bytes.len());
                }
            }
            Ok(())
        })
        .unwrap();
}
