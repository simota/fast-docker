//! Past-bug properties of whiteouts in image layers (tests/bug_pbt/bugs/G-83.json,
//! G-84.json).

use super::*;
use proptest::prelude::*;
use std::os::unix::fs::{FileTypeExt, MetadataExt};

#[derive(Debug, Clone)]
enum Entry {
    Dir(String),
    File(String),
    Link(String, &'static str),
    Whiteout(String, &'static str),
}

/// A directory below the layer, reached through plain names or links placed earlier.
fn dir() -> impl Strategy<Value = String> {
    proptest::collection::vec(prop_oneof![Just("a"), Just("b"), Just("out"), Just("up")], 0..3).prop_map(|p| p.iter().map(|n| format!("{n}/")).collect())
}

fn entry() -> impl Strategy<Value = Entry> {
    prop_oneof![
        2 => dir().prop_map(|d| Entry::Dir(format!("{d}a"))),
        2 => dir().prop_map(|d| Entry::File(format!("{d}kept"))),
        2 => (dir(), prop_oneof![Just(("out", "OUTSIDE")), Just(("up", "..")), Just(("up", "../..")), Just(("b", "a"))]).prop_map(|(d, (n, t))| Entry::Link(format!("{d}{n}"), t)),
        6 => (dir(), prop_oneof![4 => Just("kept"), 2 => Just("a"), 3 => Just(".wh..opq"), 2 => Just(""), 2 => Just("."), 2 => Just("..")]).prop_map(|(d, n)| Entry::Whiteout(d, n)),
    ]
}

fn archive(entries: &[Entry], outside: &Path) -> Vec<u8> {
    let mut b = tar::Builder::new(Vec::new());
    for e in entries {
        let mut h = tar::Header::new_gnu();
        h.set_mode(0o755);
        h.set_uid(0);
        h.set_gid(0);
        h.set_mtime(0);
        let (name, kind, data, target) = match e {
            Entry::Dir(n) => (n.clone(), tar::EntryType::Directory, &b""[..], ""),
            Entry::File(n) => (n.clone(), tar::EntryType::Regular, &b"layer"[..], ""),
            Entry::Link(n, t) => (n.clone(), tar::EntryType::Symlink, &b""[..], *t),
            Entry::Whiteout(d, n) => (format!("{d}.wh.{n}"), tar::EntryType::Regular, &b""[..], ""),
        };
        h.as_mut_bytes()[..name.len()].copy_from_slice(name.as_bytes());
        let target = if target == "OUTSIDE" { outside.to_str().unwrap() } else { target };
        h.as_mut_bytes()[157..157 + target.len()].copy_from_slice(target.as_bytes());
        h.set_entry_type(kind);
        h.set_size(data.len() as u64);
        h.set_cksum();
        b.append(&h, data).unwrap();
    }
    b.into_inner().unwrap()
}

/// Every path below `dir` with its kind, content and attributes, except below `skip`.
fn listing(dir: &Path, skip: &Path, out: &mut Vec<(PathBuf, u32, Vec<u8>, usize)>) {
    for e in fs::read_dir(dir).unwrap().flatten() {
        let (p, md) = (e.path(), e.metadata().unwrap());
        if p == skip {
            continue;
        }
        let data = if md.is_file() { fs::read(&p).unwrap() } else { vec![] };
        out.push((p.clone(), md.mode(), data, xattr::list(&p).unwrap().count()));
        if md.is_dir() {
            listing(&p, skip, out);
        }
    }
    out.sort();
}

/// Unpacks `data` beside another layer and a directory of the host, as a pulled
/// layer or as an archive copied into a container.
fn unpacked(entries: &[Entry], pulled: bool, check: impl Fn(&Path, Result<()>) -> Result<(), TestCaseError>) -> Result<(), TestCaseError> {
    let base = std::env::temp_dir().join(format!("fast-docker-g9-layer-{}", util::random_id()));
    let new = base.join("store/layers/new");
    for d in ["outside/a", "store/layers/other/a", "store/layers/new"] {
        fs::create_dir_all(base.join(d)).unwrap();
        fs::write(base.join(d).with_file_name("kept"), b"host").unwrap();
    }
    fs::remove_file(base.join("store/layers/kept")).unwrap();
    let data = archive(entries, &base.join("outside"));
    let (mut before, mut after) = (vec![], vec![]);
    listing(&base, &new, &mut before);
    let result = if pulled {
        let blob = base.join("store/blob");
        let r = unpack(Source::Stream(Box::new(io::Cursor::new(data))), "tar", None, None, &new, &blob).map(|_| ());
        let _ = fs::remove_file(blob);
        r
    } else {
        image::unpack_tar(&data[..], &new)
    };
    let kept = base.exists().then(|| listing(&base, &new, &mut after));
    let outcome = if kept.is_none() || before != after { Err(TestCaseError::fail(format!("changed outside the layer: {before:?} became {after:?}"))) } else { check(&new, result) };
    let _ = image::remove_tree(&base);
    outcome
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 400, failure_persistence: None, ..ProptestConfig::default() })]

    /// G-83, G-84: no whiteout changes anything outside the layer that holds it,
    /// through links or by its name.
    #[test]
    fn g83_prop_whiteouts_stay_inside_the_layer(links in any::<bool>(), entries in proptest::collection::vec(entry(), 1..7), pulled in any::<bool>()) {
        let placed = [Entry::Link("out".into(), "OUTSIDE"), Entry::Link("up".into(), "..")];
        let entries = [if links { &placed[..] } else { &[] }, &entries[..]].concat();
        unpacked(&entries, pulled, |_, _| Ok(()))?;
    }

    /// G-84: a whiteout that names no file of its directory is an error, and one that
    /// does hides it, whether a file, a directory or nothing of that name was there.
    #[test]
    fn g84_prop_whiteouts_hide_one_name_of_their_directory(below in prop_oneof![Just(""), Just("a/"), Just("a/a/")], name in prop_oneof![Just(""), Just("."), Just(".."), Just("kept"), Just("..."), Just(".x")], there in 0u8..3, pulled in any::<bool>()) {
        let proper = !["", ".", ".."].contains(&name);
        let mut entries = vec![Entry::File(format!("{below}sibling"))];
        if proper && there > 0 {
            entries.push(if there == 1 { Entry::File(format!("{below}{name}")) } else { Entry::Dir(format!("{below}{name}")) });
        }
        entries.push(Entry::Whiteout(below.to_string(), name));
        unpacked(&entries, pulled, |new, result| {
            prop_assert_eq!(result.is_ok(), proper, "{:?}", result);
            prop_assert_eq!(fs::read(new.join(below).join("sibling")).ok(), Some(b"layer".to_vec()));
            if proper {
                let md = fs::symlink_metadata(new.join(below).join(name)).unwrap();
                prop_assert!(md.file_type().is_char_device() && md.rdev() == 0);
            }
            Ok(())
        })?;
    }
}

/// The entry with which a pulled image deleted every layer of the store.
#[test]
fn g84_example_a_whiteout_named_dot_dot_keeps_the_other_layers() {
    for pulled in [false, true] {
        let entries = [Entry::Whiteout(String::new(), "..")];
        unpacked(&entries, pulled, |_, result| {
            assert!(result.unwrap_err().to_string().contains("invalid whiteout in layer: .wh..."));
            Ok(())
        })
        .unwrap();
    }
}
