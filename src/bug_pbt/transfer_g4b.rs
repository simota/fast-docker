//! Property tests for past bugs in container-layer capture (tests/bug_pbt/bugs/{A-50,B-15}.json).
//! The expected tar listing comes from a model over the generated tree, using Docker's
//! list of init-layer files (/etc/hosts, /etc/hostname, /etc/resolv.conf, /.dockerenv
//! and /sbin/docker-init with --init), not from `init_only`.

use super::*;
use proptest::prelude::*;
use std::collections::BTreeSet;

/// Docker's init-layer files.
const DOCKER_INIT_FILES: [&str; 5] = [".dockerenv", "etc/hosts", "etc/hostname", "etc/resolv.conf", "sbin/docker-init"];

/// Files a container upper dir can hold: the init files and user files next to
/// them, under them, and with names that share their prefixes.
fn file() -> impl Strategy<Value = &'static str> {
    prop_oneof![
        3 => prop::sample::select(DOCKER_INIT_FILES.to_vec()),
        2 => prop::sample::select(vec![
            "etc/passwd", "etc/hosts.allow", "etc/hostname2", "etc/sub/x", "sbin/tool", "sbin/docker-init.bak",
            ".dockerenvx", "data/a", "data/b/c", "hosts", "usr/sbin/docker-init", "etc/ssl/certs/ca",
        ]),
    ]
}

/// Empty directories (created by the container, or left by copy-up).
fn empty_dir() -> impl Strategy<Value = &'static str> {
    prop::sample::select(vec!["etc", "sbin", "data", "etc/sub", "tmp", "etc/ssl"])
}

/// Every path of the tree: files, their ancestor directories, and empty dirs.
fn tree(files: &BTreeSet<&str>, dirs: &BTreeSet<&str>) -> (BTreeSet<String>, BTreeSet<String>) {
    let mut fset = BTreeSet::new();
    let mut dset = BTreeSet::new();
    for f in files {
        // A path cannot be both a file and a directory: skip files below a file.
        let parts: Vec<&str> = f.split('/').collect();
        if (1..parts.len()).any(|i| files.contains(parts[..i].join("/").as_str())) {
            continue;
        }
        fset.insert(f.to_string());
        for i in 1..parts.len() {
            dset.insert(parts[..i].join("/"));
        }
    }
    for d in dirs {
        let parts: Vec<&str> = d.split('/').collect();
        if (1..=parts.len()).any(|i| fset.contains(&parts[..i].join("/"))) {
            continue;
        }
        for i in 1..=parts.len() {
            dset.insert(parts[..i].join("/"));
        }
    }
    (fset, dset)
}

/// Docker's rule: an init file is left out; so is a directory that holds nothing
/// but init files (recursively) and exists only because an init file lives below it.
fn model(fset: &BTreeSet<String>, dset: &BTreeSet<String>) -> BTreeSet<String> {
    fn init_only_dir(d: &str, fset: &BTreeSet<String>, dset: &BTreeSet<String>) -> bool {
        if !DOCKER_INIT_FILES.iter().any(|p| p.starts_with(&format!("{}/", d))) {
            return false;
        }
        let pre = format!("{}/", d);
        let child = |p: &String| p.starts_with(&pre) && !p[pre.len()..].contains('/');
        fset.iter().filter(|p| child(p)).all(|f| DOCKER_INIT_FILES.contains(&f.as_str()))
            && dset.iter().filter(|p| child(p)).all(|sd| init_only_dir(sd, fset, dset))
    }
    let mut out = BTreeSet::new();
    for f in fset {
        if !DOCKER_INIT_FILES.contains(&f.as_str()) {
            out.insert(f.clone());
        }
    }
    for d in dset {
        if !init_only_dir(d, fset, dset) {
            out.insert(d.clone());
        }
    }
    out
}

fn listing(root: &Path) -> BTreeSet<String> {
    let bytes = write_upper_tar(root, Vec::new()).unwrap();
    let mut ar = tar::Archive::new(&bytes[..]);
    ar.entries().unwrap().map(|e| e.unwrap().path().unwrap().to_string_lossy().trim_end_matches('/').to_string()).collect()
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 256, ..ProptestConfig::default() })]

    /// A-50 / B-15: the layer captured from a container's upper dir (commit, build
    /// RUN steps) leaves out exactly the init-layer files (/.dockerenv included) and
    /// the directories that only hold them; every other file and directory is kept.
    #[test]
    fn a50_prop_upper_tar_leaves_out_exactly_init_files(
        files in proptest::collection::btree_set(file(), 0..8),
        dirs in proptest::collection::btree_set(empty_dir(), 0..3),
    ) {
        let (fset, dset) = tree(&files, &dirs);
        let root = std::env::temp_dir().join(format!("fast-docker-g4b-a50-{}", util::random_id()));
        fs::create_dir_all(&root).unwrap();
        for d in &dset {
            fs::create_dir_all(root.join(d)).unwrap();
        }
        for f in &fset {
            fs::write(root.join(f), b"x").unwrap();
        }
        let got = listing(&root);
        let _ = fs::remove_dir_all(&root);
        prop_assert_eq!(got, model(&fset, &dset));
    }
}

#[test]
fn a50_example_untouched_container_layer_is_empty() {
    let root = std::env::temp_dir().join(format!("fast-docker-g4b-a50-{}", util::random_id()));
    for f in ["etc/hosts", "etc/hostname", "etc/resolv.conf", ".dockerenv"] {
        fs::create_dir_all(root.join(f).parent().unwrap()).unwrap();
        fs::write(root.join(f), b"").unwrap();
    }
    let got = listing(&root);
    fs::write(root.join("etc/passwd"), b"x").unwrap();
    let with_user = listing(&root);
    let _ = fs::remove_dir_all(&root);
    assert!(got.is_empty(), "{:?}", got);
    assert_eq!(with_user, ["etc", "etc/passwd"].iter().map(|s| s.to_string()).collect());
}

#[test]
fn b15_example_dockerenv_not_committed() {
    let root = std::env::temp_dir().join(format!("fast-docker-g4b-b15-{}", util::random_id()));
    fs::create_dir_all(&root).unwrap();
    fs::write(root.join(".dockerenv"), b"").unwrap();
    fs::write(root.join("app"), b"x").unwrap();
    let got = listing(&root);
    let _ = fs::remove_dir_all(&root);
    assert_eq!(got, ["app".to_string()].into_iter().collect());
}
