//! Past-bug properties of Engine API requests (tests/bug_pbt/bugs: G-27, G-47,
//! G-48, G-53, G-54).

use super::*;
use base64::Engine;
use proptest::prelude::*;
use std::os::unix::fs::MetadataExt;

fn any_case(word: &'static str) -> impl Strategy<Value = String> {
    proptest::collection::vec(any::<bool>(), word.len()).prop_map(move |up| word.chars().zip(up).map(|(c, u)| if u { c.to_ascii_uppercase() } else { c }).collect())
}

fn pad() -> impl Strategy<Value = &'static str> {
    prop_oneof![4 => Just(""), 1 => Just(" "), 1 => Just("\t")]
}

fn request(headers: HashMap<String, String>) -> Request {
    Request { method: "POST".into(), path: String::new(), query: vec![], headers, version: None }
}

fn with_header(auth: &str) -> Request {
    request(HashMap::from([(REGISTRY_AUTH.to_string(), auth.to_string())]))
}

/// What `registry::encode_basic` must produce, from RFC 7617.
fn basic(user: &str, password: &str) -> String {
    base64::engine::general_purpose::STANDARD.encode(format!("{user}:{password}"))
}

proptest! {
    #![proptest_config(ProptestConfig { failure_persistence: None, ..ProptestConfig::default() })]

    /// G-27: moby pauses unless the parameter is present with a value that
    /// `httputils.BoolValue` reads as false: empty, 0, no, false or none, in any
    /// case and with surrounding space.
    #[test]
    fn g27_prop_commit_pauses_unless_told_otherwise(
        off in prop_oneof![Just(String::new()), Just("0".to_string()), any_case("no"), any_case("false"), any_case("none")],
        on in prop_oneof![Just("1".to_string()), any_case("true"), any_case("yes"), "[2-9][0-9]{0,2}", "n[a-m]{1,3}"],
        (before, after) in (pad(), pad()),
    ) {
        prop_assert!(commit_pause(None));
        let (off, on) = (format!("{before}{off}{after}"), format!("{before}{on}{after}"));
        prop_assert!(!commit_pause(Some(&off)), "{:?}", off);
        prop_assert!(commit_pause(Some(&on)), "{:?}", on);
    }
}

/// G-54: `X-Registry-Auth` credentials are used for the registry of the image of
/// that request, for no other registry, and not after the request. Runs without the
/// docker configuration of the machine, and never prints what it looked up.
#[test]
fn g54_prop_request_credentials_reach_exactly_the_registry_of_the_image() {
    crate::ops::bug_pbt_g8::isolated("api::bug_pbt_g9::g54_prop_request_credentials_reach_exactly_the_registry_of_the_image", || {
        proptest!(ProptestConfig { failure_persistence: None, ..ProptestConfig::default() }, |(
            user in "[a-zA-Z0-9_.-]{1,12}",
            password in "[ -~]{0,40}|[a-z\u{e9}\u{3042}]{1,8}",
            host in prop_oneof![Just(None), "[a-z]{2,6}\\.invalid(:[1-9][0-9]{3})?".prop_map(Some)],
            other in "[a-z]{2,6}\\.example",
            padded in any::<bool>(),
            stated in any::<bool>(),
        )| {
            let image = format!("{}team/app:1", host.as_ref().map(|h| format!("{h}/")).unwrap_or_default());
            let mut body = json!({"username": user, "password": password});
            if stated {
                body["serveraddress"] = json!(other);
            }
            let header = base64::engine::general_purpose::URL_SAFE.encode(body.to_string());
            let req = with_header(if padded { &header } else { header.trim_end_matches('=') });
            let target = Reference::parse(&image).unwrap().registry;
            let used = |r: &str| crate::registry::docker_config_auth(r);
            let (during, elsewhere) = with_registry_auth(&req, &image, || (used(&target), used(&other)));
            prop_assert!(during == Some(basic(&user, &password)), "the request did not use its credentials");
            prop_assert!(elsewhere.is_none(), "another registry got credentials");
            prop_assert!(used(&target).is_none(), "credentials outlived the request");
        });
    });
}

proptest! {
    #![proptest_config(ProptestConfig { failure_persistence: None, ..ProptestConfig::default() })]

    /// G-54: a header that names no user, or cannot be read, carries no credentials.
    #[test]
    fn g54_prop_unusable_header_carries_no_credentials(junk in "[A-Za-z0-9+/=_-]{0,24}", password in "[a-z]{0,8}") {
        let anonymous = base64::engine::general_purpose::URL_SAFE.encode(json!({"username": "", "password": password}).to_string());
        for h in [junk, anonymous] {
            prop_assert_eq!(with_registry_auth(&with_header(&h), "r.invalid/a", || crate::registry::docker_config_auth("r.invalid")), None);
        }
        prop_assert_eq!(registry_auth(&request(HashMap::new())), None);
    }
}

#[derive(Debug, Clone)]
struct Item {
    name: String,
    dir: bool,
    uid: u32,
    gid: u32,
}

fn items() -> impl Strategy<Value = Vec<Item>> {
    proptest::collection::btree_map("[a-z]{1,4}x", (any::<bool>(), 0u32..3000, 0u32..3000), 1..5)
        .prop_map(|m| m.into_iter().map(|(name, (dir, uid, gid))| Item { name, dir, uid, gid }).collect())
}

fn archive(items: &[Item]) -> Vec<u8> {
    let mut b = tar::Builder::new(Vec::new());
    for i in items {
        let mut h = tar::Header::new_gnu();
        h.set_entry_type(if i.dir { tar::EntryType::Directory } else { tar::EntryType::Regular });
        h.set_mode(if i.dir { 0o755 } else { 0o644 });
        h.set_uid(i.uid as u64);
        h.set_gid(i.gid as u64);
        h.set_size(if i.dir { 0 } else { i.name.len() as u64 });
        b.append_data(&mut h, &i.name, if i.dir { &b""[..] } else { i.name.as_bytes() }).unwrap();
    }
    b.into_inner().unwrap()
}

struct Root(std::path::PathBuf);

impl Root {
    fn new() -> Root {
        let d = std::env::temp_dir().join(format!("fast-docker-g9-archive-{}", util::random_id()));
        for sub in ["etc", "data/inner", "usr/bin", "srv"] {
            std::fs::create_dir_all(d.join(sub)).unwrap();
        }
        std::fs::write(d.join("etc/passwd"), "root:x:0:0::/:/bin/sh\napp:x:405:50::/:/bin/sh\n").unwrap();
        Root(d)
    }
}

impl Drop for Root {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 48, failure_persistence: None, ..ProptestConfig::default() })]

    /// G-47: with `copyUIDGID` and a container user, every extracted entry belongs
    /// to that user; otherwise each keeps the owner the archive gives it.
    #[test]
    fn g47_prop_extracted_entries_belong_to_the_requested_owner(items in items(), copy in any::<bool>(), user in prop_oneof![Just(""), Just("root"), Just("app")]) {
        let root = Root::new();
        let mut c = Container::default();
        c.spec.user = user.into();
        extract_archive(&c, &root.0, "/srv", copy, &archive(&items)[..]).unwrap();
        for i in &items {
            let md = std::fs::symlink_metadata(root.0.join("srv").join(&i.name)).unwrap();
            let want = match (copy, user) {
                (true, "app") => (405, 50),
                (true, "root") => (0, 0),
                _ => (i.uid, i.gid),
            };
            prop_assert_eq!((md.uid(), md.gid()), want, "{:?}", i);
        }
    }

    /// G-48: an archive is refused with 400, and nothing is written, when the
    /// destination is on a read-only rootfs or in a read-only mount; a writable
    /// mount stays writable on a read-only rootfs.
    #[test]
    fn g48_prop_read_only_destinations_refuse_archives(
        items in items(),
        read_only in any::<bool>(),
        mount in proptest::option::of(any::<bool>()),
        path in prop_oneof![Just("/srv"), Just("/data"), Just("/data/inner"), Just("/data/../srv")],
    ) {
        let root = Root::new();
        let mut c = Container::default();
        c.spec.read_only = read_only;
        if let Some(readonly) = mount {
            c.spec.mounts.push(crate::container::Mount { kind: "volume".into(), name: "v".into(), destination: "/data".into(), readonly, ..Default::default() });
        }
        let in_mount = path.starts_with("/data") && !path.ends_with("srv");
        let refused = match mount {
            Some(readonly) if in_mount => readonly,
            _ => read_only,
        };
        let result = extract_archive(&c, &root.0, path, false, &archive(&items)[..]);
        let dir = root.0.join(if path.ends_with("srv") { "srv" } else { path.trim_start_matches('/') });
        let written = items.iter().filter(|i| dir.join(&i.name).exists()).count();
        if refused {
            let e = result.unwrap_err();
            prop_assert_eq!(e.downcast_ref::<HttpError>().map(|e| e.0), Some(400), "{}", e);
            prop_assert_eq!(written, 0);
        } else {
            prop_assert!(result.is_ok(), "{:?}", result);
            prop_assert_eq!(written, items.len());
        }
    }
}

/// G-53: sending a file of any size gives the file's length and bytes and holds
/// only a bounded part of it in memory.
#[test]
fn g53_prop_file_responses_are_whole_and_not_held_in_memory() {
    crate::ops::bug_pbt_g8::isolated("api::bug_pbt_g9::g53_prop_file_responses_are_whole_and_not_held_in_memory", || {
        proptest!(ProptestConfig { cases: 4, failure_persistence: None, ..ProptestConfig::default() }, |(len in prop_oneof![1 => 0u64..200_000, 2 => (64u64 << 20)..(80 << 20)], seed in any::<u8>())| {
            let path = util::root().join("object");
            let want = crate::util::bug_pbt_g9::sparse_file(&path, len, seed);
            let (server, client) = UnixStream::pair().unwrap();
            let reader = std::thread::spawn(move || {
                let mut r = BufReader::new(client);
                let mut length = None;
                loop {
                    let mut line = String::new();
                    r.read_line(&mut line).unwrap();
                    if line == "\r\n" {
                        break;
                    }
                    length = line.to_ascii_lowercase().strip_prefix("content-length: ").map(|v| v.trim().parse::<u64>().unwrap()).or(length);
                }
                (length, crate::util::bug_pbt_g9::digest(&mut r))
            });
            let mut conn = Conn { reader: BufReader::new(server.try_clone().unwrap()), stream: server, body_used: false, pre: None, head: false };
            let grown = crate::util::bug_pbt_g9::peak_growth(|| conn.send_file("application/x-tar", &path, &[]).unwrap());
            drop(conn);
            prop_assert_eq!(reader.join().unwrap(), (Some(len), want));
            prop_assert!(grown < 32 << 20, "{} bytes held for an object of {}", grown, len);
        });
    });
}
