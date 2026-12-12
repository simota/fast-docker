//! A-61: local-driver volume options `type`/`device`/`o` mount the device
//! (Docker's `local` driver), and removing such a volume leaves the device's
//! files alone.

use crate::common::{self, Sys, IMAGE};
use proptest::prelude::*;
use proptest::test_runner::TestCaseError;

fn file_names() -> impl Strategy<Value = Vec<(String, String)>> {
    proptest::collection::btree_map("[a-z]{1,8}", "[a-z0-9]{0,16}", 1..4).prop_map(|m| m.into_iter().collect())
}

/// Creates `-o type=none -o o=[r]bind[,ro] -o device=DIR`, checks what a
/// container sees and writes, then that `volume rm` keeps DIR's files.
fn check_bind_volume(files: &[(String, String)], new_name: &str, ro: bool, rbind: bool) -> Result<(), TestCaseError> {
    let s = Sys::new();
    let host = s.root.join("hostdir");
    std::fs::create_dir_all(&host).unwrap();
    for (n, c) in files {
        std::fs::write(host.join(n), c).unwrap();
    }
    let o = format!("o={}{}", if rbind { "rbind" } else { "bind" }, if ro { ",ro" } else { "" });
    let dev = format!("device={}", host.display());
    let c = s.fast_docker(&["volume", "create", "-d", "local", "-o", "type=none", "-o", &o, "-o", &dev, "v"]);
    prop_assert!(c.ok(), "{:?}", c);

    let ls = s.fast_docker(&["run", "--rm", "--network", "none", "-v", "v:/data", IMAGE, "ls", "-1", "/data"]);
    prop_assert!(ls.ok(), "{:?}", ls);
    prop_assert_eq!(ls.stdout.lines().map(String::from).collect::<Vec<_>>(), files.iter().map(|(n, _)| n.clone()).collect::<Vec<_>>(), "{} {}", o, dev);
    let (first, content) = &files[0];
    let cat = s.fast_docker(&["run", "--rm", "--network", "none", "-v", "v:/data", IMAGE, "cat", &format!("/data/{}", first)]);
    prop_assert_eq!(&cat.stdout, content, "{:?}", cat);

    let w = s.fast_docker(&["run", "--rm", "--network", "none", "-v", "v:/data", IMAGE, "sh", "-c", &format!("echo hi > /data/{}", new_name)]);
    if ro {
        prop_assert!(!w.ok(), "write to a ro bind volume succeeded: {:?}", w);
        prop_assert!(!host.join(new_name).exists());
    } else {
        prop_assert!(w.ok(), "{:?}", w);
        prop_assert_eq!(std::fs::read_to_string(host.join(new_name)).unwrap_or_default(), "hi\n");
    }

    let rm = s.fast_docker(&["volume", "rm", "v"]);
    prop_assert!(rm.ok(), "{:?}", rm);
    for (n, c) in files {
        prop_assert_eq!(&std::fs::read_to_string(host.join(n)).unwrap_or_default(), c, "{} after volume rm", n);
    }
    Ok(())
}

proptest! {
    #![proptest_config(common::config(4))]

    /// A-61: `volume create -o type=none -o o=[r]bind -o device=DIR` makes the
    /// container see DIR's files at the mount point; writes go to DIR;
    /// `volume rm` keeps DIR's files.
    #[test]
    #[ignore = "system: needs root and cgroup2 (scripts/bug_pbt_system.sh)"]
    fn a61_prop_local_bind_volume_mounts_the_device(files in file_names(), new_name in "[A-Z]{1,8}", rbind in any::<bool>()) {
        check_bind_volume(&files, &new_name, false, rbind)?;
    }

    /// A-61 (fails at HEAD): with `o=bind,ro` the volume is read-only in the
    /// container, as with Docker's local driver (moby/sys/mount remounts a bind
    /// read-only). fast-docker passes MS_BIND|MS_RDONLY to a single mount(2), where
    /// the kernel ignores MS_RDONLY, so writes reach the host directory.
    /// Counterexample: files = [("a", "")], new_name = "A", rbind = true:
    /// `sh -c 'echo hi > /data/A'` exits 0 and DIR/A is created.
    #[test]
    #[ignore = "fails at HEAD: o=bind,ro local volumes are writable (MS_RDONLY ignored on the initial bind)"]
    fn a61_prop_local_ro_bind_volume_refuses_writes(files in file_names(), new_name in "[A-Z]{1,8}", rbind in any::<bool>()) {
        check_bind_volume(&files, &new_name, true, rbind)?;
    }
}

/// A-61: the commit's case: a bind volume shows the host directory.
#[test]
#[ignore = "system: needs root and cgroup2 (scripts/bug_pbt_system.sh)"]
fn a61_example_bind_volume_shows_host_dir() {
    let s = Sys::new();
    let host = s.root.join("hostdir");
    std::fs::create_dir_all(&host).unwrap();
    std::fs::write(host.join("marker"), "x").unwrap();
    let dev = format!("device={}", host.display());
    assert!(s.fast_docker(&["volume", "create", "-o", "type=none", "-o", "o=bind", "-o", &dev, "b"]).ok());
    let o = s.fast_docker(&["run", "--rm", "--network", "none", "-v", "b:/data", IMAGE, "cat", "/data/marker"]);
    assert_eq!(o.stdout, "x", "{:?}", o);
}
