//! Past-bug properties of what the Linux VM of the macOS machine knows about its
//! client (tests/bug_pbt/bugs: G-63, G-70, G-73).

use super::*;
use proptest::prelude::*;

fn scratch_env(vars: &BTreeMap<String, String>, body: impl FnOnce() -> std::result::Result<(), TestCaseError>) -> std::result::Result<(), TestCaseError> {
    let saved: Vec<(String, Option<String>)> = vars.keys().map(|k| (k.clone(), std::env::var(k).ok())).collect();
    for (k, v) in vars {
        std::env::set_var(k, v);
    }
    let result = body();
    for (k, v) in saved {
        match v {
            Some(v) => std::env::set_var(k, v),
            None => std::env::remove_var(k),
        }
    }
    result
}

fn client_only() -> impl Strategy<Value = BTreeMap<String, String>> {
    proptest::collection::btree_map(proptest::sample::select(vec!["PATH", "HOME", "TMPDIR", "SHELL", "PWD", "OLDPWD", "USER", "LOGNAME"]).prop_map(String::from), "/?[a-zA-Z0-9/ =.]{0,12}", 0..8)
}

/// G-70: compose, `run -e NAME` and stacks see the client's value of each
/// variable withheld from processes in the VM, nothing when the client has none,
/// and every other variable as it is.
#[test]
fn g70_prop_client_variables_come_from_the_client() {
    crate::ops::bug_pbt_g8::isolated("vmguest::bug_pbt_g9::g70_prop_client_variables_come_from_the_client", || {
        proptest!(ProptestConfig { cases: 64, failure_persistence: None, ..ProptestConfig::default() }, |(client in client_only(), other in "[a-z]{0,6}", machine in any::<bool>())| {
            let mut vars = BTreeMap::from([("G70_OTHER".to_string(), other.clone())]);
            if machine {
                vars.insert(CLIENT_ENV.into(), serde_json::to_string(&client).unwrap());
            }
            let of_process: BTreeMap<String, String> = std::env::vars().collect();
            scratch_env(&vars, || {
                let env = client_env();
                prop_assert_eq!(env.get("G70_OTHER"), Some(&other));
                prop_assert!(!env.contains_key(CLIENT_ENV));
                for name in ["PATH", "HOME", "TMPDIR", "SHELL", "PWD", "OLDPWD", "USER", "LOGNAME"] {
                    let want = if machine { client.get(name) } else { of_process.get(name) };
                    prop_assert_eq!(env.get(name), want, "{}", name);
                    let own = client_var(name);
                    prop_assert_eq!(own.as_ref(), want, "{}", name);
                }
                Ok(())
            })?;
        });
    });
}

proptest! {
    #![proptest_config(ProptestConfig { failure_persistence: None, ..ProptestConfig::default() })]

    /// G-63: a bind source is the Mac path when it is below a shared directory or
    /// known to the guest, `/tmp` and `/var/folders` meaning their real places on
    /// macOS; any other path is refused, never created in the VM.
    #[test]
    fn g63_prop_bind_sources_are_shared_or_refused(
        base in proptest::sample::select(vec!["/Users/me", "/Users/me2", "/Users", "/tmp", "/tmpx", "/private/tmp", "/var/folders", "/var/run", "/Volumes/d", "/private/var/folders"]),
        rest in proptest::collection::vec("[a-z]{1,5}", 0..3),
    ) {
        let given = rest.iter().fold(PathBuf::from(base), |p, c| p.join(c));
        let shared = ["/private/tmp", "/private/var/folders", "/Users/me"].map(PathBuf::from);
        let in_guest = Path::new("/var/run");
        let result = host_source(given.clone(), &shared, |p| p == in_guest);
        let want = match base {
            "/Users/me" | "/private/tmp" | "/private/var/folders" => Some(given.clone()),
            "/tmp" | "/var/folders" => Some(PathBuf::from(format!("/private{}", given.display()))),
            _ if given == in_guest => Some(given.clone()),
            _ => None,
        };
        match want {
            Some(want) => prop_assert_eq!(result.unwrap(), want),
            None => {
                let e = result.unwrap_err();
                prop_assert!(e.downcast_ref::<crate::errdefs::InvalidParameter>().is_some());
                let names_path = e.to_string().contains(given.to_str().unwrap());
                prop_assert!(names_path, "{}", e);
            }
        }
    }

    /// G-73: the guest reports the memory the kernel calls available and the pages
    /// in the balloon that were not returned.
    #[test]
    fn g73_prop_guest_memory_reports_available_and_ballooned(available in 0u64..1 << 30, deflated in 0u64..1 << 20, held in 0u64..1 << 20, free in any::<u32>()) {
        let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) } as u64;
        let meminfo = format!("MemTotal:       99 kB\nMemFree:  {free} kB\nMemAvailable:   {available} kB\nBuffers: 1 kB\n");
        let vmstat = format!("nr_free_pages {free}\nballoon_inflate {}\nballoon_deflate {deflated}\nballoon_migrate 5\n", deflated + held);
        prop_assert_eq!(guest_memory(&meminfo, &vmstat).unwrap(), GuestMemory { available: available * 1024, ballooned: held * page });
        prop_assert!(guest_memory("MemTotal: 1 kB\n", &vmstat).is_err());
    }
}
