//! Past-bug property of `fast-docker machine` arguments
//! (tests/bug_pbt/bugs/G-49.json).

use super::*;
use proptest::prelude::*;

fn start_flag() -> impl Strategy<Value = (Vec<String>, Option<usize>, Option<u64>)> {
    (any::<bool>(), any::<bool>(), 1u64..1_000_000).prop_map(|(cpus, inline, n)| {
        let name = if cpus { "--cpus" } else { "--memory" };
        let words = if inline { vec![format!("{name}={n}")] } else { vec![name.to_string(), n.to_string()] };
        (words, cpus.then_some(n as usize), (!cpus).then_some(n))
    })
}

proptest! {
    #![proptest_config(ProptestConfig { failure_persistence: None, ..ProptestConfig::default() })]

    /// G-49: a help flag anywhere after a command prints that command's help and
    /// starts no action, whatever else is given.
    #[test]
    fn g49_prop_help_never_becomes_an_action(
        command in proptest::sample::select(vec!["start", "stop", "status", "rm"]),
        before in proptest::collection::vec("-{0,2}[a-z0-9=]{0,8}", 0..3),
        after in proptest::collection::vec("-{0,2}[a-z0-9=]{0,8}", 0..3),
        help in prop_oneof![Just("-h"), Just("--help")],
    ) {
        let args: Vec<String> = [command.to_string()].into_iter().chain(before).chain([help.to_string()]).chain(after).collect();
        match parse_machine(&args) {
            Ok(MachineCommand::Help(usage)) => {
                let own = format!("Usage: fast-docker machine {command}");
                prop_assert!(usage.contains(&own));
            }
            other => prop_assert!(false, "{:?} gave {:?}", args, other),
        }
    }

    /// G-49: an argument a command does not have is an error, never an action.
    #[test]
    fn g49_prop_unknown_arguments_are_refused(
        command in proptest::sample::select(vec!["start", "stop", "status", "rm"]),
        known in any::<bool>(),
        unknown in "[a-z0-9]{1,8}|--[a-z]{1,4}[0-9]",
        last in any::<bool>(),
    ) {
        let own: &[&str] = match command { "start" => &["--cpus=1"], "rm" => &["-f"], _ => &[] };
        let mut args = vec![command.to_string()];
        if known {
            args.extend(own.iter().map(|s| s.to_string()));
        }
        args.insert(if last { args.len() } else { 1 }, unknown);
        prop_assert!(parse_machine(&args).is_err(), "{:?}", args);
    }

    /// G-49: the last value of each start flag counts, in either spelling.
    #[test]
    fn g49_prop_start_uses_the_last_value_of_each_flag(flags in proptest::collection::vec(start_flag(), 1..5)) {
        let words: Vec<String> = flags.iter().flat_map(|f| f.0.clone()).collect();
        let args: Vec<String> = ["start".to_string()].into_iter().chain(words).collect();
        let MachineCommand::Start { cpus, memory } = parse_machine(&args).unwrap() else { panic!("no start command") };
        if let Some(n) = flags.iter().rev().find_map(|f| f.1) {
            prop_assert_eq!(cpus, n);
        }
        prop_assert_eq!(memory, flags.iter().rev().find_map(|f| f.2).unwrap_or(2048));
    }
}
