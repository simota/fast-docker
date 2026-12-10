//! Property tests for past container-store consistency bugs
//! (tests/bug_pbt/bugs/F-06..F-10, F-16..F-23, E-02, E-03).
//!
//! Expected values come from small reference models of the store contract in
//! docs/store-consistency.md (acceptance conditions 1-5: every successful
//! update survives, removal is final per incarnation, duplicate create is
//! rejected, indexes agree with a full scan, read failures are never
//! answered as absence or defaults), or from metamorphic relations (indexed
//! query == full scan, insertion-order independence). Concurrency is
//! exercised by a deterministic scheduler ([`sched::pair`]) that pauses one
//! writer between its store steps while another operation runs.

use super::*;
use proptest::prelude::*;

/// Deterministic two-operation interleavings at the store's step points.
pub(crate) mod sched {
    use super::super::STEP_HOOK;
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    fn join<T>(h: std::thread::ScopedJoinHandle<'_, T>) -> T {
        h.join().unwrap_or_else(|p| std::panic::resume_unwind(p))
    }

    /// How the two operations were ordered.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(crate) enum Order {
        /// `b` ran after `a` completed, or waited for `a`'s lock: only the
        /// serial order a;b is a valid explanation.
        AThenB,
        /// `b` ran while `a` was paused between its steps: a linearizable
        /// store must look like a;b or b;a.
        Either,
    }

    /// Whether thread `tid` of this process is blocked in flock(2).
    fn in_flock(tid: i32) -> bool {
        std::fs::read_to_string(format!("/proc/self/task/{tid}/syscall"))
            .ok()
            .and_then(|s| s.split_whitespace().next().and_then(|n| n.parse::<i64>().ok()))
            == Some(libc::SYS_flock)
    }

    /// Runs `a` until it reaches store step `pause_at` (a crash point of
    /// `write_config_in`, `update_state_in` or `remove_with_in`), then runs
    /// `b` until it finishes or blocks on a lock, then lets `a` continue.
    /// If `a` never reaches that step, `b` runs after `a`.
    pub(crate) fn pair<RA: Send, RB: Send>(pause_at: u32, a: impl FnOnce() -> RA + Send, b: impl FnOnce() -> RB + Send) -> (RA, RB, Order) {
        std::thread::scope(|s| {
            let (paused_tx, paused_rx) = mpsc::channel::<()>();
            let (go_tx, go_rx) = mpsc::channel::<()>();
            let ha = s.spawn(move || {
                let mut armed = Some((paused_tx, go_rx));
                STEP_HOOK.with(|h| {
                    *h.borrow_mut() = Some(Box::new(move |step| {
                        if step == pause_at {
                            if let Some((tx, rx)) = armed.take() {
                                let _ = tx.send(());
                                let _ = rx.recv();
                            }
                        }
                    }))
                });
                let r = a();
                STEP_HOOK.with(|h| *h.borrow_mut() = None);
                r
            });
            if paused_rx.recv().is_err() {
                // `a` completed without reaching the step.
                let ra = join(ha);
                let rb = join(s.spawn(b));
                return (ra, rb, Order::AThenB);
            }
            let (tid_tx, tid_rx) = mpsc::channel();
            let hb = s.spawn(move || {
                let _ = tid_tx.send(unsafe { libc::gettid() });
                b()
            });
            let tid = tid_rx.recv().unwrap();
            let deadline = Instant::now() + Duration::from_secs(5);
            let mut blocked = 0;
            let order = loop {
                if hb.is_finished() {
                    break Order::Either;
                }
                blocked = if in_flock(tid) { blocked + 1 } else { 0 };
                if blocked >= 3 {
                    break Order::AThenB;
                }
                if Instant::now() > deadline {
                    break Order::Either;
                }
                std::thread::sleep(Duration::from_millis(1));
            };
            go_tx.send(()).unwrap();
            let ra = join(ha);
            let rb = join(hb);
            (ra, rb, order)
        })
    }
}

struct TempRoot(PathBuf);

impl TempRoot {
    fn new(tag: &str) -> Self {
        let p = std::env::temp_dir().join(format!("fdock-bugpbt-{tag}-{}-{}", std::process::id(), util::random_id()));
        fs::create_dir_all(&p).unwrap();
        Self(p)
    }
}

impl Drop for TempRoot {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn me() -> (i32, u64) {
    let pid = std::process::id() as i32;
    (pid, util::process_start_time(pid).unwrap())
}

// ---------------------------------------------------------------------------
// Writers, removal, incarnations: serializable store model
// ---------------------------------------------------------------------------

const SLOTS: usize = 2;
const NAMES: &[&str] = &["web", "db", "api"];

fn slot_id(slot: usize) -> String {
    format!("ab{:062x}", slot + 1)
}

#[derive(Debug, Clone)]
enum Field {
    Memory(i64),
    Cpu(i64),
    Env(u8),
}

#[derive(Debug, Clone)]
enum Op {
    /// Explicit creation of `slot`'s fixed ID and timestamp (a reused ID gets a new incarnation).
    Create { slot: usize, name: usize },
    /// A field-disjoint metadata update through handle `h` (handles are the
    /// snapshots returned by creation, so most are stale).
    Update { h: usize, field: Field },
    Rename { h: usize, name: usize },
    /// A state write (`health_failing += 1`, live or exited) through handle `h`.
    State { h: usize, live: bool },
    Remove { h: usize },
}

#[derive(Debug, Clone)]
enum Step {
    One(Op),
    /// What an interrupted creation (or an orphan of an old state writer)
    /// leaves behind: a directory without config, with a running state.
    Leftover { slot: usize },
    /// `a` paused at store step `pause_at` while `b` runs.
    Pair { a: Op, pause_at: u32, b: Op },
}

fn field() -> impl Strategy<Value = Field> {
    prop_oneof![(1i64..1000).prop_map(Field::Memory), (1i64..1000).prop_map(Field::Cpu), (0u8..8).prop_map(Field::Env)]
}

fn store_op() -> impl Strategy<Value = Op> {
    prop_oneof![
        3 => (0..SLOTS, 0..NAMES.len()).prop_map(|(slot, name)| Op::Create { slot, name }),
        3 => (any::<usize>(), field()).prop_map(|(h, field)| Op::Update { h, field }),
        2 => (any::<usize>(), 0..NAMES.len()).prop_map(|(h, name)| Op::Rename { h, name }),
        2 => (any::<usize>(), any::<bool>()).prop_map(|(h, live)| Op::State { h, live }),
        2 => any::<usize>().prop_map(|h| Op::Remove { h }),
    ]
}

fn step() -> impl Strategy<Value = Step> {
    prop_oneof![
        2 => store_op().prop_map(Step::One),
        1 => (0..SLOTS).prop_map(|slot| Step::Leftover { slot }),
        5 => (store_op(), 1..3u32, store_op()).prop_map(|(a, pause_at, b)| Step::Pair { a, pause_at, b }),
    ]
}

/// One committed record of the reference model.
#[derive(Clone, Debug, PartialEq)]
struct Rec {
    token: String,
    name: String,
    memory: i64,
    cpu: i64,
    env: Vec<String>,
    health: i64,
    live: bool,
}

#[derive(Clone, Debug)]
struct Model {
    recs: Vec<Option<Rec>>,
    /// A directory without committed config (interrupted creation).
    leftover: Vec<bool>,
}

/// An operation with its handle resolved.
#[derive(Clone, Debug)]
enum ROp {
    Create { slot: usize, name: String },
    Update { h: Container, field: Field },
    Rename { h: Container, name: String },
    State { h: Container, live: bool },
    Remove { h: Container },
}

fn slot_of(id: &str) -> usize {
    (0..SLOTS).find(|s| slot_id(*s) == id).unwrap()
}

impl Model {
    /// Applies `op` at its linearization point; `token` is the incarnation
    /// the actual creation produced. Returns whether the op succeeds.
    fn apply(&mut self, op: &ROp, token: &str) -> bool {
        let current = |recs: &mut Vec<Option<Rec>>, h: &Container| -> Option<usize> {
            let slot = slot_of(&h.id);
            recs[slot].as_ref().filter(|r| r.token == h.incarnation).map(|_| slot)
        };
        match op {
            ROp::Create { slot, name } => {
                if self.recs[*slot].is_some() {
                    return false;
                }
                self.recs[*slot] = Some(Rec { token: token.to_string(), name: name.clone(), memory: 0, cpu: 0, env: vec![], health: 0, live: false });
                self.leftover[*slot] = false;
                true
            }
            ROp::Update { h, field } => match current(&mut self.recs, h) {
                Some(slot) => {
                    let r = self.recs[slot].as_mut().unwrap();
                    match field {
                        Field::Memory(v) => r.memory = *v,
                        Field::Cpu(v) => r.cpu = *v,
                        Field::Env(k) => r.env.push(format!("E{k}=1")),
                    }
                    true
                }
                None => false,
            },
            ROp::Rename { h, name } => match current(&mut self.recs, h) {
                Some(slot) => {
                    self.recs[slot].as_mut().unwrap().name = name.clone();
                    true
                }
                None => false,
            },
            ROp::State { h, live } => match current(&mut self.recs, h) {
                Some(slot) => {
                    let r = self.recs[slot].as_mut().unwrap();
                    r.health += 1;
                    r.live = *live;
                    true
                }
                None => false,
            },
            ROp::Remove { h } => {
                let slot = slot_of(&h.id);
                match &self.recs[slot] {
                    None => true,
                    Some(r) if r.token != h.incarnation => false,
                    Some(_) => {
                        self.recs[slot] = None;
                        self.leftover[slot] = false;
                        true
                    }
                }
            }
        }
    }
}

/// The store as observed through raw file reads (not through the readers under test).
#[derive(Debug, PartialEq)]
struct Observed {
    recs: Vec<Option<Rec>>,
    dirs: Vec<bool>,
}

fn observe(root: &Path) -> Observed {
    let (pid, _) = me();
    let mut recs = Vec::new();
    let mut dirs = Vec::new();
    for slot in 0..SLOTS {
        let dir = root.join(slot_id(slot));
        dirs.push(dir.is_dir());
        let config: Option<Container> = util::read_json_optional(&dir.join("config.json")).unwrap();
        recs.push(config.map(|c| {
            let st: State = util::read_json_optional(&dir.join("state.json")).unwrap().unwrap_or_default();
            Rec { token: c.incarnation, name: c.name, memory: c.spec.memory, cpu: c.spec.cpu_shares, env: c.spec.env, health: st.health_failing, live: st.status == "running" && st.pid == pid }
        }));
    }
    Observed { recs, dirs }
}

fn expected(m: &Model) -> Observed {
    Observed { recs: m.recs.clone(), dirs: (0..SLOTS).map(|s| m.recs[s].is_some() || m.leftover[s]).collect() }
}

/// Runs one resolved operation through the real store. Returns success and,
/// for a successful creation, the new handle.
fn run(root: &Path, op: &ROp) -> (bool, Option<Container>) {
    match op {
        ROp::Create { slot, name } => {
            let mut c = Container { id: slot_id(*slot), name: name.clone(), created: 100 + *slot as i128, ..Default::default() };
            match c.create_in(root) {
                Ok(()) => (true, Some(c)),
                Err(_) => (false, None),
            }
        }
        ROp::Update { h, field } => (h.update_config_in(root, |cur| {
            match field {
                Field::Memory(v) => cur.spec.memory = *v,
                Field::Cpu(v) => cur.spec.cpu_shares = *v,
                Field::Env(k) => cur.spec.env.push(format!("E{k}=1")),
            }
            Ok(())
        }).is_ok(), None),
        ROp::Rename { h, name } => (h.update_config_in(root, |cur| { cur.name = name.clone(); Ok(()) }).is_ok(), None),
        ROp::State { h, live } => {
            let (pid, start) = me();
            (h.update_state_in(root, |s| {
                s.health_failing += 1;
                if *live {
                    s.status = "running".into();
                    (s.pid, s.pid_start) = (pid, start);
                } else {
                    s.status = "exited".into();
                    (s.pid, s.pid_start) = (0, 0);
                }
            }).is_ok(), None)
        }
        ROp::Remove { h } => (remove_dir_in(root, h).is_ok(), None),
    }
}

fn resolve(op: &Op, handles: &[Container]) -> Option<ROp> {
    let pick = |h: usize| (!handles.is_empty()).then(|| handles[h % handles.len()].clone());
    Some(match op {
        Op::Create { slot, name } => ROp::Create { slot: *slot, name: NAMES[*name].into() },
        Op::Update { h, field } => ROp::Update { h: pick(*h)?, field: field.clone() },
        Op::Rename { h, name } => ROp::Rename { h: pick(*h)?, name: NAMES[*name].into() },
        Op::State { h, live } => ROp::State { h: pick(*h)?, live: *live },
        Op::Remove { h } => ROp::Remove { h: pick(*h)? },
    })
}

fn outcome(r: Result<Container>) -> std::result::Result<(String, String), String> {
    r.map(|c| (c.id, c.name)).map_err(|e| e.to_string())
}

/// Indexed lookups and listings agree with a full scan of committed records.
fn check_indexes(root: &Path, ctx: &str) -> std::result::Result<(), TestCaseError> {
    let all = list_all_in(root).map_err(|e| TestCaseError::fail(format!("list_all_in failed {ctx}: {e:#}")))?;
    let mut keys: Vec<String> = NAMES.iter().map(|s| s.to_string()).collect();
    for slot in 0..SLOTS {
        let id = slot_id(slot);
        keys.extend([id.clone(), id[..12].to_string(), id[..3].to_string(), format!("/{id}")]);
    }
    keys.push("zzz".into());
    for k in &keys {
        prop_assert_eq!(outcome(find_in(root, k)), outcome(find_among(&all, k)), "find {:?} {}", k, ctx);
        let holder = name_holder_in(root, k).map_err(|e| TestCaseError::fail(format!("{e:#}")))?.map(|c| c.id);
        prop_assert_eq!(holder, all.iter().find(|c| &c.name == k).map(|c| c.id.clone()), "holder {:?} {}", k, ctx);
    }
    let live: Vec<String> = list_live_in(root).map_err(|e| TestCaseError::fail(format!("{e:#}")))?.into_iter().map(|c| c.id).collect();
    prop_assert_eq!(live, all.iter().filter(|c| c.live()).map(|c| c.id.clone()).collect::<Vec<_>>(), "live {}", ctx);
    Ok(())
}

struct StoreWorld {
    root: PathBuf,
    handles: Vec<Container>,
    model: Model,
}

impl StoreWorld {
    fn step(&mut self, step: &Step) -> std::result::Result<(), TestCaseError> {
        match step {
            Step::Leftover { slot } => {
                if self.model.recs[*slot].is_some() {
                    return Ok(());
                }
                let (pid, start) = me();
                let dir = self.root.join(slot_id(*slot));
                fs::create_dir_all(&dir).unwrap();
                let st = State { status: "running".into(), pid, pid_start: start, health_failing: 99, ..Default::default() };
                util::write_json(&dir.join("state.json"), &st).unwrap();
                fs::write(dir.join("leftover-runtime-file"), b"x").unwrap();
                self.model.leftover[*slot] = true;
            }
            Step::One(op) => {
                let Some(r) = resolve(op, &self.handles) else { return Ok(()) };
                let (ok, created) = run(&self.root, &r);
                let token = created.as_ref().map(|c| c.incarnation.clone()).unwrap_or_default();
                let want = self.model.apply(&r, &token);
                prop_assert_eq!(ok, want, "result of {:?}", r);
                self.handles.extend(created);
                prop_assert_eq!(observe(&self.root), expected(&self.model), "store after {:?}", r);
            }
            Step::Pair { a, pause_at, b } => {
                let (Some(ra), Some(rb)) = (resolve(a, &self.handles), resolve(b, &self.handles)) else { return Ok(()) };
                let root = self.root.clone();
                let ((ok_a, ca), (ok_b, cb), order) = sched::pair(*pause_at, || run(&root, &ra), || run(&root, &rb));
                let ta = ca.as_ref().map(|c| c.incarnation.clone()).unwrap_or_default();
                let tb = cb.as_ref().map(|c| c.incarnation.clone()).unwrap_or_default();
                let actual = observe(&self.root);
                let mut orders = vec![true];
                if order == sched::Order::Either {
                    orders.push(false);
                }
                let mut explained = None;
                for a_first in orders {
                    let mut m = self.model.clone();
                    let (want_a, want_b) = if a_first {
                        let x = m.apply(&ra, &ta);
                        (x, m.apply(&rb, &tb))
                    } else {
                        let y = m.apply(&rb, &tb);
                        (m.apply(&ra, &ta), y)
                    };
                    if (want_a, want_b) == (ok_a, ok_b) && expected(&m) == actual {
                        explained = Some(m);
                        break;
                    }
                }
                let Some(m) = explained else {
                    return Err(TestCaseError::fail(format!(
                        "not serializable ({order:?}): a={ra:?} -> {ok_a}, b={rb:?} -> {ok_b}, paused at step {pause_at}\nbefore: {:?}\nafter: {actual:?}",
                        self.model
                    )));
                };
                self.model = m;
                self.handles.extend(ca);
                self.handles.extend(cb);
            }
        }
        check_indexes(&self.root, &format!("after {step:?}"))
    }
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 96, ..ProptestConfig::default() })]

    /// F-06 / F-07 / F-08 / F-09 / F-10 / E-02: for any sequence of
    /// creations, field-disjoint updates, renames, state writes and removals
    /// through old handles, with any of them paused between store steps while
    /// another runs, the store is serializable against the reference model:
    /// every successful update survives, a completed removal is never undone
    /// and no orphan directory or index entry reappears, a duplicate create
    /// fails, a re-created ID starts from fresh state, an old handle never
    /// changes or removes a new incarnation, and indexed lookups equal a scan.
    #[test]
    fn f06_prop_store_ops_are_serializable_per_incarnation(steps in proptest::collection::vec(step(), 1..14)) {
        let tmp = TempRoot::new("serial");
        let mut w = StoreWorld { root: tmp.0.clone(), handles: Vec::new(), model: Model { recs: vec![None; SLOTS], leftover: vec![false; SLOTS] } };
        for s in &steps {
            w.step(s)?;
        }
    }
}

/// F-06 / E-02: the PR #4 race: a writer of an old snapshot finishing after
/// removal must not resurrect the container (and leave it unfindable by name).
#[test]
fn e02_example_stale_writer_after_removal() {
    let tmp = TempRoot::new("e02");
    let root = &tmp.0;
    let mut c = Container { id: slot_id(0), name: "web".into(), created: 1, ..Default::default() };
    c.create_in(root).unwrap();
    find_in(root, "web").unwrap();
    let (removed, updated, _) = sched::pair(1, || remove_dir_in(root, &c).is_ok(), || c.update_config_in(root, |cur| { cur.spec.memory = 1; Ok(()) }).is_ok());
    assert!(removed && !updated);
    assert!(!root.join(&c.id).exists());
    assert!(find_in(root, "web").is_err() && list_all_in(root).unwrap().is_empty());
}

/// F-06 / F-07: late config and state writers through an old handle after removal.
#[test]
fn f06_example_late_writers_after_removal() {
    let tmp = TempRoot::new("f06");
    let root = &tmp.0;
    let mut c = Container { id: slot_id(0), name: "web".into(), created: 1, ..Default::default() };
    c.create_in(root).unwrap();
    remove_dir_in(root, &c).unwrap();
    assert!(c.update_config_in(root, |cur| { cur.spec.memory = 1; Ok(()) }).is_err());
    assert!(c.update_state_in(root, |s| s.status = "running".into()).is_err());
    assert!(!root.join(&c.id).exists());
}

/// F-07: a state write paused under the lock delays removal; afterwards the
/// directory stays gone.
#[test]
fn f07_example_state_write_vs_removal() {
    let tmp = TempRoot::new("f07");
    let root = &tmp.0;
    let mut c = Container { id: slot_id(0), name: "web".into(), created: 1, ..Default::default() };
    c.create_in(root).unwrap();
    let (stated, removed, order) = sched::pair(1, || c.update_state_in(root, |s| s.status = "running".into()).is_ok(), || remove_dir_in(root, &c).is_ok());
    assert!(stated && removed && order == sched::Order::AThenB);
    assert!(!root.join(&c.id).exists());
    assert!(c.update_state_in(root, |_| {}).is_err());
    assert!(!root.join(&c.id).exists() && !index::live_dir(root).join(&c.id).exists());
}

/// F-08: creating an existing ID fails and keeps the committed bytes.
#[test]
fn f08_example_duplicate_create_is_rejected() {
    let tmp = TempRoot::new("f08");
    let root = &tmp.0;
    let mut c = Container { id: slot_id(0), name: "web".into(), created: 1, ..Default::default() };
    c.create_in(root).unwrap();
    let before = fs::read(root.join(&c.id).join("config.json")).unwrap();
    let mut dup = Container { name: "other".into(), ..c.clone() };
    assert!(dup.create_in(root).is_err());
    assert_eq!(fs::read(root.join(&c.id).join("config.json")).unwrap(), before);
}

/// F-09: leftover state of an interrupted creation is not inherited.
#[test]
fn f09_example_recreated_id_starts_fresh() {
    let tmp = TempRoot::new("f09");
    let root = &tmp.0;
    let dir = root.join(slot_id(0));
    fs::create_dir_all(&dir).unwrap();
    util::write_json(&dir.join("state.json"), &State { status: "running".into(), pid: 1, ..Default::default() }).unwrap();
    let mut c = Container { id: slot_id(0), name: "web".into(), created: 1, ..Default::default() };
    c.create_in(root).unwrap();
    assert_eq!(Container::load_in(root, &c.id).unwrap().state.status, "created");
}

/// F-10: an old handle cannot change or remove a new incarnation with the
/// same ID and timestamp.
#[test]
fn f10_example_old_handle_and_new_incarnation() {
    let tmp = TempRoot::new("f10");
    let root = &tmp.0;
    let mut old = Container { id: slot_id(0), name: "web".into(), created: 1, ..Default::default() };
    old.create_in(root).unwrap();
    remove_dir_in(root, &old).unwrap();
    let mut fresh = Container { incarnation: String::new(), ..old.clone() };
    fresh.create_in(root).unwrap();
    let before = fs::read(root.join(&old.id).join("config.json")).unwrap();
    assert!(old.update_config_in(root, |cur| { cur.name = "stale".into(); Ok(()) }).is_err());
    assert!(old.update_state_in(root, |_| {}).is_err());
    assert!(remove_dir_in(root, &old).is_err());
    assert_eq!(fs::read(root.join(&old.id).join("config.json")).unwrap(), before);
}

// ---------------------------------------------------------------------------
// Fail-closed reads under injected faults
// ---------------------------------------------------------------------------

const FNAMES: &[&str] = &["web", "db", "web.1"];
const FPREFIXES: &[&str] = &["abc", "abd", "abc0", "f"];
const FLABELS: &[(&str, &str)] = &[("p", "a"), ("p", "b"), ("o", "x")];
const FVOLS: &[&str] = &["v1", "v2"];

#[derive(Debug, Clone, Copy, PartialEq)]
enum St {
    NoState,
    Created,
    Exited,
    Running,
    Restarting,
}

#[derive(Debug, Clone)]
struct RecSpec {
    /// Written by a version without indexes (before any index exists).
    legacy: bool,
    prefix: usize,
    name: usize,
    labels: u8,
    vols: u8,
    st: St,
}

#[derive(Debug, Clone, Copy)]
enum Fault {
    StateCorrupt(usize),
    StateDir(usize),
    ConfigCorrupt(usize),
    ConfigDir(usize),
    /// config.json names another container ID than its directory.
    ConfigWrongId(usize),
    NameBucketFile(usize),
    LabelBucketFile(usize),
    VolumeBucketFile(usize),
    PrefixBucketFile(usize),
    LiveDirFile,
    /// An index marker path (v1, a1, r1) is a directory.
    MarkerDir(usize),
}

fn rec_spec() -> impl Strategy<Value = RecSpec> {
    let st = prop_oneof![Just(St::NoState), Just(St::Created), Just(St::Exited), Just(St::Running), Just(St::Restarting)];
    (any::<bool>(), 0..FPREFIXES.len(), 0..FNAMES.len(), 0u8..8, 0u8..4, st).prop_map(|(legacy, prefix, name, labels, vols, st)| RecSpec { legacy, prefix, name, labels, vols, st })
}

fn fault() -> impl Strategy<Value = Fault> {
    prop_oneof![
        3 => any::<usize>().prop_map(Fault::StateCorrupt),
        1 => any::<usize>().prop_map(Fault::StateDir),
        2 => any::<usize>().prop_map(Fault::ConfigCorrupt),
        1 => any::<usize>().prop_map(Fault::ConfigDir),
        2 => any::<usize>().prop_map(Fault::ConfigWrongId),
        2 => any::<usize>().prop_map(Fault::NameBucketFile),
        1 => (0..FLABELS.len()).prop_map(Fault::LabelBucketFile),
        1 => (0..FVOLS.len()).prop_map(Fault::VolumeBucketFile),
        1 => any::<usize>().prop_map(Fault::PrefixBucketFile),
        1 => Just(Fault::LiveDirFile),
        2 => (0..3usize).prop_map(Fault::MarkerDir),
    ]
}

/// A model record: what a fault-free store must answer.
#[derive(Clone, Debug)]
struct FRec {
    id: String,
    name: String,
    created: i128,
    token: String,
    labels: BTreeMap<String, String>,
    vols: Vec<String>,
    st: St,
    health: i64,
}

impl FRec {
    fn status(&self) -> &'static str {
        match self.st {
            St::NoState | St::Created => "created",
            St::Exited => "exited",
            St::Running => "running",
            St::Restarting => "restarting",
        }
    }
    fn live(&self) -> bool {
        matches!(self.st, St::Running | St::Restarting)
    }
}

fn frec_id(spec: &RecSpec, i: usize) -> String {
    let mut s = format!("{}{:x}", FPREFIXES[spec.prefix], i + 1);
    while s.len() < 64 {
        s.push('7');
    }
    s
}

fn state_of(st: St, health: i64) -> Option<State> {
    let (pid, start) = me();
    let mut s = State { health_failing: health, ..Default::default() };
    match st {
        St::NoState => return None,
        St::Created => s.status = "created".into(),
        St::Exited => {
            s.status = "exited".into();
            s.exit_code = 3;
        }
        St::Running => {
            s.status = "running".into();
            (s.pid, s.pid_start) = (pid, start);
        }
        St::Restarting => {
            s.status = "restarting".into();
            s.monitor_pid = pid;
        }
    }
    Some(s)
}

/// A file-system subtree, for exact restoration after a fault.
#[derive(Debug, Clone, PartialEq)]
enum Node {
    Absent,
    File(Vec<u8>),
    Dir(BTreeMap<String, Node>),
}

fn snapshot(p: &Path) -> Node {
    match fs::symlink_metadata(p) {
        Err(_) => Node::Absent,
        Ok(m) if m.is_dir() => Node::Dir(fs::read_dir(p).unwrap().map(|e| {
            let e = e.unwrap();
            (e.file_name().into_string().unwrap(), snapshot(&e.path()))
        }).collect()),
        Ok(_) => Node::File(fs::read(p).unwrap()),
    }
}

fn restore(p: &Path, n: &Node) {
    match fs::symlink_metadata(p) {
        Ok(m) if m.is_dir() => fs::remove_dir_all(p).unwrap(),
        Ok(_) => fs::remove_file(p).unwrap(),
        Err(_) => {}
    }
    match n {
        Node::Absent => {}
        Node::File(b) => {
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(p, b).unwrap();
        }
        Node::Dir(entries) => {
            fs::create_dir_all(p).unwrap();
            for (name, child) in entries {
                restore(&p.join(name), child);
            }
        }
    }
}

/// A query's result: an answer (including "not found") or a read failure.
#[derive(Debug, PartialEq)]
enum Ans {
    Is(String),
    Failed,
}

fn ids(v: &[&FRec]) -> String {
    v.iter().map(|r| r.id.as_str()).collect::<Vec<_>>().join(",")
}

struct FaultWorld {
    root: PathBuf,
    recs: Vec<FRec>,
}

impl FaultWorld {
    fn sorted(&self) -> Vec<&FRec> {
        let mut v: Vec<&FRec> = self.recs.iter().collect();
        v.sort_by_key(|r| std::cmp::Reverse(r.created));
        v
    }

    fn keys(&self) -> Vec<String> {
        let mut k: Vec<String> = FNAMES.iter().map(|s| s.to_string()).collect();
        k.extend(FPREFIXES.iter().map(|s| s.to_string()));
        for r in &self.recs {
            k.extend([r.id.clone(), r.id[..12].to_string(), r.id[..5].to_string()]);
        }
        k.push("zzz".into());
        k.sort();
        k.dedup();
        k
    }

    fn label_queries() -> Vec<Vec<(String, String)>> {
        let one = |i: usize| (FLABELS[i].0.to_string(), FLABELS[i].1.to_string());
        vec![vec![one(0)], vec![one(1)], vec![one(2)], vec![one(0), one(2)]]
    }

    /// The fault-free answers, from the model.
    fn expected(&self) -> Vec<(String, Ans)> {
        let all = self.sorted();
        let mut out = Vec::new();
        out.push(("list_all".into(), Ans::Is(all.iter().map(|r| format!("{}:{}:{}:{}", r.id, r.name, r.status(), r.health)).collect::<Vec<_>>().join(","))));
        out.push(("list_live".into(), Ans::Is(ids(&all.iter().copied().filter(|r| r.live()).collect::<Vec<_>>()))));
        for q in Self::label_queries() {
            let got: Vec<&FRec> = all.iter().copied().filter(|r| q.iter().all(|(k, v)| r.labels.get(k) == Some(v))).collect();
            out.push((format!("labels {q:?}"), Ans::Is(ids(&got))));
        }
        for v in FVOLS {
            let got: Vec<&FRec> = all.iter().copied().filter(|r| r.vols.iter().any(|x| x == v)).collect();
            out.push((format!("volume {v}"), Ans::Is(ids(&got))));
        }
        for k in self.keys() {
            let exact = all.iter().find(|r| r.id == k || r.name == k);
            let ans = match exact {
                Some(r) => r.id.clone(),
                None => match all.iter().filter(|r| r.id.starts_with(&k)).count() {
                    0 => "miss:none".into(),
                    1 => all.iter().find(|r| r.id.starts_with(&k)).unwrap().id.clone(),
                    _ => "miss:multiple".into(),
                },
            };
            out.push((format!("find {k}"), Ans::Is(ans)));
        }
        for n in FNAMES {
            out.push((format!("holder {n}"), Ans::Is(all.iter().find(|r| r.name == *n).map(|r| r.id.clone()).unwrap_or_else(|| "none".into()))));
        }
        for r in &self.recs {
            out.push((format!("load {}", r.id), Ans::Is(format!("{}:{}:{}", r.name, r.status(), r.health))));
        }
        out
    }

    /// The same queries through the store's readers.
    fn actual(&self) -> Vec<(String, Ans)> {
        let root = &self.root;
        let list = |r: Result<Vec<Container>>| match r {
            Ok(v) => Ans::Is(v.into_iter().map(|c| c.id).collect::<Vec<_>>().join(",")),
            Err(_) => Ans::Failed,
        };
        let mut out = Vec::new();
        out.push(("list_all".into(), match list_all_in(root) {
            Ok(v) => Ans::Is(v.iter().map(|c| format!("{}:{}:{}:{}", c.id, c.name, c.state.status, c.state.health_failing)).collect::<Vec<_>>().join(",")),
            Err(_) => Ans::Failed,
        }));
        out.push(("list_live".into(), list(list_live_in(root))));
        for q in Self::label_queries() {
            out.push((format!("labels {q:?}"), list(list_labeled_in(root, &q))));
        }
        for v in FVOLS {
            out.push((format!("volume {v}"), list(volume_users_in(root, v))));
        }
        for k in self.keys() {
            let ans = match find_in(root, &k) {
                Ok(c) => Ans::Is(c.id),
                Err(e) => match e.downcast_ref::<crate::errdefs::ContainerLookupError>() {
                    Some(l) if l.0.contains("multiple") => Ans::Is("miss:multiple".into()),
                    Some(_) => Ans::Is("miss:none".into()),
                    None => Ans::Failed,
                },
            };
            out.push((format!("find {k}"), ans));
        }
        for n in FNAMES {
            out.push((format!("holder {n}"), match name_holder_in(root, n) {
                Ok(h) => Ans::Is(h.map(|c| c.id).unwrap_or_else(|| "none".into())),
                Err(_) => Ans::Failed,
            }));
        }
        for r in &self.recs {
            out.push((format!("load {}", r.id), match Container::load_in(root, &r.id) {
                Ok(c) => Ans::Is(format!("{}:{}:{}", c.name, c.state.status, c.state.health_failing)),
                Err(_) => Ans::Failed,
            }));
        }
        out
    }

    fn fault_path(&self, f: Fault) -> PathBuf {
        let rec = |k: usize| &self.recs[k % self.recs.len()];
        let root = &self.root;
        match f {
            Fault::StateCorrupt(k) | Fault::StateDir(k) => root.join(&rec(k).id).join("state.json"),
            Fault::ConfigCorrupt(k) | Fault::ConfigDir(k) | Fault::ConfigWrongId(k) => root.join(&rec(k).id).join("config.json"),
            Fault::NameBucketFile(k) => index::name_dir(root, &rec(k).name),
            Fault::LabelBucketFile(i) => index::attr_dir(root, index::LABEL, FLABELS[i].0, FLABELS[i].1),
            Fault::VolumeBucketFile(i) => index::attr_dir(root, index::VOLUME, FVOLS[i], ""),
            Fault::PrefixBucketFile(k) => index::prefix_dir(root, &rec(k).id[..index::SHARD]),
            Fault::LiveDirFile => index::live_dir(root),
            Fault::MarkerDir(i) => index::dir(root).join(["v1", "a1", "r1"][i]),
        }
    }

    fn inject(&self, f: Fault, p: &Path) {
        let replace_with_dir = |p: &Path| {
            let _ = fs::remove_file(p);
            let _ = fs::remove_dir_all(p);
            fs::create_dir_all(p.join("junk")).unwrap();
        };
        let replace_with_file = |p: &Path, b: &[u8]| {
            let _ = fs::remove_dir_all(p);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(p, b).unwrap();
        };
        match f {
            Fault::StateCorrupt(_) => replace_with_file(p, b"{\"status\":\"running\""),
            Fault::ConfigCorrupt(_) => replace_with_file(p, b"{not json"),
            Fault::StateDir(_) | Fault::ConfigDir(_) | Fault::MarkerDir(_) => replace_with_dir(p),
            Fault::ConfigWrongId(_) => {
                let mut c: Container = util::read_json(p).unwrap();
                c.id = format!("{:064x}", 0xdead);
                util::write_json(p, &c).unwrap();
            }
            Fault::NameBucketFile(_) | Fault::LabelBucketFile(_) | Fault::VolumeBucketFile(_) | Fault::PrefixBucketFile(_) | Fault::LiveDirFile => replace_with_file(p, b"not a directory"),
        }
    }
}

fn compare(want: &[(String, Ans)], got: &[(String, Ans)], fail_allowed: bool, ctx: &str) -> std::result::Result<(), TestCaseError> {
    for ((q, w), (_, g)) in want.iter().zip(got) {
        if *g == Ans::Failed && fail_allowed {
            continue;
        }
        prop_assert_eq!(g, w, "query {} {}", q, ctx);
    }
    Ok(())
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 256, ..ProptestConfig::default() })]

    /// F-16 / F-17 / F-18 / F-19 / F-20 / F-21 / F-22: for any store (legacy
    /// and current records, any subset of indexes built) and any injected
    /// fault in a state file, config file, index bucket or index marker:
    /// every query (full listing, live/label/volume listings, lookups, name
    /// conflict checks, single loads) either fails or returns exactly the
    /// fault-free answer of the model; "not found" counts as an answer, so a
    /// read failure can never look like absence or a default state. A state
    /// write under the fault either fails or uses the true base, and leaves
    /// the faulted file byte-identical. After the fault is repaired, every
    /// query succeeds with the model's answer (no index marker was committed
    /// over an unreadable record).
    #[test]
    fn f16_prop_reads_fail_closed_under_faults(
        specs in proptest::collection::vec(rec_spec(), 1..5),
        build in (any::<bool>(), any::<bool>(), any::<bool>()),
        fault in fault(),
        writer in any::<usize>(),
    ) {
        let tmp = TempRoot::new("faults");
        let root = tmp.0.clone();
        let mut w = FaultWorld { root: root.clone(), recs: Vec::new() };
        let order: Vec<usize> = (0..specs.len()).filter(|i| specs[*i].legacy).chain((0..specs.len()).filter(|i| !specs[*i].legacy)).collect();
        let mut indexes_built = false;
        for i in order {
            let spec = &specs[i];
            if !spec.legacy && !indexes_built {
                indexes_built = true;
                if build.0 { find_in(&root, "web").ok(); }
                if build.1 { list_labeled_in(&root, &[("p".into(), "a".into())]).unwrap(); }
                if build.2 { list_live_in(&root).unwrap(); }
            }
            let mut c = Container { id: frec_id(spec, i), name: FNAMES[spec.name].into(), created: 1000 + 10 * i as i128, ..Default::default() };
            for (j, (k, v)) in FLABELS.iter().enumerate() {
                if spec.labels >> j & 1 == 1 && !c.spec.labels.contains_key(*k) {
                    c.spec.labels.insert(k.to_string(), v.to_string());
                }
            }
            for (j, v) in FVOLS.iter().enumerate() {
                if spec.vols >> j & 1 == 1 {
                    c.spec.mounts.push(Mount { kind: "volume".into(), name: v.to_string(), destination: format!("/m{j}"), ..Default::default() });
                }
            }
            let state = state_of(spec.st, i as i64 + 1);
            if spec.legacy {
                fs::create_dir_all(root.join(&c.id)).unwrap();
                util::write_json(&root.join(&c.id).join("config.json"), &c).unwrap();
                if let Some(s) = &state { util::write_json(&root.join(&c.id).join("state.json"), s).unwrap(); }
            } else {
                c.create_in(&root).unwrap();
                if let Some(s) = state.clone() { c.update_state_in(&root, |st| *st = s).unwrap(); }
            }
            w.recs.push(FRec { id: c.id.clone(), name: c.name.clone(), created: c.created, token: c.incarnation.clone(), labels: c.spec.labels.clone(), vols: c.spec.mounts.iter().map(|m| m.name.clone()).collect(), st: spec.st, health: state.map(|s| s.health_failing).unwrap_or(0) });
        }
        if specs.iter().all(|s| s.legacy) {
            if build.0 { find_in(&root, "web").ok(); }
            if build.1 { list_labeled_in(&root, &[("p".into(), "a".into())]).unwrap(); }
            if build.2 { list_live_in(&root).unwrap(); }
        }
        // No query before the fault: index migrations must also run under it.
        let path = w.fault_path(fault);
        let original = snapshot(&path);
        w.inject(fault, &path);
        let faulted = snapshot(&path);
        compare(&w.expected(), &w.actual(), true, &format!("under {fault:?}"))?;

        // A read-modify-write under the fault never fabricates its base.
        let k = writer % w.recs.len();
        let r = w.recs[k].clone();
        let handle = Container { id: r.id.clone(), name: r.name.clone(), created: r.created, incarnation: r.token.clone(), ..Default::default() };
        if let Ok(st) = handle.update_state_in(&root, |s| s.health_failing += 1) {
            let base_status = if r.st == St::NoState { "" } else { r.status() };
            prop_assert_eq!((st.health_failing, st.status.as_str()), (r.health + 1, base_status), "state write under {:?} used a fabricated base", fault);
            w.recs[k].health += 1;
        }
        prop_assert_eq!(snapshot(&path), faulted, "the faulted path changed under {:?}", fault);
        compare(&w.expected(), &w.actual(), true, &format!("after a write under {fault:?}"))?;

        restore(&path, &original);
        compare(&w.expected(), &w.actual(), false, &format!("after repairing {fault:?}"))?;
    }
}

/// F-16 / F-17: a corrupt state is not "created" and is not overwritten.
#[test]
fn f16_example_corrupt_state_is_not_absence() {
    let tmp = TempRoot::new("f16");
    let root = &tmp.0;
    let mut c = Container { id: format!("{:064x}", 7), name: "web".into(), created: 1, ..Default::default() };
    c.create_in(root).unwrap();
    let path = root.join(&c.id).join("state.json");
    fs::write(&path, b"{\"status\":\"running\"").unwrap();
    assert!(Container::load_in(root, &c.id).is_err());
    assert!(c.update_state_in(root, |_| {}).is_err());
    assert_eq!(fs::read(&path).unwrap(), b"{\"status\":\"running\"");
}

/// F-18: a corrupt committed record makes the full listing fail.
#[test]
fn f18_example_corrupt_record_is_not_dropped_from_listing() {
    let tmp = TempRoot::new("f18");
    let root = &tmp.0;
    let mut c = Container { id: format!("{:064x}", 7), name: "web".into(), created: 1, ..Default::default() };
    c.create_in(root).unwrap();
    fs::write(root.join(&c.id).join("config.json"), b"{not json").unwrap();
    assert!(list_all_in(root).is_err());
}

/// F-19: an unreadable name bucket is a failure, not an unused name.
#[test]
fn f19_example_unreadable_bucket_is_not_empty() {
    let tmp = TempRoot::new("f19");
    let root = &tmp.0;
    let mut c = Container { id: format!("{:064x}", 7), name: "web".into(), created: 1, ..Default::default() };
    c.create_in(root).unwrap();
    find_in(root, "web").unwrap();
    let bucket = index::name_dir(root, "web");
    fs::remove_dir_all(&bucket).unwrap();
    fs::write(&bucket, b"x").unwrap();
    assert!(name_holder_in(root, "web").is_err());
    assert!(find_in(root, "web").unwrap_err().downcast_ref::<crate::errdefs::ContainerLookupError>().is_none());
}

/// F-20: a directory at the index marker path does not mean "indexed".
#[test]
fn f20_example_marker_directory_is_rejected() {
    let tmp = TempRoot::new("f20");
    let root = &tmp.0;
    let c = Container { id: format!("{:064x}", 7), name: "web".into(), created: 1, ..Default::default() };
    fs::create_dir_all(root.join(&c.id)).unwrap();
    util::write_json(&root.join(&c.id).join("config.json"), &c).unwrap();
    fs::create_dir_all(index::dir(root).join("v1")).unwrap();
    assert!(find_in(root, "web").is_err_and(|e| e.downcast_ref::<crate::errdefs::StoreReadError>().is_some()));
}

/// F-21: live-index migration over an unreadable running state does not
/// commit its marker.
#[test]
fn f21_example_migration_does_not_commit_over_unreadable_state() {
    let tmp = TempRoot::new("f21");
    let root = &tmp.0;
    let c = Container { id: format!("{:064x}", 7), name: "web".into(), created: 1, ..Default::default() };
    let dir = root.join(&c.id);
    fs::create_dir_all(&dir).unwrap();
    util::write_json(&dir.join("config.json"), &c).unwrap();
    let good = serde_json::to_vec(&state_of(St::Running, 1).unwrap()).unwrap();
    fs::write(dir.join("state.json"), b"{broken").unwrap();
    assert!(list_live_in(root).is_err());
    assert!(!index::dir(root).join("r1").exists());
    fs::write(dir.join("state.json"), good).unwrap();
    assert_eq!(list_live_in(root).unwrap().len(), 1);
}

/// F-22: a record whose config names another ID is a read failure, not an
/// unused volume.
#[test]
fn f22_example_mismatched_identity() {
    let tmp = TempRoot::new("f22");
    let root = &tmp.0;
    let mut c = Container { id: format!("{:064x}", 7), name: "web".into(), created: 1, ..Default::default() };
    c.spec.mounts.push(Mount { kind: "volume".into(), name: "data".into(), ..Default::default() });
    c.create_in(root).unwrap();
    assert_eq!(volume_users_in(root, "data").unwrap().len(), 1);
    let path = root.join(&c.id).join("config.json");
    let mut other = c.clone();
    other.id = format!("{:064x}", 99);
    util::write_json(&path, &other).unwrap();
    assert!(volume_users_in(root, "data").is_err());
    assert!(list_all_in(root).is_err());
}

// ---------------------------------------------------------------------------
// Timestamp ties
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
enum TName {
    Named(usize),
    /// Named after another record's full ID.
    AsIdOf(usize),
}

#[derive(Debug, Clone)]
struct TieSpec {
    seed: u64,
    later: bool,
    name: TName,
    live: bool,
}

fn tie_spec() -> impl Strategy<Value = TieSpec> {
    let name = prop_oneof![(0..2usize).prop_map(TName::Named), any::<usize>().prop_map(TName::AsIdOf)];
    (any::<u64>(), any::<bool>(), name, any::<bool>()).prop_map(|(seed, later, name, live)| TieSpec { seed, later, name, live })
}

fn tie_id(seed: u64, i: usize) -> String {
    let mut s = String::new();
    let mut x = seed | 1;
    while s.len() < 63 {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        s.push(char::from_digit((x % 16) as u32, 16).unwrap());
    }
    s.push(char::from_digit(i as u32, 16).unwrap());
    s
}

fn tie_store(root: &Path, specs: &[TieSpec], order: &[usize]) {
    let ids: Vec<String> = specs.iter().enumerate().map(|(i, s)| tie_id(s.seed, i)).collect();
    for &i in order {
        let s = &specs[i];
        let name = match s.name {
            TName::Named(n) => ["web", "db"][n].to_string(),
            TName::AsIdOf(j) => ids[j % ids.len()].clone(),
        };
        let mut c = Container { id: ids[i].clone(), name, created: if s.later { 1001 } else { 1000 }, ..Default::default() };
        c.spec.labels.insert("project".into(), "x".into());
        c.spec.mounts.push(Mount { kind: "volume".into(), name: "data".into(), ..Default::default() });
        c.create_in(root).unwrap();
        if s.live {
            let (pid, start) = me();
            c.update_state_in(root, |st| {
                st.status = "running".into();
                (st.pid, st.pid_start) = (pid, start);
            }).unwrap();
        }
    }
}

/// Every query's full answer, indexed and scanned.
fn tie_answers(root: &Path, keys: &[String]) -> std::result::Result<Vec<String>, TestCaseError> {
    let all = list_all_in(root).unwrap();
    let idlist = |v: Vec<Container>| v.into_iter().map(|c| c.id).collect::<Vec<_>>().join(",");
    let mut out = vec![idlist(all.clone())];
    let live = idlist(list_live_in(root).unwrap());
    prop_assert_eq!(&live, &idlist(all.iter().filter(|c| c.live()).cloned().collect()), "live listing vs scan");
    let labeled = idlist(list_labeled_in(root, &[("project".into(), "x".into())]).unwrap());
    prop_assert_eq!(&labeled, &out[0], "label listing vs scan");
    let users = idlist(volume_users_in(root, "data").unwrap());
    prop_assert_eq!(&users, &out[0], "volume users vs scan");
    out.extend([live, labeled, users]);
    for k in keys {
        let fast = outcome(find_in(root, k));
        prop_assert_eq!(&fast, &outcome(find_among(&all, k)), "find {:?} vs scan", k);
        let holder = name_holder_in(root, k).unwrap().map(|c| c.id);
        prop_assert_eq!(&holder, &all.iter().find(|c| &c.name == k).map(|c| c.id.clone()), "holder {:?} vs scan", k);
        out.push(format!("{fast:?} {holder:?}"));
    }
    Ok(out)
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 256, ..ProptestConfig::default() })]

    /// F-23 / E-03: with equal creation timestamps, indexed lookups, the name
    /// conflict check and every indexed listing return exactly what the full
    /// scan returns, and the answers do not depend on the order in which the
    /// records were written.
    #[test]
    fn f23_prop_ties_order_index_like_scan(specs in proptest::collection::vec(tie_spec(), 2..6), rot in any::<usize>()) {
        let ids: Vec<String> = specs.iter().enumerate().map(|(i, s)| tie_id(s.seed, i)).collect();
        let mut keys: Vec<String> = vec!["web".into(), "db".into(), "zzz".into()];
        for id in &ids {
            keys.extend([id.clone(), id[..12].to_string(), id[..1].to_string()]);
        }
        let forward: Vec<usize> = (0..specs.len()).collect();
        let mut other: Vec<usize> = forward.iter().rev().copied().collect();
        let n = other.len();
        other.rotate_left(rot % n);
        let a = TempRoot::new("ties-a");
        let b = TempRoot::new("ties-b");
        tie_store(&a.0, &specs, &forward);
        tie_store(&b.0, &specs, &other);
        let first = tie_answers(&a.0, &keys)?;
        let second = tie_answers(&b.0, &keys)?;
        prop_assert_eq!(first, second, "answers depend on write order {:?}", other);
    }
}

/// E-03 / F-23: a container named after another container's ID, with the same
/// timestamp: lookup and scan choose the same one.
#[test]
fn f23_example_name_equal_to_tied_id() {
    let tmp = TempRoot::new("f23");
    let root = &tmp.0;
    let low = format!("{:064x}", 1);
    let high = format!("{:064x}", 2);
    for (id, name) in [(&high, low.clone()), (&low, "web".to_string())] {
        let mut c = Container { id: id.clone(), name, created: 5, ..Default::default() };
        c.create_in(root).unwrap();
    }
    let all = list_all_in(root).unwrap();
    assert_eq!(find_in(root, &low).unwrap().id, find_among(&all, &low).unwrap().id);
}

/// F-17: a state update over a corrupt state.json fails and keeps its bytes.
#[test]
fn f17_example_corrupt_state_is_not_overwritten() {
    let tmp = TempRoot::new("f17");
    let root = &tmp.0;
    let mut c = Container { id: format!("{:064x}", 7), name: "web".into(), created: 1, ..Default::default() };
    c.create_in(root).unwrap();
    let path = root.join(&c.id).join("state.json");
    fs::write(&path, b"{\"status\":\"running\",\"pid\":42").unwrap();
    assert!(c.update_state_in(root, |s| s.health_failing += 1).is_err());
    assert_eq!(fs::read(&path).unwrap(), b"{\"status\":\"running\",\"pid\":42");
}
