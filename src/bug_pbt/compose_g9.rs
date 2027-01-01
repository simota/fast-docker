//! Past-bug properties of compose command flags (tests/bug_pbt/bugs: G-45, G-46).

use super::*;
use proptest::prelude::*;

#[derive(clap::Parser)]
struct Line {
    #[command(flatten)]
    args: ComposeArgs,
}

fn parse(args: &[String]) -> ComposeArgs {
    use clap::Parser;
    Line::try_parse_from(std::iter::once("compose".to_string()).chain(args.iter().cloned())).unwrap_or_else(|e| panic!("{args:?}: {e}")).args
}

fn strings(words: &[&str]) -> Vec<String> {
    words.iter().map(|w| w.to_string()).collect()
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 64, failure_persistence: None, ..ProptestConfig::default() })]

    /// G-45: `up --watch` with a conflicting flag fails for the conflict even when
    /// the project itself cannot be loaded; without one, for the project.
    #[test]
    fn g45_prop_watch_conflicts_are_reported_before_the_project(flags in proptest::sample::subsequence(vec!["--detach", "--wait", "--no-start"], 0..=3).prop_shuffle(), broken in prop_oneof![Just(None), Just(Some("services: [")), Just(Some("services: {a: {bogus: 1}}"))]) {
        let dir = std::env::temp_dir().join(format!("fast-docker-g9-up-{}", util::random_id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("compose.yaml");
        if let Some(text) = broken {
            std::fs::write(&file, text).unwrap();
        }
        let mut args = strings(&["-f", file.to_str().unwrap(), "up", "--watch"]);
        args.extend(strings(&flags));
        let e = format!("{:#}", run(parse(&args)).unwrap_err());
        std::fs::remove_dir_all(&dir).unwrap();
        prop_assert_eq!(e.starts_with("--watch cannot be combined with"), !flags.is_empty(), "{}", e);
    }

    /// G-46: `--dry-run` stops every command, and `down --rmi` takes only the two
    /// values docker compose has, before anything is done.
    #[test]
    fn g46_prop_flags_that_cannot_be_honoured_stop_the_command(
        command in proptest::sample::select(vec![&["up", "-d"][..], &["create"], &["down", "-v"], &["stop"], &["rm", "-f"], &["restart"], &["pull"], &["build"], &["kill"]]),
        rmi in proptest::option::of(prop_oneof![Just("all".to_string()), Just("local".to_string()), "[a-zA-Z]{1,6}"]),
        dry_run in any::<bool>(),
    ) {
        let mut args = if dry_run { strings(&["--dry-run"]) } else { Vec::new() };
        args.extend(strings(command));
        let rmi = rmi.filter(|_| command[0] == "down");
        if let Some(mode) = &rmi {
            args.extend(["--rmi".to_string(), mode.clone()]);
        }
        let known = rmi.is_none_or(|m| m == "all" || m == "local");
        prop_assert_eq!(parse(&args).check_mode().is_ok(), !dry_run && known, "{:?}", args);
    }
}
