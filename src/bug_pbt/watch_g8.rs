//! Property tests for past bugs in `compose watch` (tests/bug_pbt/bugs/{F-61,F-63,F-64,F-65}.json).
//!
//! Host trees, rules and filesystem operations are generated. Expected results
//! come from a small model written from the rules' documented meaning: a sync
//! rule mirrors the host files it selects (`include` keeps only files with the
//! listed extensions, `ignore` drops them) into the container; an `include`
//! rule never removes container files it does not select; without `include`,
//! removing a host directory removes the container directory.

use super::*;
use proptest::prelude::*;
use serde_json::json;
use std::sync::atomic::{AtomicU64, Ordering};

struct Tmp(PathBuf);

impl Tmp {
    fn new(tag: &str) -> Tmp {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let d = std::env::temp_dir().join(format!("fast-docker-g8-watch-{}-{}-{}", tag, std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed)));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        Tmp(d)
    }
}

impl Drop for Tmp {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn rules(dir: &Path, rule: Value) -> Vec<Trigger> {
    let d = dir.to_path_buf();
    parse_triggers("web", &json!({"develop": {"watch": [rule]}}), &move |p: &str| d.join(p.trim_start_matches("./"))).unwrap()
}

const DIRS: [&str; 4] = ["", "a", "a/b", "c"];
const NAMES: [&str; 3] = ["x.py", "y.txt", "z.tmp"];

fn ext(rel: &str) -> &str {
    rel.rsplit('.').next().unwrap_or("")
}

/// The rule variants: which extensions an `include` keeps (None: no include),
/// and whether `ignore: ["**/*.tmp"]` is set.
#[derive(Debug, Clone)]
struct RuleSpec {
    include: Option<Vec<&'static str>>,
    ignore_tmp: bool,
}

impl RuleSpec {
    fn json(&self) -> Value {
        let mut r = json!({"action": "sync", "path": "./src", "target": "/app"});
        if let Some(inc) = &self.include {
            r["include"] = json!(inc.iter().map(|e| format!("**/*.{}", e)).collect::<Vec<_>>());
        }
        if self.ignore_tmp {
            r["ignore"] = json!(["**/*.tmp"]);
        }
        r
    }

    /// Whether the rule syncs host file `rel` (model).
    fn selects(&self, rel: &str) -> bool {
        self.include.as_ref().is_none_or(|inc| inc.contains(&ext(rel))) && !(self.ignore_tmp && ext(rel) == "tmp")
    }
}

fn rule_spec() -> impl Strategy<Value = RuleSpec> {
    prop_oneof![
        Just(RuleSpec { include: None, ignore_tmp: false }),
        Just(RuleSpec { include: None, ignore_tmp: true }),
        proptest::sample::subsequence(vec!["py", "txt", "tmp"], 1..3).prop_map(|inc| RuleSpec { include: Some(inc), ignore_tmp: false }),
    ]
}

/// Every regular file below `dir`, by path relative to it.
fn files(dir: &Path) -> BTreeMap<String, Vec<u8>> {
    let mut out = BTreeMap::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(p) = stack.pop() {
        let Ok(rd) = fs::read_dir(&p) else { continue };
        for e in rd.flatten() {
            let path = e.path();
            if e.file_type().unwrap().is_dir() {
                stack.push(path);
            } else {
                out.insert(path.strip_prefix(dir).unwrap().to_string_lossy().to_string(), fs::read(&path).unwrap());
            }
        }
    }
    out
}

fn join(dir: &str, name: &str) -> String {
    if dir.is_empty() { name.to_string() } else { format!("{}/{}", dir, name) }
}

fn write(base: &Path, rel: &str, content: &str) {
    let p = base.join(rel);
    fs::create_dir_all(p.parent().unwrap()).unwrap();
    fs::write(p, content).unwrap();
}

/// A host tree below `src`: which (dir, name) files exist.
fn tree() -> impl Strategy<Value = Vec<(usize, usize)>> {
    proptest::collection::vec((0..DIRS.len(), 0..NAMES.len()), 1..8)
}

fn make_tree(src: &Path, t: &[(usize, usize)]) {
    fs::create_dir_all(src).unwrap();
    for (i, (d, n)) in t.iter().enumerate() {
        write(src, &join(DIRS[*d], NAMES[*n]), &format!("host-{}", i));
    }
}

// ------------------------------------------------------- F-63 / F-64 (fs)

#[derive(Debug, Clone, Copy)]
enum Removal {
    Delete,
    MoveAway,
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 256, failure_persistence: None, ..ProptestConfig::default() })]

    /// F-63: a path under the rule that was deleted or moved away reaches the
    /// sync unless `ignore` names it (whatever `include` says: it can no
    /// longer be classified, and a directory's included files must be
    /// removed); an
    /// existing file is routed iff the rule selects it, an existing directory
    /// always is.
    #[test]
    fn f63_prop_removed_paths_are_never_filtered_out(spec in rule_spec(), t in tree(), victim in 0usize..16, how in prop_oneof![Just(Removal::Delete), Just(Removal::MoveAway)]) {
        let d = Tmp::new("route");
        let src = d.0.join("src");
        make_tree(&src, &t);
        let rule = rules(&d.0, spec.json());
        // Every path below src before the removal: directories and files.
        let mut paths: Vec<String> = DIRS[1..].iter().filter(|x| src.join(x).is_dir()).map(|x| x.to_string()).collect();
        paths.extend(files(&src).into_keys());
        let v = &paths[victim % paths.len()];
        match how {
            Removal::Delete => if src.join(v).is_dir() { fs::remove_dir_all(src.join(v)).unwrap() } else { fs::remove_file(src.join(v)).unwrap() },
            Removal::MoveAway => fs::rename(src.join(v), d.0.join("moved")).unwrap(),
        }
        for p in &paths {
            let full = src.join(p);
            let changed: BTreeSet<PathBuf> = [full.clone()].into_iter().collect();
            let routed = route(&rule, &changed).get(&0).is_some_and(|s| s.contains(&full));
            let want = match fs::symlink_metadata(&full) {
                // `ignore` still applies by name; `include` cannot.
                Err(_) => !(spec.ignore_tmp && ext(p) == "tmp"),
                Ok(m) if m.is_dir() => true,
                Ok(_) => spec.selects(p),
            };
            prop_assert_eq!(routed, want, "path {} (removed: {}) with {:?}", p, fs::symlink_metadata(&full).is_err(), spec);
        }
    }

    /// F-64: syncing a removed host path under an `include` rule removes the
    /// included files at its container path and leaves every other container
    /// file (put there by the image, never synced) byte-identical.
    #[test]
    fn f64_prop_include_rule_removal_only_touches_included_files(
        exts in proptest::sample::subsequence(vec!["py", "txt", "tmp"], 1..3),
        t in tree(),
        image in proptest::collection::vec((0..DIRS.len(), 0..NAMES.len()), 0..6),
        victim in 0usize..16,
        how in prop_oneof![Just(Removal::Delete), Just(Removal::MoveAway)],
    ) {
        let spec = RuleSpec { include: Some(exts), ignore_tmp: false };
        let d = Tmp::new("remove");
        let src = d.0.join("src");
        let root = d.0.join("root");
        make_tree(&src, &t);
        let rule = rules(&d.0, spec.json());
        rule[0].sync_into(&root, &src).unwrap();
        // Files the image put in the container (any name, never synced by
        // the rule unless the rule selects their name).
        let app = root.join("app");
        for (i, (dd, n)) in image.iter().enumerate() {
            let rel = join(DIRS[*dd], NAMES[*n]);
            if !spec.selects(&rel) {
                write(&app, &rel, &format!("image-{}", i));
            }
        }
        let mut paths: Vec<String> = DIRS[1..].iter().filter(|x| src.join(x).is_dir()).map(|x| x.to_string()).collect();
        paths.extend(files(&src).into_keys());
        let v = paths[victim % paths.len()].clone();
        match how {
            Removal::Delete => if src.join(&v).is_dir() { fs::remove_dir_all(src.join(&v)).unwrap() } else { fs::remove_file(src.join(&v)).unwrap() },
            Removal::MoveAway => fs::rename(src.join(&v), d.0.join("moved")).unwrap(),
        }
        let before = files(&app);
        rule[0].sync_into(&root, &src.join(&v)).unwrap();
        let want: BTreeMap<String, Vec<u8>> = before.into_iter()
            .filter(|(rel, _)| !((rel == &v || rel.starts_with(&format!("{}/", v))) && spec.selects(rel)))
            .collect();
        prop_assert_eq!(files(&app), want, "removed {} with {:?}", v, spec);
    }
}

/// F-63: the reproduction: a directory moved away under an include rule.
#[test]
fn f63_example_moved_away_directory_reaches_the_sync() {
    let d = Tmp::new("f63");
    write(&d.0.join("src"), "sub/b.py", "b");
    let rule = rules(&d.0, json!({"action": "sync", "path": "./src", "target": "/app", "include": ["**/*.py"]}));
    fs::rename(d.0.join("src/sub"), d.0.join("moved")).unwrap();
    let changed: BTreeSet<PathBuf> = [d.0.join("src/sub")].into_iter().collect();
    assert!(route(&rule, &changed).contains_key(&0));
}

/// F-64: the reproduction: an image file next to a synced file survives the
/// removal of their directory on the host.
#[test]
fn f64_example_image_file_survives_directory_removal() {
    let d = Tmp::new("f64");
    let (src, root) = (d.0.join("src"), d.0.join("root"));
    write(&src, "sub/b.py", "b");
    let rule = rules(&d.0, json!({"action": "sync", "path": "./src", "target": "/app", "include": ["**/*.py"]}));
    rule[0].sync_into(&root, &src).unwrap();
    write(&root.join("app"), "sub/keep.txt", "image");
    fs::remove_dir_all(src.join("sub")).unwrap();
    rule[0].sync_into(&root, &src.join("sub")).unwrap();
    assert!(!root.join("app/sub/b.py").exists());
    assert_eq!(fs::read_to_string(root.join("app/sub/keep.txt")).unwrap(), "image");
}

// --------------------------------------------------- F-65 (real inotify)

#[derive(Debug, Clone)]
enum Op {
    Write(usize, usize),
    DeleteFile(usize),
    RemoveDir(usize),
    MoveDirAway(usize),
    RemoveRoot,
}

fn op() -> impl Strategy<Value = Op> {
    prop_oneof![
        4 => (0..DIRS.len(), 0..NAMES.len()).prop_map(|(d, n)| Op::Write(d, n)),
        2 => (0usize..16).prop_map(Op::DeleteFile),
        1 => (1..DIRS.len()).prop_map(Op::RemoveDir),
        1 => (1..DIRS.len()).prop_map(Op::MoveDirAway),
        1 => Just(Op::RemoveRoot),
    ]
}

/// The watch loop of `compose watch` for one rule: wait for a batch, route
/// it, sync every routed path into the container root.
fn sync_batch(w: &mut Watcher, rule: &[Trigger], root: &Path) -> BTreeSet<PathBuf> {
    let got = w.next_batch(rule, Some(Duration::from_secs(3))).unwrap();
    for (i, paths) in route(rule, &got) {
        for p in paths {
            rule[i].sync_into(root, &p).unwrap();
        }
    }
    got
}

struct Session {
    d: Tmp,
    spec: RuleSpec,
    rule: Vec<Trigger>,
    /// Image files (`*.img`, never selected by the rule) still expected in
    /// the container.
    image: BTreeMap<String, Vec<u8>>,
    serial: usize,
}

impl Session {
    fn src(&self) -> PathBuf {
        self.d.0.join("src")
    }
    fn app(&self) -> PathBuf {
        self.d.0.join("root/app")
    }

    /// Container files the model expects: every host file the rule selects,
    /// with the host's content, and the image's own files.
    fn expected(&self) -> BTreeMap<String, Vec<u8>> {
        let mut want: BTreeMap<String, Vec<u8>> = files(&self.src()).into_iter().filter(|(rel, _)| self.spec.selects(rel)).collect();
        want.extend(self.image.clone());
        want
    }

    /// Removing host directory `rel` ("" for the root) removes the image
    /// files below it unless the rule has an `include` list.
    fn removed_dir(&mut self, rel: &str) {
        if self.spec.include.is_none() {
            self.image.retain(|k, _| !(rel.is_empty() || k.starts_with(&format!("{}/", rel))));
        }
    }

    /// Applies one step's operations. Unless `recreate`, a path removed in
    /// this step is not created again in the same step (see the ignored
    /// property below).
    fn apply(&mut self, ops: &[Op], recreate: bool) {
        let src = self.src();
        let mut removed: Vec<String> = Vec::new();
        let mut changed = false;
        if !src.exists() {
            fs::create_dir_all(&src).unwrap();
            changed = true;
        }
        let gone = |removed: &[String], rel: &str| removed.iter().any(|r| r.is_empty() || rel == r || rel.starts_with(&format!("{}/", r)));
        for o in ops {
            match o {
                Op::Write(d, n) => {
                    let rel = join(DIRS[*d], NAMES[*n]);
                    if !recreate && (gone(&removed, &rel) || (!DIRS[*d].is_empty() && gone(&removed, DIRS[*d]))) {
                        continue;
                    }
                    self.serial += 1;
                    write(&src, &rel, &format!("w{}", self.serial));
                    changed = true;
                }
                Op::DeleteFile(i) => {
                    let all: Vec<String> = files(&src).into_keys().collect();
                    if let Some(rel) = all.get(i % all.len().max(1)) {
                        fs::remove_file(src.join(rel)).unwrap();
                        removed.push(rel.clone());
                        changed = true;
                    }
                }
                Op::RemoveDir(d) | Op::MoveDirAway(d) => {
                    let rel = DIRS[*d];
                    if !src.join(rel).is_dir() {
                        continue;
                    }
                    if matches!(o, Op::RemoveDir(_)) {
                        fs::remove_dir_all(src.join(rel)).unwrap();
                    } else {
                        self.serial += 1;
                        fs::rename(src.join(rel), self.d.0.join(format!("away-{}", self.serial))).unwrap();
                    }
                    removed.push(rel.to_string());
                    self.removed_dir(rel);
                    changed = true;
                }
                Op::RemoveRoot => {
                    fs::remove_dir_all(&src).unwrap();
                    self.removed_dir("");
                    if !recreate {
                        return;
                    }
                    fs::create_dir_all(&src).unwrap();
                    removed.push(String::new());
                    changed = true;
                }
            }
        }
        if !changed {
            self.serial += 1;
            write(&src, "x.py", &format!("w{}", self.serial));
        }
    }
}

fn session(spec: RuleSpec, t: &[(usize, usize)], image_dirs: &[usize]) -> (Session, Watcher) {
    let d = Tmp::new("session");
    make_tree(&d.0.join("src"), t);
    let rule = rules(&d.0, spec.json());
    let root = d.0.join("root");
    rule[0].sync_into(&root, &d.0.join("src")).unwrap();
    let mut s = Session { d, spec, rule, image: BTreeMap::new(), serial: 0 };
    for (i, dd) in image_dirs.iter().enumerate() {
        if s.app().join(DIRS[*dd]).is_dir() {
            let rel = join(DIRS[*dd], &format!("w{}.img", i));
            write(&s.app(), &rel, &format!("image-{}", i));
            s.image.insert(rel, format!("image-{}", i).into_bytes());
        }
    }
    let w = Watcher::new(&s.rule).unwrap();
    assert_eq!(w.mode, "inotify");
    (s, w)
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 10, failure_persistence: None, ..ProptestConfig::default() })]

    /// F-65 (and the watch loop in general): after each batch of host
    /// operations (writes, repeated writes, file deletes, directory removes
    /// and moves away, removal of the watched root and its re-creation in a
    /// later step) is synced, the container holds exactly the host files the
    /// rule selects plus the image's own files that the model keeps.
    #[test]
    fn f65_prop_inotify_watch_keeps_the_container_in_step(
        spec in rule_spec(),
        t in tree(),
        image_dirs in proptest::collection::vec(0..DIRS.len(), 0..3),
        steps in proptest::collection::vec(proptest::collection::vec(op(), 1..4), 1..5),
    ) {
        let (mut s, mut w) = session(spec, &t, &image_dirs);
        prop_assert_eq!(files(&s.app()), s.expected());
        for (i, ops) in steps.iter().enumerate() {
            s.apply(ops, false);
            let rule = std::mem::take(&mut s.rule);
            let got = sync_batch(&mut w, &rule, &s.d.0.join("root"));
            s.rule = rule;
            prop_assert_eq!(files(&s.app()), s.expected(), "after step {} {:?} (batch {:?}) with {:?}", i, ops, got, s.spec);
        }
    }
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 10, failure_persistence: None, ..ProptestConfig::default() })]

    /// The same contract when a removed path is created again within one
    /// batch (a checkout, or `rm -rf src` and a copy).
    #[test]
    fn f65_prop_watch_handles_removal_and_recreation_in_one_batch(
        spec in rule_spec(),
        t in tree(),
        steps in proptest::collection::vec(proptest::collection::vec(op(), 1..5), 1..4),
    ) {
        let (mut s, mut w) = session(spec, &t, &[]);
        for (i, ops) in steps.iter().enumerate() {
            s.apply(ops, true);
            let rule = std::mem::take(&mut s.rule);
            let got = sync_batch(&mut w, &rule, &s.d.0.join("root"));
            s.rule = rule;
            prop_assert_eq!(files(&s.app()), s.expected(), "after step {} {:?} (batch {:?}) with {:?}", i, ops, got, s.spec);
        }
    }
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 8, failure_persistence: None, ..ProptestConfig::default() })]

    /// G-03: a directory moved away reports no event for the files in it, so
    /// those missing from the directory created in its place are removed from
    /// the container only if the watcher knew them.
    #[test]
    fn g03_prop_directory_replaced_in_one_batch_leaves_no_stale_files(
        spec in rule_spec(),
        dir in 1..DIRS.len(),
        before in proptest::collection::vec(0..NAMES.len(), 1..4),
        rest in tree(),
        after in proptest::collection::vec(0..NAMES.len(), 1..3),
    ) {
        let mut t: Vec<(usize, usize)> = before.iter().map(|n| (dir, *n)).collect();
        t.extend(rest);
        let (mut s, mut w) = session(spec, &t, &[]);
        let ops: Vec<Op> = std::iter::once(Op::MoveDirAway(dir)).chain(after.iter().map(|n| Op::Write(dir, *n))).collect();
        s.apply(&ops, true);
        let rule = std::mem::take(&mut s.rule);
        let got = sync_batch(&mut w, &rule, &s.d.0.join("root"));
        s.rule = rule;
        prop_assert_eq!(files(&s.app()), s.expected(), "after {:?} (batch {:?}) with {:?}", ops, got, s.spec);
    }
}

/// F-65: the reproduction: `rm -rf src` and, later, `mkdir src` with a new file.
#[test]
fn f65_example_recreated_root_is_synced() {
    let (mut s, mut w) = session(RuleSpec { include: None, ignore_tmp: false }, &[(0, 0)], &[]);
    s.apply(&[Op::RemoveRoot], false);
    let rule = std::mem::take(&mut s.rule);
    sync_batch(&mut w, &rule, &s.d.0.join("root"));
    s.rule = rule;
    assert!(files(&s.app()).is_empty());
    s.apply(&[Op::Write(1, 1)], false);
    let rule = std::mem::take(&mut s.rule);
    sync_batch(&mut w, &rule, &s.d.0.join("root"));
    s.rule = rule;
    assert_eq!(files(&s.app()), s.expected());
}

// ------------------------------------------------------ F-61 (debounce)

proptest! {
    #![proptest_config(ProptestConfig { cases: 6, failure_persistence: None, ..ProptestConfig::default() })]

    /// F-61: a batch ends only after the tree has been quiet for QUIET: for
    /// any stream of writes with gaps shorter than QUIET (new files, then
    /// repeated writes to files already in the batch), the batch returns
    /// after the last write and holds every written file.
    #[test]
    fn f61_prop_batch_ends_only_after_the_last_write(
        new_files in 1usize..4,
        repeats in proptest::collection::vec((0usize..3, 120u64..250), 5..8),
    ) {
        let d = Tmp::new("debounce");
        fs::create_dir_all(d.0.join("src")).unwrap();
        let rule = rules(&d.0, json!({"action": "sync", "path": "./src", "target": "/app"}));
        let mut w = Watcher::new(&rule).unwrap();
        prop_assert_eq!(w.mode, "inotify");
        let src = d.0.join("src");
        let names: Vec<PathBuf> = (0..new_files).map(|i| src.join(format!("f{}.txt", i))).collect();
        let writes: Vec<(PathBuf, u64)> = names.iter().map(|p| (p.clone(), 50)).chain(repeats.iter().map(|(i, gap)| (names[i % names.len()].clone(), *gap))).collect();
        let writer = std::thread::spawn(move || {
            let mut done = Vec::new();
            for (k, (p, gap)) in writes.iter().enumerate() {
                std::thread::sleep(Duration::from_millis(*gap));
                let before = Instant::now();
                fs::write(p, format!("part {}", k)).unwrap();
                done.push((p.clone(), before, Instant::now()));
            }
            done
        });
        let got = w.next_batch(&rule, Some(Duration::from_secs(10))).unwrap();
        let returned = Instant::now();
        let done = writer.join().unwrap();
        // The planned gaps are below QUIET, but a loaded machine can delay the
        // writer past it, and the batch may then rightly end there. Each write
        // happened between its two instants, so the burst ends at the first gap
        // that may have reached QUIET, and the batch must outlast the start of
        // the burst's last write.
        let burst = 1 + done.windows(2).take_while(|p| p[1].2 - p[0].1 < QUIET).count();
        let last = done[burst - 1].1;
        prop_assert!(returned >= last, "the batch ended {:?} before the last write", last - returned);
        for (n, _, _) in &done[..burst] {
            prop_assert!(got.contains(n), "{:?} missing from {:?}", n, got);
        }
    }
}

// ------------------------------------------------------ F-66 (moved-away directory)

/// F-66: the reproduction. `a` is moved out of the watched tree and a new
/// `a/x.py` is created; later writes to it must still reach the container.
#[test]
fn f66_example_dir_recreated_after_move_away_is_watched() {
    let (mut s, mut w) = session(RuleSpec { include: None, ignore_tmp: false }, &[(0, 0)], &[]);
    for ops in [vec![Op::Write(1, 0)], vec![Op::MoveDirAway(1)], vec![Op::Write(1, 0)], vec![Op::Write(1, 0)]] {
        s.apply(&ops, false);
        let rule = std::mem::take(&mut s.rule);
        let got = sync_batch(&mut w, &rule, &s.d.0.join("root"));
        s.rule = rule;
        assert_eq!(files(&s.app()), s.expected(), "after {:?} (batch {:?})", ops, got);
    }
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 64, failure_persistence: None, ..ProptestConfig::default() })]

    /// G-53: comparing in chunks gives the answer of comparing the whole files, for
    /// one byte changed, missing or added anywhere.
    #[test]
    fn g53_prop_chunked_comparison_equals_whole_comparison(chunks in 0usize..3, extra in prop_oneof![Just(0usize), 1usize..4, COMPARE_CHUNK - 2..COMPARE_CHUNK], at in any::<prop::sample::Index>(), change in 0u8..4) {
        let d = Tmp::new("compare");
        let data: Vec<u8> = (0..chunks * COMPARE_CHUNK + extra).map(|i| (i % 253) as u8).collect();
        let mut other = data.clone();
        match change {
            1 if !other.is_empty() => { let i = at.index(other.len()); other[i] ^= 1; }
            2 if !other.is_empty() => { let i = at.index(other.len()); other.truncate(i); }
            3 => other.push(0),
            _ => {}
        }
        let (a, b) = (d.0.join("a"), d.0.join("b"));
        fs::write(&a, &data).unwrap();
        fs::write(&b, &other).unwrap();
        prop_assert_eq!(same_content(&a, &b).unwrap(), data == other);
        prop_assert_eq!(same_content(&b, &a).unwrap(), data == other);
    }
}
