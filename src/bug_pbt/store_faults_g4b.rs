//! Shared by the g4b wait properties (F-32..F-35): a child-process store per test and
//! a generator of what can happen to a container record while someone waits on it.
#![allow(dead_code)]

use crate::container::{self, Container};
use crate::util;
use proptest::prelude::*;
use proptest::test_runner::{Config, TestRunner};
use std::fs;

/// Runs `body` in a child test process with its own FAST_DOCKER_ROOT (functions under
/// test read the global store root). Copied from `ops::tests::isolated_store_case`.
pub fn isolated_store_case(test: &str, body: impl FnOnce()) {
    if std::env::var("FAST_DOCKER_G4B_STORE_TEST").as_deref() == Ok(test) {
        body();
        return;
    }
    let root = std::env::temp_dir().join(format!("fast-docker-g4b-store-{}", util::random_id()));
    fs::create_dir_all(&root).unwrap();
    let result = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", test, "--nocapture"])
        .env("FAST_DOCKER_G4B_STORE_TEST", test)
        .env("FAST_DOCKER_ROOT", &root)
        .output()
        .unwrap();
    let _ = fs::remove_dir_all(&root);
    assert!(result.status.success(), "child case failed: {}\n{}", String::from_utf8_lossy(&result.stdout), String::from_utf8_lossy(&result.stderr));
}

/// What happened to a container's record after a waiter took its handle.
#[derive(Clone, Debug)]
pub enum Fault {
    /// The container exited with this code (state committed).
    Exited(i32),
    /// The record was removed.
    Removed,
    /// The record directory exists but config.json is gone (interrupted removal).
    ConfigMissing,
    /// state.json holds these unparsable bytes.
    StateCorrupt(&'static [u8]),
    /// state.json is a directory.
    StateIsDir,
    /// config.json holds unparsable bytes.
    ConfigCorrupt(&'static [u8]),
    /// config.json names another container ID.
    ConfigIdMismatch,
    /// The ID now belongs to a new incarnation (removed and recreated) that exited.
    Replaced(i32),
}

pub fn fault() -> impl Strategy<Value = Fault> {
    prop_oneof![
        (0i32..256).prop_map(Fault::Exited),
        Just(Fault::Removed),
        Just(Fault::ConfigMissing),
        prop_oneof![Just(&b"{broken"[..]), Just(&b""[..]), Just(&b"[1]"[..]), Just(&b"{\"status\": 5}"[..])].prop_map(Fault::StateCorrupt),
        Just(Fault::StateIsDir),
        prop_oneof![Just(&b"{broken"[..]), Just(&b""[..]), Just(&b"null"[..])].prop_map(Fault::ConfigCorrupt),
        Just(Fault::ConfigIdMismatch),
        (0i32..256).prop_map(Fault::Replaced),
    ]
}

/// The outcome classes a waiter can report.
#[derive(Debug, PartialEq)]
pub enum Seen {
    Exit(i32),
    Gone,
    Error,
}

/// Creates a running-then-faulted record and returns the waiter's stale handle
/// (whose last seen exit code is `stale`).
pub fn faulted_record(n: usize, f: &Fault, stale: i32) -> Container {
    let mut c = Container { id: format!("{:064x}", 0xa000 + n), name: format!("w{}", n), created: 1, ..Default::default() };
    c.create().unwrap();
    c.update_state(|s| {
        s.status = "running".into();
        s.started_at = 1;
        s.exit_code = stale;
        // A live monitor (this process): loading keeps the recorded state.
        s.monitor_pid = std::process::id() as i32;
    })
    .unwrap();
    let handle = c.current().unwrap();
    let dir = c.dir();
    match f {
        Fault::Exited(code) => {
            c.update_state(|s| {
                s.status = "exited".into();
                s.exit_code = *code;
                s.finished_at = 2;
            })
            .unwrap();
        }
        Fault::Removed => container::remove_dir(&c).unwrap(),
        Fault::ConfigMissing => fs::remove_file(dir.join("config.json")).unwrap(),
        Fault::StateCorrupt(b) => fs::write(dir.join("state.json"), b).unwrap(),
        Fault::StateIsDir => {
            fs::remove_file(dir.join("state.json")).unwrap();
            fs::create_dir(dir.join("state.json")).unwrap();
        }
        Fault::ConfigCorrupt(b) => fs::write(dir.join("config.json"), b).unwrap(),
        Fault::ConfigIdMismatch => {
            let mut v: serde_json::Value = serde_json::from_slice(&fs::read(dir.join("config.json")).unwrap()).unwrap();
            v["id"] = serde_json::json!(format!("{:064x}", 0xffff));
            fs::write(dir.join("config.json"), serde_json::to_vec(&v).unwrap()).unwrap();
        }
        Fault::Replaced(code) => {
            container::remove_dir(&c).unwrap();
            let mut r = Container { id: c.id.clone(), name: format!("r{}", n), created: 1, ..Default::default() };
            r.create().unwrap();
            r.update_state(|s| {
                s.status = "exited".into();
                s.exit_code = *code;
                s.started_at = 1;
                s.finished_at = 2;
            })
            .unwrap();
        }
    }
    handle
}

/// Reference classification: an absent record is "gone"; any record that exists
/// but cannot be read (or no longer belongs to the handle, for handle-based
/// waits) is an error; a readable exited record reports its code.
pub fn model(f: &Fault, follows_incarnation: bool) -> Seen {
    match f {
        Fault::Exited(c) => Seen::Exit(*c),
        Fault::Removed | Fault::ConfigMissing => Seen::Gone,
        Fault::StateCorrupt(_) | Fault::StateIsDir | Fault::ConfigCorrupt(_) | Fault::ConfigIdMismatch => Seen::Error,
        Fault::Replaced(c) => {
            if follows_incarnation {
                Seen::Error
            } else {
                Seen::Exit(*c)
            }
        }
    }
}

pub fn store_runner(cases: u32) -> TestRunner {
    TestRunner::new(Config { cases, failure_persistence: None, ..Config::default() })
}

