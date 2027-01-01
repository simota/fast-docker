//! Property tests for past bugs in the Dockerfile builder and its build cache
//! (tests/bug_pbt/bugs: A-62..A-66, A-68, B-31, C-01, C-14, F-49, F-57, F-58).
//! Expected results come from small reference models written from the
//! Dockerfile / BuildKit semantics (path globbing, COPY placement, ONBUILD,
//! BuildKit vertex names, LRU pruning), not from this module's helpers.
//!
//! Builds run for real (`build_with_output`, `FROM scratch` / local images, no
//! RUN) inside a child test process with its own FAST_DOCKER_ROOT, so no test here
//! touches the user's store and none needs a registry.

use super::*;
use proptest::prelude::*;
use proptest::test_runner::{Config, TestCaseError, TestRunner};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};

// ---------------------------------------------------------------- harness

/// Runs `body` in a child process of this test binary with a fresh FAST_DOCKER_ROOT
/// (the pattern of `ops::tests::isolated_store_case`).
fn store_case(test: &str, body: impl FnOnce()) {
    if std::env::var("FAST_DOCKER_G6A_STORE_TEST").as_deref() == Ok(test) {
        body();
        return;
    }
    let root = std::env::temp_dir().join(format!("fast-docker-g6a-store-{}", util::random_id()));
    fs::create_dir_all(&root).unwrap();
    let result = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", test, "--nocapture", "--test-threads=1"])
        .env("FAST_DOCKER_G6A_STORE_TEST", test)
        .env("FAST_DOCKER_ROOT", &root)
        .output()
        .unwrap();
    let _ = fs::remove_dir_all(&root);
    let stdout = String::from_utf8_lossy(&result.stdout);
    assert!(result.status.success(), "child case failed: {}\n{}", stdout, String::from_utf8_lossy(&result.stderr));
    assert!(stdout.contains("1 passed"), "child ran no test named {}: {}", test, stdout);
}

fn run_prop<S: Strategy>(cases: u32, strat: S, f: impl Fn(S::Value) -> Result<(), TestCaseError>)
where
    S::Value: std::fmt::Debug,
{
    let mut r = TestRunner::new(Config { cases, failure_persistence: None, ..Config::default() });
    if let Err(e) = r.run(&strat, f) {
        panic!("{}", e);
    }
}

fn tmpdir(tag: &str) -> PathBuf {
    // below the child store root, which store_case removes
    let d = util::root().join(format!("g6a-{}-{}", tag, util::random_id()));
    fs::create_dir_all(&d).unwrap();
    d
}

fn opts_for(ctx: &Path, dockerfile: &Path) -> BuildOpts {
    BuildOpts {
        tags: vec![],
        attest_names: vec![],
        provenance: None,
        sbom: None,
        dockerfile: Some(dockerfile.to_string_lossy().to_string()),
        build_args: vec![],
        no_cache: true,
        quiet: true,
        target: None,
        labels: vec![],
        platform: None,
        pull: false,
        context: ctx.to_string_lossy().to_string(),
        secrets: vec![],
        ssh: vec![],
        session: None,
        named_contexts: vec![],
        extra_hosts: vec![],
    }
}

/// Builds `dockerfile` (kept outside the context) with `ctx` as the context.
fn build_df(ctx: &Path, dockerfile: &str, tweak: impl FnOnce(&mut BuildOpts)) -> Result<String> {
    let dfdir = tmpdir("df");
    let df = dfdir.join("Dockerfile");
    fs::write(&df, dockerfile).unwrap();
    let mut o = opts_for(ctx, &df);
    tweak(&mut o);
    let r = build_with_output(&o, Box::new(std::io::sink()));
    let _ = fs::remove_dir_all(&dfdir);
    r
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Entry {
    Dir,
    File(String),
}

fn walk(dir: &Path, rel: &str, out: &mut BTreeMap<String, Entry>) {
    let Ok(rd) = fs::read_dir(dir) else { return };
    for e in rd.flatten() {
        let name = e.file_name().to_string_lossy().to_string();
        let r = if rel.is_empty() { name } else { format!("{}/{}", rel, name) };
        let md = fs::symlink_metadata(e.path()).unwrap();
        if md.is_dir() {
            out.insert(r.clone(), Entry::Dir);
            walk(&e.path(), &r, out);
        } else {
            out.insert(r, Entry::File(fs::read_to_string(e.path()).unwrap_or_default()));
        }
    }
}

/// The image's merged filesystem.
fn image_tree(id: &str) -> BTreeMap<String, Entry> {
    let d = tmpdir("flat");
    let dst = d.join("root");
    flatten_image(id, &dst).unwrap();
    let mut out = BTreeMap::new();
    walk(&dst, "", &mut out);
    let _ = fs::remove_dir_all(&d);
    out
}

/// Entries strictly below `prefix/` with the prefix removed.
fn under(tree: &BTreeMap<String, Entry>, prefix: &str) -> BTreeMap<String, Entry> {
    let p = format!("{}/", prefix);
    tree.iter().filter_map(|(k, v)| k.strip_prefix(&p).map(|r| (r.to_string(), v.clone()))).collect()
}

/// Adds every ancestor directory of every path (what any copy creates).
fn with_ancestors(mut m: BTreeMap<String, Entry>) -> BTreeMap<String, Entry> {
    let keys: Vec<String> = m.keys().cloned().collect();
    for k in keys {
        let mut acc = String::new();
        let segs: Vec<&str> = k.split('/').collect();
        for s in &segs[..segs.len() - 1] {
            if !acc.is_empty() {
                acc.push('/');
            }
            acc.push_str(s);
            m.entry(acc.clone()).or_insert(Entry::Dir);
        }
    }
    m
}

// ---------------------------------------------------------------- context model

/// Directories of the generated build contexts (`d3` stays empty). Names are
/// unique across the tree, so copies into one destination never collide.
const DIRS: [&str; 4] = ["", "d0", "d1", "d0/d2"];
const EXTS: [&str; 3] = ["txt", "log", "md"];

#[derive(Debug, Clone)]
struct Tree {
    files: Vec<(usize, usize)>,
    ignore: Vec<prop::sample::Index>,
}

impl Tree {
    fn base_entries(&self) -> BTreeMap<String, Entry> {
        let mut m = BTreeMap::new();
        for d in ["d0", "d1", "d0/d2", "d3"] {
            m.insert(d.to_string(), Entry::Dir);
        }
        for (i, (d, e)) in self.files.iter().enumerate() {
            let name = format!("f{}.{}", i, EXTS[*e]);
            let p = if DIRS[*d].is_empty() { name } else { format!("{}/{}", DIRS[*d], name) };
            m.insert(p, Entry::File(format!("content-{}", i)));
        }
        m
    }

    /// Exact context paths listed in `.dockerignore`.
    fn ignored(&self) -> Vec<String> {
        let keys: Vec<String> = self.base_entries().keys().cloned().collect();
        let mut v: Vec<String> = self.ignore.iter().map(|i| keys[i.index(keys.len())].clone()).collect();
        v.sort();
        v.dedup();
        v
    }

    fn entries(&self) -> BTreeMap<String, Entry> {
        let mut m = self.base_entries();
        let ig = self.ignored();
        if !ig.is_empty() {
            m.insert(".dockerignore".into(), Entry::File(ig.iter().map(|p| format!("{}\n", p)).collect()));
        }
        m
    }

    fn write(&self, ctx: &Path) {
        for (p, e) in self.entries() {
            match e {
                Entry::Dir => fs::create_dir_all(ctx.join(&p)).unwrap(),
                Entry::File(c) => {
                    fs::create_dir_all(ctx.join(&p).parent().unwrap()).unwrap();
                    fs::write(ctx.join(&p), c).unwrap();
                }
            }
        }
    }

    /// `.dockerignore` excludes the listed path and everything below it.
    fn excluded(&self, p: &str) -> bool {
        self.ignored().iter().any(|i| p == i || p.starts_with(&format!("{}/", i)))
    }
}

fn tree() -> impl Strategy<Value = Tree> {
    (prop::collection::vec((0usize..4, 0usize..3), 0..8), prop::collection::vec(any::<prop::sample::Index>(), 0..3)).prop_map(|(files, ignore)| Tree { files, ignore })
}

/// Reference wildcard match of one path segment: `*` any run, `?` one char.
fn seg_match(p: &[u8], s: &[u8]) -> bool {
    match p.first() {
        None => s.is_empty(),
        Some(b'*') => (0..=s.len()).any(|i| seg_match(&p[1..], &s[i..])),
        Some(b'?') => !s.is_empty() && seg_match(&p[1..], &s[1..]),
        Some(c) => s.first() == Some(c) && seg_match(&p[1..], &s[1..]),
    }
}

/// Go `filepath.Match` on `/`-separated paths: segment by segment.
fn path_match(pat: &str, path: &str) -> bool {
    let ps: Vec<&str> = pat.split('/').collect();
    let ss: Vec<&str> = path.split('/').collect();
    ps.len() == ss.len() && ps.iter().zip(&ss).all(|(p, s)| seg_match(p.as_bytes(), s.as_bytes()))
}

fn clean(p: &str) -> String {
    p.split('/').filter(|s| !s.is_empty() && *s != ".").collect::<Vec<_>>().join("/")
}

fn basename(p: &str) -> String {
    p.rsplit('/').next().unwrap_or(p).to_string()
}

/// COPY semantics: what `COPY [--parents] [--exclude=E].. <sources> /out/`
/// puts below /out, given the context paths each source resolved to.
fn model_copy(t: &Tree, matched: &[String], parents: bool, excludes: &[String]) -> BTreeMap<String, Entry> {
    let all = t.entries();
    let ex = |rel: &str| {
        let segs: Vec<&str> = rel.split('/').collect();
        (1..=segs.len()).any(|n| {
            let anc = segs[..n].join("/");
            excludes.iter().any(|e| path_match(&clean(e), &anc))
        })
    };
    let mut out = BTreeMap::new();
    for m in matched {
        let is_dir = m.is_empty() || all.get(m) == Some(&Entry::Dir);
        if !is_dir {
            let dst = if parents { m.clone() } else { basename(m) };
            out.insert(dst, all[m].clone());
            continue;
        }
        if parents && !m.is_empty() {
            out.insert(m.clone(), Entry::Dir);
        }
        for (p, e) in &all {
            let rel = if m.is_empty() { Some(p.as_str()) } else { p.strip_prefix(&format!("{}/", m)) };
            let Some(rel) = rel else { continue };
            if t.excluded(p) || ex(rel) {
                continue;
            }
            let dst = if parents && !m.is_empty() { format!("{}/{}", m, rel) } else { rel.to_string() };
            out.insert(dst, e.clone());
        }
    }
    with_ancestors(out)
}

/// Context paths a wildcard source resolves to (not ignored, any depth).
fn glob_matches(t: &Tree, pat: &str) -> Vec<String> {
    t.entries().keys().filter(|p| !t.excluded(p) && path_match(&clean(pat), p)).cloned().collect()
}

fn glob() -> impl Strategy<Value = String> {
    let seg = prop::sample::select(vec!["*", "*.txt", "*.log", "f*", "d?", "d0", "d1", "d2", "f1.*", "zz*", "?0*", "*.md", "f?.txt"]);
    (prop::sample::select(vec!["", "./", "/"]), prop::collection::vec(seg, 1..4)).prop_map(|(pre, segs)| {
        let mut p = segs.join("/");
        if !p.contains(['*', '?']) {
            p.push('*');
        }
        format!("{}{}", pre, p)
    })
}

// ---------------------------------------------------------------- A-62

const KNOWN: [&str; 18] = ["FROM", "RUN", "CMD", "LABEL", "MAINTAINER", "EXPOSE", "ENV", "ADD", "COPY", "ENTRYPOINT", "VOLUME", "USER", "WORKDIR", "ARG", "ONBUILD", "STOPSIGNAL", "HEALTHCHECK", "SHELL"];

#[derive(Debug, Clone)]
enum Line {
    Blank,
    Comment,
    /// keyword, number of continuation lines, a blank/comment line inside the continuation
    Instr(String, usize, u8),
    /// RUN heredoc whose body has lines that look like instructions
    Heredoc(String, Vec<String>),
}

fn keyword() -> impl Strategy<Value = String> {
    let known = (prop::sample::select(KNOWN.to_vec()), any::<u32>()).prop_map(|(k, mask)| k.chars().enumerate().map(|(i, c)| if (mask >> (i % 32)) & 1 == 1 { c.to_ascii_lowercase() } else { c }).collect::<String>());
    let unknown = prop::sample::select(vec!["NOTACMD", "notacmd", "Form", "COPPY", "RUNN", "env2", "FROMX", "Cmdx"]).prop_map(String::from);
    prop_oneof![4 => known, 1 => unknown]
}

fn line() -> impl Strategy<Value = Line> {
    prop_oneof![
        1 => Just(Line::Blank),
        1 => Just(Line::Comment),
        5 => (keyword(), 0usize..3, 0u8..3).prop_map(|(k, n, x)| Line::Instr(k, n, x)),
        1 => (prop::sample::select(vec!["RUN", "run", "Run"]), prop::collection::vec(prop::sample::select(vec!["NOTACMD here", "echo hi", "FORM x", "COPPY a b"]).prop_map(String::from), 0..3)).prop_map(|(k, b)| Line::Heredoc(k.into(), b)),
    ]
}

/// Renders the Dockerfile and the expected parse: Ok(uppercase keywords) or the
/// first unknown keyword with the physical line it starts on.
fn render(directive: u8, lines: &[Line]) -> (String, std::result::Result<Vec<String>, String>) {
    let mut out: Vec<String> = Vec::new();
    let esc = if directive == 2 { '`' } else { '\\' };
    match directive {
        1 => out.push("# syntax=docker/dockerfile:1".into()),
        2 => out.push("# escape=`".into()),
        _ => {}
    }
    let mut cmds = Vec::new();
    let mut err = None;
    for l in lines {
        match l {
            Line::Blank => out.push(String::new()),
            Line::Comment => out.push("# a comment line".into()),
            Line::Instr(k, n, x) => {
                let start = out.len() + 1;
                if *n == 0 {
                    out.push(format!("{} arg0", k));
                } else {
                    out.push(format!("{} arg0 {}", k, esc));
                    for j in 1..=*n {
                        if j == 1 && *x == 1 {
                            out.push("# inside a continuation".into());
                        }
                        if j == 1 && *x == 2 {
                            out.push(String::new());
                        }
                        out.push(if j == *n { format!("  arg{}", j) } else { format!("  arg{} {}", j, esc) });
                    }
                }
                if KNOWN.contains(&k.to_ascii_uppercase().as_str()) {
                    cmds.push(k.to_ascii_uppercase());
                } else if err.is_none() {
                    err = Some(format!("dockerfile parse error on line {}: unknown instruction: {}", start, k));
                }
            }
            Line::Heredoc(k, body) => {
                out.push(format!("{} <<EOF", k));
                out.extend(body.iter().cloned());
                out.push("EOF".into());
                cmds.push("RUN".into());
            }
        }
    }
    let text = out.iter().map(|l| format!("{}\n", l)).collect();
    (text, err.map_or(Ok(cmds), Err))
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 512, failure_persistence: None, ..ProptestConfig::default() })]

    /// A-62: the parser rejects the first unknown instruction (any case) up
    /// front with BuildKit's message naming the line it starts on and the
    /// keyword as written; continuations, comments, an escape directive and
    /// heredoc bodies do not shift or fake it. Known instructions parse.
    #[test]
    fn a62_prop_unknown_instruction_rejected_at_parse_with_line(directive in 0u8..3, lines in prop::collection::vec(line(), 0..8)) {
        let (text, expected) = render(directive, &lines);
        let got = parse_dockerfile(&text).map(|v| v.iter().map(|i| i.cmd.clone()).collect::<Vec<_>>()).map_err(|e| e.to_string());
        prop_assert_eq!(got, expected, "dockerfile:\n{}", text);
    }
}

#[test]
fn a62_example_typo_reported_with_line() {
    let e = parse_dockerfile("FROM scratch\nNOTACMD x\n").unwrap_err().to_string();
    assert_eq!(e, "dockerfile parse error on line 2: unknown instruction: NOTACMD");
}

// ---------------------------------------------------------------- A-63, A-64, A-66

/// A-63: a wildcard source that matches nothing is allowed (BuildKit
/// AllowEmptyWildcard); every wildcard source copies exactly the context paths
/// it matches (minus .dockerignore), a directory match copying its contents.
#[test]
fn a63_prop_wildcard_sources_copy_exactly_their_matches() {
    store_case("build::bug_pbt_g6a::a63_prop_wildcard_sources_copy_exactly_their_matches", || {
        run_prop(48, (tree(), prop::collection::vec(glob(), 1..3)), |(t, pats)| {
            let ctx = tmpdir("ctx");
            t.write(&ctx);
            let df = format!("FROM scratch\nCOPY {} /out/\n", pats.join(" "));
            let res = build_df(&ctx, &df, |_| {});
            let _ = fs::remove_dir_all(&ctx);
            let id = res.map_err(|e| TestCaseError::fail(format!("{:#}\n{}", e, df)))?;
            let matched: Vec<String> = pats.iter().flat_map(|p| glob_matches(&t, p)).collect();
            prop_assert_eq!(under(&image_tree(&id), "out"), model_copy(&t, &matched, false, &[]), "{}", df);
            Ok(())
        });
    });
}

#[test]
fn a63_example_unmatched_wildcard_is_not_an_error() {
    store_case("build::bug_pbt_g6a::a63_example_unmatched_wildcard_is_not_an_error", || {
        let ctx = tmpdir("ctx");
        fs::write(ctx.join("a.txt"), "a").unwrap();
        let id = build_df(&ctx, "FROM scratch\nCOPY a.txt *.nomatch /out/\n", |_| {}).unwrap();
        assert_eq!(under(&image_tree(&id), "out"), BTreeMap::from([("a.txt".to_string(), Entry::File("a".into()))]));
    });
}

/// A COPY source as written: a path that does not exist, or a context file
/// (missing when .dockerignore excludes it), with `./`, `/` and trailing `/`.
#[derive(Debug, Clone)]
enum Src {
    Missing(&'static str),
    File(prop::sample::Index),
}

fn source() -> impl Strategy<Value = (Src, &'static str, &'static str)> {
    let s = prop_oneof![prop::sample::select(vec!["missing", "d0/missing", "d0/d2/nope.txt", "zz/yy", "d3/x"]).prop_map(Src::Missing), any::<prop::sample::Index>().prop_map(Src::File)];
    (s, prop::sample::select(vec!["", "./", "/"]), prop::sample::select(vec!["", "/"]))
}

/// A-64: a missing (or .dockerignore'd) non-wildcard COPY source fails with
/// BuildKit's message `failed to compute cache key: failed to calculate
/// checksum of ref R::R: "/<path>": not found`, the path cleaned of `./`, a
/// leading `/` and a trailing `/`; present sources succeed.
#[test]
fn a64_prop_missing_source_reports_buildkit_not_found() {
    store_case("build::bug_pbt_g6a::a64_prop_missing_source_reports_buildkit_not_found", || {
        run_prop(48, (tree(), source()), |(t, (src, pre, post))| {
            let files: Vec<String> = t.entries().into_iter().filter(|(p, e)| matches!(e, Entry::File(_)) && p != ".dockerignore").map(|(p, _)| p).collect();
            let path = match src {
                Src::Missing(p) => p.to_string(),
                Src::File(_) if files.is_empty() => "missing".to_string(),
                Src::File(i) => files[i.index(files.len())].clone(),
            };
            let written = format!("{}{}{}", pre, path, post);
            let present = t.entries().contains_key(&path) && !t.excluded(&path);
            let ctx = tmpdir("ctx");
            t.write(&ctx);
            let res = build_df(&ctx, &format!("FROM scratch\nCOPY {} /out/\n", written), |_| {});
            let _ = fs::remove_dir_all(&ctx);
            match (present, res) {
                (true, Ok(_)) => {}
                (true, Err(e)) => return Err(TestCaseError::fail(format!("present source {:?} failed: {:#}", written, e))),
                (false, Ok(_)) => return Err(TestCaseError::fail(format!("missing source {:?} built", written))),
                (false, Err(e)) => {
                    let msg = e.to_string();
                    let rest = msg.strip_prefix("failed to compute cache key: failed to calculate checksum of ref ").ok_or_else(|| TestCaseError::fail(format!("message {:?}", msg)))?;
                    let (refs, tail) = rest.split_once(": ").ok_or_else(|| TestCaseError::fail(format!("message {:?}", msg)))?;
                    let (a, b) = refs.split_once("::").ok_or_else(|| TestCaseError::fail(format!("refs {:?}", refs)))?;
                    for r in [a, b] {
                        prop_assert!(r.len() == 25 && r.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit()), "ref {:?}", r);
                    }
                    prop_assert_eq!(tail, format!("\"/{}\": not found", path));
                }
            }
            Ok(())
        });
    });
}

#[test]
fn a64_example_missing_file_message() {
    store_case("build::bug_pbt_g6a::a64_example_missing_file_message", || {
        let ctx = tmpdir("ctx");
        let e = build_df(&ctx, "FROM scratch\nCOPY ./nope/ /out/\n", |_| {}).unwrap_err().to_string();
        assert!(e.starts_with("failed to compute cache key: failed to calculate checksum of ref ") && e.ends_with(": \"/nope\": not found"), "{}", e);
    });
}

fn literal_dir() -> impl Strategy<Value = String> {
    prop::sample::select(vec![".", "d0", "d1", "d0/d2", "d3", "./d0", "d0/"]).prop_map(String::from)
}

fn exclude_pattern() -> impl Strategy<Value = String> {
    (prop::sample::select(vec!["", "./"]), prop::sample::select(vec!["*.log", "*.md", "*.txt", "d2", "d2/*", "d2/*.log", "f1.*", "f?.txt"])).prop_map(|(a, b)| format!("{}{}", a, b))
}

/// A-66 (--parents): every source keeps its context path below the
/// destination (a directory source as that directory, a wildcard match at its
/// own path), and without --parents only the base name / contents.
#[test]
fn a66_prop_parents_keeps_source_paths() {
    store_case("build::bug_pbt_g6a::a66_prop_parents_keeps_source_paths", || {
        let src = prop_oneof![literal_dir(), glob()];
        run_prop(48, (tree(), prop::collection::vec(src, 1..3), any::<bool>()), |(t, srcs, parents)| {
            let ctx = tmpdir("ctx");
            t.write(&ctx);
            let flag = if parents { "--parents " } else { "" };
            let df = format!("FROM scratch\nCOPY {}{} /out/\n", flag, srcs.join(" "));
            let res = build_df(&ctx, &df, |_| {});
            let _ = fs::remove_dir_all(&ctx);
            let matched: Vec<String> = srcs.iter().flat_map(|s| if s.contains(['*', '?']) { glob_matches(&t, s) } else { vec![clean(s)] }).collect();
            if matched.iter().any(|m| t.excluded(m)) {
                prop_assert!(res.is_err(), "ignored literal source built: {}", df);
                return Ok(());
            }
            let id = res.map_err(|e| TestCaseError::fail(format!("{:#}\n{}", e, df)))?;
            prop_assert_eq!(under(&image_tree(&id), "out"), model_copy(&t, &matched, parents, &[]), "{}", df);
            Ok(())
        });
    });
}

/// A-66 (--exclude): a directory source copies every path below it except
/// those an exclude pattern matches (the path or one of its parents, relative
/// to the source), with or without --parents.
#[test]
fn a66_prop_exclude_drops_matching_paths() {
    store_case("build::bug_pbt_g6a::a66_prop_exclude_drops_matching_paths", || {
        run_prop(48, (tree(), prop::collection::vec(literal_dir(), 1..3), prop::collection::vec(exclude_pattern(), 1..3), any::<bool>()), |(t, srcs, excludes, parents)| {
            let ctx = tmpdir("ctx");
            t.write(&ctx);
            let flags: String = excludes.iter().map(|e| format!("--exclude={} ", e)).collect();
            let pflag = if parents { "--parents " } else { "" };
            let df = format!("FROM scratch\nCOPY {}{}{} /out/\n", pflag, flags, srcs.join(" "));
            let res = build_df(&ctx, &df, |_| {});
            let _ = fs::remove_dir_all(&ctx);
            let matched: Vec<String> = srcs.iter().map(|s| clean(s)).collect();
            if matched.iter().any(|m| t.excluded(m)) {
                prop_assert!(res.is_err(), "ignored literal source built: {}", df);
                return Ok(());
            }
            let id = res.map_err(|e| TestCaseError::fail(format!("{:#}\n{}", e, df)))?;
            prop_assert_eq!(under(&image_tree(&id), "out"), model_copy(&t, &matched, parents, &excludes), "{}", df);
            Ok(())
        });
    });
}

#[test]
fn a66_example_parents_and_exclude() {
    store_case("build::bug_pbt_g6a::a66_example_parents_and_exclude", || {
        let ctx = tmpdir("ctx");
        fs::create_dir_all(ctx.join("a/b")).unwrap();
        fs::write(ctx.join("a/b/f"), "f").unwrap();
        fs::create_dir_all(ctx.join("src")).unwrap();
        fs::write(ctx.join("src/keep.txt"), "k").unwrap();
        fs::write(ctx.join("src/drop.log"), "d").unwrap();
        let id = build_df(&ctx, "FROM scratch\nCOPY --parents a/b/f /p/\nCOPY --exclude=*.log src/ /src/\n", |_| {}).unwrap();
        let t = image_tree(&id);
        assert!(t.contains_key("p/a/b/f") && !t.contains_key("p/f"), "{:?}", t);
        assert!(t.contains_key("src/keep.txt") && !t.contains_key("src/drop.log"), "{:?}", t);
    });
}

// ---------------------------------------------------------------- A-65

#[derive(Debug, Clone)]
enum Op {
    Copy(usize),
    Env(usize, usize),
    Label(usize, usize),
}

fn op() -> impl Strategy<Value = Op> {
    prop_oneof![(0usize..4).prop_map(Op::Copy), (0usize..3, 0usize..4).prop_map(|(k, v)| Op::Env(k, v)), (0usize..3, 0usize..4).prop_map(|(k, v)| Op::Label(k, v))]
}

/// The instruction text of `op` at position `pos` of a build (COPY targets are
/// unique per position, so no two copies overwrite each other).
fn op_text(op: &Op, who: &str, pos: usize) -> String {
    match op {
        Op::Copy(i) => format!("COPY f{}.txt /{}{}/", i, who, pos),
        Op::Env(k, v) => format!("ENV E{}={}{}", k, who, v),
        Op::Label(k, v) => format!("LABEL l{}={}{}", k, who, v),
    }
}

#[derive(Debug, Default, Clone, PartialEq)]
struct Effect {
    files: BTreeMap<String, Entry>,
    env: BTreeMap<String, String>,
    labels: BTreeMap<String, String>,
}

fn apply(e: &mut Effect, op: &Op, who: &str, pos: usize) {
    match op {
        Op::Copy(i) => {
            e.files.insert(format!("{}{}/f{}.txt", who, pos, i), Entry::File(format!("ob-{}", i)));
            e.files.insert(format!("{}{}", who, pos), Entry::Dir);
        }
        Op::Env(k, v) => {
            e.env.insert(format!("E{}", k), format!("{}{}", who, v));
        }
        Op::Label(k, v) => {
            e.labels.insert(format!("l{}", k), format!("{}{}", who, v));
        }
    }
}

fn observed(id: &str) -> (Effect, Option<serde_json::Value>) {
    let img = image::load(id).unwrap();
    let env = img.config.config.env.clone().unwrap_or_default().iter().filter_map(|kv| kv.split_once('=').map(|(k, v)| (k.to_string(), v.to_string()))).collect();
    let labels = img.config.config.labels.clone().unwrap_or_default();
    (Effect { files: image_tree(id), env, labels }, img.config.config.extra.get("OnBuild").cloned())
}

/// A-65: `FROM base` runs the base image's ONBUILD triggers right after FROM
/// (in the child's context, before the child's own instructions), and the
/// child image does not inherit them: its OnBuild holds only the child's own
/// ONBUILD instructions, which run in turn for a grandchild.
#[test]
fn a65_prop_onbuild_triggers_run_once_in_the_child() {
    store_case("build::bug_pbt_g6a::a65_prop_onbuild_triggers_run_once_in_the_child", || {
        let ctx = tmpdir("ctx");
        for i in 0..4 {
            fs::write(ctx.join(format!("f{}.txt", i)), format!("ob-{}", i)).unwrap();
        }
        run_prop(24, (prop::collection::vec(op(), 0..4), prop::collection::vec(op(), 0..4), prop::collection::vec(op(), 0..3), prop::collection::vec(op(), 0..3)), |(base_own, triggers, child_own, child_triggers)| {
            // base
            let mut df = "FROM scratch\n".to_string();
            let mut want = Effect::default();
            for (p, o) in base_own.iter().enumerate() {
                df.push_str(&op_text(o, "b", p));
                df.push('\n');
                apply(&mut want, o, "b", p);
            }
            for (p, o) in triggers.iter().enumerate() {
                df.push_str(&format!("ONBUILD {}\n", op_text(o, "t", p)));
            }
            build_df(&ctx, &df, |o| o.tags = vec!["g6a-base:1".into()]).map_err(|e| TestCaseError::fail(format!("{:#}", e)))?;
            // child: triggers first, then its own instructions
            let mut cdf = "FROM g6a-base:1\n".to_string();
            for (p, o) in triggers.iter().enumerate() {
                apply(&mut want, o, "t", p);
            }
            for (p, o) in child_own.iter().enumerate() {
                cdf.push_str(&op_text(o, "c", p));
                cdf.push('\n');
                apply(&mut want, o, "c", p);
            }
            for (p, o) in child_triggers.iter().enumerate() {
                cdf.push_str(&format!("ONBUILD {}\n", op_text(o, "u", p)));
            }
            let child = build_df(&ctx, &cdf, |o| o.tags = vec!["g6a-child:1".into()]).map_err(|e| TestCaseError::fail(format!("{:#}", e)))?;
            want.files = with_ancestors(want.files.clone());
            let (got, onbuild) = observed(&child);
            prop_assert_eq!(&got, &want, "base:\n{}child:\n{}", df, cdf);
            let child_ob: Vec<serde_json::Value> = child_triggers.iter().enumerate().map(|(p, o)| json!(op_text(o, "u", p))).collect();
            prop_assert_eq!(onbuild, (!child_ob.is_empty()).then(|| json!(child_ob)), "child OnBuild");
            // grandchild: only the child's triggers run
            let g = build_df(&ctx, "FROM g6a-child:1\n", |_| {}).map_err(|e| TestCaseError::fail(format!("{:#}", e)))?;
            let mut gwant = want.clone();
            for (p, o) in child_triggers.iter().enumerate() {
                apply(&mut gwant, o, "u", p);
            }
            gwant.files = with_ancestors(gwant.files.clone());
            let (ggot, gob) = observed(&g);
            prop_assert_eq!(&ggot, &gwant, "grandchild of\n{}", cdf);
            prop_assert_eq!(gob, None);
            Ok(())
        });
    });
}

#[test]
fn a65_example_trigger_runs_and_is_not_inherited() {
    store_case("build::bug_pbt_g6a::a65_example_trigger_runs_and_is_not_inherited", || {
        let ctx = tmpdir("ctx");
        fs::write(ctx.join("f0.txt"), "x").unwrap();
        build_df(&ctx, "FROM scratch\nONBUILD COPY f0.txt /triggered/\n", |o| o.tags = vec!["g6a-ob:1".into()]).unwrap();
        let id = build_df(&ctx, "FROM g6a-ob:1\n", |_| {}).unwrap();
        let (got, ob) = observed(&id);
        assert!(got.files.contains_key("triggered/f0.txt"));
        assert_eq!(ob, None);
    });
}

// ---------------------------------------------------------------- A-68, C-01

#[derive(Debug, Clone, PartialEq)]
enum Ev {
    Step(String),
    Completed(String),
    Cached,
}

#[derive(Default)]
struct Rec(Mutex<Vec<Ev>>);

impl BuildSession for Rec {
    fn secret(&self, _: &str) -> Result<Option<Vec<u8>>> {
        Ok(None)
    }
    fn ssh_agent(&self, _: &str) -> Result<Option<PathBuf>> {
        Ok(None)
    }
    fn step(&self, name: &str) {
        self.0.lock().unwrap().push(Ev::Step(name.into()));
    }
    fn completed_status(&self, id: &str) {
        self.0.lock().unwrap().push(Ev::Completed(id.into()));
    }
    fn cached(&self) {
        self.0.lock().unwrap().push(Ev::Cached);
    }
}

#[derive(Debug, Clone)]
enum Base {
    Scratch,
    /// 0: `g6a-pinned:1` (has a repo digest), 1: `g6a-plain:1` (none)
    Image(usize),
    /// an earlier named stage
    Stage(usize),
}

#[derive(Debug, Clone)]
enum SI {
    Copy(usize, Option<usize>),
    Add(usize),
    Workdir(usize, Option<usize>),
    Env(usize),
    Arg(usize),
    Label,
}

fn si() -> impl Strategy<Value = SI> {
    prop_oneof![
        3 => (0usize..3, prop::option::of(0usize..4)).prop_map(|(f, v)| SI::Copy(f, v)),
        1 => (0usize..3).prop_map(SI::Add),
        2 => (0usize..3, prop::option::of(0usize..4)).prop_map(|(w, v)| SI::Workdir(w, v)),
        1 => (0usize..2).prop_map(SI::Env),
        1 => (2usize..4).prop_map(SI::Arg),
        1 => Just(SI::Label),
    ]
}

#[derive(Debug, Clone)]
struct StageGen {
    base: Base,
    named: bool,
    body: Vec<SI>,
}

fn stages() -> impl Strategy<Value = Vec<StageGen>> {
    prop::collection::vec((0usize..4, 0usize..3, any::<bool>(), prop::collection::vec(si(), 0..5)), 1..4).prop_map(|v| {
        v.into_iter()
            .enumerate()
            .map(|(i, (b, j, named, body))| {
                let base = match b {
                    0 => Base::Scratch,
                    1 | 2 => Base::Image(b - 1),
                    _ if i > 0 => Base::Stage(j % i),
                    _ => Base::Scratch,
                };
                StageGen { base, named, body }
            })
            .collect()
    })
}

const PINNED: &str = "sha256:5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a";

/// Renders the stages as a Dockerfile and models BuildKit's session events:
/// per stage, filesystem steps (RUN/COPY/ADD/WORKDIR, plus the FROM of an
/// image base) are numbered 1..total, labelled `[<stage> n/total]` only when
/// there are several stages, the counter right-aligned to the width of total,
/// and the text has ARG/ENV references expanded. After an image FROM come its
/// `resolve <ref>@<digest>` status (only when the image has a repo digest)
/// and CACHED, unless the stage's first filesystem step is WORKDIR.
fn render_stages(st: &[StageGen]) -> (String, Vec<Ev>) {
    let mut df = String::new();
    let mut evs = Vec::new();
    let multi = st.len() > 1;
    let mut stage_env: Vec<BTreeMap<String, String>> = Vec::new();
    for (i, s) in st.iter().enumerate() {
        // a Stage base must name a named stage; otherwise use scratch
        let base = match &s.base {
            Base::Stage(j) if st[*j].named => Base::Stage(*j),
            Base::Stage(_) => Base::Scratch,
            b => b.clone(),
        };
        let base_ref = match &base {
            Base::Scratch => "scratch".to_string(),
            Base::Image(0) => "g6a-pinned:1".into(),
            Base::Image(_) => "g6a-plain:1".into(),
            Base::Stage(j) => format!("s{}", j),
        };
        df.push_str(&format!("FROM {}{}\n", base_ref, if s.named { format!(" AS s{}", i) } else { String::new() }));
        let mut vars: BTreeMap<String, String> = match &base {
            Base::Stage(j) => stage_env[*j].clone(),
            _ => BTreeMap::new(),
        };
        let mut env = vars.clone();
        let image = matches!(base, Base::Image(_));
        let fs_count = s.body.iter().filter(|x| matches!(x, SI::Copy(..) | SI::Add(_) | SI::Workdir(..))).count();
        let total = fs_count + image as usize;
        let label = if multi { format!("{} ", if s.named { format!("s{}", i) } else { format!("stage-{}", i) }) } else { String::new() };
        let width = total.to_string().len();
        let mut done = 0;
        let mut vertex = |text: String, evs: &mut Vec<Ev>| {
            done += 1;
            evs.push(Ev::Step(format!("[{}{:>width$}/{}] {}", label, done, total, text, width = width)));
        };
        if let Base::Image(k) = base {
            let full = format!("docker.io/library/{}", base_ref);
            evs.push(Ev::Step(format!("[internal] load metadata for {}", full)));
            if k == 0 {
                vertex(format!("FROM {}@{}", full, PINNED), &mut evs);
                evs.push(Ev::Completed(format!("resolve {}@{}", full, PINNED)));
            } else {
                vertex(format!("FROM {}", full), &mut evs);
            }
            let first_fs = s.body.iter().find(|x| matches!(x, SI::Copy(..) | SI::Add(_) | SI::Workdir(..)));
            if !matches!(first_fs, Some(SI::Workdir(..))) {
                evs.push(Ev::Cached);
            }
        }
        let var = |v: &Option<usize>, vars: &BTreeMap<String, String>| v.map(|k| (format!("${{V{}}}", k), vars.get(&format!("V{}", k)).cloned().unwrap_or_default())).unwrap_or_default();
        for (p, x) in s.body.iter().enumerate() {
            match x {
                SI::Copy(f, v) => {
                    let (r, val) = var(v, &vars);
                    df.push_str(&format!("COPY f{}.txt /c{}{}/\n", f, p, r));
                    vertex(format!("COPY f{}.txt /c{}{}/", f, p, val), &mut evs);
                }
                SI::Add(f) => {
                    df.push_str(&format!("ADD f{}.txt /a{}/\n", f, p));
                    vertex(format!("ADD f{}.txt /a{}/", f, p), &mut evs);
                }
                SI::Workdir(w, v) => {
                    let (r, val) = var(v, &vars);
                    df.push_str(&format!("WORKDIR /w{}{}\n", w, r));
                    vertex(format!("WORKDIR /w{}{}", w, val), &mut evs);
                }
                SI::Env(k) => {
                    df.push_str(&format!("ENV V{}=e{}s{}\n", k, p, i));
                    vars.insert(format!("V{}", k), format!("e{}s{}", p, i));
                    env.insert(format!("V{}", k), format!("e{}s{}", p, i));
                }
                SI::Arg(k) => {
                    df.push_str(&format!("ARG V{}=a{}s{}\n", k, p, i));
                    vars.insert(format!("V{}", k), format!("a{}s{}", p, i));
                }
                SI::Label => df.push_str(&format!("LABEL l{}=x\n", p)),
            }
        }
        stage_env.push(env);
    }
    (df, evs)
}

fn session_store_setup(ctx: &Path) {
    for i in 0..3 {
        fs::write(ctx.join(format!("f{}.txt", i)), format!("s{}", i)).unwrap();
    }
    let pinned = build_df(ctx, "FROM scratch\nCOPY f0.txt /pinned/\n", |o| o.tags = vec!["g6a-pinned:1".into()]).unwrap();
    image::register(&image::read_blob(&pinned).unwrap(), Some(format!("g6a-pinned@{}", PINNED)), None).unwrap();
    build_df(ctx, "FROM scratch\nCOPY f1.txt /plain/\n", |o| o.tags = vec!["g6a-plain:1".into()]).unwrap();
}

fn session_events(ctx: &Path, df: &str) -> Result<Vec<Ev>> {
    let rec = Arc::new(Rec::default());
    let r2 = rec.clone();
    build_df(ctx, df, move |o| o.session = Some(r2 as Arc<dyn BuildSession>))?;
    let ev = rec.0.lock().unwrap().clone();
    Ok(ev)
}

/// A-68: BuildKit-session step names are numbered per stage over the
/// filesystem steps only, labelled with the stage when there are several,
/// right-aligned, with arguments expanded (see [`render_stages`]).
#[test]
fn a68_prop_session_steps_numbered_per_stage_fs_steps() {
    store_case("build::bug_pbt_g6a::a68_prop_session_steps_numbered_per_stage_fs_steps", || {
        let ctx = tmpdir("ctx");
        session_store_setup(&ctx);
        run_prop(64, stages(), |st| {
            let (df, want) = render_stages(&st);
            let got = session_events(&ctx, &df).map_err(|e| TestCaseError::fail(format!("{:#}\n{}", e, df)))?;
            let steps = |v: &[Ev]| v.iter().filter(|e| matches!(e, Ev::Step(_))).cloned().collect::<Vec<_>>();
            prop_assert_eq!(steps(&got), steps(&want), "{}", df);
            Ok(())
        });
    });
}

#[test]
fn a68_example_e2e_steps() {
    store_case("build::bug_pbt_g6a::a68_example_e2e_steps", || {
        let ctx = tmpdir("ctx");
        session_store_setup(&ctx);
        let ev = session_events(&ctx, "FROM g6a-plain:1 AS base\nENV A=b\nWORKDIR /app\nCOPY f0.txt /x/\nCOPY f1.txt /y/\nFROM base\nCOPY f2.txt /$A/\n").unwrap();
        assert!(ev.contains(&Ev::Step("[base 2/4] WORKDIR /app".into())), "{:?}", ev);
        assert!(ev.contains(&Ev::Step("[stage-1 1/1] COPY f2.txt /b/".into())), "{:?}", ev);
    });
}

/// C-01: after the FROM vertex of an image base comes `resolve <ref>@<digest>`
/// iff the image has a repo digest, then CACHED unless the stage's first
/// filesystem step is WORKDIR (see [`render_stages`]).
#[test]
fn c01_prop_from_resolve_and_cached_follow_buildkit() {
    store_case("build::bug_pbt_g6a::c01_prop_from_resolve_and_cached_follow_buildkit", || {
        let ctx = tmpdir("ctx");
        session_store_setup(&ctx);
        run_prop(64, stages(), |st| {
            let (df, want) = render_stages(&st);
            let got = session_events(&ctx, &df).map_err(|e| TestCaseError::fail(format!("{:#}\n{}", e, df)))?;
            // what follows each FROM vertex, up to the next step
            let after_from = |v: &[Ev]| {
                let mut out: Vec<Vec<Ev>> = Vec::new();
                let mut cur: Option<Vec<Ev>> = None;
                for e in v {
                    match e {
                        Ev::Step(s) => {
                            out.extend(cur.take());
                            if s.contains("] FROM ") {
                                cur = Some(Vec::new());
                            }
                        }
                        other => {
                            if let Some(c) = cur.as_mut() {
                                c.push(other.clone());
                            }
                        }
                    }
                }
                out.extend(cur);
                out
            };
            prop_assert_eq!(after_from(&got), after_from(&want), "{}", df);
            Ok(())
        });
    });
}

#[test]
fn c01_example_workdir_first_is_not_cached() {
    store_case("build::bug_pbt_g6a::c01_example_workdir_first_is_not_cached", || {
        let ctx = tmpdir("ctx");
        session_store_setup(&ctx);
        let ev = session_events(&ctx, "FROM g6a-pinned:1\nCOPY f0.txt /x/\n").unwrap();
        let full = "docker.io/library/g6a-pinned:1";
        assert_eq!(ev[1..4].to_vec(), vec![Ev::Step(format!("[1/2] FROM {}@{}", full, PINNED)), Ev::Completed(format!("resolve {}@{}", full, PINNED)), Ev::Cached]);
        let ev = session_events(&ctx, "FROM g6a-pinned:1\nWORKDIR /w\n").unwrap();
        assert!(!ev.contains(&Ev::Cached), "{:?}", ev);
    });
}

// ---------------------------------------------------------------- B-31

fn fs_step() -> impl Strategy<Value = (u8, usize)> {
    (0u8..3, 0usize..3)
}

/// B-31: rebuilding with every step cached gives the same image ID, because
/// the config's `created` is the time of the last layer (not "now"). The
/// generated Dockerfiles have filesystem steps only (COPY, ADD, WORKDIR of a
/// new directory): their history entries all come from the cache.
#[test]
fn b31_prop_cached_rebuild_keeps_image_id() {
    store_case("build::bug_pbt_g6a::b31_prop_cached_rebuild_keeps_image_id", || {
        let ctx = tmpdir("ctx");
        for i in 0..3 {
            fs::write(ctx.join(format!("f{}.txt", i)), format!("r{}", i)).unwrap();
        }
        run_prop(24, prop::collection::vec(fs_step(), 1..5), |steps| {
            let mut df = "FROM scratch\n".to_string();
            for (p, (k, f)) in steps.iter().enumerate() {
                df.push_str(&match k {
                    0 => format!("COPY f{}.txt /c{}/\n", f, p),
                    1 => format!("ADD f{}.txt /a{}/\n", f, p),
                    _ => format!("WORKDIR /w{}\n", p),
                });
            }
            let first = build_df(&ctx, &df, |o| o.no_cache = false).map_err(|e| TestCaseError::fail(format!("{:#}", e)))?;
            let second = build_df(&ctx, &df, |o| o.no_cache = false).map_err(|e| TestCaseError::fail(format!("{:#}", e)))?;
            prop_assert_eq!(&first, &second, "{}", df);
            Ok(())
        });
    });
}

#[test]
fn b31_example_rebuild_same_id() {
    store_case("build::bug_pbt_g6a::b31_example_rebuild_same_id", || {
        let ctx = tmpdir("ctx");
        fs::write(ctx.join("a"), "a").unwrap();
        let df = "FROM scratch\nCOPY a /a\n";
        let a = build_df(&ctx, df, |o| o.no_cache = false).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
        assert_eq!(a, build_df(&ctx, df, |o| o.no_cache = false).unwrap());
    });
}

// ---------------------------------------------------------------- C-14

/// C-14: the built image carries a provenance attestation iff provenance was
/// requested: without it the image is a plain OCI manifest (no index, no
/// attestation); with it an index whose attestation records the build args,
/// labels and target in `request.args` exactly when mode=max and there are any.
#[test]
fn c14_prop_attestation_follows_the_request() {
    store_case("build::bug_pbt_g6a::c14_prop_attestation_follows_the_request", || {
        let ctx = tmpdir("ctx");
        fs::write(ctx.join("f"), "f").unwrap();
        let mode = prop::option::of(prop::sample::select(vec!["min", "max"]));
        let kv = prop::collection::btree_map(prop::sample::select(vec!["A", "B", "C"]), prop::sample::select(vec!["1", "x", ""]), 0..3);
        run_prop(24, (mode, kv.clone(), kv), |(mode, args, labels)| {
            let df = "FROM scratch\nCOPY f /f\n";
            let id = build_df(&ctx, df, |o| {
                o.provenance = mode.map(String::from);
                o.build_args = args.iter().map(|(k, v)| format!("{}={}", k, v)).collect();
                o.labels = labels.iter().map(|(k, v)| format!("{}={}", k, v)).collect();
            })
            .map_err(|e| TestCaseError::fail(format!("{:#}", e)))?;
            let img = image::load(&id).unwrap();
            let top = img.descriptor();
            let att = transfer::attestations_for(&id);
            match mode {
                None => {
                    prop_assert_eq!(top["mediaType"].as_str(), Some(crate::registry::MT_OCI_MANIFEST));
                    prop_assert!(att.is_empty(), "unrequested attestation: {:?}", att);
                }
                Some(m) => {
                    prop_assert_eq!(top["mediaType"].as_str(), Some(crate::registry::MT_OCI_INDEX));
                    prop_assert_eq!(att.len(), 1);
                    let manifest: serde_json::Value = serde_json::from_slice(&att[0].1).unwrap();
                    let layer = manifest["layers"].as_array().unwrap().iter().find(|l| l["annotations"]["in-toto.io/predicate-type"] == "https://slsa.dev/provenance/v1").cloned().unwrap();
                    let st: serde_json::Value = serde_json::from_slice(&image::read_blob(layer["digest"].as_str().unwrap()).unwrap()).unwrap();
                    let request = &st["predicate"]["buildDefinition"]["externalParameters"]["request"];
                    let mut want = serde_json::Map::new();
                    for (k, v) in &args {
                        want.insert(format!("build-arg:{}", k), json!(v));
                    }
                    for (k, v) in &labels {
                        want.insert(format!("label:{}", k), json!(v));
                    }
                    if m == "max" && !want.is_empty() {
                        prop_assert_eq!(&request["args"], &serde_json::Value::Object(want));
                    } else {
                        prop_assert!(request.get("args").is_none(), "args recorded for mode={}: {}", m, request);
                    }
                }
            }
            Ok(())
        });
    });
}

#[test]
fn c14_example_no_provenance_plain_manifest() {
    store_case("build::bug_pbt_g6a::c14_example_no_provenance_plain_manifest", || {
        let ctx = tmpdir("ctx");
        fs::write(ctx.join("f"), "f").unwrap();
        let id = build_df(&ctx, "FROM scratch\nCOPY f /f\n", |_| {}).unwrap();
        assert!(transfer::attestations_for(&id).is_empty());
    });
}

// ---------------------------------------------------------------- F-49 (selection)

#[derive(Debug, Clone)]
struct Rcd {
    n: usize,
    kind: &'static str,
    desc: &'static str,
    used: i128,
    size: u64,
}

fn rname(n: usize) -> String {
    format!("{:x}{}", n, "e".repeat(63))
}

fn records() -> impl Strategy<Value = Vec<Rcd>> {
    prop::collection::vec((prop::sample::select(vec!["regular", "source.local", "exec.cachemount"]), prop::sample::select(vec!["COPY a /", "RUN make", "RUN make test", "ADD b /"]), 0u64..60), 0..10).prop_flat_map(|v| {
        let n = v.len();
        // distinct last-used times (no tie-break is part of the contract)
        (Just(v), Just((0..n).collect::<Vec<usize>>()).prop_shuffle()).prop_map(|(v, order)| {
            v.into_iter().enumerate().map(|(i, (kind, desc, size))| Rcd { n: i, kind, desc, used: 1_000_000_000_000 + order[i] as i128 * 1_000_000_000, size }).collect()
        })
    })
}

fn rjson(r: &Rcd) -> serde_json::Value {
    json!({"ID": rname(r.n)[..25].to_string(), "Type": r.kind, "Description": r.desc, "InUse": false, "Shared": false, "Size": r.size, "LastUsedAt": util::rfc3339(r.used)})
}

#[derive(Debug, Clone, Default)]
struct PruneModel {
    until: Option<i128>,
    id: Option<String>,
    kind: Option<String>,
    desc: Option<String>,
    inuse: Option<bool>,
    shared: Option<bool>,
    private: Option<bool>,
    parent: bool,
}

impl PruneModel {
    fn matches(&self, r: &Rcd) -> bool {
        self.until.is_none_or(|u| r.used < u)
            && self.id.as_ref().is_none_or(|i| rname(r.n).starts_with(i.as_str()))
            && self.kind.as_ref().is_none_or(|k| k == r.kind)
            && self.desc.as_ref().is_none_or(|d| r.desc.contains(d.as_str()))
            // fast-docker records are never in use, never shared (so private) and have no parent
            && self.inuse.is_none_or(|b| !b)
            && self.shared.is_none_or(|b| !b)
            && self.private.is_none_or(|b| b)
            && !self.parent
    }

    /// LRU: the matching records, least recently used first, until what is left
    /// of the whole cache fits in `keep` (all of them when keep is 0).
    fn select(&self, rs: &[Rcd], keep: u64) -> Vec<usize> {
        let mut m: Vec<&Rcd> = rs.iter().filter(|r| self.matches(r)).collect();
        m.sort_by_key(|r| r.used);
        let total: u64 = rs.iter().map(|r| r.size).sum();
        if keep == 0 {
            return m.iter().map(|r| r.n).collect();
        }
        let mut k = 0;
        let mut freed = 0;
        while k < m.len() && total - freed > keep {
            freed += m[k].size;
            k += 1;
        }
        m[..k].iter().map(|r| r.n).collect()
    }
}

fn prune_model() -> impl Strategy<Value = PruneModel> {
    (
        prop::option::of(0i128..12),
        prop::option::of(prop::sample::select(vec!["0", "1", "2e", "3eee", "zz", "a"])),
        prop::option::of(prop::sample::select(vec!["regular", "source.local", "frontend"])),
        prop::option::of(prop::sample::select(vec!["make", "RUN", "test", "COPY a", "zzz"])),
        (prop::option::of(any::<bool>()), prop::option::of(any::<bool>()), prop::option::of(any::<bool>()), prop::bool::weighted(0.1)),
    )
        .prop_map(|(u, id, kind, desc, (inuse, shared, private, parent))| PruneModel {
            until: u.map(|k| 1_000_000_000_000 + k * 1_000_000_000 - 500_000_000),
            id: id.map(String::from),
            kind: kind.map(String::from),
            desc: desc.map(String::from),
            inuse,
            shared,
            private,
            parent,
        })
}

fn filters_of(m: &PruneModel) -> crate::filters::Filters {
    let mut f = crate::filters::Filters::default();
    if let Some(u) = m.until {
        f.add("until", &util::rfc3339(u));
    }
    for (k, v) in [("id", &m.id), ("type", &m.kind), ("description", &m.desc)] {
        if let Some(v) = v {
            f.add(k, v);
        }
    }
    for (k, v) in [("inuse", m.inuse), ("shared", m.shared), ("private", m.private)] {
        if let Some(b) = v {
            f.add(k, &b.to_string());
        }
    }
    if m.parent {
        f.add("parent", "abc");
    }
    f
}

fn select_ids(p: &CachePrune, rs: &[Rcd]) -> Vec<usize> {
    let entries = rs.iter().map(|r| (PathBuf::from(rname(r.n)), rname(r.n), rjson(r), r.used, r.size)).collect();
    let mut got: Vec<usize> = select_entries(p, entries).into_iter().map(|(path, _)| rs.iter().find(|r| path.to_str() == Some(rname(r.n).as_str())).unwrap().n).collect();
    got.sort();
    got
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 1024, failure_persistence: None, ..ProptestConfig::default() })]

    /// F-49: build cache pruning removes exactly the records the filters select
    /// (until: last used before; id prefix; type; description substring;
    /// inuse/shared/private/parent against the records' own fields), least
    /// recently used first and only until what is left fits keep-storage.
    #[test]
    fn f49_prop_prune_selects_filtered_lru_prefix(rs in records(), m in prune_model(), keep in prop_oneof![Just(0u64), 1u64..400]) {
        let p = CachePrune::from_filters(&filters_of(&m), keep).unwrap();
        let mut want = m.select(&rs, keep);
        want.sort();
        prop_assert_eq!(select_ids(&p, &rs), want);
    }

    /// F-49: unknown filter keys and malformed until values are rejected.
    #[test]
    fn f49_prop_bad_filters_rejected(key in prop::sample::select(vec!["label", "dangling", "bogus", "before"]), until in prop::sample::select(vec!["not-a-time", "12x"])) {
        let mut f = crate::filters::Filters::default();
        f.add(key, "x");
        prop_assert!(CachePrune::from_filters(&f, 0).is_err());
        let mut f = crate::filters::Filters::default();
        f.add("until", until);
        prop_assert!(CachePrune::from_filters(&f, 0).is_err());
    }
}

#[test]
fn f49_example_keep_storage_keeps_recent() {
    let rs: Vec<Rcd> = (0..3).map(|i| Rcd { n: i, kind: "regular", desc: "RUN x", used: 1_000_000_000_000 + i as i128 * 1_000_000_000, size: 10 }).collect();
    let p = CachePrune::from_filters(&crate::filters::Filters::default(), 15).unwrap();
    assert_eq!(select_ids(&p, &rs), vec![0, 1]);
}

// ---------------------------------------------------------------- F-57, F-58

const OLD: std::time::Duration = std::time::Duration::from_secs(1_000_000_000);

fn reset_cache() {
    let _ = fs::remove_dir_all(cache_dir());
}

fn age_cache() {
    for e in fs::read_dir(cache_dir()).into_iter().flatten().flatten() {
        fs::File::options().write(true).open(e.path()).unwrap().set_modified(std::time::UNIX_EPOCH + OLD).unwrap();
    }
}

fn chain_df(d: &[u8]) -> String {
    let mut df = "FROM scratch\n".to_string();
    for s in d {
        df.push_str(&format!("COPY f{}.txt /d{}/\n", s, s));
    }
    df
}

fn lru_ctx() -> PathBuf {
    let ctx = tmpdir("ctx");
    for i in 0..2 {
        fs::write(ctx.join(format!("f{}.txt", i)), format!("l{}", i)).unwrap();
    }
    ctx
}

/// F-57: a cache hit refreshes the record's LastUsedAt. After each build (all
/// records aged first), exactly the records of that build's steps (one per
/// prefix of its step list) are recent, and pruning `until` the build's start
/// removes every other record and none of them.
#[test]
fn f57_prop_cache_hit_refreshes_last_used() {
    store_case("build::bug_pbt_g6a::f57_prop_cache_hit_refreshes_last_used", || {
        let ctx = lru_ctx();
        let dfs = prop::collection::vec((prop::collection::vec(0u8..2, 1..4), any::<bool>()), 1..5);
        run_prop(24, dfs, |ops| {
            reset_cache();
            let mut model: BTreeSet<Vec<u8>> = BTreeSet::new();
            for (d, prune) in &ops {
                age_cache();
                // file times come from the coarse kernel clock: allow it to lag
                let t0 = util::now_nanos() - 100_000_000;
                build_df(&ctx, &chain_df(d), |o| o.no_cache = false).map_err(|e| TestCaseError::fail(format!("{:#}", e)))?;
                let prefixes: BTreeSet<Vec<u8>> = (1..=d.len()).map(|n| d[..n].to_vec()).collect();
                model.extend(prefixes.iter().cloned());
                let recs = cache_records();
                prop_assert_eq!(recs.len(), model.len());
                let fresh = recs.iter().filter(|r| util::parse_rfc3339(r["LastUsedAt"].as_str().unwrap()).unwrap() >= t0).count();
                prop_assert_eq!(fresh, prefixes.len(), "steps of {:?} after {:?}", d, ops);
                if *prune {
                    let (deleted, _) = prune_cache(&CachePrune { until: Some(t0), ..Default::default() }).unwrap();
                    prop_assert_eq!(deleted.len(), model.len() - prefixes.len());
                    model = prefixes;
                    prop_assert_eq!(cache_records().len(), model.len());
                }
            }
            Ok(())
        });
    });
}

#[test]
fn f57_example_hit_is_recent() {
    store_case("build::bug_pbt_g6a::f57_example_hit_is_recent", || {
        let ctx = lru_ctx();
        build_df(&ctx, &chain_df(&[0]), |o| o.no_cache = false).unwrap();
        age_cache();
        let t0 = util::now_nanos();
        build_df(&ctx, &chain_df(&[0]), |o| o.no_cache = false).unwrap();
        let (deleted, _) = prune_cache(&CachePrune { until: Some(t0), ..Default::default() }).unwrap();
        assert!(deleted.is_empty(), "{:?}", deleted);
    });
}

/// F-58: a record's CreatedAt is its creation: stable across later cache hits
/// and never after its LastUsedAt.
#[test]
fn f58_prop_created_at_stable_across_hits() {
    store_case("build::bug_pbt_g6a::f58_prop_created_at_stable_across_hits", || {
        let ctx = lru_ctx();
        run_prop(16, prop::collection::vec(prop::collection::vec(0u8..2, 1..4), 1..5), |builds| {
            reset_cache();
            let mut first: BTreeMap<String, String> = BTreeMap::new();
            for d in &builds {
                build_df(&ctx, &chain_df(d), |o| o.no_cache = false).map_err(|e| TestCaseError::fail(format!("{:#}", e)))?;
                for r in cache_records() {
                    let id = r["ID"].as_str().unwrap().to_string();
                    let c = r["CreatedAt"].as_str().unwrap().to_string();
                    let u = r["LastUsedAt"].as_str().unwrap();
                    prop_assert!(util::parse_rfc3339(&c).unwrap() <= util::parse_rfc3339(u).unwrap(), "{} after {}", c, u);
                    let was = first.entry(id).or_insert(c.clone()).clone();
                    prop_assert_eq!(was, c, "CreatedAt moved after {:?}", builds);
                }
            }
            Ok(())
        });
    });
}

#[test]
fn f58_example_created_kept_after_hit() {
    store_case("build::bug_pbt_g6a::f58_example_created_kept_after_hit", || {
        let ctx = lru_ctx();
        build_df(&ctx, &chain_df(&[1]), |o| o.no_cache = false).unwrap();
        let before = cache_records()[0]["CreatedAt"].clone();
        std::thread::sleep(std::time::Duration::from_millis(30));
        build_df(&ctx, &chain_df(&[1]), |o| o.no_cache = false).unwrap();
        assert_eq!(cache_records()[0]["CreatedAt"], before);
    });
}

// ---------------------------------------------------------------- G-66

/// G-66: a copied directory lands in a destination no layer has yet, however the
/// destination spells it (`./`, `.`, `/.`, dots inside), from the context and from
/// another stage, with an archive unpacked beside it or not.
#[test]
fn g66_prop_copy_into_a_new_directory_ignores_dots() {
    store_case("build::bug_pbt_g6a::g66_prop_copy_into_a_new_directory_ignores_dots", || {
        let dest = || (prop::collection::vec(prop::sample::select(vec!["a", "b", "."]), 0..4), prop::sample::select(vec!["/", "/."]), any::<bool>());
        run_prop(24, (tree(), dest(), any::<bool>(), any::<bool>(), prop::sample::select(vec!["COPY", "ADD"]), any::<bool>()), |(t, (segments, end, absolute), staged, file, instruction, packed)| {
            let packed = packed && instruction == "ADD";
            let t = Tree { files: t.files, ignore: vec![] };
            let ctx = tmpdir("ctx");
            t.write(&ctx);
            fs::write(ctx.join("single"), "one").unwrap();
            if packed {
                let mut b = tar::Builder::new(fs::File::create(ctx.join("packed.tar")).unwrap());
                let mut h = tar::Header::new_gnu();
                h.set_size(6);
                h.set_mode(0o644);
                h.set_uid(0);
                h.set_gid(0);
                h.set_mtime(0);
                b.append_data(&mut h, "packed", &b"packed"[..]).unwrap();
                b.into_inner().unwrap();
            }
            let below = segments.join("/");
            let destination = match (absolute, below.is_empty()) {
                (true, _) => format!("/new/{}{}", below, end),
                (false, true) => format!(".{}", end),
                (false, false) => format!("{}{}", below, end),
            };
            let source = match (file, packed) {
                (true, false) => "single",
                (false, false) => "./",
                (true, true) => "packed.tar single",
                (false, true) => "packed.tar ./",
            };
            let (stage, from) = if staged && instruction == "COPY" { ("FROM scratch AS src\nCOPY . /in/\n", "--from=src /in/") } else { ("", "") };
            let source = if from.is_empty() { format!(" {}", source) } else { format!(" {}{}", from, if file { "single" } else { "" }) };
            let dockerfile = format!("{}FROM scratch\nWORKDIR /new\n{}{} {}\n", stage, instruction, source, destination);
            let id = build_df(&ctx, &dockerfile, |_| {}).map_err(|e| TestCaseError::fail(format!("{}: {:#}", dockerfile, e)))?;
            let mut got = under(&image_tree(&id), &clean(&format!("new/{}", below)));
            let mut want = BTreeMap::from([("single".to_string(), Entry::File("one".into()))]);
            if !file {
                want.extend(t.entries());
            }
            if packed {
                want.insert("packed".into(), Entry::File("packed".into()));
            }
            got.remove("packed.tar");
            let _ = fs::remove_dir_all(&ctx);
            prop_assert_eq!(got, want, "{}", dockerfile);
            Ok(())
        });
    });
}

// ---------------------------------------------------------------- G-53

/// G-53: `ADD <url>` stores a download of any size whole without holding it in
/// memory.
#[test]
fn g53_prop_downloads_are_whole_and_not_held_in_memory() {
    store_case("build::bug_pbt_g6a::g53_prop_downloads_are_whole_and_not_held_in_memory", || {
        run_prop(3, (prop_oneof![1 => 0u64..200_000, 3 => (64u64 << 20)..(72 << 20)], any::<u8>()), |(len, seed)| {
            use std::io::BufRead;
            let dir = tmpdir("add");
            let object = dir.join("object");
            let want = crate::util::bug_pbt_g9::sparse_file(&object, len, seed);
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let url = format!("http://{}/object", listener.local_addr().unwrap());
            std::thread::spawn(move || {
                for s in listener.incoming() {
                    let mut s = s.unwrap();
                    let mut r = std::io::BufReader::new(s.try_clone().unwrap());
                    let mut line = String::new();
                    while r.read_line(&mut line).unwrap() > 2 {
                        line.clear();
                    }
                    write!(s, "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", len).unwrap();
                    let _ = std::io::copy(&mut fs::File::open(&object).unwrap(), &mut s);
                }
            });
            let ctx = tmpdir("ctx");
            let mut built = None;
            let grown = crate::util::bug_pbt_g9::peak_growth(|| built = Some(build_df(&ctx, &format!("FROM scratch\nADD {} /object\n", url), |_| {})));
            let id = built.unwrap().map_err(|e| TestCaseError::fail(format!("{:#}", e)))?;
            let flat = tmpdir("flat").join("root");
            flatten_image(&id, &flat).unwrap();
            prop_assert_eq!(crate::util::bug_pbt_g9::digest(&mut fs::File::open(flat.join("object")).unwrap()), want);
            prop_assert!(grown < 48 << 20, "{} bytes held for a download of {}", grown, len);
            Ok(())
        });
    });
}
