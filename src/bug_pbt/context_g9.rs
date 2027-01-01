//! Past-bug properties of choosing the engine (tests/bug_pbt/bugs: G-50, G-51).
//! The expected order is docker/cli's `resolveContextName`: --host, --context,
//! DOCKER_HOST, DOCKER_CONTEXT, the configured context, the default one.

use super::*;
use proptest::prelude::*;

struct Dir(PathBuf);

impl Dir {
    fn new() -> Dir {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!("fast-docker-g9-context-{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed)));
        fs::create_dir_all(&dir).unwrap();
        Dir(dir)
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn words(line: &str) -> Vec<String> {
    line.split_whitespace().map(String::from).collect()
}

fn lookup(host: bool, context: bool) -> fn(&str) -> Option<String> {
    match (host, context) {
        (false, false) => |_| None,
        (true, false) => |k| (k == "DOCKER_HOST").then(|| "unix:///env-host".into()),
        (false, true) => |k| (k == "DOCKER_CONTEXT").then(|| "env".into()),
        (true, true) => |k| match k {
            "DOCKER_HOST" => Some("unix:///env-host".into()),
            "DOCKER_CONTEXT" => Some("env".into()),
            _ => None,
        },
    }
}

#[derive(Debug, Clone)]
enum Flag {
    Host(String),
    Context(String),
    Config(String),
    Debug,
}

fn flag() -> impl Strategy<Value = (Flag, u8)> {
    let value = "[a-z][a-z0-9/._]{0,8}";
    (prop_oneof![value.prop_map(Flag::Host), value.prop_map(Flag::Context), value.prop_map(Flag::Config), Just(Flag::Debug)], 0u8..4)
}

fn written((flag, form): &(Flag, u8)) -> Vec<String> {
    let (long, short, value) = match flag {
        Flag::Host(v) => ("--host", Some("-H"), v),
        Flag::Context(v) => ("--context", Some("-c"), v),
        Flag::Config(v) => ("--config", None, v),
        Flag::Debug => return vec!["--debug".into()],
    };
    match (form, short) {
        (0, Some(short)) => vec![short.into(), value.clone()],
        (1, Some(short)) => vec![format!("{short}{value}")],
        (0 | 2, _) => vec![long.into(), value.clone()],
        _ => vec![format!("{long}={value}")],
    }
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 96, failure_persistence: None, ..ProptestConfig::default() })]

    /// G-50: the engine comes from the first source that is set, in docker's order,
    /// and a context's endpoint is the one stored for it.
    #[test]
    fn g50_prop_the_engine_comes_from_the_first_source_set(flag_host in any::<bool>(), flag_context in any::<bool>(), env_host in any::<bool>(), env_context in any::<bool>(), configured in any::<bool>()) {
        let home = Dir::new();
        let client = |env| Client { dir: home.0.clone(), local: "/local.sock".into(), env };
        for name in ["flag", "env", "conf"] {
            client(|_| None).command(&Selection::default(), &words(&format!("create {name} --docker host=unix:///{name}.sock"))).unwrap();
        }
        if configured {
            client(|_| None).command(&Selection::default(), &words("use conf")).unwrap();
        }
        let flag_context = flag_context && !flag_host;
        let selection = Selection { host: flag_host.then(|| "unix:///flag-host".into()), context: flag_context.then(|| "flag".into()), config: None };
        let (context, socket) = if flag_host {
            ("default", Some("/flag-host"))
        } else if flag_context {
            ("flag", Some("/flag.sock"))
        } else if env_host {
            ("default", Some("/env-host"))
        } else if env_context {
            ("env", Some("/env.sock"))
        } else if configured {
            ("conf", Some("/conf.sock"))
        } else {
            ("default", None)
        };
        let want = Endpoint { context: context.into(), remote: socket.map(|s| Remote { address: Address::Unix(s.into()), tls: None, tunnel: None }) };
        prop_assert_eq!(client(lookup(env_host, env_context)).resolve(&selection).unwrap(), want);
    }

    /// G-50, G-51: `-H`, `-c` and `--config` are global in every spelling up to the
    /// command, and everything from the command on reaches it unchanged.
    #[test]
    fn g51_prop_global_flags_are_read_up_to_the_command(flags in proptest::collection::vec(flag(), 0..5), rest in proptest::collection::vec(prop_oneof![Just("-H"), Just("--config"), Just("-c"), Just("x"), Just("--context=y")], 0..4)) {
        let mut args: Vec<String> = flags.iter().flat_map(written).collect();
        let command: Vec<String> = ["run".to_string()].into_iter().chain(rest.iter().map(|s| s.to_string())).collect();
        args.extend(command.clone());
        let hosts: Vec<&String> = flags.iter().filter_map(|(f, _)| if let Flag::Host(v) = f { Some(v) } else { None }).collect();
        let context = flags.iter().rev().find_map(|(f, _)| if let Flag::Context(v) = f { Some(v.clone()) } else { None });
        let config = flags.iter().rev().find_map(|(f, _)| if let Flag::Config(v) = f { Some(v.clone()) } else { None });
        let result = take_selection(&args);
        if hosts.len() > 1 || (hosts.len() == 1 && context.is_some()) {
            prop_assert!(result.is_err(), "{:?}", args);
        } else {
            let (selection, left) = result.unwrap();
            prop_assert_eq!(selection, Selection { host: hosts.first().map(|h| h.to_string()), context, config });
            let debug = flags.iter().filter(|(f, _)| matches!(f, Flag::Debug)).map(|_| "--debug".to_string());
            prop_assert_eq!(left, debug.chain(command).collect::<Vec<_>>());
        }
    }
}
