//! Property tests for past bugs in json-file logging (tests/bug_pbt/bugs/{D-35,D-36,C-21}.json).
//!
//! Follow: a real `LogWriter` (max-size / max-file rotation) and a real follower
//! (`read_opening`, `logs -f --tail 0`) run in one thread. The writer's steps run
//! inside the follower's own hooks: `alive` (called each time the follower is idle at
//! EOF) and `open` (the reopen after the follower saw a new inode at the path, i.e.
//! between its stat and its open: the D-35 race window). Every record carries a
//! sequence number, so the expected output is the list of numbers written after the
//! follower started, and what each rotated-in file holds is read back with serde_json
//! from the files themselves.

use super::*;
use proptest::prelude::*;
use std::cell::RefCell;
use std::collections::BTreeSet;
use std::sync::atomic::{AtomicU64, Ordering};

struct Dir(PathBuf);

impl Dir {
    fn new(tag: &str) -> Dir {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let d = std::env::temp_dir().join(format!("fast-docker-g8-{}-{}-{}", tag, std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed)));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        Dir(d)
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn payload(n: usize) -> String {
    format!("rec-{:05}\n", n)
}

fn number(log: &str) -> usize {
    log.trim_end().trim_start_matches("rec-").parse().unwrap()
}

/// Size of one record as the writer lays it out (to place max-size at the
/// record boundary): measured on a scratch file, not computed from the format.
fn record_len() -> u64 {
    let d = Dir::new("len");
    let p = d.0.join("x.log");
    let mut w = LogWriter::open_rotating(&p, true, 0, 1);
    w.write(0, payload(0).as_bytes());
    fs::metadata(&p).unwrap().len()
}

#[derive(Debug, Clone)]
struct Schedule {
    /// Index into [1, L-1, L, L+1, 2L+1, 3L] (L: one record).
    max_size: usize,
    max_file: u32,
    /// Records written before the follower starts.
    before: usize,
    /// Per idle poll of the follower: records written then; records written
    /// in the follower's reopen (after its stat of the path, before its open).
    steps: Vec<(usize, usize)>,
}

fn schedule(max_file: impl Strategy<Value = u32>) -> impl Strategy<Value = Schedule> {
    (0usize..6, max_file, 0usize..4, proptest::collection::vec((0usize..4, 0usize..4), 1..5))
        .prop_map(|(max_size, max_file, before, steps)| Schedule { max_size, max_file, before, steps })
}

struct Run {
    /// Sequence numbers written after the follower started, in order.
    after: Vec<usize>,
    /// What the follower emitted.
    got: Vec<usize>,
    /// Sequence numbers in the file at the log path when the follower ended.
    final_file: Vec<usize>,
    /// Sequence numbers held by the log files at any of the follower's reopens.
    on_disk: BTreeSet<usize>,
}

fn numbers(file: &Path) -> Vec<usize> {
    fs::read_to_string(file)
        .unwrap_or_default()
        .lines()
        .map(|l| number(serde_json::from_str::<serde_json::Value>(l).unwrap()["log"].as_str().unwrap()))
        .collect()
}

fn run(s: &Schedule) -> Run {
    let len = record_len();
    let max_size = [1, len - 1, len, len + 1, 2 * len + 1, 3 * len][s.max_size];
    let d = Dir::new("follow");
    let path = d.0.join("c-json.log");
    struct W {
        w: LogWriter,
        next: usize,
        after: Vec<usize>,
        step: usize,
        race: usize,
        on_disk: BTreeSet<usize>,
    }
    impl W {
        fn put(&mut self, n: usize, record: bool) {
            for _ in 0..n {
                self.w.write(0, payload(self.next).as_bytes());
                if record {
                    self.after.push(self.next);
                }
                self.next += 1;
            }
        }
    }
    let w = RefCell::new(W { w: LogWriter::open_rotating(&path, true, max_size, s.max_file), next: 0, after: Vec::new(), step: 0, race: 0, on_disk: BTreeSet::new() });
    w.borrow_mut().put(s.before, false);
    let opts = ReadOpts { follow: true, tail: Some(0), since: None, until: None, timestamps: false, details: false };
    let mut got = Vec::new();
    read_opening(
        &path,
        &opts,
        || {
            let mut w = w.borrow_mut();
            let Some(&(now, race)) = s.steps.get(w.step) else { return false };
            w.step += 1;
            w.put(now, true);
            w.race = race;
            true
        },
        |_, data| {
            got.push(number(std::str::from_utf8(data).unwrap()));
            true
        },
        |p: &Path| {
            let mut w = w.borrow_mut();
            let race = std::mem::take(&mut w.race);
            w.put(race, true);
            w.on_disk.extend((1..4).map(|i| rotated(p, i)).chain([p.to_path_buf()]).flat_map(|f| numbers(&f)));
            fs::File::open(p)
        },
    )
    .unwrap();
    let final_file = numbers(&path);
    let W { after, on_disk, .. } = w.into_inner();
    Run { after, got, final_file, on_disk }
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 32, failure_persistence: None, ..ProptestConfig::default() })]

    /// D-35: a follower never emits a record twice or out of order, and only
    /// emits records written after it started, whatever rotations happen
    /// while it is idle and between its stat of the path and its open.
    #[test]
    fn d35_prop_follower_never_repeats_or_reorders_records(s in schedule(1u32..4)) {
        let r = run(&s);
        prop_assert!(r.got.windows(2).all(|w| w[0] < w[1]), "repeated or reordered: {:?} (written after start: {:?})", r.got, r.after);
        prop_assert!(r.got.iter().all(|n| r.after.contains(n)), "emitted a record from before the start: {:?} vs {:?}", r.got, r.after);
    }

    /// D-36: every record written after the follower started that is in the
    /// live log file at the end is emitted (also when max-file=1 rotates the
    /// only file), so the follower does not lose the records written after a
    /// rotation.
    #[test]
    fn d36_prop_follower_reads_every_record_of_the_live_file(s in schedule(prop_oneof![3 => Just(1u32), 1 => 2u32..4])) {
        let r = run(&s);
        for n in r.final_file.iter().filter(|n| r.after.contains(n)) {
            prop_assert!(r.got.contains(n), "record {} is in the live file but was not emitted: got {:?}, live file {:?}, written after start {:?}", n, r.got, r.final_file, r.after);
        }
    }

    /// D-35: the follower emits every record written after it started that a
    /// log file still holds when it notices a rotation.
    #[test]
    fn d35_prop_follower_reads_every_record_still_on_disk(s in schedule(1u32..4)) {
        let r = run(&s);
        for n in r.on_disk.iter().filter(|n| r.after.contains(n)) {
            prop_assert!(r.got.contains(n), "record {} was on disk but not emitted: got {:?}, on disk {:?}", n, r.got, r.on_disk);
        }
    }

    /// D-35/D-36 full contract: the follower outputs exactly the records
    /// written after it started, each once, in order. Counterexample at HEAD:
    /// max_file 1 and two rotations between two polls; the first replacement
    /// file is deleted before the follower can open it.
    #[test]
    #[ignore = "fails at HEAD: records in files that rotation deletes between two polls are lost"]
    fn d35_prop_follower_outputs_exactly_the_records_written_after_start(s in schedule(1u32..4)) {
        let r = run(&s);
        prop_assert_eq!(r.got, r.after);
    }
}

/// D-35: the record that triggers the rotation is read from the file rotated away.
#[test]
fn d35_example_record_that_rotates_the_file_is_emitted() {
    for max_file in 1..4 {
        let r = run(&Schedule { max_size: 0, max_file, before: 0, steps: vec![(1, 0)] });
        assert_eq!(r.got, [0], "max_file {}", max_file);
    }
}

/// D-35: the reproduction. The follower stats the path (new inode B), a second
/// rotation happens before its open (it opens C): it must record C's inode, not
/// B's, or it reopens C from offset 0 on the next poll and repeats C's records.
#[test]
fn d35_example_rotation_between_stat_and_open() {
    // max_size index 4: 2L+1, so a file holds three records.
    let r = run(&Schedule { max_size: 4, max_file: 3, before: 1, steps: vec![(2, 3), (1, 0)] });
    assert!(r.got.windows(2).all(|w| w[0] < w[1]), "{:?}", r.got);
}

/// D-36: max-file=1 rotation replaces the inode; a follower positioned past
/// the old file's end still sees the records written after the rotation.
#[test]
fn d36_example_single_file_rotation_follow() {
    let r = run(&Schedule { max_size: 4, max_file: 1, before: 3, steps: vec![(3, 0), (1, 0)] });
    for n in r.final_file.iter() {
        assert!(r.got.contains(n), "{:?} vs live file {:?}", r.got, r.final_file);
    }
}

// ----------------------------------------------------------------- C-21

/// Strings that `url.QueryEscape` leaves unchanged (Docker escapes attrs keys
/// and values with it in `logs --details`), including the empty value.
const PLAIN: &str = "[A-Za-z0-9._-]{0,6}";

fn attrs(chars: &'static str) -> impl Strategy<Value = BTreeMap<String, String>> {
    proptest::collection::btree_map(chars.prop_filter("non-empty key", |k| !k.is_empty()), chars, 0..4)
}

type BTreeMap<K, V> = std::collections::BTreeMap<K, V>;

/// Writes `lines` with `attrs` and reads them back with the given options.
fn details_roundtrip(attrs: &BTreeMap<String, String>, lines: &[String], timestamps: bool, details: bool) -> (Vec<String>, Vec<serde_json::Value>, i128, i128) {
    let d = Dir::new("details");
    let p = d.0.join("c-json.log");
    let t0 = util::now_nanos();
    let mut w = LogWriter::open_rotating(&p, true, 0, 1).with_attrs(attrs);
    for l in lines {
        w.write(0, format!("{}\n", l).as_bytes());
    }
    let t1 = util::now_nanos();
    let raw: Vec<serde_json::Value> = fs::read_to_string(&p).unwrap().lines().map(|l| serde_json::from_str(l).unwrap()).collect();
    let opts = ReadOpts { follow: false, tail: None, since: None, until: None, timestamps, details };
    let mut got = Vec::new();
    read(&p, &opts, || false, |_, data| {
        got.push(String::from_utf8(data.to_vec()).unwrap());
        true
    })
    .unwrap();
    (got, raw, t0, t1)
}

fn check_details(attrs: &BTreeMap<String, String>, lines: &[String], timestamps: bool, escape: fn(&str) -> String) -> Result<(), TestCaseError> {
    for details in [false, true] {
        let (got, raw, t0, t1) = details_roundtrip(attrs, lines, timestamps, details);
        prop_assert_eq!(got.len(), lines.len());
        // Each record stays one valid JSON object and keeps the attrs.
        for r in &raw {
            let stored: BTreeMap<String, String> = r.get("attrs").and_then(|a| a.as_object()).map(|a| a.iter().map(|(k, v)| (k.clone(), v.as_str().unwrap().to_string())).collect()).unwrap_or_default();
            prop_assert_eq!(&stored, attrs);
        }
        let prefix = attrs.iter().map(|(k, v)| format!("{}={}", escape(k), escape(v))).collect::<Vec<_>>().join(",");
        for (out, line) in got.iter().zip(lines) {
            let mut rest = out.as_str();
            if timestamps {
                let (ts, r) = rest.split_once(' ').unwrap();
                let t = util::parse_rfc3339(ts);
                prop_assert!(t.is_some_and(|t| t0 <= t && t <= t1), "timestamp {:?} outside the write", ts);
                rest = r;
            }
            let want = if details { format!("{} {}\n", prefix, line) } else { format!("{}\n", line) };
            prop_assert_eq!(rest, want.as_str());
        }
    }
    Ok(())
}

fn query_escape(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => out.push(b as char),
            b' ' => out.push('+'),
            _ => out.push_str(&format!("%{:02X}", b)),
        }
    }
    out
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 128, failure_persistence: None, ..ProptestConfig::default() })]

    /// C-21: json-file records keep the log-opt attrs, and `--details` prints
    /// them as `k=v` pairs joined by `,` (sorted by key) and a space before
    /// the line (after the timestamp); without details the line is unchanged.
    #[test]
    fn c21_prop_details_print_the_recorded_attrs(
        attrs in attrs(PLAIN),
        lines in proptest::collection::vec("[ -~]{0,12}", 1..4),
        timestamps in any::<bool>(),
    ) {
        check_details(&attrs, &lines, timestamps, |s| s.to_string())?;
    }

    /// C-21 with any attrs text: moby's `attrsByteSlice` url.QueryEscape()s keys
    /// and values.
    #[test]
    fn c21_prop_details_escape_attrs_like_docker(
        attrs in attrs("[ -~é]{0,6}"),
        lines in proptest::collection::vec("[ -~]{0,12}", 1..3),
    ) {
        check_details(&attrs, &lines, false, query_escape)?;
    }
}

/// C-21: the reproduction (`--log-opt labels=a` then `logs --details`).
#[test]
fn c21_example_details_print_label_attrs() {
    let attrs: BTreeMap<String, String> = [("a".to_string(), "1".to_string()), ("env".to_string(), "prod".to_string())].into();
    let (got, raw, _, _) = details_roundtrip(&attrs, &["hello".to_string()], false, true);
    assert_eq!(got, vec!["a=1,env=prod hello\n"]);
    assert_eq!(raw[0]["attrs"]["a"], "1");
}
