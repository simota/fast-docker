//! Property tests for past bugs in atomic replacement (tests/bug_pbt/bugs/F-14.json, F-15.json).
//! Contract (docs/store-consistency.md, acceptance condition 4): concurrent
//! replacements never share a temporary file or publish partial content, and a
//! failed replacement leaves the prior target and the directory unchanged.

use super::*;
use proptest::prelude::*;
use std::collections::BTreeMap;

struct Dir(PathBuf);

impl Dir {
    fn new(tag: &str) -> Self {
        let p = std::env::temp_dir().join(format!("fdock-bugpbt-{tag}-{}-{}", std::process::id(), random_id()));
        fs::create_dir_all(&p).unwrap();
        Self(p)
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn entries(d: &Path) -> Vec<String> {
    let mut v: Vec<String> = fs::read_dir(d).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
    v.sort();
    v
}

/// Target names, several sharing a stem (`config.*`, `config`).
const TARGETS: &[&str] = &["config.json", "config.backup", "config", "state.json"];

/// A payload identifies its writer and round by its byte value and length.
fn payload(tag: u8, base: usize) -> Vec<u8> {
    vec![tag; base + usize::from(tag)]
}

fn complete(content: &[u8], base: usize) -> Option<u8> {
    let tag = *content.first()?;
    (content == payload(tag, base).as_slice()).then_some(tag)
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 24, ..ProptestConfig::default() })]

    /// F-14: for any number of concurrent writers (threads) over targets that
    /// share stems, any number of rounds and any payload size, every
    /// replacement succeeds, every concurrent read sees one writer's complete
    /// payload, each final target holds the last payload of one of its
    /// writers, and only the targets remain in the directory.
    #[test]
    fn f14_prop_concurrent_replacements_are_isolated(
        assign in proptest::collection::vec(0..TARGETS.len(), 3..8),
        rounds in 1usize..10,
        base in prop_oneof![Just(1usize), Just(4096), Just(64 * 1024), Just(256 * 1024)],
    ) {
        let dir = Dir::new("atomic");
        let paths: Vec<PathBuf> = assign.iter().map(|t| dir.0.join(TARGETS[*t])).collect();
        let tag = |w: usize, r: usize| (1 + w * 16 + r) as u8;
        let barrier = std::sync::Barrier::new(assign.len() + 1);
        let failures = std::sync::Mutex::new(Vec::<String>::new());
        std::thread::scope(|s| {
            let writers: Vec<_> = paths.iter().enumerate().map(|(w, p)| {
                let (barrier, failures) = (&barrier, &failures);
                s.spawn(move || {
                    barrier.wait();
                    for r in 0..rounds {
                        if let Err(e) = write_atomic(p, &payload(tag(w, r), base)) {
                            failures.lock().unwrap().push(format!("writer {w} round {r}: {e:#}"));
                        }
                    }
                })
            }).collect();
            barrier.wait();
            loop {
                let done = writers.iter().all(|h| h.is_finished());
                for p in &paths {
                    if let Ok(content) = fs::read(p) {
                        if complete(&content, base).is_none() {
                            failures.lock().unwrap().push(format!("partial or mixed content in {} ({} bytes)", p.display(), content.len()));
                        }
                    }
                }
                if done {
                    break;
                }
            }
        });
        let failures = failures.into_inner().unwrap();
        prop_assert!(failures.is_empty(), "{:?}", failures);
        let mut finals: BTreeMap<&str, Vec<u8>> = BTreeMap::new();
        for (w, t) in assign.iter().enumerate() {
            finals.entry(TARGETS[*t]).or_default().push(tag(w, rounds - 1));
        }
        for (name, allowed) in &finals {
            let got = complete(&fs::read(dir.0.join(name)).unwrap(), base);
            prop_assert!(got.is_some_and(|t| allowed.contains(&t)), "{} holds {:?}, expected one of {:?}", name, got, allowed);
        }
        prop_assert_eq!(entries(&dir.0), finals.keys().map(|s| s.to_string()).collect::<Vec<_>>());
    }
}

#[derive(Debug, Clone)]
enum Target {
    Absent,
    File(Vec<u8>),
    EmptyDir,
    NonEmptyDir,
}

fn target() -> impl Strategy<Value = Target> {
    prop_oneof![
        Just(Target::Absent),
        proptest::collection::vec(any::<u8>(), 0..64).prop_map(Target::File),
        Just(Target::EmptyDir),
        Just(Target::NonEmptyDir),
    ]
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 256, ..ProptestConfig::default() })]

    /// F-15: for any prior target (absent, a file, or a directory that cannot
    /// be replaced), other files in the directory and any payload, a
    /// replacement either succeeds (target = payload, no other entry added)
    /// or fails leaving the target and the directory's entries unchanged:
    /// no temporary file is left behind.
    #[test]
    fn f15_prop_failed_replacement_leaves_no_trace(
        name in prop_oneof![Just("state.json"), Just("config"), Just("x.tmp")],
        prior in target(),
        others in proptest::collection::btree_set("[a-z]{1,6}\\.json", 0..3),
        data in proptest::collection::vec(any::<u8>(), 0..8192),
    ) {
        let dir = Dir::new("atomic-fail");
        let path = dir.0.join(name);
        for o in &others {
            if o != name {
                fs::write(dir.0.join(o), b"other").unwrap();
            }
        }
        match &prior {
            Target::Absent => {}
            Target::File(b) => fs::write(&path, b).unwrap(),
            Target::EmptyDir => fs::create_dir(&path).unwrap(),
            Target::NonEmptyDir => {
                fs::create_dir(&path).unwrap();
                fs::write(path.join("inner"), b"keep").unwrap();
            }
        }
        let before = entries(&dir.0);
        let target_before = fs::read(&path).ok();
        let replaceable = matches!(prior, Target::Absent | Target::File(_));
        let result = write_atomic(&path, &data);
        prop_assert_eq!(result.is_ok(), replaceable, "result {:?}", result.as_ref().err().map(|e| format!("{e:#}")));
        if replaceable {
            prop_assert_eq!(fs::read(&path).unwrap(), data);
            let mut want = before.clone();
            if !want.contains(&name.to_string()) {
                want.push(name.to_string());
                want.sort();
            }
            prop_assert_eq!(entries(&dir.0), want);
        } else {
            prop_assert_eq!(entries(&dir.0), before);
            prop_assert_eq!(fs::read(&path).ok(), target_before);
            prop_assert!(path.is_dir());
            if matches!(prior, Target::NonEmptyDir) {
                prop_assert_eq!(fs::read(path.join("inner")).unwrap(), b"keep");
            }
        }
    }
}

/// F-14: the original reproduction: two writers of `config.json` and
/// `config.backup` (the same `config.tmp<pid>` before the fix).
#[test]
fn f14_example_equal_stems_in_one_process() {
    let dir = Dir::new("atomic-ex");
    let a = dir.0.join("config.json");
    let b = dir.0.join("config.backup");
    std::thread::scope(|s| {
        s.spawn(|| (0..50).for_each(|i| write_atomic(&a, &payload(1 + (i % 2) as u8, 64 * 1024)).unwrap()));
        s.spawn(|| (0..50).for_each(|i| write_atomic(&b, &payload(3 + (i % 2) as u8, 64 * 1024)).unwrap()));
    });
    assert!(complete(&fs::read(&a).unwrap(), 64 * 1024).is_some());
    assert!(complete(&fs::read(&b).unwrap(), 64 * 1024).is_some());
    assert_eq!(entries(&dir.0), vec!["config.backup".to_string(), "config.json".to_string()]);
}

/// F-15: a rename onto a directory fails and leaves no temporary file.
#[test]
fn f15_example_rename_failure_cleans_up() {
    let dir = Dir::new("atomic-ex2");
    let target = dir.0.join("state.json");
    fs::create_dir(&target).unwrap();
    fs::write(target.join("inner"), b"x").unwrap();
    assert!(write_atomic(&target, b"data").is_err());
    assert_eq!(entries(&dir.0), vec!["state.json".to_string()]);
}
