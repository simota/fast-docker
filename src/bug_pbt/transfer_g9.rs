//! Past-bug properties of commit and of the archives `cp` and `commit` write
//! (tests/bug_pbt/bugs: G-28, G-29, G-30, G-55).

use super::*;
use proptest::prelude::*;

/// Returns what it holds in the generated pieces, then the end of the file.
struct Pieces(std::collections::VecDeque<Vec<u8>>);

impl Read for Pieces {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let Some(mut p) = self.0.pop_front() else { return Ok(0) };
        let n = p.len().min(buf.len());
        buf[..n].copy_from_slice(&p[..n]);
        if n < p.len() {
            self.0.push_front(p.split_off(n));
        }
        Ok(n)
    }
}

fn entries(bytes: &[u8]) -> Vec<(String, Vec<u8>)> {
    let mut a = tar::Archive::new(bytes);
    a.entries()
        .unwrap()
        .map(|e| {
            let mut e = e.unwrap();
            let name = String::from_utf8(e.path_bytes().into_owned()).unwrap();
            let mut data = Vec::new();
            e.read_to_end(&mut data).unwrap();
            (name, data)
        })
        .collect()
}

proptest! {
    #![proptest_config(ProptestConfig { failure_persistence: None, ..ProptestConfig::default() })]

    /// G-28: whatever a file holds by the time it is read, the archive has the
    /// announced number of its bytes and every later entry intact, or the archive
    /// fails.
    #[test]
    fn g28_prop_entries_keep_their_announced_size(
        files in proptest::collection::vec((proptest::collection::vec(proptest::collection::vec(any::<u8>(), 1..400), 0..4), 0u64..1500), 1..5),
    ) {
        let mut b = tar::Builder::new(Vec::new());
        let mut want = Vec::new();
        for (i, (pieces, announced)) in files.iter().enumerate() {
            let content = pieces.concat();
            let name = format!("f{i}");
            let mut h = tar::Header::new_gnu();
            h.set_size(*announced);
            h.set_mode(0o644);
            let added = b.append_data(&mut h, &name, SizedReader::new(Pieces(pieces.clone().into()), *announced, Path::new(&name)));
            if (content.len() as u64) < *announced {
                let e = added.unwrap_err();
                prop_assert_eq!(e.kind(), io::ErrorKind::UnexpectedEof);
                prop_assert!(e.to_string().contains(&name), "{}", e);
                return Ok(());
            }
            added.unwrap();
            want.push((name, content[..*announced as usize].to_vec()));
        }
        prop_assert_eq!(entries(&b.into_inner().unwrap()), want);
    }

    /// G-29: `--change` accepts exactly the instructions of moby's
    /// `validCommitCommands`, in any case; any other word is a client error naming
    /// it, before the configuration changes.
    #[test]
    fn g29_prop_changes_are_limited_to_commit_instructions(word in prop_oneof![
        proptest::sample::select(vec!["run", "from", "copy", "add", "arg", "shell", "maintainer", "envs", "labe"]).prop_map(String::from),
        "[a-z]{1,10}",
        proptest::sample::select(vec!["cmd", "entrypoint", "env", "expose", "healthcheck", "label", "onbuild", "stopsignal", "user", "volume", "workdir"]).prop_map(String::from),
    ], upper in any::<bool>(), space in prop_oneof![Just(" "), Just("\t"), Just("  ")]) {
        let accepted = ["cmd", "entrypoint", "env", "expose", "healthcheck", "label", "onbuild", "stopsignal", "user", "volume", "workdir"];
        let argument = match word.as_str() {
            "env" | "label" => "A=1",
            "expose" => "80",
            "healthcheck" => "NONE",
            "onbuild" => "RUN true",
            "stopsignal" => "SIGTERM",
            "volume" | "workdir" => "/x",
            _ => "x",
        };
        let written = if upper { word.to_ascii_uppercase() } else { word.clone() };
        let mut cfg = ImageConfig::default();
        let result = apply_changes(&mut cfg, &[format!("{written}{space}{argument}")]);
        if accepted.contains(&word.as_str()) {
            prop_assert!(result.is_ok(), "{}: {:?}", word, result);
            prop_assert!(serde_json::to_value(&cfg).unwrap() != serde_json::to_value(ImageConfig::default()).unwrap(), "{} had no effect", word);
        } else {
            let e = result.unwrap_err();
            prop_assert_eq!(e.to_string(), format!("{word} is not a valid change command"));
            prop_assert!(e.downcast_ref::<crate::errdefs::InvalidParameter>().is_some());
            prop_assert_eq!(serde_json::to_value(&cfg).unwrap(), serde_json::to_value(ImageConfig::default()).unwrap());
        }
    }

    /// G-30: a digest reference is refused before the container is looked up.
    #[test]
    fn g30_prop_digest_references_are_refused_first(host in prop_oneof![Just(""), Just("r.invalid:5000/")], name in "[a-z]{1,8}(/[a-z]{1,8})?", tag in prop_oneof![Just(""), Just(":v1")], digest in "[0-9a-f]{64}") {
        let e = commit("no-such-container", Some(&format!("{host}{name}{tag}@sha256:{digest}")), None, None, &[], true).unwrap_err();
        prop_assert_eq!(e.to_string(), "refusing to create a tag with a digest reference");
        prop_assert!(e.downcast_ref::<crate::errdefs::InvalidParameter>().is_some());
    }
}

/// G-28 on files whose size as reported and as read differ by nature: proc(5)
/// files report 0 bytes and sysfs attributes a whole page.
#[test]
fn g28_prop_live_kernel_files_do_not_corrupt_the_archive() {
    let grown: Vec<PathBuf> = ["/proc/sys/fs/inotify", "/proc/sys/fs/mqueue", "/proc/sys/net/core", "/proc/sys/net/unix", "/proc/sys/kernel/random", "/proc/sys/user"].into_iter().map(PathBuf::from).filter(|d| d.is_dir()).collect();
    let shrunk: Vec<PathBuf> = ["/sys/kernel/mm/transparent_hugepage", "/sys/kernel/mm/ksm"].into_iter().map(PathBuf::from).filter(|d| d.is_dir()).collect();
    assert!(!grown.is_empty());
    proptest!(ProptestConfig { cases: 24, failure_persistence: None, ..ProptestConfig::default() }, |(i in 0usize..8, copy in any::<bool>(), shrinking in any::<bool>())| {
        let dirs = if shrinking && !shrunk.is_empty() { &shrunk } else { &grown };
        let dir = &dirs[i % dirs.len()];
        let mut out = Vec::new();
        let result = if copy { write_copy_archive(dir, "d", &mut out) } else { write_upper_tar(dir, &mut out).map(|_| ()) };
        if dirs == &shrunk {
            let e = format!("{:#}", result.unwrap_err());
            prop_assert!(e.contains("shrank"), "{}", e);
        } else {
            result.unwrap();
            let mut want: Vec<String> = fs::read_dir(dir).unwrap().map(|e| e.unwrap()).filter(|e| e.file_type().unwrap().is_file()).map(|e| e.file_name().to_string_lossy().into_owned()).collect();
            want.sort();
            let mut got: Vec<String> = entries(&out).into_iter().filter(|(n, _)| !n.ends_with('/')).map(|(n, d)| { assert!(d.is_empty()); n.rsplit('/').next().unwrap().to_string() }).collect();
            got.sort();
            got.retain(|n| want.contains(n));
            prop_assert_eq!(got, want);
        }
    });
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 48, failure_persistence: None, ..ProptestConfig::default() })]

    /// G-55: the entries of a copied path are rooted at its last component, at `.`
    /// for a path ending in `/.`, and at `/` for the root, as `docker cp` names
    /// them (moby archive `TarResourceRebase`).
    #[test]
    fn g55_prop_copy_archive_is_rooted_as_docker_names_it(
        parents in proptest::collection::vec("[a-z]{1,5}", 0..3),
        name in "[a-z]{1,8}|[a-z]{101,130}",
        children in proptest::collection::btree_set("[A-Z]{1,6}", 0..4),
        suffix in prop_oneof![Just(""), Just("/"), Just("/."), Just("//."), Just("/./.")],
        root_form in proptest::option::weighted(0.15, prop_oneof![Just("/"), Just("//")]),
    ) {
        let d = std::env::temp_dir().join(format!("fast-docker-g9-cp-{}", util::random_id()));
        let inside = parents.iter().chain([&name]).fold(String::new(), |p, c| format!("{p}/{c}"));
        fs::create_dir_all(d.join(&inside[1..])).unwrap();
        for c in &children {
            fs::write(d.join(&inside[1..]).join(c), c).unwrap();
        }
        let asked = root_form.map(String::from).unwrap_or(format!("{inside}{suffix}"));
        let (from, stored) = resolve_archive_source(&d, &asked);
        let mut out = Vec::new();
        write_copy_archive(&from, &stored, &mut out).unwrap();
        fs::remove_dir_all(&d).unwrap();
        let got: Vec<String> = entries(&out).into_iter().map(|(n, _)| n).collect();
        let (top, below) = match root_form {
            Some(_) => ("/".to_string(), inside[1..].to_string() + "/"),
            None if suffix.ends_with('.') => ("./".to_string(), String::new()),
            None => (format!("{name}/"), String::new()),
        };
        let mut want = vec![top.clone()];
        if root_form.is_some() {
            want.extend(below.match_indices('/').map(|(i, _)| format!("/{}", &below[..=i])));
        }
        want.extend(children.iter().map(|c| format!("{top}{below}{c}")));
        prop_assert_eq!(got, want, "for {}", asked);
    }
}
