//! Property tests for past bugs in CLI-side error handling
//! (tests/bug_pbt/bugs/{A-35,F-41}.json). Store-reading cases run in a child
//! process with an isolated FAST_DOCKER_ROOT.

use super::*;
use proptest::prelude::*;
use proptest::test_runner::{TestCaseError, TestRunner};

fn isolated(test: &str, body: impl FnOnce()) {
    if std::env::var("FAST_DOCKER_CLI_G2_TEST").as_deref() == Ok(test) {
        body();
        return;
    }
    let root = std::env::temp_dir().join(format!("fast-docker-cli-g2-{}", util::random_id()));
    std::fs::create_dir_all(&root).unwrap();
    let out = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", test, "--nocapture", "--test-threads=1"])
        .env("FAST_DOCKER_CLI_G2_TEST", test)
        .env("FAST_DOCKER_ROOT", &root)
        .output()
        .unwrap();
    let _ = std::fs::remove_dir_all(&root);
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

// ---------------------------------------------------------------- A-35

/// A restart policy name Docker does not know, and an optional `:max` part.
fn unknown_policy() -> impl Strategy<Value = (String, Option<String>)> {
    let name = prop_oneof![
        "[a-z][a-z_-]{0,10}",
        prop::sample::select(vec!["Always", "on-failur", "unless_stopped", "no-", "never", "on-failure-"]).prop_map(String::from),
    ]
    .prop_filter("known policies are valid", |n| !["no", "always", "unless-stopped", "on-failure"].contains(&n.as_str()));
    (name, prop::option::of(prop_oneof!["[0-9]{1,3}", "[a-z]{1,3}"]))
}

fn docker_restart_message(name: &str) -> String {
    format!("invalid restart policy: unknown policy '{}'; use one of 'no', 'always', 'on-failure', or 'unless-stopped'", name)
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 256, ..ProptestConfig::default() })]

    /// A-35: `run|create --restart name[:max]` with an unknown name is
    /// rejected with Docker's text, naming only the policy name (not `:max`).
    #[test]
    fn a35_prop_cli_restart_policy_message_names_the_policy(
        (name, max) in unknown_policy(),
        run in any::<bool>(),
    ) {
        let r = match &max { Some(m) => format!("{}:{}", name, m), None => name.clone() };
        let sub = if run { "run" } else { "create" };
        let cli = Cli::try_parse_from(["fast-docker", sub, "--restart", &r, "pbt"]).map_err(|e| TestCaseError::fail(e.to_string()))?;
        let a = match cli.cmd { Cmd::Run(a) | Cmd::Create(a) => a, _ => unreachable!() };
        let e = create_opts(&a).and_then(|o| ops::validate_create(&o)).expect_err("unknown policy");
        prop_assert_eq!(e.to_string(), docker_restart_message(&name), "--restart {}", r);
    }
}

/// A-35: `docker update --restart name[:max]` with an unknown name gets the
/// same text, naming only the policy, and leaves the container unchanged.
#[test]
fn a35_prop_update_restart_policy_message_names_the_policy() {
    isolated("cli::bug_pbt_g2::a35_prop_update_restart_policy_message_names_the_policy", || {
        let mut c = Container { id: format!("{:064x}", 0x35), name: "a35".into(), created: 1, ..Default::default() };
        c.create().unwrap();
        check(128, unknown_policy(), |(name, max)| {
            let r = match &max { Some(m) => format!("{}:{}", name, m), None => name.clone() };
            let c = container::find("a35").unwrap();
            let u = ops::Update { restart: Some(r.clone()), ..Default::default() };
            let e = ops::update(&c, &u).expect_err("unknown policy");
            prop_assert_eq!(e.to_string(), docker_restart_message(&name), "update --restart {}", r);
            prop_assert_eq!(&container::find("a35").unwrap().spec.restart_policy, &c.spec.restart_policy);
            Ok(())
        });
    });
}

/// A-35: the commit's case.
#[test]
fn a35_example_restart_sometimes_with_max() {
    let cli = Cli::try_parse_from(["fast-docker", "run", "--restart", "sometimes:3", "pbt"]).unwrap();
    let Cmd::Run(a) = cli.cmd else { unreachable!() };
    let e = create_opts(&a).and_then(|o| ops::validate_create(&o)).unwrap_err();
    assert_eq!(e.to_string(), docker_restart_message("sometimes"));
}

// ---------------------------------------------------------------- F-41

#[derive(Debug, Clone, Copy)]
enum Record {
    Absent,
    Healthy,
    Corrupt(&'static str),
}

/// F-41: `inspect NAME` falls through to other object kinds only when no
/// container is named NAME. A container record that cannot be read is an
/// error (exit 1), never hidden behind a volume of the same name.
#[test]
fn f41_prop_inspect_does_not_hide_store_errors_behind_other_kinds() {
    isolated("cli::bug_pbt_g2::f41_prop_inspect_does_not_hide_store_errors_behind_other_kinds", || {
        let record = prop_oneof![
            Just(Record::Absent),
            Just(Record::Healthy),
            prop::sample::select(vec!["{broken", "{\"id\": 5}", "", "[]"]).prop_map(Record::Corrupt),
        ];
        let n = std::sync::atomic::AtomicUsize::new(0);
        check(48, (record, any::<bool>(), any::<bool>()), |(record, volume, typed)| {
            let i = n.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let name = format!("f41-{}", i);
            let _ = std::fs::remove_dir_all(container::containers_root());
            if volume {
                ops::create_volume(&name, "local", BTreeMap::new(), BTreeMap::new(), false).unwrap();
            }
            match record {
                Record::Absent => {}
                Record::Healthy | Record::Corrupt(_) => {
                    let mut c = Container { id: format!("{:064x}", 0xf41000 + i), name: name.clone(), created: 1, ..Default::default() };
                    c.create().unwrap();
                    if let Record::Corrupt(text) = record {
                        std::fs::write(c.dir().join("config.json"), text).unwrap();
                    }
                }
            }
            let kind = if typed { Some("container".to_string()) } else { None };
            let code = cmd_inspect(vec![name.clone()], None, kind, false).map_err(|e| TestCaseError::fail(format!("{:#}", e)))?;
            let want = match record {
                Record::Healthy => 0,
                Record::Corrupt(_) => 1,
                Record::Absent => i32::from(!(volume && !typed)),
            };
            prop_assert_eq!(code, want, "{:?} volume={} typed={}", record, volume, typed);
            Ok(())
        });
    });
}

/// F-41: a corrupt container record next to a same-named volume.
#[test]
fn f41_example_corrupt_container_with_same_named_volume() {
    isolated("cli::bug_pbt_g2::f41_example_corrupt_container_with_same_named_volume", || {
        ops::create_volume("shared", "local", BTreeMap::new(), BTreeMap::new(), false).unwrap();
        let mut c = Container { id: format!("{:064x}", 0xf41), name: "shared".into(), created: 1, ..Default::default() };
        c.create().unwrap();
        std::fs::write(c.dir().join("config.json"), "{broken").unwrap();
        assert_eq!(cmd_inspect(vec!["shared".into()], None, None, false).unwrap(), 1);
    });
}
