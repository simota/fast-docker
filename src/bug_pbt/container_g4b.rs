//! Property tests for past bugs in container state loading (tests/bug_pbt/bugs/A-47.json).
//! Real processes stand in for the container's init and its shim (monitor): live,
//! exited (reaped), zombie, and live with a comm containing ") Z (".

use super::*;
use proptest::prelude::*;
use std::process::{Child, Command};
use std::sync::OnceLock;

struct Procs {
    me: i32,
    dead: i32,
    zombie: i32,
    odd_comm: i32,
    _keep: Vec<Child>,
}

/// Processes shared by all cases (created once; the zombie is never reaped while
/// the test binary runs, the sleeper ends by itself after 60 s).
fn procs() -> &'static Procs {
    static P: OnceLock<Procs> = OnceLock::new();
    P.get_or_init(|| {
        let mut dead = Command::new("true").spawn().unwrap();
        let dead_pid = dead.id() as i32;
        dead.wait().unwrap();
        let zombie = Command::new("true").spawn().unwrap();
        let zpid = zombie.id() as i32;
        while !std::fs::read_to_string(format!("/proc/{}/stat", zpid)).map(|s| s.contains(") Z ")).unwrap_or(false) {
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        let dir = std::env::temp_dir().join(format!("fast-docker-g4b-a47-{}", util::random_id()));
        fs::create_dir_all(&dir).unwrap();
        let exe = dir.join("x) Z (y");
        fs::copy("/bin/sleep", &exe).unwrap();
        let odd = Command::new(&exe).arg("60").spawn().unwrap();
        let odd_pid = odd.id() as i32;
        while util::process_start_time(odd_pid).is_none() {
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        let _ = fs::remove_dir_all(&dir);
        Procs { me: std::process::id() as i32, dead: dead_pid, zombie: zpid, odd_comm: odd_pid, _keep: vec![zombie, odd] }
    })
}

#[derive(Clone, Copy, Debug)]
enum P {
    None,
    Dead,
    Zombie,
    Live,
    LiveOddComm,
}

impl P {
    fn pid(self) -> i32 {
        let p = procs();
        match self {
            P::None => 0,
            P::Dead => p.dead,
            P::Zombie => p.zombie,
            P::Live => p.me,
            P::LiveOddComm => p.odd_comm,
        }
    }
    /// Is this a running (non-zombie) process? (Reference, from the kind.)
    fn live(self) -> bool {
        matches!(self, P::Live | P::LiveOddComm)
    }
}

fn pkind() -> impl Strategy<Value = P> {
    prop_oneof![Just(P::None), Just(P::Dead), Just(P::Zombie), Just(P::Live), Just(P::LiveOddComm)]
}

fn status() -> impl Strategy<Value = &'static str> {
    prop_oneof![Just("running"), Just("restarting"), Just("exited"), Just("created"), Just("paused"), Just("dead")]
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 256, ..ProptestConfig::default() })]

    /// A-47: loading a record only reconciles "running"/"restarting" to "exited"
    /// when neither the init process nor the shim (monitor) is alive. While the shim
    /// lives it is about to record the real exit code, so status and exit code stay
    /// as recorded (a racing `wait` must not see a made-up 137).
    #[test]
    fn a47_prop_load_leaves_exit_to_a_live_monitor(
        st in status(),
        init in pkind(),
        right_start in any::<bool>(),
        monitor in pkind(),
        finished in prop_oneof![Just(0i128), Just(5i128)],
        code in 0i32..256,
    ) {
        let root = std::env::temp_dir().join(format!("fast-docker-g4b-a47-{}", util::random_id()));
        fs::create_dir_all(&root).unwrap();
        let mut c = Container { id: format!("{:064x}", 0xa47), name: "a47".into(), created: 1, ..Default::default() };
        c.create_in(&root).unwrap();
        let pid = init.pid();
        let start = util::process_start_time(pid).unwrap_or(0);
        let state = State {
            status: st.into(),
            pid,
            pid_start: if right_start { start } else { start + 1 },
            monitor_pid: monitor.pid(),
            exit_code: code,
            finished_at: finished,
            started_at: 1,
            ..Default::default()
        };
        util::write_json(&root.join(&c.id).join("state.json"), &state).unwrap();
        let got = Container::load_in(&root, &c.id).unwrap();
        let _ = fs::remove_dir_all(&root);

        // The init process counts as alive while its /proc entry (zombie included)
        // has the recorded start time: the shim, its parent, reaps it.
        let init_alive = matches!(init, P::Live | P::LiveOddComm | P::Zombie) && right_start;
        let reconcile = (st == "running" || st == "restarting") && !init_alive && !monitor.live();
        if reconcile {
            prop_assert_eq!(got.state.status.as_str(), "exited");
        } else {
            prop_assert_eq!(got.state.status.as_str(), st);
            prop_assert_eq!(got.state.exit_code, code);
            prop_assert_eq!(got.state.finished_at, finished);
        }
    }
}

#[test]
fn a47_example_wait_racing_exit_keeps_real_code() {
    let root = std::env::temp_dir().join(format!("fast-docker-g4b-a47-{}", util::random_id()));
    fs::create_dir_all(&root).unwrap();
    let mut c = Container { id: format!("{:064x}", 0xa48), name: "a47e".into(), created: 1, ..Default::default() };
    c.create_in(&root).unwrap();
    // The init process (P::Dead) exited; the shim (this process) has not yet
    // recorded the code.
    let st = State { status: "running".into(), pid: procs().dead, monitor_pid: procs().me, ..Default::default() };
    util::write_json(&root.join(&c.id).join("state.json"), &st).unwrap();
    let got = Container::load_in(&root, &c.id).unwrap();
    let _ = fs::remove_dir_all(&root);
    assert_eq!(got.state.status, "running");
    assert_ne!(got.state.exit_code, 137);
}
