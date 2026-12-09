//! Property tests for past bugs in Go-template rendering (tests/bug_pbt/bugs/A-36.json).
//! The expected outcome and error text come from a model of Go's
//! `text/template` with `missingkey=error` over maps (as `docker inspect`
//! runs it): the first map lacking the next key fails the action, and the
//! position is `line:col` of the `.` before that key (byte column, 0-based
//! within its line, as dockerd 29 prints it).

use super::*;
use proptest::prelude::*;
use serde_json::json;

const KEYS: [&str; 5] = ["a", "b", "State", "名前", "x_1"];

fn leaf() -> impl Strategy<Value = Value> {
    prop_oneof![Just(Value::Null), any::<bool>().prop_map(Value::from), (-5i64..5).prop_map(Value::from), "[a-z]{0,3}".prop_map(Value::from), Just(json!([1, {"a": 1}]))]
}

fn tree() -> impl Strategy<Value = Value> {
    leaf().prop_recursive(3, 24, 4, |inner| {
        proptest::collection::btree_map(proptest::sample::select(KEYS.to_vec()).prop_map(String::from), inner, 0..4).prop_map(|m| Value::Object(m.into_iter().collect()))
    })
}

fn root() -> impl Strategy<Value = Value> {
    proptest::collection::btree_map(proptest::sample::select(KEYS.to_vec()).prop_map(String::from), tree(), 0..5).prop_map(|m| Value::Object(m.into_iter().collect()))
}

#[derive(Debug, Clone)]
struct Shape {
    prefix: Vec<&'static str>,
    bind: Option<usize>,
    base: usize,
    open: &'static str,
    close: &'static str,
    steps: Vec<(bool, usize)>,
    trailing: Vec<usize>,
}

fn shape() -> impl Strategy<Value = Shape> {
    (
        proptest::collection::vec(proptest::sample::select(vec!["x ", "\n", "日本語", " ", "\t"]), 0..5),
        proptest::option::of(0usize..8),
        0usize..3,
        proptest::sample::select(vec!["{{", "{{ ", "{{- "]),
        proptest::sample::select(vec!["}}", " }}", " -}}"]),
        proptest::collection::vec((prop::bool::weighted(0.75), 0usize..8), 1..5),
        proptest::collection::vec(0usize..8, 0..3),
    )
        .prop_map(|(prefix, bind, base, open, close, steps, trailing)| Shape { prefix, bind, base, open, close, steps, trailing })
}

/// Outcome of the model: Ok, or (token, key, byte offset of the `.` before key).
fn model(v: &Value, s: &Shape) -> (String, Option<(String, String, usize)>) {
    let mut src: String = s.prefix.concat();
    // `{{$v := .K}}` binds an existing object child of the root.
    let mut bound = None;
    if let Some(i) = s.bind {
        let objs: Vec<(&String, &Value)> = v.as_object().unwrap().iter().filter(|(_, x)| x.is_object()).collect();
        if !objs.is_empty() {
            let (k, x) = objs[i % objs.len()];
            src.push_str(&format!("{{{{$v := .{}}}}}", k));
            bound = Some(x);
        }
    }
    // Dot and `$` are the root at top level; `$v` is the bound object.
    let (prefix, start) = match (s.base, bound) {
        (2, Some(b)) => ("$v.", b),
        (1, _) => ("$.", v),
        _ => (".", v),
    };
    let mut segs: Vec<String> = Vec::new();
    let mut cur = Some(start);
    let mut missing: Option<usize> = None;
    for (exists, idx) in &s.steps {
        let Some(Value::Object(m)) = cur else { break };
        if *exists && !m.is_empty() {
            let (k, x) = m.iter().nth(idx % m.len()).unwrap();
            segs.push(k.clone());
            cur = Some(x);
            if !x.is_object() {
                break;
            }
        } else {
            let absent: Vec<&str> = KEYS.iter().copied().filter(|k| !m.contains_key(*k)).collect();
            let k = if absent.is_empty() { "zz".to_string() } else { absent[idx % absent.len()].to_string() };
            missing = Some(segs.len());
            segs.push(k);
            // Anything after the first missing key is never looked up.
            segs.extend(s.trailing.iter().map(|i| KEYS[i % KEYS.len()].to_string()));
            break;
        }
    }
    let token = format!("{}{}", prefix, segs.join("."));
    src.push_str(s.open);
    let tok_at = src.len();
    src.push_str(&token);
    src.push_str(s.close);
    let err = missing.map(|j| {
        let dot = tok_at + prefix.len() - 1 + segs[..j].iter().map(|x| x.len() + 1).sum::<usize>();
        (token.clone(), segs[j].clone(), dot)
    });
    (src, err)
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 768, ..ProptestConfig::default() })]

    /// A-36: a strict (`docker inspect`) render fails exactly when the path
    /// reaches a map without the next key, with Go's message and position;
    /// the default render never fails on a missing key.
    #[test]
    fn a36_prop_strict_render_fails_exactly_on_missing_map_keys(v in root(), s in shape()) {
        let (src, want) = model(&v, &s);
        let strict = Template::new(&src).unwrap().missing_key_error().render(&v);
        match &want {
            None => prop_assert!(strict.is_ok(), "src {:?}: {:?}", src, strict.err().map(|e| e.to_string())),
            Some((token, key, dot)) => {
                let before = &src[..*dot];
                let line = before.matches('\n').count() + 1;
                let col = dot - before.rfind('\n').map(|i| i + 1).unwrap_or(0);
                let msg = format!("template: :{}:{}: executing \"\" at <{}>: map has no entry for key \"{}\"", line, col, token, key);
                prop_assert_eq!(strict.map_err(|e| e.to_string()), Err(msg), "src {:?}", src);
            }
        }
        prop_assert!(Template::new(&src).unwrap().render(&v).is_ok(), "default render of {:?}", src);
    }
}

/// A-36: the PR's reproduction: `{{.State.Nope}}` is an error for inspect.
#[test]
fn a36_example_missing_state_key() {
    let v = json!({"State": {"Pid": 1}});
    assert_eq!(
        Template::new("{{.State.Nope}}").unwrap().missing_key_error().render(&v).unwrap_err().to_string(),
        "template: :1:8: executing \"\" at <.State.Nope>: map has no entry for key \"Nope\""
    );
    assert_eq!(Template::new("{{.State.Nope}}").unwrap().render(&v).unwrap(), "<no value>");
}
