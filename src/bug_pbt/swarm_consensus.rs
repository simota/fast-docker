//! Past-bug properties of the election and replication of the managers
//! (tests/bug_pbt/bugs/G-97.json to G-104.json). The rules come from Raft (Ongaro and
//! Ousterhout, sections 5.2 and 5.4.1); tests/formal/tla/Swarm.tla and
//! tests/formal/smt/swarm_induction.py check what they give together.

use super::*;
use proptest::prelude::*;
use proptest::test_runner::{Config, TestRunner};
use std::collections::BTreeSet;

const CASE: &str = "FAST_DOCKER_BUGPBT_SWARM_CASE";

fn child(test: &str, root: &Path) -> std::process::Command {
    let mut c = std::process::Command::new(std::env::current_exe().unwrap());
    c.args(["--exact", test, "--nocapture", "--test-threads=1"]).env(CASE, test).env("FAST_DOCKER_ROOT", root);
    c
}

fn isolated(test: &str, body: impl FnOnce()) {
    if std::env::var(CASE).as_deref() == Ok(test) {
        body();
        return;
    }
    let root = std::env::temp_dir().join(format!("fast-docker-bugpbt-swarm-{}", util::random_id()));
    fs::create_dir_all(&root).unwrap();
    let result = child(test, &root).output().unwrap();
    let _ = fs::remove_dir_all(&root);
    assert!(result.status.success(), "child case failed: {}\n{}", String::from_utf8_lossy(&result.stdout), String::from_utf8_lossy(&result.stderr));
}

fn runner(cases: u32) -> TestRunner {
    TestRunner::new(Config { cases, failure_persistence: None, ..Config::default() })
}

type Rev = (u64, u64);

fn text(rev: Rev) -> String {
    format!("{}:{}", rev.0, rev.1)
}

fn write_raft(term: u64, voted: &str, leader: &str) {
    util::write_json(&raft_path(), &json!({"Term": term, "VotedFor": voted, "Leader": leader, "LeaderSeen": now()})).unwrap();
}

/// This node is the manager "me" with these revisions; `managers` have acknowledged theirs.
fn manager(own: Rev, applied: Rev, managers: &[(&str, Rev, bool)]) {
    let _ = fs::remove_dir_all(dir());
    for k in ["nodes", "services", "configs", "tasks"] {
        fs::create_dir_all(kind_dir(k)).unwrap();
    }
    util::write_json(&state_path(), &json!({"NodeID": "me", "Role": "manager", "Index": 1, "_rev": text(applied)})).unwrap();
    util::write_atomic(&rev_path(), text(own).as_bytes()).unwrap();
    for (id, rev, ready) in managers {
        let seen = if *ready { now() } else { "2020-01-01T00:00:00Z".to_string() };
        util::write_json(&kind_dir("nodes").join(format!("{id}.json")), &json!({"ID": id, "Spec": {"Role": "manager"}, "Status": {"State": "ready", "Addr": "127.0.0.1"}, "_rev": text(*rev), "_lastSeen": seen})).unwrap();
    }
}

fn rev() -> impl Strategy<Value = Rev> {
    (0u64..4, 0u64..4)
}

/// A vote goes to one candidate a term, whose store is at least as new as the voter's,
/// whether the voter leads, led, or only follows.
#[test]
fn g97_prop_votes_go_once_a_term_to_a_store_as_new() {
    isolated("swarm::bug_pbt::g97_prop_votes_go_once_a_term_to_a_store_as_new", || {
        let voted = prop_oneof![Just(""), Just("me"), Just("b"), Just("c")];
        runner(400)
            .run(&(rev(), rev(), 1u64..5, voted, any::<bool>(), 1u64..7, rev()), |(own, applied, term, voted, leads, asked, candidate)| {
                manager(own, applied, &[("me", own, true), ("b", candidate, true), ("c", applied, true)]);
                let voted = if leads { "me" } else { voted };
                write_raft(term, voted, if leads { "me" } else { "c" });
                let granted = handle_vote(&json!({"Term": asked, "CandidateID": "b", "RevTerm": candidate.0, "RevSeq": candidate.1})).unwrap();
                let free = asked > term || asked == term && matches!(voted, "" | "b");
                let expected = free && candidate >= own.max(applied);
                prop_assert_eq!(&granted["Granted"], expected);
                prop_assert_eq!(&granted["Term"], asked.max(term));
                let after = raft().unwrap();
                prop_assert_eq!(&after["VotedFor"], if expected { "b" } else if asked > term { "" } else { voted });
                prop_assert_eq!(is_leader(), leads && asked <= term);
                Ok(())
            })
            .unwrap();
    });
}

#[test]
fn g97_example_leader_keeps_its_vote_from_a_lagging_candidate() {
    isolated("swarm::bug_pbt::g97_example_leader_keeps_its_vote_from_a_lagging_candidate", || {
        manager((1, 9), (1, 2), &[("me", (1, 2), true), ("a", (1, 9), true), ("b", (1, 3), true)]);
        write_raft(1, "me", "me");
        commit().unwrap();
        let vote = handle_vote(&json!({"Term": 2, "CandidateID": "b", "RevTerm": 1, "RevSeq": 3})).unwrap();
        assert_eq!(vote["Granted"], false, "me and a committed 1:9, which b lacks");
    });
}

/// A write is committed only while its writer leads its term and a majority has it.
#[test]
fn g98_prop_a_commit_has_a_majority_and_its_leader() {
    isolated("swarm::bug_pbt::g98_prop_a_commit_has_a_majority_and_its_leader", || {
        let others = proptest::collection::vec(((1u64..4, 0u64..5), any::<bool>()), 0..5);
        runner(300)
            .run(&(1u64..3, 1u64..5, others, 0u64..3, any::<bool>()), |(term, seq, others, newer, deposed)| {
                let names = ["a", "b", "c", "d"];
                let mut managers = vec![("me", (0, 0), true)];
                managers.extend(names.iter().zip(&others).map(|(n, (rev, ready))| (*n, *rev, *ready)));
                manager((term, seq), (0, 0), &managers);
                let leads = newer == 0 && !deposed;
                write_raft(term + newer, if leads { "me" } else { "a" }, if leads { "me" } else { "a" });
                let holders = 1 + managers[1..].iter().filter(|(_, (t, s), _)| *t > term || *t == term && *s >= seq).count();
                let majority = 2 * holders > managers.len();
                let nodes = read_all("nodes");
                prop_assert_eq!(replicated(&manager_nodes(&nodes), "me", (term, seq), false), majority);
                prop_assert!(majority || !replicated(&manager_nodes(&nodes), "me", (term, seq), true));
                if majority || !leads {
                    prop_assert_eq!(commit().is_ok(), leads);
                }
                Ok(())
            })
            .unwrap();
    });
}

#[test]
fn g98_example_no_other_manager_has_the_write() {
    isolated("swarm::bug_pbt::g98_example_no_other_manager_has_the_write", || {
        manager((1, 9), (1, 2), &[("me", (1, 2), false), ("a", (1, 3), false), ("b", (1, 3), false)]);
        write_raft(1, "me", "me");
        assert!(commit().is_err());
    });
}

#[derive(Clone, Debug)]
enum Op {
    Write,
    /// A writer that checked the leader before a newer term came.
    LateWrite,
    StepDown(u64),
    Campaign { newer_term_first: bool },
}

fn op() -> impl Strategy<Value = Op> {
    prop_oneof![
        3 => Just(Op::Write),
        1 => Just(Op::LateWrite),
        2 => (0u64..3).prop_map(Op::StepDown),
        3 => prop::bool::weighted(0.3).prop_map(|newer_term_first| Op::Campaign { newer_term_first }),
    ]
}

/// Every revision a node makes has a term that node was elected in, grows, and is
/// what the node votes with after it stepped down.
#[test]
fn g99_prop_revisions_carry_a_term_this_node_led() {
    isolated("swarm::bug_pbt::g99_prop_revisions_carry_a_term_this_node_led", || {
        runner(120)
            .run(&proptest::collection::vec(op(), 1..14), |ops| {
                manager((1, 1), (0, 0), &[("me", (1, 1), true)]);
                write_raft(1, "me", "me");
                let (mut term, mut leads, mut rev) = (1, true, (1, 1));
                for (i, op) in ops.iter().enumerate() {
                    match op {
                        Op::Write => {
                            let spec = json!({"Name": format!("c{}", i), "Data": "eA=="});
                            let written = secret_create_local("configs", &spec);
                            prop_assert_eq!(written.is_ok(), leads, "{:?}", written);
                            rev.1 += u64::from(leads);
                        }
                        Op::LateWrite => {
                            write_obj("services", &json!({"ID": "late"})).unwrap();
                            rev.1 += 1;
                        }
                        Op::StepDown(newer) => {
                            step_down((*newer > 0).then_some(term + newer));
                            (term, leads) = (term + newer, false);
                        }
                        Op::Campaign { newer_term_first } => {
                            if leads {
                                continue;
                            }
                            let asked = candidacy("me").unwrap();
                            prop_assert_eq!(asked, term + 1);
                            term += 1;
                            if *newer_term_first {
                                step_down(Some(term + 1));
                                term += 1;
                            }
                            let won = become_leader(asked);
                            prop_assert_eq!(won.is_ok(), !newer_term_first, "{:?}", won);
                            leads = !newer_term_first;
                            if leads {
                                rev = (term, rev.1 + 1);
                            }
                        }
                    }
                    prop_assert_eq!(applied_rev().unwrap(), rev, "after {:?}", &ops[..=i]);
                    prop_assert_eq!(super::term(), term);
                    prop_assert_eq!(is_leader(), leads);
                }
                Ok(())
            })
            .unwrap();
    });
}

#[test]
fn g99_example_write_after_a_newer_term() {
    isolated("swarm::bug_pbt::g99_example_write_after_a_newer_term", || {
        manager((1, 9), (0, 0), &[("me", (1, 9), true), ("a", (1, 9), true), ("b", (1, 9), true)]);
        write_raft(1, "me", "me");
        step_down(Some(2));
        write_obj("services", &json!({"ID": "s"})).unwrap();
        assert_eq!(own_rev().unwrap(), (1, 10), "term 2 belongs to another leader");
        assert!(lock_as_leader().is_err());
    });
}

/// Changes of raft.json by several processes of this node are all kept.
#[test]
fn g100_prop_every_process_keeps_the_votes_of_the_others() {
    const NAME: &str = "swarm::bug_pbt::g100_prop_every_process_keeps_the_votes_of_the_others";
    const WRITER: &str = "FAST_DOCKER_BUGPBT_SWARM_WRITER";
    if let Ok(name) = std::env::var(WRITER) {
        for i in 1..=60 {
            update_raft(|r| r[&name] = json!(i)).unwrap();
        }
        return;
    }
    isolated(NAME, || {
        runner(4)
            .run(&(2usize..5), |processes| {
                manager((1, 1), (1, 1), &[]);
                write_raft(1, "", "");
                let writers: Vec<_> = (0..processes).map(|i| child(NAME, &util::root()).env(WRITER, format!("w{i}")).stdout(std::process::Stdio::null()).spawn().unwrap()).collect();
                for mut w in writers {
                    prop_assert!(w.wait().unwrap().success());
                }
                let r = raft().unwrap();
                for i in 0..processes {
                    prop_assert_eq!(&r[format!("w{}", i)], 60);
                }
                Ok(())
            })
            .unwrap();
    });
}

/// A change another writer makes while a leader steps down stays.
#[test]
fn g101_prop_stepping_down_keeps_a_concurrent_change() {
    isolated("swarm::bug_pbt::g101_prop_stepping_down_keeps_a_concurrent_change", || {
        runner(24)
            .run(&(2u64..50, "[a-z]{1,8}"), |(newer, value)| {
                manager((1, 9), (1, 2), &[("me", (1, 9), true)]);
                write_raft(1, "me", "me");
                let writer = lock().unwrap();
                let stepping = std::thread::spawn(move || step_down(Some(newer)));
                while is_leader() {
                    std::thread::sleep(Duration::from_millis(1));
                }
                let mut s = require().unwrap();
                s["Changed"] = json!(value);
                save_state(&s).unwrap();
                drop(writer);
                stepping.join().unwrap();
                let s = require().unwrap();
                prop_assert_eq!(&s["Changed"], &json!(value));
                prop_assert_eq!(&s["_rev"], "1:9");
                Ok(())
            })
            .unwrap();
    });
}

/// A raft.json that cannot be read is an error: no vote, no term, no new file.
#[test]
fn g102_prop_an_unreadable_vote_record_is_not_an_empty_one() {
    isolated("swarm::bug_pbt::g102_prop_an_unreadable_vote_record_is_not_an_empty_one", || {
        runner(64)
            .run(&(1usize..40, 1u64..9), |(cut, asked)| {
                manager((1, 1), (1, 1), &[]);
                write_raft(7, "a", "a");
                let whole = fs::read(raft_path()).unwrap();
                fs::write(raft_path(), &whole[..whole.len() - cut]).unwrap();
                util::write_json(&kind_dir("nodes").join("b.json"), &json!({"ID": "b", "Spec": {"Role": "manager"}})).unwrap();
                let vote = handle_vote(&json!({"Term": asked, "CandidateID": "b", "RevTerm": 9, "RevSeq": 9}));
                prop_assert!(vote.is_err(), "{:?}", vote);
                prop_assert!(candidacy("me").is_err());
                prop_assert!(!is_leader());
                prop_assert_eq!(fs::read(raft_path()).unwrap(), &whole[..whole.len() - cut]);
                Ok(())
            })
            .unwrap();
    });
}

/// An answer of the leader of an older term changes nothing.
#[test]
fn g103_prop_the_leader_of_an_older_term_is_not_followed() {
    isolated("swarm::bug_pbt::g103_prop_the_leader_of_an_older_term_is_not_followed", || {
        runner(128)
            .run(&(1u64..6, 1u64..6), |(term, led)| {
                manager((0, 0), (1, 1), &[]);
                write_raft(term, "b", "b");
                prop_assert_eq!(heard_from("a", led).unwrap(), led >= term);
                let r = raft().unwrap();
                prop_assert_eq!(term_of(&r), term.max(led));
                prop_assert_eq!(&r["Leader"], if led >= term { "a" } else { "b" });
                prop_assert_eq!(&r["VotedFor"], if led > term { "" } else { "b" });
                Ok(())
            })
            .unwrap();
    });
}

/// Every overlay network made or removed gives the store a new revision, so that a
/// commit waits for the managers to have it.
#[test]
fn g104_prop_a_network_change_is_a_new_revision() {
    isolated("swarm::bug_pbt::g104_prop_a_network_change_is_a_new_revision", || {
        runner(12)
            .run(&proptest::collection::vec((0usize..3, any::<bool>()), 1..8), |ops| {
                manager((1, 1), (0, 0), &[("me", (1, 1), true)]);
                write_raft(1, "me", "me");
                let _ = fs::remove_dir_all(util::root().join("networks"));
                let mut present = BTreeSet::new();
                for (i, create) in ops {
                    let (name, before) = (format!("net{i}"), own_rev().unwrap());
                    let changed = if create { present.insert(i) } else { present.remove(&i) };
                    let result = if create { network::create(&name, network::CreateNet { driver: "overlay".into(), ..Default::default() }).map(|_| ()) } else { network::remove(&name) };
                    prop_assert_eq!(result.is_ok(), changed, "{:?}", result);
                    prop_assert_eq!(own_rev().unwrap() > before, changed);
                }
                Ok(())
            })
            .unwrap();
    });
}
