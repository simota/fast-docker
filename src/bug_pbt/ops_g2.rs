//! Property tests for past bugs in container operation errors (rename, kill,
//! rm) — tests/bug_pbt/bugs/{A-37,A-38,A-39,B-14}.json. Each case runs in a
//! child process with an isolated FAST_DOCKER_ROOT; a "running" record uses this
//! test process's own PID (as `ops::tests` does), so no container is started.
//! Expected texts are Docker 29's, written out here.

use super::*;
use proptest::prelude::*;
use proptest::test_runner::{TestCaseError, TestRunner};

fn isolated(test: &str, body: impl FnOnce()) {
    if std::env::var("FAST_DOCKER_OPS_G2_TEST").as_deref() == Ok(test) {
        body();
        return;
    }
    let root = std::env::temp_dir().join(format!("fast-docker-ops-g2-{}", util::random_id()));
    fs::create_dir_all(&root).unwrap();
    let out = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", test, "--nocapture", "--test-threads=1"])
        .env("FAST_DOCKER_OPS_G2_TEST", test)
        .env("FAST_DOCKER_ROOT", &root)
        .output()
        .unwrap();
    let _ = fs::remove_dir_all(&root);
    let text = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    assert!(out.status.success(), "child case failed:\n{}", text);
    assert!(text.contains("1 passed"), "child ran no test:\n{}", text);
}

fn check<S: Strategy>(cases: u32, strategy: S, f: impl Fn(S::Value) -> Result<(), TestCaseError>)
where
    S::Value: std::fmt::Debug,
{
    let config = ProptestConfig { cases, failure_persistence: None, ..ProptestConfig::default() };
    if let Err(e) = TestRunner::new(config).run(&strategy, f) {
        panic!("{}", e);
    }
}

/// Distinct case-local container records; returns them reloaded from the store.
fn make(tag: usize, names: &[String]) -> Vec<Container> {
    for old in container::list_all().unwrap() {
        container::remove_dir(&old).unwrap();
    }
    names
        .iter()
        .enumerate()
        .map(|(i, n)| {
            let mut c = Container { id: format!("{:032x}{:032x}", tag + 1, i + 1), name: n.clone(), created: 1 + i as i128, ..Default::default() };
            c.create().unwrap();
            c.update_state(|s| s.status = "created".into()).unwrap();
            container::find(&c.id).unwrap()
        })
        .collect()
}

fn mark_running(c: &Container) -> Container {
    let pid = unsafe { libc::getpid() };
    let pid_start = util::process_start_time(pid).unwrap();
    c.update_state(|s| {
        s.status = "running".into();
        s.pid = pid;
        s.pid_start = pid_start;
    })
    .unwrap();
    container::find(&c.id).unwrap()
}

/// A valid container name of at least two characters (valid under Docker's
/// `^[a-zA-Z0-9][a-zA-Z0-9_.-]+$`).
fn valid_name() -> impl Strategy<Value = String> {
    "[a-zA-Z0-9][a-zA-Z0-9_.-]{1,10}"
}

/// A name Docker rejects: empty, bad first character, or an illegal character.
fn invalid_name() -> impl Strategy<Value = String> {
    prop_oneof![
        Just(String::new()),
        ("[_.-]", "[a-z0-9]{0,6}").prop_map(|(a, b)| format!("{}{}", a, b)),
        ("[a-z0-9]{0,4}", "[ !@#$%^&*()+=:;,?\\\\é]", "[a-z0-9]{0,4}").prop_map(|(a, b, c)| format!("{}{}{}", a, b, c)),
    ]
}

static CASE: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

fn next_case() -> usize {
    CASE.fetch_add(1, std::sync::atomic::Ordering::Relaxed) * 64
}

#[derive(Debug, Clone)]
enum Target {
    Own { slash: bool },
    Other { idx: usize, slash: bool },
    Invalid(String),
    Fresh(String),
}

/// A-37 + B-14: renaming answers, in Docker's words, (a) the same-name error
/// for the container's own name (with or without '/'), (b) "Error when
/// allocating new name: invalid container name (...)" for names Docker
/// rejects, (c) a conflict naming the holder's ID for another container's
/// name, and (d) succeeds for a free valid name. Failed renames change nothing.
#[test]
fn a37_b14_prop_rename_errors_match_docker() {
    isolated("ops::bug_pbt_g2::a37_b14_prop_rename_errors_match_docker", || {
        let names = prop::collection::btree_set(valid_name(), 2..5).prop_map(|s| s.into_iter().collect::<Vec<_>>());
        let target = prop_oneof![
            any::<bool>().prop_map(|slash| Target::Own { slash }),
            (0usize..8, any::<bool>()).prop_map(|(idx, slash)| Target::Other { idx, slash }),
            invalid_name().prop_map(Target::Invalid),
            valid_name().prop_map(Target::Fresh),
        ];
        check(96, (names, 0usize..8, target), |(names, who, target)| {
            let tag = next_case();
            let cs = make(tag, &names);
            let me = &cs[who % cs.len()];
            let (arg, want): (String, Option<String>) = match &target {
                Target::Own { slash } => (format!("{}{}", if *slash { "/" } else { "" }, me.name), Some("Renaming a container with the same name as its current name".into())),
                Target::Other { idx, slash } => {
                    let others: Vec<&Container> = cs.iter().filter(|c| c.id != me.id).collect();
                    let h = others[idx % others.len()];
                    (
                        format!("{}{}", if *slash { "/" } else { "" }, h.name),
                        Some(format!("Error when allocating new name: Conflict. The container name \"/{}\" is already in use by container \"{}\". You have to remove (or rename) that container to be able to reuse that name.", h.name, h.id)),
                    )
                }
                Target::Invalid(n) => (n.clone(), Some(format!("Error when allocating new name: invalid container name ({}): only [a-zA-Z0-9][a-zA-Z0-9_.-] are allowed", n.trim_start_matches('/')))),
                Target::Fresh(n) if names.contains(n) => return Ok(()),
                Target::Fresh(n) => (n.clone(), None),
            };
            let res = rename(me, &arg);
            let after = container::find(&me.id).unwrap();
            match want {
                Some(msg) => {
                    let e = res.expect_err("rename must fail");
                    prop_assert_eq!(e.to_string(), msg, "rename {} -> {:?}", me.name, arg);
                    prop_assert_eq!(&after.name, &me.name);
                }
                None => {
                    prop_assert!(res.is_ok(), "rename {} -> {:?}: {:?}", me.name, arg, res.err());
                    prop_assert_eq!(&after.name, &arg);
                }
            }
            Ok(())
        });
    });
}

/// A-37: the conflict names the holder.
#[test]
fn a37_example_conflict_names_holder() {
    isolated("ops::bug_pbt_g2::a37_example_conflict_names_holder", || {
        let cs = make(1000, &["web".into(), "db".into()]);
        let e = rename(&cs[0], "db").unwrap_err().to_string();
        assert!(e.contains(&format!("already in use by container \"{}\"", cs[1].id)), "{}", e);
    });
}

/// B-14: the two cases from the commit.
#[test]
fn b14_example_same_and_invalid_name() {
    isolated("ops::bug_pbt_g2::b14_example_same_and_invalid_name", || {
        let cs = make(2000, &["web".into()]);
        assert_eq!(rename(&cs[0], "web").unwrap_err().to_string(), "Renaming a container with the same name as its current name");
        assert!(rename(&cs[0], "bad name").unwrap_err().to_string().starts_with("Error when allocating new name: invalid container name (bad name)"));
    });
}

fn bad_signal() -> impl Strategy<Value = String> {
    prop_oneof![
        "[A-Za-z]{1,7}",
        "SIG[A-Z]{0,5}",
        "[0-9]{1,2}[a-z]{1,2}",
        Just(String::new()),
        Just("SIGKIL".to_string()),
        Just("KILLL".to_string()),
        Just("sig-term".to_string()),
    ]
}

/// A-38: kill with a signal Docker does not know fails with
/// "cannot kill container: <name>: invalid signal: <sig>" (sig verbatim).
#[test]
fn a38_prop_kill_invalid_signal_message() {
    isolated("ops::bug_pbt_g2::a38_prop_kill_invalid_signal_message", || {
        check(128, (valid_name(), bad_signal()), |(name, sig)| {
            prop_assume!(signal_number(&sig).is_err(), "only signals the engine rejects (a valid one would be sent)");
            let tag = next_case();
            let c = mark_running(&make(tag, std::slice::from_ref(&name))[0]);
            let e = kill(&c, &sig).expect_err("invalid signal");
            prop_assert_eq!(e.to_string(), format!("cannot kill container: {}: invalid signal: {}", name, sig));
            Ok(())
        });
    });
}

/// A-38: the commit's case.
#[test]
fn a38_example_kill_bogus_signal() {
    isolated("ops::bug_pbt_g2::a38_example_kill_bogus_signal", || {
        let c = mark_running(&make(3000, &["web".into()])[0]);
        assert_eq!(kill(&c, "SIGBOGUS").unwrap_err().to_string(), "cannot kill container: web: invalid signal: SIGBOGUS");
    });
}

/// A-39: removing a running container without force names it as Docker 29
/// does, without a leading '/', and leaves it in place.
#[test]
fn a39_prop_remove_running_message_has_no_slash() {
    isolated("ops::bug_pbt_g2::a39_prop_remove_running_message_has_no_slash", || {
        check(64, (valid_name(), any::<bool>()), |(name, volumes)| {
            let tag = next_case();
            let c = mark_running(&make(tag, std::slice::from_ref(&name))[0]);
            let e = remove(&c, false, volumes).expect_err("running");
            prop_assert_eq!(e.to_string(), format!("cannot remove container \"{}\": container is running: stop the container before removing or force remove", name));
            prop_assert!(container::find(&c.id).is_ok());
            c.update_state(|s| {
                s.status = "exited".into();
                s.pid = 0;
            })
            .unwrap();
            Ok(())
        });
    });
}

/// A-39: the commit's case.
#[test]
fn a39_example_rm_running() {
    isolated("ops::bug_pbt_g2::a39_example_rm_running", || {
        let c = mark_running(&make(4000, &["web".into()])[0]);
        assert!(remove(&c, false, false).unwrap_err().to_string().starts_with("cannot remove container \"web\": container is running"));
        c.update_state(|s| s.pid = 0).unwrap();
    });
}
