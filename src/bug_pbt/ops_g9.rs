//! Past-bug properties of what a restart of the machine changes and of client
//! variables in `run` (tests/bug_pbt/bugs: G-65, G-71, G-72, G-74).

use super::*;
use proptest::prelude::*;

const STATUSES: [&str; 7] = ["created", "running", "restarting", "paused", "exited", "dead", "removing"];

/// Docker's rule: after a daemon restart `always` containers that ever ran start
/// again, `unless-stopped` ones too unless the user stopped them.
fn starts_again(policy: &str, ran: bool, stopped: bool) -> bool {
    ran && (policy == "always" || (policy == "unless-stopped" && !stopped))
}

proptest! {
    #![proptest_config(ProptestConfig { failure_persistence: None, ..ProptestConfig::default() })]

    /// G-74: the machine may be replaced only while no container would notice: none
    /// runs and none would be started by the boot.
    #[test]
    fn g74_prop_the_machine_restarts_only_when_no_container_notices(status in proptest::sample::select(STATUSES.to_vec()), policy in proptest::sample::select(vec!["", "no", "always", "unless-stopped", "on-failure"]), ran in any::<bool>(), stopped in any::<bool>()) {
        let mut c = Container::default();
        c.spec.restart_policy = policy.into();
        c.state.status = status.into();
        c.state.started_at = i128::from(ran);
        c.state.stopping = stopped;
        let settled = ["created", "exited", "dead"].contains(&status);
        prop_assert_eq!(unchanged_by_reboot(&c), settled && !starts_again(policy, ran, stopped));
    }
}

/// G-65: preparing a container after the boot records how it ended when the
/// machine took it down, and returns it exactly when it starts again.
#[test]
fn g65_prop_boot_records_the_end_of_interrupted_containers() {
    crate::ops::bug_pbt_g8::isolated("ops::bug_pbt_g9::g65_prop_boot_records_the_end_of_interrupted_containers", || {
        let config = ProptestConfig { cases: 48, failure_persistence: None, ..ProptestConfig::default() };
        proptest!(config, |(status in prop_oneof![Just("running"), Just("restarting"), Just("exited")], policy in proptest::sample::select(vec!["no", "always", "unless-stopped"]), finished in 0i128..3000, stopped in any::<bool>())| {
            let mut c = Container { id: util::random_id(), name: format!("c{}", util::random_id()), created: 1, ..Default::default() };
            c.spec.restart_policy = policy.into();
            c.create().unwrap();
            c.update_state(|s| {
                s.status = status.into();
                s.started_at = 2000;
                s.finished_at = finished;
                s.exit_code = 3;
                s.stopping = stopped;
            }).unwrap();
            let again = prepare_after_boot(&c).unwrap();
            prop_assert_eq!(again.is_some(), starts_again(policy, true, stopped));
            let s = c.current().unwrap().state;
            prop_assert_eq!(&s.status, "exited");
            if status == "exited" || finished >= 2000 {
                prop_assert_eq!((s.exit_code, s.finished_at), (3, finished));
            } else {
                prop_assert_eq!(s.exit_code, 137);
                prop_assert!(s.finished_at > 3000);
            }
        });
    });
}

/// G-71, G-72: `-e NAME` takes the client's value and is left out when the client
/// has none, and `-v ~…` is below the client's home directory.
#[test]
fn g71_prop_run_takes_names_and_home_from_the_client() {
    crate::ops::bug_pbt_g8::isolated("ops::bug_pbt_g9::g71_prop_run_takes_names_and_home_from_the_client", || {
        let config = ProptestConfig { cases: 64, failure_persistence: None, ..ProptestConfig::default() };
        proptest!(config, |(user in proptest::option::of("[a-z]{1,8}"), name in "[a-z]{1,8}", bare in any::<bool>())| {
            let home = util::root().join("client-home");
            let mut client = BTreeMap::from([("HOME", home.to_str().unwrap().to_string())]);
            client.extend(user.iter().map(|u| ("USER", u.clone())));
            std::env::set_var("USER", "root-in-the-vm");
            std::env::set_var("HOME", util::root().join("vm-home"));
            std::env::set_var("FAST_DOCKER_VM_CLIENT_ENV", serde_json::to_string(&client).unwrap());
            let want: Vec<String> = user.iter().map(|u| format!("USER={u}")).chain(["A=1".to_string()]).collect();
            prop_assert_eq!(merge_env(&["A=1".into()], &["USER".into()]), want);
            let (spec, source) = if bare { ("~:/x".to_string(), home) } else { (format!("~/{name}:/x"), home.join(&name)) };
            let m = parse_volume(&spec).unwrap();
            prop_assert_eq!((m.kind.as_str(), m.source.as_str()), ("bind", source.to_str().unwrap()));
        });
    });
}
