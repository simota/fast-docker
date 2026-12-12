//! Plugin system properties for F-44: when `plugin enable` times out, the cleanup works
//! from the handle enable created, so a failed read of the record cannot replace the
//! timeout error (and cannot pick up another incarnation).

use crate::common::{self, Sys};
use proptest::prelude::*;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

/// Damage applied to the plugin container's record while enable waits for the socket.
#[derive(Clone, Copy, Debug)]
enum Damage {
    None,
    CorruptConfig,
    ConfigIsDir,
    CorruptState,
    StateIsDir,
}

fn damage() -> impl Strategy<Value = Damage> {
    prop_oneof![Just(Damage::None), Just(Damage::CorruptConfig), Just(Damage::ConfigIsDir), Just(Damage::CorruptState), Just(Damage::StateIsDir)]
}

/// A unique `sleep` argument per case, so teardown can find the plugin's process
/// even when its record is damaged.
fn marker() -> String {
    let mut b = [0u8; 3];
    std::io::Read::read_exact(&mut std::fs::File::open("/dev/urandom").unwrap(), &mut b).unwrap();
    format!("{}", 400_000 + (u32::from(b[0]) << 8 | u32::from(b[1])))
}

/// PIDs of live `sleep MARKER` processes.
fn sleepers(marker: &str) -> Vec<i32> {
    let want = format!("sleep\0{}\0", marker);
    let mut v = Vec::new();
    for e in std::fs::read_dir("/proc").unwrap().flatten() {
        let Ok(pid) = e.file_name().to_string_lossy().parse::<i32>() else { continue };
        let cmd = std::fs::read(e.path().join("cmdline")).unwrap_or_default();
        let st = std::fs::read_to_string(e.path().join("stat")).unwrap_or_default();
        let zombie = st.rsplit_once(") ").map(|(_, r)| r.starts_with('Z')).unwrap_or(true);
        let base = cmd.strip_suffix(want.as_bytes()).filter(|b| b.is_empty() || b.ends_with(b"/"));
        if base.is_some() && !zombie {
            v.push(pid);
        }
    }
    v
}

/// Kills what a case left behind: the plugin process and the plugin's run directory.
struct Cleanup {
    marker: String,
    run_dir: Option<PathBuf>,
}
impl Drop for Cleanup {
    fn drop(&mut self) {
        for pid in sleepers(&self.marker) {
            unsafe { libc::kill(pid, libc::SIGKILL) };
        }
        if let Some(d) = &self.run_dir {
            let _ = std::fs::remove_dir_all(d);
        }
    }
}

fn create_plugin(s: &Sys, marker: &str) {
    let ctx = s.root.join("ctx");
    std::fs::create_dir_all(ctx.join("rootfs")).unwrap();
    let st = Command::new("tar").arg("-C").arg(ctx.join("rootfs")).arg("-xf").arg(common::rootfs_tar()).status().unwrap();
    assert!(st.success());
    std::fs::write(
        ctx.join("config.json"),
        format!(r#"{{"description":"g8","entrypoint":["sleep","{}"],"interface":{{"socket":"g8.sock","types":["docker.volumedriver/1.0"]}},"network":{{"type":"none"}}}}"#, marker),
    )
    .unwrap();
    let o = s.fast_docker(&["plugin", "create", "g8p:latest", ctx.to_str().unwrap()]);
    assert!(o.ok(), "{:?}", o);
}

/// The only container directory in the store, once its state says running.
fn running_record(root: &Path, deadline: Instant) -> Option<PathBuf> {
    while Instant::now() < deadline {
        for e in std::fs::read_dir(root.join("containers")).into_iter().flatten().flatten() {
            if e.file_name().to_string_lossy().starts_with('.') {
                continue;
            }
            if std::fs::read_to_string(e.path().join("state.json")).map(|t| t.contains("\"running\"")).unwrap_or(false) {
                return Some(e.path());
            }
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    None
}

fn apply(dir: &Path, d: Damage) {
    let (file, as_dir) = match d {
        Damage::None => return,
        Damage::CorruptConfig => ("config.json", false),
        Damage::ConfigIsDir => ("config.json", true),
        Damage::CorruptState => ("state.json", false),
        Damage::StateIsDir => ("state.json", true),
    };
    let p = dir.join(file);
    let _ = std::fs::remove_file(&p);
    if as_dir {
        std::fs::create_dir_all(&p).unwrap();
    } else {
        std::fs::write(&p, "{\"id\": ").unwrap();
    }
}

/// Runs `plugin enable --timeout T` on a plugin that never creates its socket,
/// applying `d` to its container record while enable waits. Returns enable's output,
/// the marker and the plugin run directory (from the error message).
fn enable_times_out(s: &Sys, timeout: u64, d: Damage, cleanup: &mut Cleanup) -> common::Out {
    create_plugin(s, &cleanup.marker);
    let root = s.root.clone();
    let t = std::thread::spawn(move || {
        // Damage the record well before the deadline (the shim has started it).
        if let Some(dir) = running_record(&root, Instant::now() + Duration::from_millis(timeout * 1000 - 300)) {
            apply(&dir, d);
            true
        } else {
            false
        }
    });
    let o = s.fast_docker(&["plugin", "enable", "--timeout", &timeout.to_string(), "g8p:latest"]);
    let damaged = t.join().unwrap();
    if let Some(sock) = o.stderr.split_whitespace().find(|w| w.starts_with("/run/") && w.ends_with("/g8.sock")) {
        cleanup.run_dir = Path::new(sock).parent().map(Path::to_path_buf);
    }
    assert!(damaged, "the plugin container never ran before the deadline: {:?}", o);
    o
}

/// F-44 example: the plugin container's config.json is corrupt when the timeout fires.
#[test]
#[ignore = "system: needs root and cgroup2 (scripts/bug_pbt_system.sh)"]
fn f44_example_timeout_error_survives_a_corrupt_record() {
    let s = Sys::new();
    let mut c = Cleanup { marker: marker(), run_dir: None };
    let o = enable_times_out(&s, 1, Damage::CorruptConfig, &mut c);
    assert!(!o.ok() && o.stderr.contains("did not create its socket"), "{:?}", o);
}

proptest! {
    #![proptest_config(common::config(4))]

    /// F-44: whatever happens to the plugin container's record while enable waits, a
    /// timed-out enable fails with the timeout error (the cleanup reads nothing back by ID).
    #[test]
    #[ignore = "system: needs root and cgroup2 (scripts/bug_pbt_system.sh)"]
    fn f44_prop_timeout_is_reported_whatever_the_record_holds(timeout in 1u64..=2, d in damage()) {
        let s = Sys::new();
        let mut c = Cleanup { marker: marker(), run_dir: None };
        let o = enable_times_out(&s, timeout, d, &mut c);
        prop_assert!(!o.ok(), "{:?}", o);
        prop_assert!(o.stderr.contains("did not create its socket") && o.stderr.contains(&format!("within {}s", timeout)), "{:?} with {:?}", o, d);
    }

    /// F-44, cleanup half: after a timed-out enable (no damage) the plugin's process is
    /// gone. Fails at HEAD: the cleanup passes `ops::remove` the handle built before
    /// start (status "created", no pid), so remove neither kills the process nor
    /// removes the record; the plugin container keeps running until the next enable.
    /// Counterexample: timeout = 1 (any timeout): `sleep MARKER` is still alive 5 s after
    /// enable returned, and the record's state.json says "running".
    #[test]
    #[ignore = "fails at HEAD: a timed-out plugin enable leaves the plugin container running"]
    fn f44_prop_timeout_stops_the_plugin_process(timeout in 1u64..=2) {
        let s = Sys::new();
        let mut c = Cleanup { marker: marker(), run_dir: None };
        let o = enable_times_out(&s, timeout, Damage::None, &mut c);
        prop_assert!(!o.ok(), "{:?}", o);
        let deadline = Instant::now() + Duration::from_secs(5);
        while !sleepers(&c.marker).is_empty() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(50));
        }
        prop_assert!(sleepers(&c.marker).is_empty(), "plugin process still running after a timed-out enable: {:?}", o);
    }
}
